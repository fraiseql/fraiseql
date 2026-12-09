//! An operation's audience: `expose = "functions"` marks a query or mutation only
//! functions may call, and it survives a compiled schema's round trip.
//!
//! The tests read the serialized form, as the server's loader does, so a definition that
//! drops the key on the way in, or writes it for an operation every client may call,
//! reddens one of them.
#![allow(clippy::unwrap_used)] // Reason: test code

use serde_json::{Value, json};

use super::{mutation::MutationDefinition, query::QueryDefinition};

fn with_key(mut definition: Value, key: &str, value: Value) -> Value {
    definition.as_object_mut().unwrap().insert(key.to_string(), value);
    definition
}

fn query_json() -> Value {
    serde_json::to_value(QueryDefinition::new("invoicesDue", "Invoice")).unwrap()
}

fn mutation_json() -> Value {
    serde_json::to_value(MutationDefinition::new("enqueueDueInvoices", "Invoice")).unwrap()
}

#[test]
fn a_query_for_functions_keeps_its_audience_through_a_round_trip() {
    let stored = with_key(query_json(), "expose", json!("functions"));
    let query: QueryDefinition = serde_json::from_value(stored).unwrap();
    let written = serde_json::to_value(&query).unwrap();
    assert_eq!(written.get("expose"), Some(&json!("functions")));
}

#[test]
fn a_mutation_for_functions_keeps_its_audience_through_a_round_trip() {
    let stored = with_key(mutation_json(), "expose", json!("functions"));
    let mutation: MutationDefinition = serde_json::from_value(stored).unwrap();
    let written = serde_json::to_value(&mutation).unwrap();
    assert_eq!(written.get("expose"), Some(&json!("functions")));
}

#[test]
fn a_public_query_is_written_without_an_audience() {
    let stored = with_key(query_json(), "expose", json!("public"));
    let query: QueryDefinition = serde_json::from_value(stored).unwrap();
    let written = serde_json::to_value(&query).unwrap();
    assert_eq!(written, query_json());
}

#[test]
fn a_public_mutation_is_written_without_an_audience() {
    let stored = with_key(mutation_json(), "expose", json!("public"));
    let mutation: MutationDefinition = serde_json::from_value(stored).unwrap();
    let written = serde_json::to_value(&mutation).unwrap();
    assert_eq!(written, mutation_json());
}

#[test]
fn an_unknown_audience_on_a_query_is_refused() {
    let stored = with_key(query_json(), "expose", json!("everyone"));
    let refused = serde_json::from_value::<QueryDefinition>(stored).unwrap_err();
    assert!(refused.to_string().contains("everyone"), "{refused}");
}

#[test]
fn an_unknown_audience_on_a_mutation_is_refused() {
    let stored = with_key(mutation_json(), "expose", json!("everyone"));
    let refused = serde_json::from_value::<MutationDefinition>(stored).unwrap_err();
    assert!(refused.to_string().contains("everyone"), "{refused}");
}
