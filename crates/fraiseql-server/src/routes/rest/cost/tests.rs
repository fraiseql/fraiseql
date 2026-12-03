//! A REST write is scored as its GraphQL mutation is; an export, as the read of its total.
#![allow(clippy::unwrap_used)] // Reason: test code; panics surface failures.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    graphql::{estimate_query_cost, parse_graphql_document},
    runtime::{Executor, QueryMatch},
    schema::{CompiledSchema, FieldType},
};
use fraiseql_test_utils::{
    failing_adapter::FailingAdapter,
    schema_builder::{TestFieldBuilder, TestMutationBuilder, TestQueryBuilder, TestTypeBuilder},
};

use super::{export_cost, write_cost};

/// `Order { id total }`, read by `orders` and written by `createOrder`; `weights` are the
/// schema's `@cost` weights.
fn executor(weights: &[(&str, usize)]) -> Executor {
    let mut schema = CompiledSchema::new();
    schema.types.push(
        TestTypeBuilder::new("Order", "v_order")
            .with_field(TestFieldBuilder::new("id", FieldType::Id).build())
            .with_field(TestFieldBuilder::new("total", FieldType::Int).build())
            .build(),
    );
    schema.queries.push(
        TestQueryBuilder::new("orders", "Order")
            .returns_list(true)
            .with_sql_source("v_order")
            .build(),
    );
    schema.mutations.push(TestMutationBuilder::new("createOrder", "Order").build());
    schema.operation_cost_weights =
        weights.iter().map(|(name, weight)| ((*name).to_string(), *weight)).collect();
    schema.build_indexes();
    Executor::new(schema, Arc::new(FailingAdapter::new()))
}

/// What the GraphQL scorer charges `document` against `executor`'s weights.
fn graphql_score(executor: &Executor, document: &str) -> u64 {
    let document = parse_graphql_document(document).unwrap();
    let weights = &executor.schema().operation_cost_weights;
    u64::try_from(estimate_query_cost(&document, weights, None)).unwrap()
}

#[test]
fn a_write_scores_as_the_mutation_selecting_what_it_returns() {
    let executor = executor(&[]);
    let mutation = "mutation { createOrder { id total } }";
    assert_eq!(write_cost(&executor, "createOrder"), graphql_score(&executor, mutation));
    assert_eq!(write_cost(&executor, "createOrder"), 3);
}

#[test]
fn a_write_with_a_cost_weight_scores_the_weight() {
    let executor = executor(&[("createOrder", 9)]);
    let mutation = "mutation { createOrder { id total } }";
    assert_eq!(write_cost(&executor, "createOrder"), graphql_score(&executor, mutation));
    assert_eq!(write_cost(&executor, "createOrder"), 9);
}

fn orders(executor: &Executor) -> QueryMatch {
    let query_def = executor.schema().find_query("orders").unwrap().clone();
    let fields = vec!["id".to_string(), "total".to_string()];
    QueryMatch::from_operation(query_def, fields, HashMap::new(), None).unwrap()
}

#[test]
fn an_export_scores_the_read_of_its_total() {
    let executor = executor(&[]);
    assert_eq!(export_cost(&executor, &orders(&executor), Some(2)), 1 + 2 * 2);
}

#[test]
fn an_export_with_no_total_scores_the_page_ceiling() {
    let executor = executor(&[]);
    assert_eq!(export_cost(&executor, &orders(&executor), None), 1 + 2 * 100);
}

#[test]
fn an_export_over_the_ceiling_scores_the_ceiling() {
    let executor = executor(&[]);
    assert_eq!(export_cost(&executor, &orders(&executor), Some(u64::MAX)), 1 + 2 * 100);
}
