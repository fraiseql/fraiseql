use std::collections::BTreeMap;

use super::*;
use crate::{
    backend::OrderByClause,
    schema::{FieldDefinition, FieldType, TypeDefinition},
};

fn schema_with_order() -> CompiledSchema {
    let mut schema = CompiledSchema::default();
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields.push(FieldDefinition::new("reference", FieldType::String));
    order.fields.push(FieldDefinition::new("total", FieldType::Decimal));
    schema.types.push(order);
    schema
}

fn clause(field: &str) -> Vec<OrderByClause> {
    vec![OrderByClause::new(
        field.to_string(),
        crate::backend::OrderDirection::Asc,
    )]
}

#[test]
fn an_unknown_sort_field_is_refused() {
    let err = enrich_order_by_clauses(
        clause("totallyBogusField"),
        &schema_with_order(),
        "Order",
        &BTreeMap::new(),
        None,
        true,
    )
    .expect_err("an unknown sort key silently ordered nothing");
    let msg = err.to_string();
    assert!(msg.contains("totallyBogusField"), "must name the field: {msg}");
    assert!(msg.contains("Order"), "must name the type: {msg}");
}

#[test]
fn a_near_miss_sort_field_gets_a_did_you_mean_hint() {
    let err = enrich_order_by_clauses(
        clause("referense"),
        &schema_with_order(),
        "Order",
        &BTreeMap::new(),
        None,
        true,
    )
    .expect_err("a typo must be refused");
    assert!(err.to_string().contains("Did you mean 'reference'?"), "got: {err}");
}

#[test]
fn a_declared_sort_field_passes_and_keeps_its_cast() {
    let enriched = enrich_order_by_clauses(
        clause("total"),
        &schema_with_order(),
        "Order",
        &BTreeMap::new(),
        None,
        true,
    )
    .expect("a declared field is a legitimate sort key");
    assert_eq!(
        enriched[0].field_type,
        ScalarFieldType::Numeric,
        "the declared type must still drive the cast"
    );
}

/// A sort key can be legitimate **without** being a declared type field: the
/// statement right below the check routes a native column to a real column.
/// Rejecting on "not a type field" alone would break those deployments.
#[test]
fn a_native_column_that_is_not_a_type_field_passes() {
    let mut native = BTreeMap::new();
    native.insert("pk_order".to_string(), crate::schema::NativeColumn::nullable("int4"));
    let enriched = enrich_order_by_clauses(
        clause("pk_order"),
        &schema_with_order(),
        "Order",
        &native,
        None,
        true,
    )
    .expect("a native column is a legitimate sort key");
    assert_eq!(
        enriched[0].native_column.as_deref(),
        Some("pk_order"),
        "the native mapping must still be applied"
    );
}

/// #1533: a native column's `NOT NULL` proof reaches the clause the keyset reads, and
/// only a proof does: the relay seeks its index on that flag alone.
#[test]
fn a_native_columns_not_null_proof_reaches_the_clause() {
    for not_null in [true, false] {
        let mut native = BTreeMap::new();
        native.insert(
            "pk_order".to_string(),
            crate::schema::NativeColumn {
                pg_type: "int4".to_string(),
                not_null,
            },
        );
        let enriched = enrich_order_by_clauses(
            clause("pk_order"),
            &schema_with_order(),
            "Order",
            &native,
            None,
            true,
        )
        .expect("a native column is a legitimate sort key");
        assert_eq!(enriched[0].native_not_null, not_null);
    }
}

#[test]
fn an_unknown_type_cannot_adjudicate_and_passes() {
    enrich_order_by_clauses(
        clause("anything"),
        &schema_with_order(),
        "NoSuchType",
        &BTreeMap::new(),
        None,
        true,
    )
    .expect("no type information — a rejection cannot be justified");
}

#[test]
fn a_type_with_no_fields_cannot_adjudicate_and_passes() {
    let mut schema = CompiledSchema::default();
    schema.types.push(TypeDefinition::new("Order", "v_order"));
    enrich_order_by_clauses(clause("anything"), &schema, "Order", &BTreeMap::new(), None, true)
        .expect("an empty field list is absence of evidence, not evidence of absence");
}

/// `Order` whose `ownerId` refuses a caller without `read:owner`, granted by `reader`; the
/// query maps the column `owner_id`, the field's storage key, so `owner_id` is a sort key.
fn scoped_owner() -> (CompiledSchema, BTreeMap<String, crate::schema::NativeColumn>) {
    let mut schema = CompiledSchema::default();
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields.push(FieldDefinition::new("label", FieldType::String));
    order.fields.push(
        FieldDefinition::new("ownerId", FieldType::String)
            .with_requires_scope("read:owner")
            .with_on_deny(crate::schema::FieldDenyPolicy::Reject),
    );
    schema.types.push(order);
    let mut security = crate::schema::SecurityConfig::default();
    security.add_role(crate::schema::RoleDefinition::new("reader", vec!["read:owner".into()]));
    schema.security = Some(security);
    let mut native = BTreeMap::new();
    native.insert("owner_id".to_string(), crate::schema::NativeColumn::nullable("text"));
    (schema, native)
}

fn caller(roles: &[&str]) -> crate::security::SecurityContext {
    crate::security::SecurityContext::service_account(
        "sorter",
        "req-1",
        roles.iter().map(ToString::to_string).collect(),
        vec![],
        None,
    )
}

/// Ordering by a field ranks rows by its value (ruling AA 3), whichever spelling of the
/// field names it: its declared name or the storage key it is read under.
#[test]
fn a_sort_key_spelled_as_a_restricted_fields_storage_key_is_refused() {
    let (schema, native) = scoped_owner();
    for key in ["ownerId", "owner_id"] {
        let unscoped = caller(&[]);
        let refused =
            enrich_order_by_clauses(clause(key), &schema, "Order", &native, Some(&unscoped), true);
        assert!(
            matches!(refused, Err(crate::error::FraiseQLError::Authorization { .. })),
            "ordering by `{key}` without `read:owner` is refused: {refused:?}"
        );
        let reader = caller(&["reader"]);
        let served =
            enrich_order_by_clauses(clause(key), &schema, "Order", &native, Some(&reader), true);
        assert!(served.is_ok(), "a caller holding `read:owner` orders by `{key}`: {served:?}");
    }
}
