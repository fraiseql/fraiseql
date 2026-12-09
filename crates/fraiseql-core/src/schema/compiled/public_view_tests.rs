//! The public view: the schema every client transport is served from.
//!
//! It is the schema without its function-only operations and without each type that only
//! they reached. A type nothing reached in the first place is kept, so the view of a schema
//! equals the schema an author gets by deleting the function-only operations and the types
//! only they used.
#![allow(clippy::unwrap_used)] // Reason: test code

use serde_json::{Value, json};

use super::CompiledSchema;

/// `items` and `itemsChanged` are public; `hiddenReport` and `hideItem` are for functions.
///
/// - `Item`, `Shared`, `Ticked` and `Keyed` stay: a public operation reaches each, or (for `Keyed`)
///   a federation entity is reachable through `_entities`.
/// - `HiddenResult`, `HiddenDetail`, `HiddenState` and `HiddenFilter` go: only the function-only
///   operations reach them, directly or through each other.
/// - `Orphan` and the `Everything` union stay: nothing reached them in the full schema either.
///   `Everything` loses its `HiddenResult` member.
fn schema_document() -> Value {
    json!({
        "types": [
            {"name": "Item", "sql_source": "v_item", "fields": [
                {"name": "id", "field_type": "ID"},
                {"name": "shared", "field_type": {"Object": "Shared"}}
            ]},
            {"name": "Shared", "sql_source": "", "embedded": true, "fields": [
                {"name": "label", "field_type": "String"}
            ]},
            {"name": "Ticked", "sql_source": "", "embedded": true, "fields": [
                {"name": "at", "field_type": "String"}
            ]},
            {"name": "Keyed", "sql_source": "v_keyed", "fields": [
                {"name": "id", "field_type": "ID"}
            ]},
            {"name": "HiddenResult", "sql_source": "v_hidden", "fields": [
                {"name": "id", "field_type": "ID"},
                {"name": "shared", "field_type": {"Object": "Shared"}},
                {"name": "detail", "field_type": {"Object": "HiddenDetail"}},
                {"name": "keyed", "field_type": {"Object": "Keyed"}},
                {"name": "state", "field_type": {"Enum": "HiddenState"}}
            ]},
            {"name": "HiddenDetail", "sql_source": "", "embedded": true, "fields": [
                {"name": "note", "field_type": "String"}
            ]},
            {"name": "Orphan", "sql_source": "v_orphan", "fields": [
                {"name": "id", "field_type": "ID"}
            ]}
        ],
        "enums": [{"name": "HiddenState", "values": [{"name": "DUE"}]}],
        "input_types": [{"name": "HiddenFilter", "fields": [
            {"name": "due", "field_type": "Boolean"}
        ]}],
        "unions": [{"name": "Everything", "member_types": ["Item", "HiddenResult"]}],
        "queries": [
            {"name": "hiddenReport", "return_type": "HiddenResult", "sql_source": "v_hidden",
             "expose": "functions"},
            {"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"}
        ],
        "mutations": [
            {"name": "hideItem", "return_type": "HiddenResult", "sql_source": "fn_hide_item",
             "expose": "functions",
             "arguments": [{"name": "filter", "arg_type": {"Input": "HiddenFilter"}}]},
            {"name": "saveItem", "return_type": "Item", "sql_source": "fn_save_item"}
        ],
        "subscriptions": [
            {"name": "itemsChanged", "return_type": "Ticked"}
        ],
        "federation": {"enabled": true, "version": "v2", "entities": [
            {"name": "Keyed", "key_fields": ["id"]}
        ]},
        "schema_sdl": "type Query { hiddenReport: HiddenResult items: [Item] }"
    })
}

fn full() -> CompiledSchema {
    let mut schema: CompiledSchema = serde_json::from_value(schema_document()).unwrap();
    schema.build_indexes();
    schema
}

fn names(list: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut names: Vec<String> = list.into_iter().collect();
    names.sort();
    names
}

fn type_names(schema: &CompiledSchema) -> Vec<String> {
    names(schema.types.iter().map(|t| t.name.to_string()))
}

#[test]
fn the_function_only_operations_are_not_in_the_view() {
    let view = full().public_view();
    assert_eq!(names(view.queries.iter().map(|q| q.name.clone())), ["items"]);
    assert_eq!(names(view.mutations.iter().map(|m| m.name.clone())), ["saveItem"]);
}

#[test]
fn the_view_finds_each_operation_it_keeps_by_name() {
    let view = full().public_view();
    assert_eq!(view.find_query("items").map(|q| q.name.as_str()), Some("items"));
    assert!(view.find_query("hiddenReport").is_none());
    assert_eq!(view.find_mutation("saveItem").map(|m| m.name.as_str()), Some("saveItem"));
    assert!(view.find_mutation("hideItem").is_none());
}

#[test]
fn a_type_only_function_only_operations_reach_is_not_in_the_view() {
    let view = full().public_view();
    assert_eq!(type_names(&view), ["Item", "Keyed", "Orphan", "Shared", "Ticked"]);
}

#[test]
fn an_enum_only_function_only_operations_reach_is_not_in_the_view() {
    let view = full().public_view();
    assert!(view.enums.is_empty(), "{:?}", view.enums);
}

#[test]
fn an_input_only_function_only_operations_take_is_not_in_the_view() {
    let view = full().public_view();
    assert!(view.input_types.is_empty(), "{:?}", view.input_types);
}

#[test]
fn a_union_keeps_only_the_members_the_view_keeps() {
    let view = full().public_view();
    assert_eq!(view.unions.len(), 1);
    assert_eq!(view.unions[0].member_types, ["Item"]);
}

#[test]
fn the_stored_sdl_is_not_in_the_view() {
    let view = full().public_view();
    assert_eq!(view.schema_sdl, None);
}

/// A schema with no function-only operation is its own view, unchanged to the byte.
#[test]
fn a_schema_without_function_only_operations_is_its_own_view() {
    let mut document = schema_document();
    for list in ["queries", "mutations"] {
        for operation in document[list].as_array_mut().unwrap() {
            operation.as_object_mut().unwrap().remove("expose");
        }
    }
    let mut schema: CompiledSchema = serde_json::from_value(document).unwrap();
    schema.build_indexes();
    let view = schema.public_view();
    assert_eq!(serde_json::to_value(&view).unwrap(), serde_json::to_value(&schema).unwrap());
}

/// Whether a schema has anything for its public view to leave out.
#[test]
fn a_schema_says_whether_it_has_function_only_operations() {
    assert!(full().has_function_only_operations());
    assert!(!full().public_view().has_function_only_operations());
}

/// Loading a compiled schema answers its public view, so a caller that does not ask for
/// the function-only operations never holds them.
#[test]
fn loading_a_schema_answers_its_public_view() {
    let loaded = CompiledSchema::from_json(&schema_document().to_string(), false).unwrap();
    assert!(loaded.find_query("hiddenReport").is_none());
    assert!(loaded.find_mutation("hideItem").is_none());
    assert!(!type_names(&loaded).contains(&"HiddenResult".to_string()));
}

/// The loader the function runtime is built from keeps the function-only operations.
#[test]
fn loading_with_function_operations_keeps_them() {
    let loaded =
        CompiledSchema::from_json_with_function_operations(&schema_document().to_string(), false)
            .unwrap();
    assert!(loaded.find_query("hiddenReport").is_some());
    assert!(loaded.find_mutation("hideItem").is_some());
    assert!(type_names(&loaded).contains(&"HiddenResult".to_string()));
}

/// A cost weight names a root field. A function-only root's weight is not in the view, so a
/// client's document naming it is costed as one naming no root, as on a schema without it.
#[test]
fn a_function_only_roots_cost_weight_is_not_in_the_view() {
    let mut schema = full();
    schema.operation_cost_weights = [("hiddenReport".to_string(), 5000), ("items".to_string(), 3)]
        .into_iter()
        .collect();
    let view = schema.public_view();
    assert_eq!(names(view.operation_cost_weights.into_keys()), ["items"]);
}
