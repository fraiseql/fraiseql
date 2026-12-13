//! What introspection publishes of an input field's rules is exactly what the input walk
//! holds every written value to: each rule the field declares, in the form the walk
//! applies it, and nothing else.
//!
//! Every case loads an artifact, as a server does, and asks through
//! [`Executor::execute`], the path a client takes.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Executor, test_support::*};
use crate::schema::CompiledSchema;

const RULE_MEMBERS: &str = "ruleType pattern min max allowedValues algorithm \
                            rules { ruleType pattern min max allowedValues algorithm }";

/// `CreateContactInput`, one field per enforced kind, loaded from its compiled spelling.
fn schema() -> CompiledSchema {
    let artifact = json!({"input_types": [{"name": "CreateContactInput", "fields": [
        {"name": "plain", "field_type": "String"},
        {"name": "code", "field_type": "String", "validation_rules": [
            {"type": "pattern", "value": {"pattern": "[a-z]+", "message": null}}]},
        {"name": "name", "field_type": "String", "validation_rules": [
            {"type": "length", "value": {"min": 3, "max": 5}}]},
        {"name": "age", "field_type": "Int", "validation_rules": [
            {"type": "range", "value": {"min": 0, "max": 10}}]},
        {"name": "tier", "field_type": "String", "validation_rules": [
            {"type": "enum", "value": {"values": ["gold", "silver"]}}]},
        {"name": "card", "field_type": "String", "validation_rules": [
            {"type": "checksum", "value": {"algorithm": "luhn"}}]},
        {"name": "email", "field_type": "String", "validation_rules": [{"type": "email"}]},
        {"name": "phone", "field_type": "String", "validation_rules": [{"type": "phone"}]},
        {"name": "handle", "field_type": "String", "validation_rules": [
            {"type": "all", "value": [
                {"type": "length", "value": {"min": null, "max": 8}},
                {"type": "pattern", "value": {"pattern": "[a-z]+", "message": null}}]}]},
        {"name": "reach", "field_type": "String", "validation_rules": [
            {"type": "any", "value": [{"type": "email"}, {"type": "phone"}]}]}
    ]}]});
    let mut schema = CompiledSchema::from_json(&artifact.to_string(), false).unwrap();
    schema.queries.extend(test_schema().queries);
    schema
}

/// Each input field's published rules, by field name, as a client selects them.
async fn published() -> serde_json::Map<String, Value> {
    let executor = Executor::new(schema(), Arc::new(MockAdapter::new(vec![])));
    let query = format!(
        r#"{{ __type(name: "CreateContactInput") {{ inputFields {{ name validationRules {{ {RULE_MEMBERS} }} }} }} }}"#
    );
    let response = executor.execute(&query, None).await.unwrap();
    assert!(response.get("errors").is_none(), "{response}");
    response["data"]["__type"]["inputFields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|field| {
            (field["name"].as_str().unwrap().to_string(), field["validationRules"].clone())
        })
        .collect()
}

/// A rule as a client receives it, every selected member present.
fn rule(rule_type: &str, members: &Value) -> Value {
    let mut published = json!({"ruleType": rule_type, "pattern": null, "min": null,
        "max": null, "allowedValues": null, "algorithm": null, "rules": null});
    for (key, value) in members.as_object().unwrap() {
        published[key] = value.clone();
    }
    published
}

#[tokio::test]
async fn each_field_publishes_exactly_the_rules_it_holds_values_to() {
    let published = published().await;
    let leaf = |rule_type: &str, members: Value| {
        let mut nested = rule(rule_type, &members);
        nested.as_object_mut().unwrap().remove("rules");
        nested
    };
    for (field, expected) in [
        ("plain", json!([])),
        ("code", json!([rule("pattern", &json!({"pattern": "^(?:[a-z]+)$"}))])),
        ("name", json!([rule("length", &json!({"min": 3, "max": 5}))])),
        ("age", json!([rule("range", &json!({"min": 0, "max": 10}))])),
        ("tier", json!([rule("enum", &json!({"allowedValues": ["gold", "silver"]}))])),
        ("card", json!([rule("checksum", &json!({"algorithm": "luhn"}))])),
        ("email", json!([rule("email", &json!({}))])),
        ("phone", json!([rule("phone", &json!({}))])),
        (
            "handle",
            json!([rule(
                "all",
                &json!({"rules": [
                    leaf("length", json!({"max": 8})),
                    leaf("pattern", json!({"pattern": "^(?:[a-z]+)$"}))
                ]})
            )]),
        ),
        (
            "reach",
            json!([rule(
                "any",
                &json!({"rules": [
                    leaf("email", json!({})),
                    leaf("phone", json!({}))
                ]})
            )]),
        ),
    ] {
        assert_eq!(published[field], expected, "`{field}` publishes what it enforces");
    }
    assert_eq!(published.len(), 10, "every input field is listed: {published:?}");
}

/// A pattern is matched against the whole value; the published form says so, so a client
/// that checks with it accepts and refuses what the server does.
#[tokio::test]
async fn a_published_pattern_matches_what_the_server_matches() {
    let published = published().await;
    let source = published["code"][0]["pattern"].as_str().unwrap();
    let client = regex::Regex::new(source).unwrap();
    assert!(client.is_match("abc"));
    assert!(!client.is_match("abc1"), "the server refuses `abc1` at `code`");
}

/// The published schema reads back into the introspection types, rules included: a client
/// library mapping the answer onto them (Apollo Sandbox, a generated client) loses none.
#[test]
fn the_published_schema_reads_back_with_its_rules() {
    use crate::schema::{IntrospectionBuilder, IntrospectionSchema};

    let rules_of = |schema: &IntrospectionSchema| {
        let input = schema
            .types
            .iter()
            .find(|t| t.name.as_deref() == Some("CreateContactInput"))
            .unwrap();
        serde_json::to_value(
            input
                .input_fields
                .as_ref()
                .unwrap()
                .iter()
                .map(|f| (f.name.clone(), f.validation_rules.clone()))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    let built = IntrospectionBuilder::build(&schema());
    let read_back: IntrospectionSchema =
        serde_json::from_str(&serde_json::to_string(&built).unwrap()).unwrap();
    assert_eq!(rules_of(&read_back), rules_of(&built));
    assert_eq!(rules_of(&read_back)[8][1][0]["rules"].as_array().map(Vec::len), Some(2));
}
