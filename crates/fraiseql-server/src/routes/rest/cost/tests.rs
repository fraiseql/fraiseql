//! A REST export is scored as the read of its total; a write, by the engine's write score.
#![allow(clippy::unwrap_used)] // Reason: test code; panics surface failures.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    runtime::{Executor, QueryMatch},
    schema::{CompiledSchema, FieldType},
};
use fraiseql_test_utils::{
    failing_adapter::FailingAdapter,
    schema_builder::{TestFieldBuilder, TestMutationBuilder, TestQueryBuilder, TestTypeBuilder},
};

use super::export_cost;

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

fn orders(executor: &Executor) -> QueryMatch {
    let query_def = executor.public_schema().find_query("orders").unwrap().clone();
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
