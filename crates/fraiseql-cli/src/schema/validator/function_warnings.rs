//! Warnings for a function that runs as a global identity.
//!
//! A `run_as` with no `tenant` is a global identity: the function's writes are not
//! confined to one tenant. That is the intended shape for a job that works across
//! tenants, and the mutations such a job calls are best kept from clients
//! (`expose = "functions"`), so that only functions write across tenants. These
//! warnings name the cases compile can see where that does not hold. They never
//! fail the compile.
//!
//! Only functions dispatched through the query bridge are concerned: `cron:`,
//! `after:mutation`, `after:ingest` and `after:capture`. A request-path function runs
//! as its caller, and a scheduled source re-scopes each write to its message's tenant.

use fraiseql_core::utils::config_diagnostic::DiagnosticCode;
use fraiseql_functions::triggers::registry::ParsedTrigger;

use super::types::{ErrorSeverity, ValidationError};
use crate::schema::intermediate::IntermediateSchema;

/// The warnings for every function in `schema` that runs as a global identity:
///
/// - W1, once per public mutation it declares;
/// - W2, when it declares no operations and the schema has a public mutation.
pub(super) fn global_run_as(schema: &IntermediateSchema) -> Vec<ValidationError> {
    let public_mutations: Vec<&str> = schema
        .mutations
        .iter()
        .filter(|m| m.expose.is_public())
        .map(|m| m.name.as_str())
        .collect();
    let mut warnings = Vec::new();
    for (idx, function) in schema.functions.as_deref().unwrap_or_default().iter().enumerate() {
        let global = function.run_as.as_ref().is_some_and(|run_as| run_as.tenant.is_none());
        if !global || !dispatched_through_the_bridge(&function.trigger) {
            continue;
        }
        match &function.operations {
            Some(operations) => {
                for mutation in
                    operations.iter().filter(|op| public_mutations.contains(&op.as_str()))
                {
                    warnings.push(warning(
                        format!(
                            "function \"{}\" runs as a global identity and calls mutation \
                             \"{mutation}\", which clients can also call; declare it expose = \
                             \"functions\" if only functions should",
                            function.name
                        ),
                        format!("functions[{idx}].operations"),
                    ));
                }
            },
            None if !public_mutations.is_empty() => warnings.push(warning(
                format!(
                    "function \"{}\" runs as a global identity and does not declare the \
                     operations it calls, so compile cannot check that it calls no \
                     client-callable mutation; declare operations = [...]",
                    function.name
                ),
                format!("functions[{idx}]"),
            )),
            None => {},
        }
    }
    warnings
}

/// Whether a function on `trigger` is dispatched through the query bridge, under its
/// `run_as`. A trigger that does not parse is reported elsewhere.
fn dispatched_through_the_bridge(trigger: &str) -> bool {
    matches!(
        ParsedTrigger::parse(trigger),
        Ok(ParsedTrigger::Cron { .. }
            | ParsedTrigger::AfterMutation { .. }
            | ParsedTrigger::AfterIngest { .. }
            | ParsedTrigger::AfterCapture { .. })
    )
}

const fn warning(message: String, path: String) -> ValidationError {
    ValidationError {
        code: DiagnosticCode::RunAs,
        message,
        path,
        severity: ErrorSeverity::Warning,
        suggestion: None,
    }
}

#[cfg(test)]
mod tests;
