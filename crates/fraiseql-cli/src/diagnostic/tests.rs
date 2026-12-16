#![allow(clippy::unwrap_used)] // Reason: test code

use anyhow::Context as _;
use fraiseql_core::utils::config_diagnostic::{ConfigDiagnostic, DiagnosticCode};
use serde_json::json;

use super::*;

fn refused() -> Refused {
    Refused {
        what:        "Schema validation",
        diagnostics: vec![
            Diagnostic {
                code:       DiagnosticCode::DuplicateName,
                severity:   Severity::Error,
                path:       "queries[1].name".to_owned(),
                message:    "Duplicate query name: 'orders'".to_owned(),
                suggestion: Some("Query names must be unique".to_owned()),
                config:     None,
            },
            Diagnostic {
                code:       DiagnosticCode::NoSource,
                severity:   Severity::Warning,
                path:       "queries[0]".to_owned(),
                message:    "Query 'orders' returns a list but has no sql_source".to_owned(),
                suggestion: None,
                config:     None,
            },
        ],
    }
}

#[test]
fn a_diagnostic_serializes_every_field_with_a_null_config_outside_configuration() {
    assert_eq!(
        serde_json::to_value(&refused().diagnostics[0]).unwrap(),
        json!({
            "code": "E-SCHEMA-DUPLICATE-NAME",
            "severity": "error",
            "path": "queries[1].name",
            "message": "Duplicate query name: 'orders'",
            "suggestion": "Query names must be unique",
            "config": null
        })
    );
}

#[test]
fn a_refused_schema_displays_its_errors_and_not_its_warnings() {
    assert_eq!(
        refused().to_string(),
        "Schema validation failed with 1 error(s):\n  - Duplicate query name: 'orders' \
         (queries[1].name)"
    );
}

#[test]
fn a_configuration_refusal_is_pathed_by_table_and_key_and_suggests_its_replacement() {
    let refusal =
        ConfigDiagnostic::new(DiagnosticCode::UnknownKey, "project", "nmae", "no".to_owned())
            .with_replacement("`name`");
    let diagnostic = Diagnostic::from(&refusal);
    assert_eq!(diagnostic.path, "project.nmae");
    assert_eq!(diagnostic.suggestion.as_deref(), Some("`name`"));
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.config, Some(refusal));
}

#[test]
fn a_refused_table_and_a_top_level_key_are_pathed_alone() {
    let table = ConfigDiagnostic::new(DiagnosticCode::Retired, "schema", "", "no".to_owned());
    let key = ConfigDiagnostic::new(DiagnosticCode::Unread, "", "description", "no".to_owned());
    assert_eq!(Diagnostic::from(&table).path, "schema");
    assert_eq!(Diagnostic::from(&key).path, "description");
}

#[test]
fn the_diagnostics_are_found_under_any_context() {
    let error = Err::<(), _>(refused()).context("compiling").unwrap_err();
    assert_eq!(diagnostics_of(&error), refused().diagnostics);
    let config = ConfigDiagnostic::new(DiagnosticCode::Retired, "schema", "", "no".to_owned());
    let error = Err::<(), _>(config.clone()).context("loading").unwrap_err();
    assert_eq!(diagnostics_of(&error), vec![Diagnostic::from(&config)]);
    assert_eq!(diagnostics_of(&anyhow::anyhow!("file not found")), Vec::<Diagnostic>::new());
}

#[test]
fn nothing_found_is_not_refused_and_anything_found_is() {
    assert_eq!(Refused::unless_empty("Schema validation", Vec::new()), Ok(()));
    let found = refused().diagnostics;
    assert_eq!(
        Refused::unless_empty("Schema validation", found.clone()),
        Err(Refused {
            what:        "Schema validation",
            diagnostics: found,
        })
    );
}
