#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

//! End-to-end aggregate query tests
//!
//! These tests exercise the full analytics pipeline from query parsing to SQL generation

#![allow(clippy::format_push_string)] // Reason: test query builders use push_str(&format!()) for readability
mod common;

use common::{assert_sql_contains, create_sales_metadata};
use fraiseql_core::{
    db::types::DatabaseType,
    runtime::{AggregateQueryParser, AggregationSqlGenerator, ParameterizedAggregationSql},
};
use serde_json::json;

// =============================================================================
// Helper Functions
// =============================================================================

/// The filter columns the server reads natively, as it builds them from the fact table: a
/// filter column is read from its own column, not from the JSONB dimensions.
fn native_columns(
    metadata: &fraiseql_core::compiler::fact_table::FactTableMetadata,
) -> std::collections::HashMap<String, String> {
    metadata
        .denormalized_filters
        .iter()
        .map(|f| (f.name.clone(), String::new()))
        .collect()
}

fn parse_plan_generate_full(query: &serde_json::Value) -> ParameterizedAggregationSql {
    let metadata = create_sales_metadata();
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    let parsed = AggregateQueryParser::parse(query, &metadata, &native_columns(&metadata)).unwrap();
    let plan =
        fraiseql_core::compiler::aggregation::AggregationPlanner::plan(parsed, metadata).unwrap();
    generator.generate_parameterized(&plan).unwrap()
}

fn parse_plan_generate(query: &serde_json::Value) -> String {
    parse_plan_generate_full(query).sql
}

// =============================================================================
// Basic Aggregate Tests
// =============================================================================

#[test]
fn test_simple_count_all() {
    let query = json!({
        "aggregates": [{"count": true}]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["SELECT", "COUNT(*)", "FROM tf_sales"]);
}

#[test]
fn test_count_with_sum() {
    let query = json!({
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["COUNT(*)", "SUM(revenue)", "FROM tf_sales"]);
}

#[test]
fn test_all_aggregate_functions() {
    let query = json!({
        "aggregates": [
            {"count": true},
            {"revenue_sum": true},
            {"revenue_avg": true},
            {"revenue_min": true},
            {"revenue_max": true},
            {"quantity_sum": true},
            {"quantity_avg": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(
        &sql,
        &[
            "COUNT(*)",
            "SUM(revenue)",
            "AVG(revenue)",
            "MIN(revenue)",
            "MAX(revenue)",
            "SUM(quantity)",
            "AVG(quantity)",
        ],
    );
}

// =============================================================================
// GROUP BY Tests
// =============================================================================

#[test]
fn test_group_by_single_dimension() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["data->>'category'", "GROUP BY", "COUNT(*)", "SUM(revenue)"]);
}

#[test]
fn test_group_by_multiple_dimensions() {
    let query = json!({
        "groupBy": {
            "category": true,
            "region": true
        },
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["data->>'category'", "data->>'region'", "GROUP BY"]);
}

// =============================================================================
// WHERE Clause Tests
// =============================================================================

#[test]
fn test_where_denormalized_filter() {
    let query = json!({
        "where": {
            "customer_id_eq": "cust-001"
        },
        "aggregates": [{"count": true}]
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["WHERE", "customer_id"]);
    assert!(result.params.contains(&json!("cust-001")), "value must be a bind param");
}

#[test]
fn test_where_jsonb_dimension() {
    let query = json!({
        "where": {
            "category_eq": "Electronics"
        },
        "aggregates": [{"count": true}]
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["WHERE", "data->>'category'"]);
    assert!(result.params.contains(&json!("Electronics")), "value must be a bind param");
}

#[test]
fn test_where_with_comparison_operators() {
    let query = json!({
        "where": {
            "occurred_at_gt": "2026-01-01",
            "customer_id_lte": "cust-900"
        },
        "aggregates": [{"count": true}]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["WHERE", "occurred_at", ">", "customer_id", "<="]);
}

/// A measure is not a dimension: a `where` on one names no declared path and is refused,
/// rather than reading a JSONB key that happens to share its name.
#[test]
fn a_filter_on_a_measure_is_refused_as_an_undeclared_dimension() {
    let metadata = create_sales_metadata();
    let query = json!({"where": {"revenue_gt": 100.0}, "aggregates": [{"count": true}]});
    let err = AggregateQueryParser::parse(&query, &metadata, &native_columns(&metadata))
        .expect_err("a filter on a measure reads no JSONB key");
    assert!(err.to_string().contains("declare it under dimensions.paths"), "{err}");
}

#[test]
fn test_where_with_like_operator() {
    let query = json!({
        "where": {
            "category_contains": "electr"
        },
        "aggregates": [{"count": true}]
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["WHERE", "data->>'category'", "LIKE"]);
    assert!(
        result.params.iter().any(|p| p.as_str() == Some("%electr%")),
        "LIKE pattern must be a bind param: {:?}",
        result.params
    );
}

// =============================================================================
// ORDER BY and LIMIT Tests
// =============================================================================

#[test]
fn test_order_by_aggregate_desc() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ],
        "orderBy": [{ "field": "revenue_sum", "direction": "DESC" }]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["ORDER BY", "DESC"]);
}

#[test]
fn test_order_by_dimension_asc() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [{"count": true}],
        "orderBy": [{ "field": "category", "direction": "ASC" }]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["ORDER BY", "ASC"]);
}

#[test]
fn test_limit_only() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [{"count": true}],
        "limit": 10
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["LIMIT 10"]);
}

#[test]
fn test_limit_and_offset() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [{"count": true}],
        "limit": 5,
        "offset": 10
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["LIMIT 5", "OFFSET 10"]);
}

// =============================================================================
// Complex Query Tests
// =============================================================================

#[test]
fn test_complex_query_all_clauses() {
    let query = json!({
        "where": {
            "region_eq": "North",
            "occurred_at_gt": "2026-01-01"
        },
        "groupBy": {
            "category": true
        },
        "aggregates": [
            {"count": true},
            {"revenue_sum": true},
            {"revenue_avg": true}
        ],
        "orderBy": [{ "field": "revenue_sum", "direction": "DESC" }],
        "limit": 10
    });

    let sql = parse_plan_generate(&query);

    // Verify all clauses present
    assert_sql_contains(&sql, &["SELECT", "WHERE", "GROUP BY", "ORDER BY", "LIMIT"]);

    // Verify specific content
    assert_sql_contains(
        &sql,
        &[
            "data->>'region'",
            "data->>'category'",
            "COUNT(*)",
            "SUM(revenue)",
            "AVG(revenue)",
            "DESC",
        ],
    );
}

#[test]
fn test_multiple_where_conditions() {
    let query = json!({
        "where": {
            "customer_id_eq": "cust-001",
            "category_eq": "Electronics",
            "occurred_at_gte": "2026-01-01"
        },
        "aggregates": [{"count": true}]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(
        &sql,
        &[
            "WHERE",
            "customer_id",
            "data->>'category'",
            "occurred_at",
            "AND", // Multiple conditions should be AND-ed
        ],
    );
}

#[test]
fn test_group_by_with_multiple_aggregates() {
    let query = json!({
        "groupBy": {
            "category": true,
            "region": true
        },
        "aggregates": [
            {"count": true},
            {"revenue_sum": true},
            {"revenue_avg": true},
            {"revenue_min": true},
            {"revenue_max": true},
            {"quantity_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    // Verify GROUP BY with both dimensions
    assert_sql_contains(&sql, &["data->>'category'", "data->>'region'", "GROUP BY"]);

    // Verify all aggregates
    assert_sql_contains(
        &sql,
        &[
            "COUNT(*)",
            "SUM(revenue)",
            "AVG(revenue)",
            "MIN(revenue)",
            "MAX(revenue)",
            "SUM(quantity)",
        ],
    );
}

// =============================================================================
// SQL Correctness Tests
// =============================================================================

#[test]
fn test_sql_structure_validity() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    // Verify SQL structure follows: SELECT ... FROM ... GROUP BY ...
    let select_pos = sql.find("SELECT").expect("Missing SELECT");
    let from_pos = sql.find("FROM").expect("Missing FROM");
    let group_by_pos = sql.find("GROUP BY").expect("Missing GROUP BY");

    assert!(select_pos < from_pos, "SELECT should come before FROM");
    assert!(from_pos < group_by_pos, "FROM should come before GROUP BY");
}

#[test]
fn test_sql_no_unnecessary_clauses() {
    let query = json!({
        "aggregates": [{"count": true}]
    });

    let sql = parse_plan_generate(&query);

    // Simple count should not have GROUP BY, WHERE, HAVING, ORDER BY
    assert!(!sql.contains("GROUP BY"));
    assert!(!sql.contains("WHERE"));
    assert!(!sql.contains("HAVING"));
    assert!(!sql.contains("ORDER BY"));
    assert!(!sql.contains("LIMIT"));
}

// =============================================================================
// HAVING Clause Tests
// =============================================================================

#[test]
fn test_having_simple_count() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [{"count": true}],
        "having": {
            "count_gt": 5
        }
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["GROUP BY", "HAVING", "COUNT(*) >"]);
    assert!(result.params.contains(&json!(5)), "HAVING value must be a bind param");
}

#[test]
fn test_having_aggregate_sum() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ],
        "having": {
            "revenue_sum_gte": 1000.0
        }
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["GROUP BY", "HAVING", "SUM(revenue) >="]);
    assert!(result.params.contains(&json!(1000.0)), "HAVING value must be a bind param");
}

#[test]
fn test_having_multiple_conditions() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true},
            {"revenue_avg": true}
        ],
        "having": {
            "count_gt": 10,
            "revenue_avg_gte": 50.0
        }
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(&result.sql, &["HAVING", "COUNT(*) >", "AVG(revenue) >=", "AND"]);
    assert!(result.params.contains(&json!(10)), "count threshold must be a bind param");
    assert!(result.params.contains(&json!(50.0)), "avg threshold must be a bind param");
}

#[test]
fn test_having_with_where() {
    // WHERE filters rows before aggregation
    // HAVING filters aggregated results
    let query = json!({
        "where": {
            "region_eq": "North"
        },
        "groupBy": {"category": true},
        "aggregates": [{"revenue_sum": true}],
        "having": {
            "revenue_sum_gt": 5000.0
        }
    });

    let result = parse_plan_generate_full(&query);
    let sql = &result.sql;

    // Verify SQL clause order: WHERE → GROUP BY → HAVING
    let where_pos = sql.find("WHERE").expect("Missing WHERE");
    let group_pos = sql.find("GROUP BY").expect("Missing GROUP BY");
    let having_pos = sql.find("HAVING").expect("Missing HAVING");

    assert!(where_pos < group_pos, "WHERE should come before GROUP BY");
    assert!(group_pos < having_pos, "GROUP BY should come before HAVING");

    assert_sql_contains(sql, &["data->>'region'", "SUM(revenue) >"]);
    assert!(result.params.contains(&json!("North")), "WHERE value must be a bind param");
    assert!(result.params.contains(&json!(5000.0)), "HAVING value must be a bind param");
}

#[test]
fn test_sql_clause_order_with_having() {
    let query = json!({
        "where": {"customer_id_eq": "cust-001"},
        "groupBy": {"category": true},
        "aggregates": [{"count": true}, {"revenue_sum": true}],
        "having": {"count_gt": 5},
        "orderBy": [{ "field": "revenue_sum", "direction": "DESC" }],
        "limit": 10
    });

    let sql = parse_plan_generate(&query);

    // Verify correct SQL clause order:
    // SELECT → FROM → WHERE → GROUP BY → HAVING → ORDER BY → LIMIT
    let select_pos = sql.find("SELECT").expect("Missing SELECT");
    let from_pos = sql.find("FROM").expect("Missing FROM");
    let where_pos = sql.find("WHERE").expect("Missing WHERE");
    let group_pos = sql.find("GROUP BY").expect("Missing GROUP BY");
    let having_pos = sql.find("HAVING").expect("Missing HAVING");
    let order_pos = sql.find("ORDER BY").expect("Missing ORDER BY");
    let limit_pos = sql.find("LIMIT").expect("Missing LIMIT");

    assert!(select_pos < from_pos);
    assert!(from_pos < where_pos);
    assert!(where_pos < group_pos);
    assert!(group_pos < having_pos);
    assert!(having_pos < order_pos);
    assert!(order_pos < limit_pos);
}

#[test]
fn test_having_different_operators() {
    // Test various HAVING operators: gt, gte, lt, lte, eq, neq
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"revenue_sum": true},
            {"revenue_avg": true},
            {"revenue_min": true},
            {"revenue_max": true}
        ],
        "having": {
            "count_gt": 10,
            "revenue_sum_gte": 1000.0,
            "revenue_avg_lt": 200.0,
            "revenue_min_lte": 50.0,
            "revenue_max_eq": 500.0
        }
    });

    let result = parse_plan_generate_full(&query);

    assert_sql_contains(
        &result.sql,
        &[
            "HAVING",
            "COUNT(*) >",
            "SUM(revenue) >=",
            "AVG(revenue) <",
            "MIN(revenue) <=",
            "MAX(revenue) =",
        ],
    );
    assert!(result.params.contains(&json!(10)), "count threshold must be a bind param");
    assert!(result.params.contains(&json!(1000.0)), "sum threshold must be a bind param");
    assert!(result.params.contains(&json!(200.0)), "avg threshold must be a bind param");
    assert!(result.params.contains(&json!(50.0)), "min threshold must be a bind param");
    assert!(result.params.contains(&json!(500.0)), "max threshold must be a bind param");
}

// =============================================================================
// Temporal Bucketing Tests
// =============================================================================

#[test]
fn test_temporal_bucket_day() {
    let query = json!({
        "groupBy": {
            "occurred_at_day": true
        },
        "aggregates": [
            {"count": true},
            {"revenue_sum": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(
        &sql,
        &[
            "DATE_TRUNC('day', \"occurred_at\")", // PostgreSQL
            "GROUP BY",
        ],
    );
}

#[test]
fn test_temporal_bucket_month() {
    let query = json!({
        "groupBy": {
            "occurred_at_month": true
        },
        "aggregates": [{"count": true}]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(&sql, &["DATE_TRUNC('month', \"occurred_at\")", "GROUP BY"]);
}

#[test]
fn test_temporal_bucket_with_dimension() {
    // Mix temporal bucketing with regular dimension grouping
    let query = json!({
        "groupBy": {
            "category": true,
            "occurred_at_day": true
        },
        "aggregates": [{"count": true}, {"revenue_sum": true}]
    });

    let sql = parse_plan_generate(&query);

    assert_sql_contains(
        &sql,
        &[
            "data->>'category'",
            "DATE_TRUNC('day', \"occurred_at\")",
            "GROUP BY",
        ],
    );
}

#[test]
fn test_temporal_bucket_all_types() {
    for bucket in &[
        "second", "minute", "hour", "day", "week", "month", "quarter", "year",
    ] {
        let query = json!({
            "groupBy": {
                format!("occurred_at_{bucket}"): true
            },
            "aggregates": [{"count": true}]
        });

        let sql = parse_plan_generate(&query);

        // Verify SQL generation doesn't panic for any bucket type
        assert!(!sql.is_empty(), "expected non-empty SQL");
        assert!(sql.contains("GROUP BY"));
    }
}

#[test]
fn test_temporal_bucket_with_where_having() {
    let query = json!({
        "where": {
            "customer_id_eq": "cust-001"
        },
        "groupBy": {
            "occurred_at_month": true
        },
        "aggregates": [{"revenue_sum": true}],
        "having": {
            "revenue_sum_gt": 1000.0
        },
        "orderBy": [{ "field": "revenue_sum", "direction": "DESC" }],
        "limit": 5
    });

    let result = parse_plan_generate_full(&query);

    // Verify all clauses present with temporal bucketing
    assert_sql_contains(
        &result.sql,
        &[
            "WHERE",
            "customer_id",
            "DATE_TRUNC('month', \"occurred_at\")",
            "GROUP BY",
            "HAVING",
            "SUM(revenue) >",
            "ORDER BY",
            "DESC",
            "LIMIT 5",
        ],
    );
    assert!(result.params.contains(&json!("cust-001")), "WHERE value must be a bind param");
    assert!(result.params.contains(&json!(1000.0)), "HAVING value must be a bind param");
}

#[test]
fn test_temporal_bucket_week_quarter_year() {
    // Test less common bucket types
    for bucket in &["week", "quarter", "year"] {
        let query = json!({
            "groupBy": {
                format!("occurred_at_{bucket}"): true
            },
            "aggregates": [{"count": true}, {"revenue_sum": true}]
        });

        let sql = parse_plan_generate(&query);

        // PostgreSQL generates DATE_TRUNC for all types
        assert!(sql.contains(&format!("DATE_TRUNC('{}', \"occurred_at\")", bucket)));
        assert!(sql.contains("GROUP BY"));
        assert!(sql.contains("COUNT(*)"));
        assert!(sql.contains("SUM(revenue)"));
    }
}

// =============================================================================
// Advanced Aggregates Tests
// =============================================================================

#[test]
fn test_string_agg_simple() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"customer_id_string_agg": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    // PostgreSQL uses STRING_AGG
    assert_sql_contains(&sql, &["GROUP BY", "STRING_AGG(customer_id"]);
}

#[test]
fn test_array_agg_simple() {
    let query = json!({
        "groupBy": {"category": true},
        "aggregates": [
            {"count": true},
            {"customer_id_array_agg": true}
        ]
    });

    let sql = parse_plan_generate(&query);

    // PostgreSQL uses ARRAY_AGG
    assert_sql_contains(&sql, &["GROUP BY", "ARRAY_AGG(customer_id"]);
}

#[test]
fn test_measure_columns_and_dimension_mapping_combined() {
    // Measures read from declared columns, grouped by a mapped dimension
    let metadata = create_native_metadata();
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    let query = json!({
        "aggregates": [
            {"volume_sum": true},
            {"latency_avg": true}
        ],
        "groupBy": {"dimensions.category.id": true}
    });

    let parsed =
        AggregateQueryParser::parse(&query, &metadata, &native_columns(&metadata)).unwrap();
    let plan =
        fraiseql_core::compiler::aggregation::AggregationPlanner::plan(parsed, metadata).unwrap();
    let result = generator.generate_parameterized(&plan).unwrap();

    // Declared measure columns are quoted identifiers, not JSONB extraction
    assert_sql_contains(&result.sql, &["SUM(\"volume\")", "AVG(\"latency_ms\")"]);
    // Native dimension mapping should produce quoted GROUP BY column
    assert_sql_contains(&result.sql, &["GROUP BY", "\"category_id\""]);
    // Should NOT contain JSONB extraction for the native columns
    assert!(
        !result.sql.contains("data->>"),
        "Native columns should not use JSONB extraction: {}",
        result.sql
    );
}

#[test]
fn test_native_and_jsonb_dimensions_coexist() {
    // A query that groups by both a native-mapped dimension and a regular JSONB dimension
    let metadata = create_native_metadata();
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    let query = json!({
        "aggregates": [{"volume_sum": true}],
        "groupBy": {"dimensions.category.id": true, "source": true}
    });

    let parsed =
        AggregateQueryParser::parse(&query, &metadata, &native_columns(&metadata)).unwrap();
    let plan =
        fraiseql_core::compiler::aggregation::AggregationPlanner::plan(parsed, metadata).unwrap();
    let result = generator.generate_parameterized(&plan).unwrap();

    // Native dimension → quoted identifier
    assert_sql_contains(&result.sql, &["\"category_id\""]);
    // JSONB dimension → extraction expression
    assert_sql_contains(&result.sql, &["data->>'source'"]);
}

#[test]
fn test_measure_columns_with_where_filter() {
    // Measure columns combined with WHERE clause on denormalized filter
    let metadata = create_native_metadata();
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    let query = json!({
        "where": { "device_id_eq": "sensor-42" },
        "aggregates": [{"volume_sum": true}],
        "groupBy": {"dimensions.region.code": true}
    });

    let parsed =
        AggregateQueryParser::parse(&query, &metadata, &native_columns(&metadata)).unwrap();
    let plan =
        fraiseql_core::compiler::aggregation::AggregationPlanner::plan(parsed, metadata).unwrap();
    let result = generator.generate_parameterized(&plan).unwrap();

    assert_sql_contains(
        &result.sql,
        &[
            "SUM(\"volume\")",
            "WHERE",
            "device_id",
            "GROUP BY",
            "\"region_code\"",
        ],
    );
    assert!(result.params.contains(&json!("sensor-42")));
}

// =============================================================================
// #795 — the aggregate FROM target must be the resolved fact table
//
// `executor/runners/aggregate.rs` resolves `FactTableMetadata` from the GraphQL root
// field (`sales_aggregate` -> `tf_sales`), but the FROM target was taken from a separate
// client-controlled `table` key that nothing reconciled against it. Beyond reading an
// arbitrary relation, the RLS policy was looked up by that same unvalidated name — naming
// an unpolicied table yielded `None`, so no RLS WHERE was composed and the tenant filter
// disappeared. The key is now refused whatever it names (#1800).
// =============================================================================

mod table_reconciliation {
    use super::*;

    fn plan_with_table(table: &serde_json::Value) -> fraiseql_core::error::Result<()> {
        let metadata = create_sales_metadata();
        let query = json!({
            "table": table,
            "aggregates": [{"count": true}]
        });
        let parsed = AggregateQueryParser::parse(&query, &metadata, &native_columns(&metadata))?;
        fraiseql_core::compiler::aggregation::AggregationPlanner::plan(parsed, metadata)?;
        Ok(())
    }

    fn assert_refused(table: &serde_json::Value, what: &str) {
        let err = plan_with_table(table).expect_err(what);
        assert!(err.to_string().contains("`table` is no longer an argument"), "{what}: {err}");
    }

    #[test]
    fn a_subquery_cannot_substitute_the_relation() {
        assert_refused(
            &json!(
                "(SELECT jsonb_build_object('category', rolname) AS dimensions FROM pg_authid) \
                 AS x"
            ),
            "a subquery in `table` must be rejected before it reaches `FROM`",
        );
    }

    #[test]
    fn another_relation_cannot_be_named() {
        assert_refused(
            &json!("pg_authid"),
            "`table` must not select a relation other than the resolved one",
        );
    }

    /// The RLS-bypass half: another tenant's fact table is a well-formed identifier.
    #[test]
    fn another_tenants_fact_table_cannot_be_named() {
        assert_refused(
            &json!("tf_sales_tenant_b"),
            "naming another tenant's fact table must be rejected — the RLS policy is looked \
             up by this same name, so an unpolicied table silently drops the tenant filter",
        );
    }

    /// Even the resolved table is refused: the root names it, so the key is never read.
    #[test]
    fn the_resolved_fact_table_is_refused_too() {
        assert_refused(&json!("tf_sales"), "the root already names its table");
    }
}

/// Create metadata with measures stored under declared columns, and `native_dimension_mapping`
fn create_native_metadata() -> fraiseql_core::compiler::fact_table::FactTableMetadata {
    use fraiseql_core::compiler::fact_table::*;

    FactTableMetadata {
        table_name:               "tf_metrics".to_string(),
        type_name:                None,
        row_scope:                fraiseql_core::compiler::fact_table::FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![
            MeasureColumn {
                name:       "raw_value".to_string(),
                sql_type:   SqlType::Decimal,
                nullable:   false,
                additivity: Additivity::Additive,
                column:     None,
            },
            MeasureColumn {
                name:       "volume".to_string(),
                sql_type:   SqlType::BigInt,
                nullable:   false,
                additivity: Additivity::Additive,
                column:     Some("volume".to_string()),
            },
            MeasureColumn {
                name:       "latency".to_string(),
                sql_type:   SqlType::Float,
                nullable:   false,
                additivity: Additivity::Additive,
                column:     Some("latency_ms".to_string()),
            },
        ],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![DimensionPath {
                name:      "source".to_string(),
                json_path: "data->>'source'".to_string(),
                data_type: "text".to_string(),
            }],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "device_id".to_string(),
            sql_type:  SqlType::Text,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::BTreeMap::from([
            ("dimensions.category.id".to_string(), "category_id".to_string()),
            ("dimensions.region.code".to_string(), "region_code".to_string()),
        ]),
    }
}
