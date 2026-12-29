//! A relay query's cursor carries the value of the column it pages by, `pk_<type>`, for
//! every edge it serves, whatever the client selects. The field that reads that column
//! cannot be restricted: a schema that restricts it, by a scope or a policy, is refused at
//! load, naming the query, the type and the field.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use super::schema::CompiledSchema;
use crate::schema::{
    FieldDefinition, FieldDenyPolicy, FieldType, QueryDefinition, RoleDefinition, SecurityConfig,
    TypeDefinition,
};

/// `Item`, a Relay type read from `v_item`, with `id`, `name` and `pk`; `itemConnection`
/// pages it as a relay query keyed on `pk_item`. The `reader` role grants `read:pk`.
fn artifact(pk: FieldDefinition) -> String {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("name", FieldType::String),
            pk,
        ],
        relay: true,
        ..TypeDefinition::new("Item", "v_item")
    });
    let mut query = QueryDefinition::new("items", "Item");
    query.returns_list = true;
    query.sql_source = Some("v_item".to_string());
    query.relay = true;
    query.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(query);
    let mut security = SecurityConfig::default();
    security.add_role(RoleDefinition::new("reader", vec!["read:pk".to_string()]));
    schema.security = Some(security);
    schema.to_json().unwrap()
}

fn refusal(json: &str) -> String {
    CompiledSchema::from_json(json, false)
        .expect_err("a relay query keyed on a restricted field must be refused")
        .to_string()
}

#[test]
fn an_unrestricted_cursor_field_loads() {
    let json = artifact(FieldDefinition::new("pk_item", FieldType::Int));
    CompiledSchema::from_json(&json, false).expect("an unrestricted pk field loads");
}

#[test]
fn a_cursor_field_that_refuses_without_a_scope_is_refused() {
    let pk = FieldDefinition::new("pk_item", FieldType::Int)
        .with_requires_scope("read:pk")
        .with_on_deny(FieldDenyPolicy::Reject);
    let message = refusal(&artifact(pk));
    for name in ["items", "Item", "pk_item"] {
        assert!(message.contains(name), "the refusal names `{name}`: {message}");
    }
}

#[test]
fn a_cursor_field_that_masks_without_a_scope_is_refused() {
    let pk = FieldDefinition::new("pk_item", FieldType::Int)
        .with_requires_scope("read:pk")
        .with_on_deny(FieldDenyPolicy::Mask);
    let message = refusal(&artifact(pk));
    assert!(message.contains("Item.pk_item"), "the refusal names the field: {message}");
}

/// The cursor is read from the stored document by its `snake_case` key, which a camelCase
/// field is stored under too.
#[test]
fn a_camel_case_cursor_field_is_refused() {
    let pk = FieldDefinition::new("pkItem", FieldType::Int)
        .with_requires_scope("read:pk")
        .with_on_deny(FieldDenyPolicy::Mask);
    let message = refusal(&artifact(pk));
    assert!(message.contains("Item.pkItem"), "the refusal names the field: {message}");
}

#[test]
fn a_cursor_field_under_a_policy_is_refused() {
    let mut pk = FieldDefinition::new("pk_item", FieldType::Int);
    pk.authorize = true;
    let message = refusal(&artifact(pk));
    assert!(message.contains("Item.pk_item"), "the refusal names the field: {message}");
}

/// The rule reads the column the query pages by, not the name `pk_<type>`: a restricted
/// field of that name on a query that is not relay is no cursor.
#[test]
fn a_restricted_pk_field_on_a_query_that_is_not_relay_loads() {
    let pk = FieldDefinition::new("pk_item", FieldType::Int)
        .with_requires_scope("read:pk")
        .with_on_deny(FieldDenyPolicy::Reject);
    let mut schema = CompiledSchema::from_json(
        &artifact(FieldDefinition::new("pk_item", FieldType::Int)),
        false,
    )
    .unwrap();
    schema.types[0].fields[2] = pk;
    schema.queries[0].relay = false;
    schema.queries[0].relay_cursor_column = None;
    CompiledSchema::from_json(&schema.to_json().unwrap(), false)
        .expect("a restricted field no cursor reads loads");
}
