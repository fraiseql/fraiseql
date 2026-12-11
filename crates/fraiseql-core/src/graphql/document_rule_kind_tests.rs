//! A document that parses and breaks a rule the parse enforces is a validation error, not a
//! parse error, through every entry that classifies a parse failure.
//!
//! The parse refuses four such documents (a name written twice where names are unique, and a
//! type-system definition in a request). Each is well formed, so the client is told it is
//! invalid rather than sent hunting for a syntax mistake that is not there.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use super::{
    complexity::{ComplexityValidationError, parse_graphql_document},
    parser::{operation_selection_error, parse_query},
};
use crate::error::FraiseQLError;

const BROKEN_RULES: [(&str, &str); 4] = [
    ("{ users(limit: 1, limit: 2) { id } }", "5.4.2"),
    ("{ users(where: {id: 1, id: 2}) { id } }", "5.6.3"),
    (
        "{ users { ...F } } fragment F on User { id } fragment F on User { id }",
        "5.5.1.1",
    ),
    ("{ users { id } } type T { a: Int }", "5.1.1"),
];

#[test]
fn the_shared_parse_reports_each_as_an_invalid_document() {
    for (source, rule) in BROKEN_RULES {
        match parse_graphql_document(source) {
            Err(ComplexityValidationError::InvalidDocument(message)) => {
                assert!(message.contains(rule), "{source}: {message}");
            },
            other => panic!("{source}: {other:?}"),
        }
    }
}

#[test]
fn the_operation_parse_classifies_each_as_a_validation_error() {
    for (source, rule) in BROKEN_RULES {
        match operation_selection_error(&parse_query(source).unwrap_err()) {
            FraiseQLError::Validation { message, .. } => {
                assert!(message.contains(rule), "{source}: {message}");
            },
            other => panic!("{source}: {other:?}"),
        }
    }
}

#[test]
fn a_document_that_does_not_parse_stays_a_parse_error() {
    let source = "{ users { id }";
    assert!(
        matches!(
            parse_graphql_document(source),
            Err(ComplexityValidationError::MalformedQuery(_))
        ),
        "the shared parse"
    );
    assert!(
        matches!(
            operation_selection_error(&parse_query(source).unwrap_err()),
            FraiseQLError::Parse { .. }
        ),
        "the operation parse"
    );
}
