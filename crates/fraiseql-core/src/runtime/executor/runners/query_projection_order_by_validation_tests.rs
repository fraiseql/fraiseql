use std::collections::HashMap;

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
        &HashMap::new(),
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
        &HashMap::new(),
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
        &HashMap::new(),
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
    let mut native = HashMap::new();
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
        let mut native = HashMap::new();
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
        &HashMap::new(),
        None,
        true,
    )
    .expect("no type information — a rejection cannot be justified");
}

#[test]
fn a_type_with_no_fields_cannot_adjudicate_and_passes() {
    let mut schema = CompiledSchema::default();
    schema.types.push(TypeDefinition::new("Order", "v_order"));
    enrich_order_by_clauses(clause("anything"), &schema, "Order", &HashMap::new(), None, true)
        .expect("an empty field list is absence of evidence, not evidence of absence");
}
