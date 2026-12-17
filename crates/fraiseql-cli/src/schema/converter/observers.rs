//! Declared observers, compiled into the shape the observer runtime reads.
//!
//! The server stores each compiled observer in `core.tb_observer` at boot and the runtime
//! loads it from there, reading an action through [`fraiseql_observers::ActionConfig`] and
//! the retry policy through [`fraiseql_observers::RetryConfig`]. A declaration is checked
//! against those types here, so what compiles is what delivers. An action goes through
//! [`ActionConfig::from_authored`], the check the admin API applies to the actions it is
//! sent.

use anyhow::{Context, Result};
use fraiseql_core::{
    schema::{CompiledSchema, ConditionRead, ObserverDefinition},
    utils::config_diagnostic::DiagnosticCode,
};
use fraiseql_observers::{
    ActionConfig, ConditionParser, FieldRead, body_template_placeholders, is_secret_header_name,
};
use tracing::warn;

use crate::{diagnostic::Diagnostic, schema::intermediate::IntermediateObserver};

/// Compile `declared` against `schema`, which holds every type and the `[observers]`
/// section: the observers the runtime can run as written.
///
/// Each declaration it cannot run is refused into `found`, at the observer's key. With
/// `[observers]` not enabled, the declarations are refused once, together, and not each
/// checked: none of them would fire.
///
/// # Errors
///
/// Returns an error that is not a refusal: a retry policy that does not serialize.
pub(super) fn compile(
    declared: &[IntermediateObserver],
    schema: &CompiledSchema,
    found: &mut Vec<Diagnostic>,
) -> Result<Vec<ObserverDefinition>> {
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    if !schema.observers_config.as_ref().is_some_and(|o| o.enabled) {
        let names: Vec<&str> = declared.iter().map(|o| o.name.as_str()).collect();
        found.push(Diagnostic::error(
            DiagnosticCode::SchemaConflict,
            "observers",
            format!(
                "this schema declares {} observer(s) ({}), and [observers] is not enabled: the \
                 server would start no observer runtime and none of them would fire. Set \
                 `enabled = true` under [observers], or remove the declarations",
                declared.len(),
                names.join(", ")
            ),
        ));
        return Ok(Vec::new());
    }
    let mut compiled = Vec::with_capacity(declared.len());
    for (index, observer) in declared.iter().enumerate() {
        let refused = found.len();
        let definition = compile_one(observer, schema, &format!("observers[{index}]"), found)?;
        if found.len() == refused {
            compiled.push(definition);
        }
    }
    Ok(compiled)
}

fn compile_one(
    observer: &IntermediateObserver,
    schema: &CompiledSchema,
    at: &str,
    found: &mut Vec<Diagnostic>,
) -> Result<ObserverDefinition> {
    let name = observer.name.as_str();
    let refused = found.len();
    let condition_warnings = check_condition(observer, schema).unwrap_or_else(|refusal| {
        found.push(Diagnostic::error(
            DiagnosticCode::InvalidValue,
            format!("{at}.condition"),
            format!("observer `{name}`: {refusal}"),
        ));
        Vec::new()
    });
    for (index, action) in observer.actions.iter().enumerate() {
        if let Err((code, key, refusal)) = check_action(action, &observer.entity, schema) {
            found.push(Diagnostic::error(
                code,
                super::found::joined(&format!("{at}.actions[{index}]"), &key),
                format!("observer `{name}`, action {index}: {refusal}"),
            ));
        }
    }
    let retry = observer.retry.resolved();
    let document = serde_json::to_value(&retry)
        .with_context(|| format!("observer `{name}`: `retry` does not serialize"))?;
    if let Err(e) = serde_json::from_value::<fraiseql_observers::RetryConfig>(document) {
        found.push(Diagnostic::error(
            DiagnosticCode::InvalidValue,
            format!("{at}.retry"),
            format!("observer `{name}`: `retry` is not a policy the runtime reads: {e}"),
        ));
    }
    if found.len() == refused {
        for message in condition_warnings.iter().chain(&captured_row_warnings(observer, schema)) {
            warn!(observer = name, "{message}");
        }
    }

    Ok(ObserverDefinition {
        name: observer.name.clone(),
        entity: observer.entity.clone(),
        event: observer.event.clone(),
        condition: observer.condition.clone(),
        actions: observer.actions.clone(),
        retry,
    })
}

/// Parse the observer's condition, and check each key it reads against the entity
/// ([`CompiledSchema::condition_key`]): the warnings to print once the observer is
/// accepted, one per message.
///
/// # Errors
///
/// Returns why the condition does not parse, or the refusal of the first key no event of
/// the entity can hold.
fn check_condition(
    observer: &IntermediateObserver,
    schema: &CompiledSchema,
) -> std::result::Result<Vec<String>, String> {
    let Some(condition) = observer.condition.as_deref() else {
        return Ok(Vec::new());
    };
    let ast = ConditionParser::new()
        .parse(condition)
        .map_err(|e| format!("`condition` {condition:?} does not parse: {e}"))?;
    // An entity the schema does not declare is refused by the validator before this runs.
    let Some(entity) = schema.find_type(&observer.entity) else {
        return Ok(Vec::new());
    };
    let mut warnings: Vec<String> = Vec::new();
    for (key, read) in ast.field_references() {
        if let Some(warning) = schema.condition_key(entity, key, condition_read(read))? {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    Ok(warnings)
}

/// The schema's name for how a condition reads a key.
const fn condition_read(read: FieldRead) -> ConditionRead {
    match read {
        FieldRead::Value => ConditionRead::Value,
        FieldRead::Presence => ConditionRead::Presence,
        FieldRead::Change => ConditionRead::Change,
    }
}

/// What the compile says of a declared observer it accepts: each webhook `body_template`
/// placeholder a captured row of the entity cannot fill
/// ([`CompiledSchema::captured_row_warning`]).
///
/// Values, apart from their emission, so the rule can be asserted.
pub(super) fn captured_row_warnings(
    observer: &IntermediateObserver,
    schema: &CompiledSchema,
) -> Vec<String> {
    let Some(entity) = schema.find_type(&observer.entity) else {
        return Vec::new();
    };
    observer
        .actions
        .iter()
        .filter_map(|action| ActionConfig::from_authored(action).ok())
        .filter_map(|action| match action {
            ActionConfig::Webhook { body_template, .. } => body_template,
            _ => None,
        })
        .flat_map(|template| body_template_placeholders(&template))
        .filter_map(|path| schema.captured_row_warning(entity, &path))
        .collect()
}

/// An action's refusal: its code, the key at fault under the action (empty for the action
/// itself), and why.
type ActionRefusal = (DiagnosticCode, String, String);

/// Refuse an action the runtime would not run as written: its first refusal.
fn check_action(
    action: &serde_json::Value,
    entity: &str,
    schema: &CompiledSchema,
) -> std::result::Result<(), ActionRefusal> {
    let Some(authored) = action.as_object() else {
        return Err((
            DiagnosticCode::InvalidValue,
            String::new(),
            "an action is an object with a `type`".to_owned(),
        ));
    };
    // Before the action is parsed, so the refusal cannot repeat the secret.
    if authored.get("signing_secret").is_some_and(|secret| !secret.is_null()) {
        return Err((
            DiagnosticCode::SchemaMisplaced,
            "signing_secret".to_owned(),
            "`signing_secret` writes the signing key into the compiled schema, a build \
             artifact. Name the environment variable that holds it with `signing_secret_env`"
                .to_owned(),
        ));
    }
    // The same for a header whose name says it carries a credential.
    if let Some(name) = authored
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .and_then(|headers| headers.keys().find(|name| is_secret_header_name(name)))
    {
        return Err((
            DiagnosticCode::SchemaMisplaced,
            format!("headers.{name}"),
            format!(
                "header `{name}` under `headers` writes its value into the compiled schema, a \
                 build artifact. Name the environment variable that holds it under `headers_env`"
            ),
        ));
    }
    let read = ActionConfig::from_authored(action)
        .map_err(|e| (DiagnosticCode::InvalidValue, String::new(), e.to_string()))?;

    let ActionConfig::Webhook {
        body_template: Some(template),
        ..
    } = &read
    else {
        return Ok(());
    };
    // An entity the schema does not declare is refused by the validator before this runs.
    let Some(entity) = schema.find_type(entity) else {
        return Ok(());
    };
    for path in body_template_placeholders(template) {
        if let Err(unfillable) = schema.document_path(entity, &path) {
            let held = unfillable.held.map_or_else(String::new, |key| {
                format!(" The document holds that field as `{key}`.")
            });
            return Err((
                DiagnosticCode::UnknownField,
                "body_template".to_owned(),
                format!(
                    "`body_template` placeholder `{{{{ {path} }}}}` names no field of `{}`: \
                     every event would be dead-lettered at delivery.{held}",
                    entity.name
                ),
            ));
        }
    }
    Ok(())
}
