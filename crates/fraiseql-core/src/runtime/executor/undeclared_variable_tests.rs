//! A document that references a variable it does not declare is refused before anything
//! runs (GraphQL § 5.8.3, All Variable Uses Defined), whatever the request's variables
//! hold: the reference never resolves to `null`, nor to a request variable of its name.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use serde_json::json;

use crate::{
    compiler::fact_table::{
        DimensionColumn, FactRowScope, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
    },
    runtime::{Executor, executor::test_support::CapturingMockAdapter},
    schema::CompiledSchema,
};

fn schema() -> CompiledSchema {
    let doc = json!({
        "types": [{"name": "Item", "sql_source": "v_item", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false}
        ]}],
        "queries": [{"name": "items", "return_type": "Item", "returns_list": true,
                     "nullable": false, "sql_source": "v_item",
                     "auto_params": {"has_where": true, "has_limit": true}, "arguments": []}],
        "mutations": [{"name": "purge", "return_type": "Item", "sql_source": "fn_purge",
                       "arguments": [{"name": "page", "arg_type": "Int", "nullable": false}]}]
    });
    let mut schema = CompiledSchema::from_json(&doc.to_string(), false).expect("fixture loads");
    schema.add_fact_table(
        "tf_ledger".to_string(),
        FactTableMetadata {
            table_name:               "tf_ledger".to_string(),
            type_name:                None,
            row_scope:                FactRowScope::Server,
            inject_params:            indexmap::IndexMap::default(),
            measures:                 vec![MeasureColumn {
                name:       "amount".to_string(),
                sql_type:   SqlType::Int,
                nullable:   false,
                additivity: crate::compiler::fact_table::Additivity::Additive,
                column:     None,
            }],
            dimensions:               DimensionColumn {
                name:  "data".to_string(),
                paths: vec![],
            },
            denormalized_filters:     vec![FilterColumn {
                name:      "region".to_string(),
                sql_type:  SqlType::Text,
                indexed:   true,
                hierarchy: None,
            }],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: std::collections::BTreeMap::new(),
        },
    );
    schema.build_indexes();
    schema
}

/// Each root kind, the reference written at an argument, inside an input object, and at a
/// built-in directive.
const DOCUMENTS: &[&str] = &[
    "{ items(limit: $x) { id } }",
    "{ items(where: {id: {eq: $x}}) { id } }",
    "{ items { id @skip(if: $x) } }",
    "mutation { purge(page: $x) { id } }",
    "{ ledger_aggregate(where: {region_eq: $x}) { count } }",
    "query ($y: Int) { items(limit: $y) { id } items2: items(limit: $x) { id } }",
];

#[tokio::test]
async fn a_reference_to_an_undeclared_variable_is_refused_whatever_the_request_holds() {
    for document in DOCUMENTS {
        for variables in [json!({}), json!({"x": 1}), json!({"x": true, "y": 1})] {
            let adapter = Arc::new(CapturingMockAdapter::new(vec![]));
            let executor = Executor::new(schema(), adapter.clone());
            let error = match executor.execute(document, Some(&variables)).await {
                Err(error) => error,
                Ok(response) => panic!("{document} with {variables}: served {response}"),
            };
            assert_eq!(error.error_code(), "GRAPHQL_VALIDATION_FAILED", "{document}: {error}");
            assert!(error.to_string().contains("$x"), "{document}: {error}");
            assert!(
                adapter.captured_source().is_none() && adapter.captured_aggregate_sql().is_none(),
                "{document}: a read ran"
            );
        }
    }
}
