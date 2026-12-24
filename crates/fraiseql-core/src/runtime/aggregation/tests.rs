#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
use super::*;
use crate::compiler::{
    aggregate_types::HavingOperator,
    aggregation::{AggregateSelection, AggregationRequest, GroupBySelection, OrderDirection},
    fact_table::{
        DimensionColumn, FactRowScope, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
    },
};

/// Metadata helper for integration tests — includes `customer_id` as a native int8 column.
fn create_aggregation_test_metadata() -> crate::compiler::fact_table::FactTableMetadata {
    use crate::compiler::fact_table::{DimensionColumn, FilterColumn, MeasureColumn, SqlType};
    crate::compiler::fact_table::FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "customer_id".to_string(),
            sql_type:  SqlType::BigInt,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    }
}

fn create_test_plan() -> AggregationPlan {
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "dimensions".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "dimensions->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "dimensions->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "occurred_at".to_string(),
            sql_type:  SqlType::TimestampTz,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    };

    let request = AggregationRequest {
        table_name:   "tf_sales".to_string(),
        where_clause: None,
        group_by:     vec![
            GroupBySelection::Dimension {
                path:  "category".to_string(),
                alias: "category".to_string(),
            },
            GroupBySelection::TemporalBucket {
                column: "occurred_at".to_string(),
                bucket: TemporalBucket::Day,
                alias:  "day".to_string(),
            },
        ],
        aggregates:   vec![
            AggregateSelection::Count {
                alias: "count".to_string(),
            },
            AggregateSelection::MeasureAggregate {
                measure:  "revenue".to_string(),
                function: AggregateFunction::Sum,
                alias:    "revenue_sum".to_string(),
            },
        ],
        having:       vec![],
        order_by:     vec![],
        limit:        Some(10),
        offset:       None,
    };

    crate::compiler::aggregation::AggregationPlanner::plan(request, metadata).unwrap()
}

#[test]
fn test_postgres_sql_generation() {
    let plan = create_test_plan();
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    assert!(sql.sql.contains("dimensions->>'category'"));
    assert!(sql.sql.contains("DATE_TRUNC('day', \"occurred_at\")"));
    assert!(sql.sql.contains("COUNT(*)"));
    assert!(sql.sql.contains("SUM(revenue)"));
    assert!(sql.sql.contains("GROUP BY"));
    assert!(sql.sql.contains("LIMIT 10"));
}

#[test]
fn test_having_clause() {
    let mut plan = create_test_plan();
    plan.having_conditions = vec![ValidatedHavingCondition {
        aggregate: AggregateExpression::MeasureAggregate {
            column:   "revenue".to_string(),
            function: AggregateFunction::Sum,
            alias:    "revenue_sum".to_string(),
            native:   false,
        },
        operator:  HavingOperator::Gt,
        value:     serde_json::json!(1000),
    }];

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    assert!(sql.sql.contains("HAVING SUM(revenue) > $1"));
    assert_eq!(sql.params, vec![serde_json::json!(1000)]);
}

#[test]
fn test_order_by_clause() {
    use crate::compiler::aggregation::OrderByClause;

    let mut plan = create_test_plan();
    plan.request.order_by = vec![OrderByClause::new(
        "revenue_sum".to_string(),
        OrderDirection::Desc,
    )];

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    assert!(sql.sql.contains("ORDER BY \"revenue_sum\" DESC"));
}

// ========================================
// NativeField WHERE clause tests
// ========================================

mod native_where {
    use fraiseql_db::where_clause::{WhereClause, WhereOperator};

    use super::*;

    fn plan_with_native_where(
        column: &str,
        pg_cast: &str,
        value: serde_json::Value,
    ) -> AggregationPlan {
        let mut plan = create_test_plan();
        plan.request.where_clause = Some(WhereClause::NativeField {
            column: column.to_string(),
            pg_cast: pg_cast.to_string(),
            operator: WhereOperator::Eq,
            value,
        });
        plan
    }

    #[test]
    fn postgres_native_uuid_where() {
        let plan = plan_with_native_where("order_id", "uuid", serde_json::json!("abc-123"));
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""order_id" = $1::text::uuid"#), "got: {sql}");
    }

    #[test]
    fn postgres_native_int_where() {
        let plan = plan_with_native_where("customer_id", "int8", serde_json::json!(42));
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""customer_id" = $1::text::int8"#), "got: {sql}");
    }

    #[test]
    fn postgres_native_no_cast_where() {
        let plan = plan_with_native_where("status", "", serde_json::json!("active"));
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""status" = $1"#), "got: {sql}");
        assert!(!sql.contains("::"), "unexpected cast: {sql}");
    }

    #[test]
    fn and_wrapping_native_field() {
        let mut plan = create_test_plan();
        plan.request.where_clause = Some(WhereClause::And(vec![
            WhereClause::NativeField {
                column:   "customer_id".to_string(),
                pg_cast:  "int8".to_string(),
                operator: WhereOperator::Eq,
                value:    serde_json::json!(1),
            },
            WhereClause::NativeField {
                column:   "status".to_string(),
                pg_cast:  String::new(),
                operator: WhereOperator::Eq,
                value:    serde_json::json!("active"),
            },
        ]));
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""customer_id" = $1::text::int8"#), "got: {sql}");
        assert!(sql.contains(r#""status" = $2"#), "got: {sql}");
    }
}

// ========================================
// NativeColumn GROUP BY variant tests
// ========================================

mod native_groupby {
    use super::*;
    use crate::compiler::aggregation::GroupByExpression;

    fn plan_with_native_groupby() -> AggregationPlan {
        let mut plan = create_test_plan();
        plan.group_by_expressions = vec![GroupByExpression::NativeColumn {
            column:  "customer_id".to_string(),
            pg_cast: "int8".to_string(),
            alias:   "customer_id".to_string(),
        }];
        plan
    }

    #[test]
    fn postgres_native_groupby_select_clause() {
        let plan = plan_with_native_groupby();
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""customer_id" AS "customer_id""#), "got: {sql}");
        assert!(!sql.contains("data->>'customer_id'"), "unexpected JSONB ref: {sql}");
    }

    #[test]
    fn postgres_native_groupby_group_by_clause() {
        let plan = plan_with_native_groupby();
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#"GROUP BY "customer_id""#), "got: {sql}");
        assert!(!sql.contains("data->>'customer_id'"), "unexpected JSONB ref: {sql}");
    }

    #[test]
    fn mixed_native_and_jsonb_groupby() {
        let mut plan = create_test_plan();
        plan.group_by_expressions = vec![
            GroupByExpression::NativeColumn {
                column:  "customer_id".to_string(),
                pg_cast: "int8".to_string(),
                alias:   "customer_id".to_string(),
            },
            GroupByExpression::JsonbPath {
                jsonb_column: "data".to_string(),
                path:         vec!["status".to_string()],
                alias:        "status".to_string(),
                localized:    None,
            },
        ];
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;
        assert!(sql.contains(r#""customer_id" AS "customer_id""#), "got: {sql}");
        // PostgreSQL jsonb_extract_sql produces a trailing space before AS
        assert!(sql.contains("data->>'status'"), "got: {sql}");
        assert!(sql.contains(r#"AS "status""#), "got: {sql}");
        assert!(sql.contains(r#""customer_id""#), "got: {sql}");
    }
}

// ========================================
// native_columns threading integration tests
// ========================================

mod native_columns_integration {
    use std::collections::HashMap;

    use fraiseql_db::where_clause::WhereClause;

    use super::*;
    use crate::{
        compiler::aggregation::{AggregationPlanner, GroupByExpression},
        runtime::aggregate_parser::AggregateQueryParser,
    };

    fn native_cols() -> HashMap<String, String> {
        std::iter::once(("customer_id".to_string(), "int8".to_string())).collect()
    }

    #[test]
    fn parser_emits_native_where_when_column_in_map() {
        let query_json = serde_json::json!({
            "where": { "customer_id_eq": 42 },
            "groupBy": { "status": true },
            "aggregates": [{ "count": true }]
        });
        let metadata = create_aggregation_test_metadata();
        let native = native_cols();

        let request = AggregateQueryParser::parse(&query_json, &metadata, &native).unwrap();

        let where_clause = request.where_clause.unwrap();
        let found_native = match &where_clause {
            WhereClause::And(clauses) => clauses.iter().any(
                |c| matches!(c, WhereClause::NativeField { column, .. } if column == "customer_id"),
            ),
            WhereClause::NativeField { column, .. } => column == "customer_id",
            _ => false,
        };
        assert!(found_native, "expected NativeField for customer_id, got: {where_clause:?}");
    }

    #[test]
    fn parser_emits_native_groupby_when_column_in_map() {
        let query_json = serde_json::json!({
            "groupBy": { "customer_id": true, "status": true },
            "aggregates": [{ "count": true }]
        });
        let metadata = create_aggregation_test_metadata();
        let native = native_cols();

        let request = AggregateQueryParser::parse(&query_json, &metadata, &native).unwrap();
        let plan = AggregationPlanner::plan(request, metadata).unwrap();

        let has_native = plan.group_by_expressions.iter().any(|e| {
            matches!(e, GroupByExpression::NativeColumn { column, .. } if column == "customer_id")
        });
        assert!(
            has_native,
            "expected NativeColumn for customer_id; got: {:?}",
            plan.group_by_expressions
        );

        let has_jsonb = plan
            .group_by_expressions
            .iter()
            .any(|e| matches!(e, GroupByExpression::JsonbPath { path, .. } if path == &["status"]));
        assert!(has_jsonb, "expected JsonbPath for status; got: {:?}", plan.group_by_expressions);
    }

    #[test]
    fn full_sql_uses_native_column_references() {
        let query_json = serde_json::json!({
            "where": { "customer_id_eq": 42 },
            "groupBy": { "customer_id": true },
            "aggregates": [{ "count": true }]
        });
        let metadata = create_aggregation_test_metadata();
        let native = native_cols();

        let request = AggregateQueryParser::parse(&query_json, &metadata, &native).unwrap();
        let plan = AggregationPlanner::plan(request, metadata).unwrap();
        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let result = gen.generate_parameterized(&plan).unwrap();

        assert!(result.sql.contains(r#""customer_id""#), "got: {}", result.sql);
        assert!(result.sql.contains("$1::text::int8"), "got: {}", result.sql);
        assert!(!result.sql.contains("data->>'customer_id'"), "unexpected JSONB: {}", result.sql);
    }

    #[test]
    fn a_column_outside_the_native_map_is_not_read_from_jsonb() {
        let query_json = serde_json::json!({
            "groupBy": { "customer_id": true },
            "aggregates": [{ "count": true }]
        });
        let metadata = create_aggregation_test_metadata();
        let empty: HashMap<String, String> = HashMap::new();

        // `customer_id` is no declared dimension path, so without a native column it names
        // nothing readable: refused, not read as `data->>'customer_id'`.
        let refused = AggregateQueryParser::parse(&query_json, &metadata, &empty)
            .and_then(|request| AggregationPlanner::plan(request, metadata))
            .expect_err("an undeclared key is not read from the JSONB column");
        assert!(refused.to_string().contains("declare it under dimensions.paths"), "{refused}");
    }
}

// ========================================
// native_aliases and ORDER BY tests
// ========================================

mod native_orderby {
    use super::*;
    use crate::compiler::aggregation::{GroupByExpression, OrderByClause, OrderDirection};

    #[test]
    fn order_by_native_column_uses_alias_not_jsonb() {
        let mut plan = create_test_plan();
        plan.group_by_expressions = vec![GroupByExpression::NativeColumn {
            column:  "customer_id".to_string(),
            pg_cast: "int8".to_string(),
            alias:   "customer_id".to_string(),
        }];
        plan.request.order_by = vec![OrderByClause::new(
            "customer_id".to_string(),
            OrderDirection::Asc,
        )];

        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;

        assert!(sql.contains(r#"ORDER BY "customer_id" ASC"#), "got: {sql}");
        assert!(!sql.contains("data->>'customer_id'"), "unexpected JSONB in ORDER BY: {sql}");
    }

    #[test]
    fn order_by_jsonb_dimension_unchanged() {
        let mut plan = create_test_plan();
        plan.request.order_by = vec![OrderByClause::new(
            "category".to_string(),
            OrderDirection::Desc,
        )];

        let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
        let sql = gen.generate_parameterized(&plan).unwrap().sql;

        assert!(sql.contains(r#"ORDER BY "category" DESC"#), "got: {sql}");
    }

    #[test]
    fn native_aliases_helper_returns_correct_set() {
        let mut plan = create_test_plan();
        plan.group_by_expressions = vec![
            GroupByExpression::NativeColumn {
                column:  "customer_id".to_string(),
                pg_cast: "int8".to_string(),
                alias:   "customer_id".to_string(),
            },
            GroupByExpression::JsonbPath {
                jsonb_column: "data".to_string(),
                path:         vec!["status".to_string()],
                alias:        "status".to_string(),
                localized:    None,
            },
        ];

        let aliases = plan.native_aliases();
        assert!(aliases.contains("customer_id"), "expected customer_id in {aliases:?}");
        assert!(!aliases.contains("status"), "status should not be native: {aliases:?}");
    }
}

// ========================================
// Advanced Aggregates Tests
// ========================================

#[test]
fn test_array_agg_postgres() {
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    // Test without ORDER BY
    let sql = generator.generate_array_agg_sql("product_id", None);
    assert_eq!(sql, "ARRAY_AGG(product_id)");

    // Test with ORDER BY
    let order_by = vec![OrderByClause::new(
        "revenue".to_string(),
        OrderDirection::Desc,
    )];
    let sql = generator.generate_array_agg_sql("product_id", Some(&order_by));
    assert_eq!(sql, "ARRAY_AGG(product_id ORDER BY \"revenue\" DESC)");
}

#[test]
fn test_string_agg_postgres() {
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);

    // Test without ORDER BY
    let sql = generator.generate_string_agg_sql("product_name", ", ", None);
    assert_eq!(sql, "STRING_AGG(product_name, ', ')");

    // Test with ORDER BY
    let order_by = vec![OrderByClause::new(
        "revenue".to_string(),
        OrderDirection::Desc,
    )];
    let sql = generator.generate_string_agg_sql("product_name", ", ", Some(&order_by));
    assert_eq!(sql, "STRING_AGG(product_name, ', ' ORDER BY \"revenue\" DESC)");
}

#[test]
fn test_json_agg_postgres() {
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_json_agg_sql("data", None);
    assert_eq!(sql, "JSON_AGG(data)");

    let order_by = vec![OrderByClause::new(
        "created_at".to_string(),
        OrderDirection::Asc,
    )];
    let sql = generator.generate_json_agg_sql("data", Some(&order_by));
    assert_eq!(sql, "JSON_AGG(data ORDER BY \"created_at\" ASC)");
}

#[test]
fn test_jsonb_agg_postgres() {
    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_jsonb_agg_sql("data", None);
    assert_eq!(sql, "JSONB_AGG(data)");
}

#[test]
fn test_bool_and_postgres() {
    use crate::compiler::aggregate_types::BoolAggregateFunction;

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_bool_agg_sql("is_active", BoolAggregateFunction::And);
    assert_eq!(sql, "BOOL_AND(is_active)");

    let sql = generator.generate_bool_agg_sql("has_discount", BoolAggregateFunction::Or);
    assert_eq!(sql, "BOOL_OR(has_discount)");
}

#[test]
fn test_advanced_aggregate_full_query() {
    // Create a plan with advanced aggregates
    let mut plan = create_test_plan();

    // Add an ARRAY_AGG aggregate
    plan.aggregate_expressions.push(AggregateExpression::AdvancedAggregate {
        column:    "product_id".to_string(),
        function:  AggregateFunction::ArrayAgg,
        alias:     "products".to_string(),
        delimiter: None,
        order_by:  Some(vec![OrderByClause::new(
            "revenue".to_string(),
            OrderDirection::Desc,
        )]),
    });

    // Add a STRING_AGG aggregate
    plan.aggregate_expressions.push(AggregateExpression::AdvancedAggregate {
        column:    "product_name".to_string(),
        function:  AggregateFunction::StringAgg,
        alias:     "product_names".to_string(),
        delimiter: Some(", ".to_string()),
        order_by:  None,
    });

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    assert!(sql.sql.contains("ARRAY_AGG(product_id ORDER BY \"revenue\" DESC)"));
    assert!(sql.sql.contains("STRING_AGG(product_name, ', ')"));
}

// ========================================
// Security / Escaping Tests
// ========================================

#[test]
fn test_having_string_value_is_bound_not_escaped() {
    use crate::compiler::aggregate_types::AggregateFunction;

    let mut plan = create_test_plan();
    plan.having_conditions = vec![ValidatedHavingCondition {
        aggregate: AggregateExpression::MeasureAggregate {
            column:   "label".to_string(),
            function: AggregateFunction::Max,
            alias:    "label_max".to_string(),
            native:   false,
        },
        operator:  HavingOperator::Eq,
        value:     serde_json::json!("O'Reilly"),
    }];

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    // Value must be a bind parameter — raw string must never appear in SQL.
    assert!(sql.sql.contains("HAVING MAX(label) = $1"));
    assert!(!sql.sql.contains("O'Reilly"), "raw string must not appear in SQL: {}", sql.sql);
    assert_eq!(sql.params, vec![serde_json::json!("O'Reilly")]);
}

#[test]
fn test_escape_sql_string_postgres_only_doubles_quote() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    // Backslash is not special in standard SQL string literals.
    assert_eq!(gen.escape_sql_string("test\\"), "test\\");
    assert_eq!(gen.escape_sql_string("te'st"), "te''st");
}

// ── jsonb_extract_sql injection tests ──────────────────────────────────────

#[test]
fn test_jsonb_postgres_single_quote_escaped() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = gen.jsonb_extract_sql("dimensions", &["user'name".to_string()]);
    // Single quote must be doubled; must not break out of the string literal.
    assert!(sql.contains("user''name"), "Expected doubled quote, got: {sql}");
    assert!(!sql.contains("user'name'"), "Unescaped quote still present");
}

#[test]
fn test_jsonb_postgres_pg_sleep_injection_neutralised() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = gen.jsonb_extract_sql("dimensions", &["a' || pg_sleep(10) --".to_string()]);
    // The injected payload must appear inside the string literal (quote doubled).
    assert!(sql.contains("a'' || pg_sleep(10) --"), "Escaping not applied: {sql}");
}

#[test]
fn test_jsonb_postgres_clean_path_unchanged() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = gen.jsonb_extract_sql("dimensions", &["category".to_string()]);
    assert!(sql.contains("dimensions->>'category'"), "Clean path altered: {sql}");
}

// ── STRING_AGG delimiter injection tests ───────────────────────────────────

#[test]
fn test_stringagg_delimiter_single_quote_escaped() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = gen.generate_string_agg_sql("product_name", "O'Reilly", None);
    assert!(sql.contains("'O''Reilly'"), "single quote must be doubled: {sql}");
    assert!(!sql.contains("'O'Reilly'"), "unescaped quote must not appear");
}

#[test]
fn test_stringagg_delimiter_injection_payload_neutralised() {
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let payload = "'; DROP TABLE users; --";
    let sql = gen.generate_string_agg_sql("product_name", payload, None);
    // After escaping, the payload single quote is doubled — no free semicolon outside a literal.
    assert!(sql.contains("''"), "single quotes must be doubled: {sql}");
    // Verify the SQL starts and ends as a valid STRING_AGG call (no injected statements).
    assert!(sql.starts_with("STRING_AGG("), "must remain a STRING_AGG call: {sql}");
}

#[test]
fn test_stringagg_delimiter_clean_value_unchanged() {
    // A safe delimiter should pass through unchanged.
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = gen.generate_string_agg_sql("product_name", ", ", None);
    assert_eq!(sql, "STRING_AGG(product_name, ', ')");
}

// =========================================================================
// Parameterized query generation tests
// =========================================================================

fn make_string_where_plan(_db: DatabaseType) -> AggregationPlan {
    make_where_plan(WhereClause::Field {
        path:     vec!["status".to_string()],
        operator: WhereOperator::Eq,
        value:    serde_json::json!("test_value"),
    })
}

/// `tf_sales` counted by `category`, filtered by `clause`.
fn make_where_plan(clause: WhereClause) -> AggregationPlan {
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "status".to_string(),
            sql_type:  SqlType::TimestampTz,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    };

    let request = AggregationRequest {
        table_name:   "tf_sales".to_string(),
        where_clause: Some(clause),
        group_by:     vec![GroupBySelection::Dimension {
            path:  "category".to_string(),
            alias: "category".to_string(),
        }],
        aggregates:   vec![AggregateSelection::Count {
            alias: "count".to_string(),
        }],
        having:       vec![],
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    crate::compiler::aggregation::AggregationPlanner::plan(request, metadata).unwrap()
}

/// A fact-table filter folds nothing: each accent-insensitive operator is refused, bare or
/// in its node, rather than run as a plain comparison.
#[test]
fn an_accent_insensitive_filter_is_refused_on_a_fact_table() {
    use fraiseql_db::where_clause::UnaccentFunction;
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    for name in [
        "aicontains",
        "aistartswith",
        "aiendswith",
        "aieq",
        "ailike",
        "nailike",
        "airegex",
        "nairegex",
    ] {
        let leaf = WhereClause::Field {
            path:     vec!["status".to_string()],
            operator: WhereOperator::from_str(name).unwrap(),
            value:    serde_json::json!("creme"),
        };
        let err = gen.generate_parameterized(&make_where_plan(leaf.clone())).unwrap_err();
        assert!(
            err.to_string().contains("is not supported in a fact-table aggregate filter"),
            "{name}: {err}"
        );
        let node = WhereClause::Unaccented {
            function: UnaccentFunction::default(),
            inner:    Box::new(leaf),
        };
        let err = gen.generate_parameterized(&make_where_plan(node)).unwrap_err();
        assert!(
            err.to_string().contains("accent-insensitive filter is not supported"),
            "{name}: {err}"
        );
    }
}

#[test]
fn test_generate_parameterized_where_string_becomes_placeholder() {
    // PostgreSQL: string value must become $1, not an escaped literal
    let plan = make_string_where_plan(DatabaseType::PostgreSQL);
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let result = gen.generate_parameterized(&plan).unwrap();

    assert!(result.sql.contains("$1"), "PostgreSQL placeholder must be $1: {}", result.sql);
    assert!(
        !result.sql.contains("'test_value'"),
        "String value must not appear as literal: {}",
        result.sql
    );
    assert_eq!(result.params.len(), 1);
    assert_eq!(result.params[0], serde_json::json!("test_value"));
}

#[test]
fn test_parameterized_postgres_placeholder_numbering() {
    // WHERE uses $1, HAVING uses $2 (shared counter).
    // Build a plan with a WHERE clause on a denormalized filter field,
    // then inject a HAVING condition directly (like test_having_clause).
    let injection = "risky";
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "dimensions".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "dimensions->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "dimensions->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![
            FilterColumn {
                name:      "occurred_at".to_string(),
                sql_type:  SqlType::TimestampTz,
                indexed:   true,
                hierarchy: None,
            },
            FilterColumn {
                name:      "channel".to_string(),
                sql_type:  SqlType::TimestampTz,
                indexed:   true,
                hierarchy: None,
            },
        ],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    };

    let request = AggregationRequest {
        table_name:   "tf_sales".to_string(),
        where_clause: Some(WhereClause::Field {
            path:     vec!["channel".to_string()],
            operator: WhereOperator::Eq,
            value:    serde_json::json!(injection),
        }),
        group_by:     vec![GroupBySelection::TemporalBucket {
            column: "occurred_at".to_string(),
            bucket: TemporalBucket::Day,
            alias:  "day".to_string(),
        }],
        aggregates:   vec![AggregateSelection::MeasureAggregate {
            measure:  "revenue".to_string(),
            function: AggregateFunction::Sum,
            alias:    "total".to_string(),
        }],
        having:       vec![],
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let mut plan =
        crate::compiler::aggregation::AggregationPlanner::plan(request, metadata).unwrap();
    // Inject HAVING directly to avoid navigating the unvalidated HavingCondition type.
    plan.having_conditions = vec![ValidatedHavingCondition {
        aggregate: AggregateExpression::MeasureAggregate {
            column:   "revenue".to_string(),
            function: AggregateFunction::Sum,
            alias:    "total".to_string(),
            native:   false,
        },
        operator:  HavingOperator::Gt,
        value:     serde_json::json!("threshold"),
    }];

    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let result = gen.generate_parameterized(&plan).unwrap();

    assert!(result.sql.contains("WHERE channel = $1"), "SQL: {}", result.sql);
    assert!(result.sql.contains("HAVING SUM(revenue) > $2"), "SQL: {}", result.sql);
    assert_eq!(result.params.len(), 2);
    assert_eq!(result.params[0], serde_json::json!(injection));
    assert_eq!(result.params[1], serde_json::json!("threshold"));
}

#[test]
fn test_parameterized_in_array_expands_to_multiple_placeholders() {
    // WHERE status IN ("a","b","c") → WHERE status IN ($1,$2,$3) with 3 params
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "status".to_string(),
            sql_type:  SqlType::TimestampTz,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    };
    let request = AggregationRequest {
        table_name:   "tf_sales".to_string(),
        where_clause: Some(WhereClause::Field {
            path:     vec!["status".to_string()],
            operator: WhereOperator::In,
            value:    serde_json::json!(["a", "b", "c"]),
        }),
        group_by:     vec![],
        aggregates:   vec![AggregateSelection::Count {
            alias: "count".to_string(),
        }],
        having:       vec![],
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };
    let plan = crate::compiler::aggregation::AggregationPlanner::plan(request, metadata).unwrap();
    let gen = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let result = gen.generate_parameterized(&plan).unwrap();

    assert!(
        result.sql.contains("status IN ($1, $2, $3)"),
        "IN clause must expand to 3 placeholders: {}",
        result.sql
    );
    assert_eq!(result.params.len(), 3);
    assert_eq!(result.params[0], serde_json::json!("a"));
    assert_eq!(result.params[1], serde_json::json!("b"));
    assert_eq!(result.params[2], serde_json::json!("c"));
}

/// An empty `in` or `nin` list, on a denormalized column (`status`) and on a dimension
/// (`category`), writes no `IN ()`, which PostgreSQL refuses as a syntax error.
#[test]
fn an_empty_membership_list_writes_no_empty_in() {
    for (field, extract) in [("status", "status"), ("category", "data->>'category'")] {
        for (operator, expected) in [
            (WhereOperator::In, "FALSE".to_string()),
            (
                WhereOperator::Nin,
                format!("CASE WHEN ({extract}) IS NULL THEN NULL ELSE TRUE END"),
            ),
        ] {
            let request = AggregationRequest {
                table_name:   "tf_sales".to_string(),
                where_clause: Some(WhereClause::Field {
                    path:     vec![field.to_string()],
                    operator: operator.clone(),
                    value:    serde_json::json!([]),
                }),
                group_by:     vec![],
                aggregates:   vec![AggregateSelection::Count {
                    alias: "count".to_string(),
                }],
                having:       vec![],
                order_by:     vec![],
                limit:        None,
                offset:       None,
            };
            let plan = crate::compiler::aggregation::AggregationPlanner::plan(
                request,
                status_and_category_metadata(),
            )
            .unwrap();
            let result = AggregationSqlGenerator::new(DatabaseType::PostgreSQL)
                .generate_parameterized(&plan);
            let sql = result.unwrap_or_else(|e| panic!("{field} {operator:?}: {e}")).sql;
            assert!(!sql.contains("IN ()"), "{field} {operator:?}: {sql}");
            assert!(sql.contains(&expected), "{field} {operator:?}: {sql}");
        }
    }
}

/// `tf_sales`, with `status` a denormalized column and `category` a dimension.
fn status_and_category_metadata() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![crate::compiler::fact_table::DimensionPath {
                name:      "category".to_string(),
                json_path: "data->>'category'".to_string(),
                data_type: "text".to_string(),
            }],
        },
        denormalized_filters:     vec![FilterColumn {
            name:      "status".to_string(),
            sql_type:  SqlType::Text,
            indexed:   true,
            hierarchy: None,
        }],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    }
}

// ==================== Measure Column Tests ====================

/// `tf_daily_sales` publishes `volume`, stored as `volume_total`.
fn column_mapped_metadata() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               "mv_daily_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "volume".to_string(),
            sql_type:   SqlType::BigInt,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     Some("volume_total".to_string()),
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    }
}

fn column_mapped_request(
    aggregates: Vec<AggregateSelection>,
    having: Vec<crate::compiler::aggregation::HavingCondition>,
) -> AggregationRequest {
    AggregationRequest {
        table_name: "mv_daily_sales".to_string(),
        where_clause: None,
        group_by: vec![],
        aggregates,
        having,
        order_by: vec![],
        limit: None,
        offset: None,
    }
}

fn volume(function: crate::compiler::aggregate_types::AggregateFunction) -> AggregateSelection {
    AggregateSelection::MeasureAggregate {
        measure: "volume".to_string(),
        function,
        alias: "volume_agg".to_string(),
    }
}

#[test]
fn a_measure_with_a_column_is_planned_on_its_column() {
    use crate::compiler::aggregation::{AggregateExpression, AggregationPlanner};

    let request = column_mapped_request(
        vec![volume(
            crate::compiler::aggregate_types::AggregateFunction::Sum,
        )],
        vec![],
    );
    let plan = AggregationPlanner::plan(request, column_mapped_metadata()).unwrap();
    match &plan.aggregate_expressions[0] {
        AggregateExpression::MeasureAggregate { column, native, .. } => {
            assert_eq!(column, "volume_total");
            assert!(native, "a declared column is quoted");
        },
        other => panic!("Expected MeasureAggregate, got: {other:?}"),
    }
}

/// Every read of the measure reads its column, quoted: the aggregate, an advanced
/// aggregate, a distinct count and a `HAVING` condition.
#[test]
fn every_read_of_a_measure_with_a_column_quotes_the_column() {
    use crate::compiler::{
        aggregate_types::{AggregateFunction, HavingOperator},
        aggregation::{AggregationPlanner, HavingCondition},
    };

    let request = column_mapped_request(
        vec![
            volume(AggregateFunction::Sum),
            volume(AggregateFunction::ArrayAgg),
            AggregateSelection::CountDistinct {
                field: "volume".to_string(),
                alias: "volume_count_distinct".to_string(),
            },
        ],
        vec![HavingCondition {
            aggregate: volume(AggregateFunction::Max),
            operator:  HavingOperator::Gt,
            value:     serde_json::json!(5),
        }],
    );
    let plan = AggregationPlanner::plan(request, column_mapped_metadata()).unwrap();
    let sql = AggregationSqlGenerator::new(DatabaseType::PostgreSQL)
        .generate_parameterized(&plan)
        .unwrap()
        .sql;

    for read in [
        r#"SUM("volume_total")"#,
        r#"ARRAY_AGG("volume_total")"#,
        r#"COUNT(DISTINCT "volume_total")"#,
        r#"HAVING MAX("volume_total") > $"#,
    ] {
        assert!(sql.contains(read), "expected {read} in: {sql}");
    }
    assert!(!sql.contains("(volume)"), "the published name is not a column: {sql}");
    assert!(!sql.contains("::numeric"), "{sql}");
}

#[test]
fn test_non_native_measure_unchanged() {
    use crate::compiler::aggregation::{AggregateExpression, AggregationPlanner};

    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "revenue".to_string(),
            sql_type:   SqlType::Decimal,
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::new(),
    };

    let request = AggregationRequest {
        table_name:   "tf_sales".to_string(),
        where_clause: None,
        group_by:     vec![],
        aggregates:   vec![AggregateSelection::MeasureAggregate {
            measure:  "revenue".to_string(),
            function: crate::compiler::aggregate_types::AggregateFunction::Sum,
            alias:    "revenue_sum".to_string(),
        }],
        having:       vec![],
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = AggregationPlanner::plan(request, metadata).unwrap();
    match &plan.aggregate_expressions[0] {
        AggregateExpression::MeasureAggregate { column, native, .. } => {
            assert_eq!(column, "revenue");
            assert!(!native, "native flag should be false for regular measures");
        },
        other => panic!("Expected MeasureAggregate, got: {other:?}"),
    }

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();
    assert!(
        sql.sql.contains("SUM(revenue)"),
        "regular measure should not be quoted: {}",
        sql.sql
    );
}

#[test]
fn test_native_dimension_mapping_sql_output() {
    use crate::compiler::aggregation::{AggregationPlan, AggregationRequest, GroupByExpression};

    let metadata = FactTableMetadata {
        table_name:               "mv_daily_sales".to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![
                crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "data->>'category'".to_string(),
                    data_type: "text".to_string(),
                },
                crate::compiler::fact_table::DimensionPath {
                    name:      "status".to_string(),
                    json_path: "data->>'status'".to_string(),
                    data_type: "text".to_string(),
                },
            ],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::HashMap::from([(
            "dimensions.category.id".to_string(),
            "category_id".to_string(),
        )]),
    };

    let request = AggregationRequest {
        table_name:   "mv_daily_sales".to_string(),
        where_clause: None,
        group_by:     vec![GroupBySelection::NativeDimension {
            column:  "category_id".to_string(),
            pg_cast: String::new(),
            alias:   "category_id".to_string(),
        }],
        aggregates:   vec![AggregateSelection::Count {
            alias: "count".to_string(),
        }],
        having:       vec![],
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = AggregationPlan {
        metadata,
        request,
        group_by_expressions: vec![GroupByExpression::NativeColumn {
            column:  "category_id".to_string(),
            pg_cast: String::new(),
            alias:   "category_id".to_string(),
        }],
        aggregate_expressions: vec![AggregateExpression::Count {
            alias: "count".to_string(),
        }],
        having_conditions: vec![],
        time_reduction: None,
    };

    let generator = AggregationSqlGenerator::new(DatabaseType::PostgreSQL);
    let sql = generator.generate_parameterized(&plan).unwrap();

    assert!(
        sql.sql.contains(r#"GROUP BY "category_id""#),
        "expected GROUP BY \"category_id\", got: {}",
        sql.sql
    );
    assert!(!sql.sql.contains("data->"), "should not contain JSONB extraction: {}", sql.sql);
}

// ========================================
// #1460: a filter the aggregate path cannot honour is refused, never approximated
// ========================================

mod fail_closed_filters {
    use std::collections::HashMap;

    use fraiseql_db::where_clause::{WhereClause, WhereOperator};

    use super::*;
    use crate::runtime::aggregate_parser::AggregateQueryParser;

    fn sql_for(clause: WhereClause) -> crate::Result<String> {
        let mut plan = create_test_plan();
        plan.request.where_clause = Some(clause);
        AggregationSqlGenerator::new(DatabaseType::PostgreSQL)
            .generate_parameterized(&plan)
            .map(|q| q.sql)
    }

    fn native(operator: WhereOperator, value: serde_json::Value) -> WhereClause {
        WhereClause::NativeField {
            column: "customer_id".to_string(),
            pg_cast: String::new(),
            operator,
            value,
        }
    }

    fn field(operator: WhereOperator, value: serde_json::Value) -> WhereClause {
        WhereClause::Field {
            path: vec!["customer_id".to_string()],
            operator,
            value,
        }
    }

    /// An operator the generator does not implement used to become `=`: `descendantOf "a.b"`
    /// matched only the row whose path IS `a.b`. One it still does not implement is refused on
    /// both column kinds.
    #[test]
    fn an_unimplemented_operator_is_refused_not_turned_into_equality() {
        for op in [
            WhereOperator::CosineDistance,
            WhereOperator::Matches,
            WhereOperator::InSubnet,
        ] {
            for clause in [
                native(op.clone(), serde_json::json!("a.b")),
                field(op.clone(), serde_json::json!("a.b")),
            ] {
                let err = sql_for(clause).expect_err("must be refused");
                assert!(err.to_string().contains("not supported"), "{op:?}: {err}");
            }
        }
    }

    /// The ltree operators render the main WHERE generator's SQL; the native column's cast
    /// suffix is not appended to an operand the operator already casts.
    #[test]
    fn ltree_operators_render_the_dialect_sql() {
        let native_ltree = |operator, value| WhereClause::NativeField {
            column: "path".to_string(),
            pg_cast: "ltree".to_string(),
            operator,
            value,
        };
        for (clause, want) in [
            (
                native_ltree(WhereOperator::DescendantOf, serde_json::json!("a.b")),
                r#"("path")::ltree <@ $1::ltree"#,
            ),
            (
                native_ltree(WhereOperator::MatchesLquery, serde_json::json!("a.*")),
                r#"("path")::ltree ~ $1::lquery"#,
            ),
            (
                native_ltree(WhereOperator::DepthGt, serde_json::json!(2)),
                r#"nlevel(("path")::ltree) > $1::text::int"#,
            ),
        ] {
            let sql = sql_for(clause.clone()).unwrap();
            assert!(sql.contains(want), "{clause:?}: {sql}");
        }
        // `field` is the JSONB `customer_id`: AncestorOf is `@>`, not `<@`.
        let sql = sql_for(field(WhereOperator::AncestorOf, serde_json::json!("a.b"))).unwrap();
        assert!(sql.contains("::ltree @> $1::ltree"), "{sql}");
    }

    /// `descendantOfId` resolves an id through a declared hierarchy; a fact-table filter has
    /// none, so it is refused with the path operator to use instead.
    #[test]
    fn an_id_based_hierarchy_operator_is_refused_with_its_alternative() {
        let err = sql_for(native(WhereOperator::DescendantOfId, serde_json::json!("x")))
            .expect_err("no hierarchy on a fact table");
        assert!(err.to_string().contains("descendant_of"), "{err}");
    }

    /// `IsNotNull` also fell through to `=`, and `IsNull` ignored its operand, so
    /// `isnull: false` filtered for NULL. Both follow the operand, as the main WHERE generator
    /// does (#828).
    #[test]
    fn null_tests_follow_their_operand() {
        for (clause, want) in [
            (native(WhereOperator::IsNull, serde_json::json!(true)), "IS NULL"),
            (native(WhereOperator::IsNull, serde_json::json!(false)), "IS NOT NULL"),
            (native(WhereOperator::IsNotNull, serde_json::json!(true)), "IS NOT NULL"),
            (field(WhereOperator::IsNull, serde_json::json!(false)), "IS NOT NULL"),
            (field(WhereOperator::IsNotNull, serde_json::json!(false)), "IS NULL"),
        ] {
            let sql = sql_for(clause.clone()).unwrap();
            let negated = if want == "IS NULL" {
                "IS NOT NULL"
            } else {
                "IS NULL"
            };
            assert!(
                sql.contains(want) && !sql.contains(&format!("{negated} ")),
                "{clause:?}: {sql}"
            );
        }
        let err = sql_for(native(WhereOperator::IsNull, serde_json::json!("yes"))).unwrap_err();
        assert!(err.to_string().contains("boolean"), "{err}");
    }

    /// A `where` key whose suffix is no operator used to be skipped, and the aggregate ran over
    /// the whole table. The key is refused, named.
    #[test]
    fn a_where_key_with_no_known_operator_is_refused() {
        let metadata = create_aggregation_test_metadata();
        for key in ["customer_id_eqq", "customer", "customer_id_descendant_off"] {
            let query = serde_json::json!({
                "where": { key: 1 },
                "groupBy": { "status": true }, "aggregates": [{ "count": true }]
            });
            let err = AggregateQueryParser::parse(&query, &metadata, &HashMap::new())
                .expect_err("must be refused");
            assert!(err.to_string().contains(key), "names {key}: {err}");
        }
    }

    fn where_of(
        metadata: &crate::compiler::fact_table::FactTableMetadata,
        key: &str,
    ) -> crate::Result<WhereClause> {
        let query = serde_json::json!({
            "where": { key: 1 }, "aggregates": [{ "count": true }]
        });
        // The native columns the server builds: every filter column, read from itself.
        let native = crate::runtime::native_columns::filter_columns_to_native_map(
            &metadata.denormalized_filters,
        );
        AggregateQueryParser::parse(&query, metadata, &native)
            .map(|r| r.where_clause.expect("a where clause"))
    }

    fn only_field(clause: &WhereClause) -> (&str, &WhereOperator) {
        match clause {
            WhereClause::And(c) => match c.as_slice() {
                [WhereClause::Field { path, operator, .. }] => (path[0].as_str(), operator),
                [
                    WhereClause::NativeField {
                        column, operator, ..
                    },
                ] => (column.as_str(), operator),
                other => panic!("one field condition expected, got {other:?}"),
            },
            other => panic!("an And expected, got {other:?}"),
        }
    }

    /// Splitting at the last underscore could not reach an operator spelled with one.
    #[test]
    fn an_operator_spelled_with_underscores_is_parsed() {
        let metadata = create_aggregation_test_metadata();
        for (key, want) in [
            ("customer_id_is_not_null", WhereOperator::IsNotNull),
            ("customer_id_descendant_of", WhereOperator::DescendantOf),
            ("customer_id_matches_any_lquery", WhereOperator::MatchesAnyLquery),
            ("customer_id_eq", WhereOperator::Eq),
        ] {
            let clause = where_of(&metadata, key).unwrap();
            assert_eq!(only_field(&clause), ("customer_id", &want), "{key}");
        }
    }

    /// `x_depth_eq` reads as `x` + `depth_eq` or `x_depth` + `eq`. The declared field decides;
    /// with none or both declared, the key is refused rather than guessed.
    #[test]
    fn an_ambiguous_key_is_settled_by_the_declared_field_or_refused() {
        let mut metadata = create_aggregation_test_metadata();
        let clause = where_of(&metadata, "customer_id_depth_eq").unwrap();
        assert_eq!(only_field(&clause), ("customer_id", &WhereOperator::DepthEq));

        let err = where_of(&metadata, "region_depth_eq").expect_err("neither reading declared");
        assert!(err.to_string().contains("ambiguous"), "{err}");

        metadata.denormalized_filters.push(crate::compiler::fact_table::FilterColumn {
            name:      "customer_id_depth".to_string(),
            sql_type:  crate::compiler::fact_table::SqlType::Int,
            indexed:   false,
            hierarchy: None,
        });
        let err = where_of(&metadata, "customer_id_depth_eq").expect_err("both readings declared");
        assert!(err.to_string().contains("ambiguous"), "{err}");
    }
}

#[path = "nulls_order_tests.rs"]
mod nulls_order;

#[path = "order_by_list_tests.rs"]
mod order_by_list_tests;

#[path = "order_key_tests.rs"]
mod order_key_tests;
