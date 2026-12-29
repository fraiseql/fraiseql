//! A relay query is answered through the connection generated for its type, and that surface
//! is generated for the types marked `relay` only. A schema whose relay query returns any
//! other type (an object type without the mark, an interface, a union, or an undeclared
//! name) is refused at load, naming the query and the type.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use super::schema::CompiledSchema;
use crate::schema::{
    FieldDefinition, FieldType, InterfaceDefinition, QueryDefinition, TypeDefinition,
    UnionDefinition,
};

/// `Item`, read from `v_item` (marked `relay` when `relay_type`), the interface `Named` and
/// the union `Hit = Item`; `items` is a relay query returning `returns`, keyed on `pk_item`.
fn artifact(relay_type: bool, returns: &str) -> String {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("pk_item", FieldType::Int),
        ],
        relay: relay_type,
        ..TypeDefinition::new("Item", "v_item")
    });
    schema.interfaces.push(
        InterfaceDefinition::new("Named").with_field(FieldDefinition::new("id", FieldType::Id)),
    );
    let mut hit = UnionDefinition::new("Hit");
    hit.member_types = vec!["Item".to_string()];
    schema.unions.push(hit);
    let mut query = QueryDefinition::new("items", returns);
    query.returns_list = true;
    query.sql_source = Some("v_item".to_string());
    query.relay = true;
    query.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(query);
    schema.to_json().unwrap()
}

/// The refusal of `json`, which names the query, `names` and the fix `fix`.
fn assert_refused(json: &str, names: &str, fix: &str) {
    let message = CompiledSchema::from_json(json, false)
        .expect_err("a relay query that does not return a Relay type must be refused")
        .to_string();
    for part in ["items", names, fix] {
        assert!(message.contains(part), "the refusal names `{part}`: {message}");
    }
}

#[test]
fn a_relay_query_over_a_relay_type_loads() {
    CompiledSchema::from_json(&artifact(true, "Item"), false).expect("a Relay type loads");
}

#[test]
fn a_list_query_over_a_type_not_marked_relay_loads() {
    let mut schema: serde_json::Value = serde_json::from_str(&artifact(false, "Item")).unwrap();
    let query = &mut schema["queries"][0];
    query.as_object_mut().unwrap().remove("relay");
    query.as_object_mut().unwrap().remove("relay_cursor_column");
    CompiledSchema::from_json(&schema.to_string(), false).expect("a plain list query loads");
}

#[test]
fn a_relay_query_over_a_type_not_marked_relay_is_refused() {
    assert_refused(&artifact(false, "Item"), "`Item` is not marked `relay`", "Mark `Item` `relay`");
}

#[test]
fn a_relay_query_over_an_interface_is_refused() {
    assert_refused(&artifact(true, "Named"), "`Named` is an interface", "remove `relay`");
}

#[test]
fn a_relay_query_over_a_union_is_refused() {
    assert_refused(&artifact(true, "Hit"), "`Hit` is a union", "remove `relay`");
}

#[test]
fn a_relay_query_over_an_undeclared_type_is_refused() {
    assert_refused(&artifact(true, "Ghost"), "declares no type `Ghost`", "Relay type");
}
