//! A write is scored as the GraphQL mutation selecting what it returns.
#![allow(clippy::unwrap_used)] // Reason: test code; panics surface failures.

use super::mutation_write_cost;
use crate::{
    graphql::{estimate_query_cost, parse_graphql_document},
    schema::{CompiledSchema, FieldDefinition, FieldType, MutationDefinition, TypeDefinition},
};

/// `Order { id total }`, written by `createOrder`; `weights` are the schema's `@cost`
/// weights.
fn schema(weights: &[(&str, usize)]) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields.push(FieldDefinition::new("id", FieldType::Id));
    order.fields.push(FieldDefinition::new("total", FieldType::Int));
    schema.types.push(order);
    schema.mutations.push(MutationDefinition::new("createOrder", "Order"));
    schema.operation_cost_weights =
        weights.iter().map(|(name, weight)| ((*name).to_string(), *weight)).collect();
    schema.build_indexes();
    schema
}

/// What the GraphQL scorer charges `document` against `schema`'s weights.
fn graphql_score(schema: &CompiledSchema, document: &str) -> u64 {
    let document = parse_graphql_document(document).unwrap();
    let shapes = crate::graphql::list_shapes::ListShapes::of_schema(
        schema,
        crate::runtime::RuntimeConfig::default().max_page_size,
    );
    u64::try_from(estimate_query_cost(&document, &schema.operation_cost_weights, None, &shapes))
        .unwrap()
}

#[test]
fn a_write_scores_as_the_mutation_selecting_what_it_returns() {
    let schema = schema(&[]);
    let mutation = "mutation { createOrder { id total } }";
    assert_eq!(mutation_write_cost(&schema, "createOrder"), graphql_score(&schema, mutation));
    assert_eq!(mutation_write_cost(&schema, "createOrder"), 3);
}

#[test]
fn a_write_with_a_cost_weight_scores_the_weight() {
    let schema = schema(&[("createOrder", 9)]);
    let mutation = "mutation { createOrder { id total } }";
    assert_eq!(mutation_write_cost(&schema, "createOrder"), graphql_score(&schema, mutation));
    assert_eq!(mutation_write_cost(&schema, "createOrder"), 9);
}
