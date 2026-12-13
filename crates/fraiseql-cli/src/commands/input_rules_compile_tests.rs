//! `fraiseql compile` and the rules an input field declares: an enforced rule on a field it
//! can hold of is compiled onto the field; anything else is refused at compile, naming the
//! field and the rule, before an artifact the server would refuse is written.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use fraiseql_core::{schema::CompiledSchema, validation::ValidationRule};
use serde_json::{Value, json};

use super::compile::{CompileOptions, compile_to_schema};

/// A schema with one mutation taking `input: CreateUserInput`, whose fields are `fields`.
fn document(fields: &Value) -> Value {
    json!({
        "types": [{"name": "User", "sql_source": "v_user", "fields": [
            {"name": "id", "type": "ID", "nullable": false}
        ]}],
        "input_types": [{"name": "CreateUserInput", "fields": fields}],
        "queries": [{"name": "users", "return_type": "User", "returns_list": true,
            "nullable": false, "sql_source": "v_user", "arguments": []}],
        "mutations": [{"name": "createUser", "return_type": "User", "operation": "insert",
            "sql_source": "fn_create_user",
            "arguments": [{"name": "input", "type": "CreateUserInput", "nullable": false}]}]
    })
}

async fn compile(document: &Value) -> anyhow::Result<CompiledSchema> {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("schema.json");
    std::fs::write(&input, serde_json::to_vec(document).unwrap()).unwrap();
    let (artifact, _) = compile_to_schema(CompileOptions::new(input.to_str().unwrap())).await?;
    Ok(artifact.schema)
}

async fn refusal(document: &Value) -> String {
    match compile(document).await {
        Ok(_) => panic!("{document} must be refused at compile"),
        Err(error) => format!("{error:#}"),
    }
}

#[tokio::test]
async fn an_enforced_rule_is_compiled_onto_its_input_field() {
    let schema = compile(&document(&json!([
        {"name": "email", "type": "String", "validation_rules": [{"type": "email"}]},
        {"name": "age", "type": "Int",
            "validation_rules": [{"type": "range", "value": {"min": 0, "max": 150}}]}
    ])))
    .await
    .unwrap();
    let input = schema.find_input_type("CreateUserInput").unwrap();
    let rules =
        |name: &str| input.fields.iter().find(|f| f.name == name).unwrap().validation_rules.clone();
    assert_eq!(rules("email"), vec![ValidationRule::Email]);
    assert_eq!(
        rules("age"),
        vec![ValidationRule::Range {
            min: Some(0),
            max: Some(150),
        }]
    );
}

#[tokio::test]
async fn a_rule_on_a_field_it_does_not_apply_to_is_refused_at_compile() {
    let message = refusal(&document(&json!([
        {"name": "age", "type": "Int",
            "validation_rules": [{"type": "length", "value": {"min": 1, "max": null}}]}
    ])))
    .await;
    assert!(message.contains("CreateUserInput.age"), "names the field: {message}");
    assert!(message.contains("`length`"), "names the rule: {message}");
    assert!(message.contains("Int"), "names the type: {message}");
}

#[tokio::test]
async fn required_is_refused_at_compile_by_name() {
    let message = refusal(&document(&json!([
        {"name": "email", "type": "String", "validation_rules": [{"type": "required"}]}
    ])))
    .await;
    assert!(message.contains("CreateUserInput.email"), "{message}");
    assert!(message.contains("`required`") && message.contains("non-null"), "{message}");
}

#[tokio::test]
async fn an_object_level_rule_is_refused_at_compile_pointing_at_its_issue() {
    let message = refusal(&document(&json!([
        {"name": "email", "type": "String",
            "validation_rules": [{"type": "one_of", "value": {"fields": ["a", "b"]}}]}
    ])))
    .await;
    assert!(message.contains("`one_of`") && message.contains("#3335"), "{message}");
}

/// Rules on an operation's own argument are not carried: refused naming the argument and
/// the follow-up that would carry them.
#[tokio::test]
async fn a_rule_on_an_operation_argument_is_refused_pointing_at_its_issue() {
    let mut document = document(&json!([{"name": "email", "type": "String"}]));
    document["mutations"][0]["arguments"] = json!([
        {"name": "email", "type": "String", "validation_rules": [{"type": "email"}]}
    ]);
    let message = refusal(&document).await;
    assert!(message.contains("'createUser(email)'"), "{message}");
    assert!(message.contains("#3336"), "{message}");
}

/// An `is_input` type's fields are output fields reread as input: rules are declared on an
/// `input_types` entry.
#[tokio::test]
async fn a_rule_on_an_is_input_type_field_is_refused_naming_where_it_belongs() {
    let mut document = document(&json!([{"name": "email", "type": "String"}]));
    document["types"].as_array_mut().unwrap().push(json!({
        "name": "MarkedInput", "is_input": true, "fields": [
            {"name": "email", "type": "String", "validation_rules": [{"type": "email"}]}
        ]
    }));
    let message = refusal(&document).await;
    assert!(message.contains("'MarkedInput.email'"), "{message}");
    assert!(message.contains("input_types"), "says where rules are declared: {message}");
}

#[tokio::test]
async fn a_rule_on_a_custom_scalar_is_refused_pointing_at_its_issue() {
    let mut document = document(&json!([{"name": "email", "type": "String"}]));
    document["custom_scalars"] = json!([{"name": "Email", "base_type": "String",
        "validation_rules": [{"type": "email"}]}]);
    let message = refusal(&document).await;
    assert!(message.contains("'Email'") && message.contains("#3337"), "{message}");
}
