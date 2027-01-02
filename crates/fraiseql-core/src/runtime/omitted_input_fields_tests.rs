//! What an input object field written with an omitted variable becomes.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::remove_omitted_input_fields;
use crate::{
    graphql::value_json::{resolve_variables, variable_ref},
    schema::{CompiledSchema, FieldType, InputFieldDefinition, InputObjectDefinition},
};

/// `OrderInput { buyer: String, tags: [String], line: LineInput, lines: [LineInput!],
/// extra: JSON, only: OrderWhereInput, label: StringFilter }`.
fn schema() -> CompiledSchema {
    let input = |name: &str, fields: &[(&str, &str)]| {
        InputObjectDefinition::new(name).with_fields(
            fields.iter().map(|(name, ty)| InputFieldDefinition::new(*name, *ty)).collect(),
        )
    };
    let mut schema = CompiledSchema::new();
    schema.input_types = vec![
        input("LineInput", &[("sku", "String"), ("qty", "Int")]),
        input("StringFilter", &[("eq", "String"), ("neq", "String")]),
        input("OrderWhereInput", &[("buyer", "StringFilter"), ("_and", "[OrderWhereInput!]")]),
        input(
            "OrderInput",
            &[
                ("buyer", "String"),
                ("tags", "[String]"),
                ("line", "LineInput"),
                ("lines", "[LineInput!]"),
                ("extra", "JSON"),
                ("only", "OrderWhereInput"),
                ("label", "StringFilter"),
            ],
        ),
    ];
    schema.build_indexes();
    schema
}

/// `value` at an argument of type `declared`, as the write binds it, in a request that
/// supplies `sent` and `none` (null), and omits every other variable.
fn bound_as(declared: &FieldType, mut value: Value) -> Value {
    let variables = HashMap::from([
        ("sent".to_string(), json!("v")),
        ("none".to_string(), Value::Null),
    ]);
    remove_omitted_input_fields(&schema(), declared, &mut value, &variables);
    resolve_variables(value, &variables)
}

fn bound(value: Value) -> Value {
    bound_as(&FieldType::Object("OrderInput".to_string()), value)
}

fn omitted() -> Value {
    variable_ref("omitted")
}

#[test]
fn an_omitted_variable_leaves_its_field_out() {
    assert_eq!(bound(json!({ "buyer": omitted() })), json!({}));
}

#[test]
fn a_null_and_a_supplied_variable_are_kept() {
    assert_eq!(
        bound(json!({ "buyer": variable_ref("none"), "tags": [variable_ref("sent")] })),
        json!({ "buyer": null, "tags": ["v"] })
    );
}

#[test]
fn a_list_item_written_with_an_omitted_variable_is_null() {
    assert_eq!(bound(json!({ "tags": ["a", omitted()] })), json!({ "tags": ["a", null] }));
}

#[test]
fn nested_input_objects_and_lists_of_them_are_walked() {
    let line = json!({ "sku": variable_ref("sent"), "qty": omitted() });
    assert_eq!(
        bound(json!({ "line": line, "lines": [line, line] })),
        json!({ "line": { "sku": "v" }, "lines": [{ "sku": "v" }, { "sku": "v" }] })
    );
}

#[test]
fn a_list_argument_is_walked() {
    let declared = FieldType::list(FieldType::Object("LineInput".to_string()));
    assert_eq!(bound_as(&declared, json!([{ "qty": omitted() }])), json!([{}]));
}

/// An empty operator object matches every row, so a filter keeps its null (#719).
#[test]
fn a_filter_keeps_its_null() {
    assert_eq!(
        bound(json!({ "only": { "buyer": { "eq": omitted() } }, "label": { "eq": omitted() } })),
        json!({ "only": { "buyer": { "eq": null } }, "label": { "eq": null } })
    );
}

#[test]
fn a_value_no_input_type_describes_keeps_its_null() {
    assert_eq!(bound(json!({ "extra": { "a": omitted() } })), json!({ "extra": { "a": null } }));
}
