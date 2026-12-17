//! The JSON Schema of the authoring format, generated from [`IntermediateSchema`], and the
//! walk that finds every key a schema document writes that no object of it takes.
//!
//! The schema is the format's second statement, so it is generated from the type that reads
//! the document rather than written beside it. What serde takes that the type's fields do not
//! say is added to it here: each alias, as a property of its own. A key the drift guard
//! refuses by name is in it as `"not": {}`, with `"deprecated": true` and the reason, so an
//! editor flags it with the compiler's words.
//!
//! The walk reads a document against the schema and refuses every key no object takes, each
//! where it is written (`types[0].fields[1].nulable`), so a document with three misspelt keys
//! is refused once, for all three. It refuses only where the schema says an object is closed;
//! a shape it cannot judge is left to serde.

use std::{collections::HashSet, sync::OnceLock};

use fraiseql_core::utils::config_diagnostic::{DiagnosticCode, schema as config_schema};
use schemars::{Schema, SchemaGenerator, json_schema};
use serde_json::{Value, json};

use super::{IntermediateSchema, drift_guard};
use crate::diagnostic::{Diagnostic, Refused};

/// Where the schema is committed, from the repository root.
pub const AUTHORING_JSON_SCHEMA_PATH: &str = "docs/schemas/fraiseql-authoring.schema.json";

/// The schema's URL for this release, and its `$id`.
///
/// It is the committed file at the release's tag, so a document naming it under `$schema`
/// is checked against the format of the compiler it was written for.
#[must_use]
pub fn authoring_json_schema_url() -> String {
    format!(
        "https://raw.githubusercontent.com/fraiseql/fraiseql/v{}/{AUTHORING_JSON_SCHEMA_PATH}",
        env!("CARGO_PKG_VERSION")
    )
}

/// The JSON Schema an editor checks a schema document against.
#[must_use]
pub fn authoring_json_schema() -> Value {
    schema().clone()
}

/// The keys serde takes under another spelling: the object (`None` for the document's top
/// level, else its definition), the alias, and the key it spells.
pub(super) const ALIASES: &[(Option<&str>, &str, &str)] = &[
    (None, "federation", "federation_config"),
    (Some("IntermediateFactTable"), "type", "type_name"),
    (Some("IntermediateDimensionPath"), "path", "json_path"),
    (Some("IntermediateDimensionPath"), "type", "data_type"),
];

/// The top-level keys whose setting a `fraiseql.toml` table owns, and that table. The
/// compiler writes each into the document it compiles from that table.
pub(super) const TOML_OWNED: &[(&str, &str)] = &[
    ("federation_config", "federation"),
    ("auth", "auth"),
    ("subscriptions_config", "subscriptions"),
    ("validation_config", "validation"),
    ("debug_config", "debug"),
    ("mcp_config", "mcp"),
    ("rest_config", "rest"),
    ("grpc_config", "grpc"),
    ("changelog_config", "changelog"),
    ("hierarchies_config", "hierarchies"),
    ("query_defaults", "query_defaults"),
    ("security", "security"),
    ("session_variables", "session_variables"),
    ("locale", "locale"),
    ("periods", "periods"),
    ("accent_insensitive", "accent_insensitive"),
    ("functions_config", "functions"),
    ("observers_config", "observers"),
    ("inject_defaults", "inject_defaults"),
    ("naming_convention", "naming"),
];

/// The keys the drift guard refuses by name wherever their object is written: the
/// definition, the key, and why.
fn refused_by_name() -> Vec<(&'static str, String, String)> {
    let mut refused = Vec::new();
    for definition in ["IntermediateQuery", "IntermediateMutation"] {
        for (key, canonical) in
            drift_guard::DRIFTED_INJECT_KEYS.iter().chain(drift_guard::DRIFTED_SHAPE_KEYS)
        {
            refused.push((
                definition,
                (*key).to_owned(),
                format!("Not read by the compiler: write `{canonical}`."),
            ));
        }
    }
    for key in drift_guard::DRIFTED_SCOPE_KEYS {
        refused.push((
            "IntermediateField",
            (*key).to_owned(),
            format!("Not read by the compiler: write `{}`.", drift_guard::CANONICAL_SCOPE_KEY),
        ));
    }
    refused.push((
        "IntermediateSubscription",
        "expose".to_owned(),
        "Only a query or a mutation takes `expose`: a subscription is a client stream, and no \
         function consumes one."
            .to_owned(),
    ));
    for key in fraiseql_core::schema::GRPC_REMOVED_KEYS {
        refused.push((
            "GrpcConfig",
            key.to_owned(),
            fraiseql_core::schema::grpc_removed_key_refusal(key),
        ));
    }
    refused
}

fn schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let mut schema =
            serde_json::to_value(schemars::schema_for!(IntermediateSchema)).unwrap_or_default();
        for (definition, alias, key) in ALIASES {
            spell_also(object_mut(&mut schema, *definition), alias, key);
        }
        for (definition, key, reason) in refused_by_name() {
            object_mut(&mut schema, Some(definition))["properties"][key] = json!({
                "not": {},
                "deprecated": true,
                "description": reason,
            });
        }
        for (key, table) in TOML_OWNED {
            let property = &mut schema["properties"][*key];
            let said = property["description"].as_str().unwrap_or_default().to_owned();
            property["description"] = json!(format!(
                "{said}\n\nThe `[{table}]` table of fraiseql.toml owns this setting: the \
                 compiler writes it here from that table."
            ));
        }
        schema["$id"] = json!(authoring_json_schema_url());
        schema["title"] = json!("FraiseQL schema document");
        schema["description"] = json!(
            "The authoring format: the schema document an SDK writes and `fraiseql compile` \
             reads."
        );
        schema
    })
}

/// `alias` written into `object` as another spelling of its property `key`: a property of
/// its own, and one of the two written, as serde reads it. A required key is required in
/// either spelling, and no key is taken in both.
fn spell_also(object: &mut Value, alias: &str, key: &str) {
    let Some(mut property) = object["properties"].get(key).cloned() else {
        return;
    };
    property["description"] = json!(format!("Another spelling of `{key}`."));
    object["properties"][alias] = property;
    let required = object
        .get_mut("required")
        .and_then(Value::as_array_mut)
        .and_then(|required| {
            let at = required.iter().position(|k| k == key)?;
            required.remove(at);
            Some(())
        })
        .is_some();
    let either = if required {
        json!({"oneOf": [{"required": [key]}, {"required": [alias]}]})
    } else {
        json!({"not": {"required": [key, alias]}})
    };
    match object.get_mut("allOf").and_then(Value::as_array_mut) {
        Some(all) => all.push(either),
        None => object["allOf"] = json!([either]),
    }
}

/// The object schema `definition` names, or the document's top level.
fn object_mut<'s>(schema: &'s mut Value, definition: Option<&str>) -> &'s mut Value {
    match definition {
        None => schema,
        Some(name) => &mut schema["$defs"][name],
    }
}

/// Every key `raw` writes that no object of the authoring format takes, each a diagnostic
/// at its path, with the spelling meant when one is near.
#[must_use]
pub fn unknown_keys(raw: &Value) -> Vec<Diagnostic> {
    config_schema::unknown_json_keys(schema(), raw)
        .iter()
        .map(unknown_key)
        .collect()
}

fn unknown_key(unknown: &config_schema::UnknownKey) -> Diagnostic {
    let accepted: Vec<&str> = unknown.accepted.iter().map(String::as_str).collect();
    let near = fraiseql_core::runtime::suggest_similar(&unknown.key, &accepted)
        .first()
        .copied();
    let (path, place) = if unknown.table.is_empty() {
        (unknown.key.clone(), "at its top level".to_owned())
    } else {
        (format!("{}.{}", unknown.table, unknown.key), format!("in `{}`", unknown.table))
    };
    let key = &unknown.key;
    match near {
        Some(near) => Diagnostic::error(
            DiagnosticCode::UnknownKey,
            path,
            format!("the schema document takes no `{key}` {place}; did you mean `{near}`?"),
        )
        .suggesting(format!("`{near}`")),
        None => Diagnostic::error(
            DiagnosticCode::UnknownKey,
            path,
            format!(
                "the schema document takes no `{key}` {place}; remove it. There it takes: {}",
                accepted.join(", ")
            ),
        ),
    }
}

/// Refuse a schema document that writes a key the compiler does not read.
///
/// Every key the drift guard refuses by name ([`drift_guard::drifted_keys`]), then every
/// other key no object takes ([`unknown_keys`]), in one report.
///
/// Called on the raw document before it is deserialized, where serde would stop at the
/// first such key, with no code and no path.
///
/// # Errors
///
/// Returns every such key, as a [`Refused`].
pub fn refuse_unread_keys(raw: &Value) -> Result<(), Refused> {
    let mut found = drift_guard::drifted_keys(raw);
    let refused_by_name: HashSet<String> = found.iter().map(|d| d.path.clone()).collect();
    found.extend(unknown_keys(raw).into_iter().filter(|d| !refused_by_name.contains(&d.path)));
    Refused::unless_empty("Schema document validation", found)
}

/// The schema of an `inject_params` map: each parameter's source, `"<source>:<claim>"` or
/// `{"source": …, "claim": …}`.
pub(crate) fn inject_params(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "type": "object",
        "additionalProperties": {
            "oneOf": [
                {"type": "string", "pattern": ":"},
                {
                    "type": "object",
                    "properties": {"source": {"type": "string"}, "claim": {"type": "string"}},
                    "required": ["source", "claim"],
                    "additionalProperties": false
                }
            ]
        }
    })
}

/// The schema of a query's `read_routing`: `"any"`, `"primary"`, or
/// `{"replica": {"max_lag_ms": …}}`.
pub(crate) fn read_routing(_: &mut SchemaGenerator) -> Schema {
    json_schema!({
        "oneOf": [
            {"type": "string", "enum": ["any", "primary"]},
            {
                "type": "object",
                "properties": {
                    "replica": {
                        "type": "object",
                        "properties": {
                            "max_lag_ms": {"type": ["integer", "null"], "minimum": 0}
                        },
                        "additionalProperties": false
                    }
                },
                "required": ["replica"],
                "additionalProperties": false
            }
        ]
    })
}

/// The schema of an enum member's stored value: a string or an integer.
pub(crate) fn stored_enum_value(_: &mut SchemaGenerator) -> Schema {
    json_schema!({"type": ["string", "integer", "null"]})
}

#[cfg(test)]
mod tests;
