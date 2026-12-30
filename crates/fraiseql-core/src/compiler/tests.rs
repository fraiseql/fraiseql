//! Tests for the `compiler` module.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
// ---------------------------------------------------------------------------
// mod.rs tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod compiler_tests {
    use crate::{
        compiler::fact_table::{DimensionColumn, FactRowScope, FactTableMetadata},
        schema::CompiledSchema,
    };

    #[test]
    fn test_compiled_schema_fact_table_operations() {
        let mut schema = CompiledSchema::new();

        let metadata = FactTableMetadata {
            table_name:               "tf_sales".to_string(),
            type_name:                None,
            row_scope:                FactRowScope::Server,
            inject_params:            indexmap::IndexMap::default(),
            measures:                 vec![],
            dimensions:               DimensionColumn {
                name:  "data".to_string(),
                paths: vec![],
            },
            denormalized_filters:     vec![],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: std::collections::BTreeMap::new(),
        };

        schema.add_fact_table("tf_sales".to_string(), metadata.clone());

        assert!(schema.has_fact_tables());

        let tables = schema.list_fact_tables();
        assert_eq!(tables.len(), 1);
        assert!(tables.contains(&"tf_sales"));

        let retrieved = schema.get_fact_table("tf_sales");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap(), &metadata);

        assert!(schema.get_fact_table("tf_nonexistent").is_none());
    }
}

// ---------------------------------------------------------------------------
// ir.rs tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// parser.rs tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// validator.rs tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// enum_validator.rs tests
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// aggregate_types.rs tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod dimension_resolution_tests {
    use crate::{
        compiler::fact_table::{
            DimensionColumn, DimensionPath, FactTableMetadata, MeasureColumn, SqlType,
        },
        error::FraiseQLError,
    };

    fn metadata(paths: Vec<DimensionPath>) -> FactTableMetadata {
        FactTableMetadata {
            table_name:               "tf_sales".to_string(),
            type_name:                None,
            row_scope:                crate::compiler::fact_table::FactRowScope::Server,
            inject_params:            indexmap::IndexMap::default(),
            measures:                 vec![MeasureColumn {
                name:       "revenue".to_string(),
                sql_type:   SqlType::Decimal,
                nullable:   false,
                additivity: crate::compiler::fact_table::Additivity::Additive,
                column:     None,
            }],
            dimensions:               DimensionColumn {
                name: "dimensions".to_string(),
                paths,
            },
            denormalized_filters:     vec![],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: std::collections::BTreeMap::new(),
        }
    }

    fn path(name: &str, json_path: &str) -> DimensionPath {
        DimensionPath {
            name:      name.to_string(),
            json_path: json_path.to_string(),
            data_type: "text".to_string(),
        }
    }

    fn declared() -> FactTableMetadata {
        metadata(vec![
            path("category", "dimensions->>'category'"),
            path("item_kind", "dimensions->'item'->>'kind'"),
        ])
    }

    fn refused_as_undeclared(result: crate::error::Result<Vec<String>>, name: &str) {
        match result {
            Err(FraiseQLError::Validation { message, .. }) => assert!(
                message.contains(&format!("'{name}'"))
                    && message.contains("declare it under dimensions.paths"),
                "{message}"
            ),
            other => panic!("`{name}` must be refused as undeclared, got {other:?}"),
        }
    }

    #[test]
    fn a_declared_path_resolves_to_its_location_in_either_casing() {
        let m = declared();
        assert_eq!(m.dimension_location("category").unwrap(), vec!["category"]);
        assert_eq!(m.dimension_location("item_kind").unwrap(), vec!["item", "kind"]);
        assert_eq!(m.dimension_location("itemKind").unwrap(), vec!["item", "kind"]);
    }

    #[test]
    fn a_name_no_path_declares_is_refused() {
        refused_as_undeclared(declared().dimension_location("unlisted_column"), "unlisted_column");
        // The storage key of a declared path is not a name of it.
        refused_as_undeclared(declared().dimension_location("item"), "item");
    }

    #[test]
    fn a_table_declaring_no_path_resolves_no_dimension() {
        let m = metadata(vec![]);
        for name in ["category", "anything", "revenue"] {
            refused_as_undeclared(m.dimension_location(name), name);
        }
    }

    #[test]
    fn sql_shaped_names_are_refused() {
        let m = declared();
        for payload in [
            "'; DROP TABLE users; --",
            "1 UNION SELECT * FROM secrets",
            "category' OR '1'='1",
            "dimensions->>'category'",
        ] {
            refused_as_undeclared(m.dimension_location(payload), payload);
        }
    }

    #[test]
    fn a_location_renders_as_escaped_text_and_names_its_path() {
        let m = declared();
        let location = m.dimension_location("item_kind").unwrap();
        assert_eq!(m.dimension_text_sql(&location), "dimensions->'item'->>'kind'");
        assert_eq!(m.dimension_named_at(&location), Some("item_kind"));
        assert_eq!(m.dimension_named_at(&["item".to_string()]), None);
        assert_eq!(
            m.dimension_text_sql(&["it's".to_string()]),
            "dimensions->>'it''s'",
            "a quote in a key is escaped, not interpolated"
        );
    }
}

// ---------------------------------------------------------------------------
// aggregation.rs tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod aggregation_tests {
    use super::super::aggregation::{
        AggregateExpression, AggregateSelection, AggregationPlanner, AggregationRequest,
        GroupByExpression, GroupBySelection, HavingCondition, OrderByClause, OrderDirection,
    };
    use crate::{
        compiler::{
            aggregate_types::{AggregateFunction, HavingOperator, TemporalBucket},
            fact_table::{
                DimensionColumn, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
            },
        },
        error::FraiseQLError,
    };

    fn create_test_metadata() -> FactTableMetadata {
        FactTableMetadata {
            table_name:               "tf_sales".to_string(),
            type_name:                None,
            row_scope:                crate::compiler::fact_table::FactRowScope::Server,
            inject_params:            indexmap::IndexMap::default(),
            measures:                 vec![
                MeasureColumn {
                    name:       "revenue".to_string(),
                    sql_type:   SqlType::Decimal,
                    nullable:   false,
                    additivity: crate::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
                MeasureColumn {
                    name:       "quantity".to_string(),
                    sql_type:   SqlType::Int,
                    nullable:   false,
                    additivity: crate::compiler::fact_table::Additivity::Additive,
                    column:     None,
                },
            ],
            dimensions:               DimensionColumn {
                name:  "dimensions".to_string(),
                paths: vec![crate::compiler::fact_table::DimensionPath {
                    name:      "category".to_string(),
                    json_path: "dimensions->>'category'".to_string(),
                    data_type: "text".to_string(),
                }],
            },
            denormalized_filters:     vec![
                FilterColumn {
                    name:      "customer_id".to_string(),
                    sql_type:  SqlType::Uuid,
                    indexed:   true,
                    hierarchy: None,
                },
                FilterColumn {
                    name:      "occurred_at".to_string(),
                    sql_type:  SqlType::TimestampTz,
                    indexed:   true,
                    hierarchy: None,
                },
            ],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: std::collections::BTreeMap::new(),
        }
    }

    #[test]
    fn test_plan_simple_aggregation() {
        let metadata = create_test_metadata();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![],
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
            limit:        None,
            offset:       None,
        };

        let plan = AggregationPlanner::plan(request, metadata).unwrap();

        assert_eq!(plan.aggregate_expressions.len(), 2);
        assert!(matches!(plan.aggregate_expressions[0], AggregateExpression::Count { .. }));
        assert!(matches!(
            plan.aggregate_expressions[1],
            AggregateExpression::MeasureAggregate { .. }
        ));
    }

    #[test]
    fn test_plan_with_group_by() {
        let metadata = create_test_metadata();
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
                    alias:  "occurred_at_day".to_string(),
                },
            ],
            aggregates:   vec![AggregateSelection::Count {
                alias: "count".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };

        let plan = AggregationPlanner::plan(request, metadata).unwrap();

        assert_eq!(plan.group_by_expressions.len(), 2);
        assert!(matches!(plan.group_by_expressions[0], GroupByExpression::JsonbPath { .. }));
        assert!(matches!(plan.group_by_expressions[1], GroupByExpression::TemporalBucket { .. }));
    }

    #[test]
    fn test_plan_with_having() {
        let metadata = create_test_metadata();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![GroupBySelection::Dimension {
                path:  "category".to_string(),
                alias: "category".to_string(),
            }],
            aggregates:   vec![AggregateSelection::MeasureAggregate {
                measure:  "revenue".to_string(),
                function: AggregateFunction::Sum,
                alias:    "revenue_sum".to_string(),
            }],
            having:       vec![HavingCondition {
                aggregate: AggregateSelection::MeasureAggregate {
                    measure:  "revenue".to_string(),
                    function: AggregateFunction::Sum,
                    alias:    "revenue_sum".to_string(),
                },
                operator:  HavingOperator::Gt,
                value:     serde_json::json!(1000),
            }],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };

        let plan = AggregationPlanner::plan(request, metadata).unwrap();

        assert_eq!(plan.having_conditions.len(), 1);
        assert_eq!(plan.having_conditions[0].operator, HavingOperator::Gt);
    }

    #[test]
    fn test_validate_invalid_measure() {
        let metadata = create_test_metadata();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![],
            aggregates:   vec![AggregateSelection::MeasureAggregate {
                measure:  "nonexistent".to_string(),
                function: AggregateFunction::Sum,
                alias:    "nonexistent_sum".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };

        let result = AggregationPlanner::plan(request, metadata);
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. }) if message.contains("not found")),
            "expected Validation error about measure not found, got: {result:?}"
        );
    }

    /// #795: the parser takes the table from the metadata (#1800); a request built by hand is
    /// held to the same table by the planner, so no second channel names the relation.
    #[test]
    fn a_hand_built_request_naming_another_table_is_refused() {
        let request = AggregationRequest {
            table_name:   "pg_authid".to_string(),
            where_clause: None,
            group_by:     vec![],
            aggregates:   vec![AggregateSelection::Count {
                alias: "count".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };

        let result = AggregationPlanner::plan(request, create_test_metadata());
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. })
                if message.contains("does not match the fact table")),
            "got: {result:?}"
        );
    }

    #[test]
    fn test_validate_invalid_temporal_column() {
        let metadata = create_test_metadata();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![GroupBySelection::TemporalBucket {
                column: "nonexistent".to_string(),
                bucket: TemporalBucket::Day,
                alias:  "day".to_string(),
            }],
            aggregates:   vec![AggregateSelection::Count {
                alias: "count".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };

        let result = AggregationPlanner::plan(request, metadata);
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. }) if message.contains("not found")),
            "expected Validation error about column not found, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_from_graphql_json_object_format_is_refused() {
        let json = serde_json::json!({ "name": "DESC", "created_at": "ASC" });
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. })
                if message == "orderBy item takes `field` and `direction`, got `created_at`"
                    || message == "orderBy item takes `field` and `direction`, got `name`"),
            "expected the object form refused naming its key, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_from_graphql_json_array_format() {
        let json = serde_json::json!([
            { "field": "name", "direction": "DESC" },
            { "field": "age" }
        ]);
        let clauses = OrderByClause::from_graphql_json(&json).unwrap();
        assert_eq!(clauses.len(), 2);
        assert_eq!(clauses[0].field, "name");
        assert_eq!(clauses[0].direction, OrderDirection::Desc);
        assert_eq!(clauses[1].field, "age");
        assert_eq!(clauses[1].direction, OrderDirection::Asc); // default
    }

    #[test]
    fn test_order_by_from_graphql_json_invalid_direction() {
        let json = serde_json::json!([{ "field": "name", "direction": "INVALID" }]);
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(result, Err(FraiseQLError::Validation { .. })),
            "expected Validation error for invalid direction, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_rejects_sql_injection_in_field() {
        let json = serde_json::json!([{ "field": "x' || pg_sleep(5) || '", "direction": "ASC" }]);
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(result, Err(FraiseQLError::Validation { .. })),
            "expected Validation error for SQL injection in field, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_rejects_field_with_dot() {
        let json = serde_json::json!([{ "field": "a.b" }]);
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(result, Err(FraiseQLError::Validation { .. })),
            "expected Validation error for dot in field name, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_rejects_empty_field() {
        let json = serde_json::json!([{ "field": "" }]);
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(result, Err(FraiseQLError::Validation { .. })),
            "expected Validation error for empty field name, got: {result:?}"
        );
    }

    #[test]
    fn test_order_by_accepts_valid_identifiers() {
        let json = serde_json::json!([
            { "field": "created_at", "direction": "DESC" },
            { "field": "_score" }
        ]);
        let clauses = OrderByClause::from_graphql_json(&json).unwrap();
        assert_eq!(clauses.len(), 2);
    }

    #[test]
    fn test_order_by_array_rejects_injection_field() {
        let json = serde_json::json!([{ "field": "x' OR '1'='1", "direction": "ASC" }]);
        let result = OrderByClause::from_graphql_json(&json);
        assert!(
            matches!(result, Err(FraiseQLError::Validation { .. })),
            "expected Validation error for SQL injection in array field, got: {result:?}"
        );
    }

    /// Helper: metadata with declared dimension paths (for allowlist tests).
    fn create_metadata_with_paths() -> FactTableMetadata {
        use crate::compiler::fact_table::DimensionPath;
        let mut meta = create_test_metadata();
        meta.dimensions.paths = vec![DimensionPath {
            name:      "category".to_string(),
            json_path: "dimensions->>'category'".to_string(),
            data_type: "text".to_string(),
        }];
        meta
    }

    #[test]
    fn test_dimension_allowlist_accepts_declared_path() {
        let metadata = create_metadata_with_paths();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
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
        AggregationPlanner::plan(request, metadata)
            .unwrap_or_else(|e| panic!("declared dimension path should be accepted: {e}"));
    }

    #[test]
    fn test_dimension_allowlist_rejects_unknown_path() {
        let metadata = create_metadata_with_paths();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![GroupBySelection::Dimension {
                path:  "undeclared_path".to_string(),
                alias: "x".to_string(),
            }],
            aggregates:   vec![AggregateSelection::Count {
                alias: "count".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };
        let result = AggregationPlanner::plan(request, metadata);
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. }) if message.contains("not found")),
            "expected Validation error about undeclared dimension path, got: {result:?}"
        );
    }

    #[test]
    fn a_table_declaring_no_path_groups_by_no_jsonb_key() {
        // Only declared paths are readable: a table that declares none serves its
        // measures only, so no JSONB key can be grouped by.
        let mut metadata = create_test_metadata();
        metadata.dimensions.paths.clear();
        let request = AggregationRequest {
            table_name:   "tf_sales".to_string(),
            where_clause: None,
            group_by:     vec![GroupBySelection::Dimension {
                path:  "any_undeclared_path".to_string(),
                alias: "x".to_string(),
            }],
            aggregates:   vec![AggregateSelection::Count {
                alias: "count".to_string(),
            }],
            having:       vec![],
            order_by:     vec![],
            limit:        None,
            offset:       None,
        };
        let err = AggregationPlanner::plan(request, metadata)
            .expect_err("a table declaring no path reads no JSONB key");
        assert!(err.to_string().contains("declare it under dimensions.paths"), "{err}");
    }
}

/// #1014 — the two ORDER BY conversions on the window path need *different*
/// allowlists, and getting them the same way round is the whole point.
///
/// | Clause | Runs | Accepts |
/// |---|---|---|
/// | in-window, inside `OVER (…)` | before the window functions produce anything | measures, filter columns, dimension paths |
/// | the final ORDER BY | after the window functions | the above **plus** every window and select alias |
mod window_order_by_allowlist_tests {
    use std::collections::BTreeMap;

    use crate::compiler::{
        aggregation::OrderDirection,
        fact_table::{
            DimensionColumn, DimensionPath, FactTableMetadata, FilterColumn, MeasureColumn, SqlType,
        },
        window_functions::{
            WindowFunctionRequest, WindowFunctionSpec, WindowOrderBy, WindowPlanner, WindowRequest,
            WindowSelectColumn,
        },
    };

    fn metadata() -> FactTableMetadata {
        FactTableMetadata {
            table_name:               "tf_sales".to_string(),
            type_name:                None,
            row_scope:                crate::compiler::fact_table::FactRowScope::Server,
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
                paths: vec![DimensionPath {
                    name:      "category".to_string(),
                    json_path: "dimensions->>'category'".to_string(),
                    data_type: "text".to_string(),
                }],
            },
            denormalized_filters:     vec![FilterColumn {
                name:      "occurred_at".to_string(),
                sql_type:  SqlType::TimestampTz,
                indexed:   true,
                hierarchy: None,
            }],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: BTreeMap::new(),
        }
    }

    /// A request with one `rank()` window aliased `rank`, one selected measure
    /// aliased `total`, and a caller-chosen final ORDER BY.
    fn request_ordering_by(field: &str) -> WindowRequest {
        WindowRequest {
            table_name:   "tf_sales".to_string(),
            select:       vec![WindowSelectColumn::Measure {
                name:  "revenue".to_string(),
                alias: "total".to_string(),
            }],
            windows:      vec![WindowFunctionRequest {
                function:     WindowFunctionSpec::Rank,
                alias:        "rank".to_string(),
                partition_by: vec![],
                order_by:     vec![],
                frame:        None,
            }],
            where_clause: None,
            order_by:     vec![WindowOrderBy {
                field:     field.to_string(),
                direction: OrderDirection::Desc,
                nulls:     None,
            }],
            limit:        None,
            offset:       None,
        }
    }

    /// **#1014's literal ask.** The final ORDER BY runs after the window
    /// functions, so `rank` is a real output column and must be emitted as one: the quoted
    /// alias the SELECT list declares (#1516).
    /// Asserting on the generated expression rather than on absence of an error
    /// is load-bearing: before this, the clause "succeeded" as
    /// `dimensions->>'rank'`, which is NULL, which sorted nothing.
    #[test]
    fn the_final_order_by_accepts_a_window_alias_and_emits_it_as_a_column() {
        let plan = WindowPlanner::plan(request_ordering_by("rank"), &metadata())
            .expect("ordering by a window alias is #1014's ask");
        assert_eq!(
            plan.order_by[0].field, r#""rank""#,
            "a window alias must be a column, not a JSONB dimension read"
        );
    }

    #[test]
    fn the_final_order_by_accepts_a_select_alias_and_emits_it_as_a_column() {
        let plan = WindowPlanner::plan(request_ordering_by("total"), &metadata())
            .expect("ordering by a select alias must work");
        assert_eq!(plan.order_by[0].field, r#""total""#);
    }

    #[test]
    fn the_final_order_by_still_accepts_a_measure_and_a_filter_column() {
        for (field, expected) in [("revenue", "revenue"), ("occurred_at", "occurred_at")] {
            let plan = WindowPlanner::plan(request_ordering_by(field), &metadata())
                .unwrap_or_else(|e| panic!("'{field}' must remain a valid sort key: {e}"));
            assert_eq!(plan.order_by[0].field, expected);
        }
    }

    #[test]
    fn the_final_order_by_still_accepts_a_dimension_path() {
        let plan = WindowPlanner::plan(request_ordering_by("category"), &metadata())
            .expect("a declared dimension is a valid sort key");
        assert_eq!(plan.order_by[0].field, "dimensions->>'category'");
    }

    /// The generalisation beyond #1014: a name that is neither a schema field
    /// nor an output alias used to become `dimensions->>'nope'` — NULL, sorting
    /// nothing, silently.
    #[test]
    fn the_final_order_by_refuses_a_name_that_is_neither_field_nor_alias() {
        let err = WindowPlanner::plan(request_ordering_by("totallyBogusField"), &metadata())
            .expect_err("an unknown sort key must not silently sort nothing");
        assert!(
            err.to_string().contains("totallyBogusField"),
            "the error must name the field: {err}"
        );
    }

    /// The asymmetry that is the whole phase: inside `OVER (…)` the window
    /// columns do not exist yet, so a window function cannot order by its own
    /// sibling's alias.
    #[test]
    fn the_in_window_order_by_refuses_a_window_alias() {
        let mut request = request_ordering_by("revenue");
        request.windows[0].order_by = vec![WindowOrderBy {
            field:     "rank".to_string(),
            direction: OrderDirection::Desc,
            nulls:     None,
        }];
        let err = WindowPlanner::plan(request, &metadata())
            .expect_err("`rank` is not a column inside the OVER(...) that produces it");
        assert!(err.to_string().contains("rank"), "got: {err}");
    }

    #[test]
    fn the_in_window_order_by_still_accepts_a_measure_and_a_dimension() {
        for field in ["revenue", "occurred_at", "category"] {
            let mut request = request_ordering_by("revenue");
            request.windows[0].order_by = vec![WindowOrderBy {
                field:     field.to_string(),
                direction: OrderDirection::Desc,
                nulls:     None,
            }];
            WindowPlanner::plan(request, &metadata())
                .unwrap_or_else(|e| panic!("'{field}' is valid inside OVER(...): {e}"));
        }
    }

    #[test]
    fn the_in_window_order_by_refuses_an_unknown_name() {
        let mut request = request_ordering_by("revenue");
        request.windows[0].order_by = vec![WindowOrderBy {
            field:     "totallyBogusField".to_string(),
            direction: OrderDirection::Desc,
            nulls:     None,
        }];
        WindowPlanner::plan(request, &metadata())
            .expect_err("an unknown in-window sort key must be refused");
    }

    /// A table that declares nothing names nothing: an empty declaration is not an
    /// absence of constraint, so a sort key it does not declare is refused like any other.
    #[test]
    fn empty_metadata_declares_no_sort_key() {
        let empty = FactTableMetadata {
            table_name:               "tf_sales".to_string(),
            type_name:                None,
            row_scope:                crate::compiler::fact_table::FactRowScope::Server,
            inject_params:            indexmap::IndexMap::default(),
            measures:                 vec![],
            dimensions:               DimensionColumn {
                name:  "dimensions".to_string(),
                paths: vec![],
            },
            denormalized_filters:     vec![],
            calendar_dimensions:      vec![],
            grain:                    None,
            native_dimension_mapping: BTreeMap::new(),
        };
        let mut request = request_ordering_by("anythingAtAll");
        request.select = vec![];
        request.windows = vec![];
        let err = WindowPlanner::plan(request, &empty)
            .expect_err("a table declaring nothing has no sort key named `anythingAtAll`");
        assert!(err.to_string().contains("declare it under dimensions.paths"), "{err}");
    }
}

// ---------------------------------------------------------------------------
// relay.rs tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod relay_tests {
    use serde_json::json;

    use crate::{
        compiler::relay::{GeneratedNameTaken, inject_relay_types, is_relay_surface_type},
        schema::CompiledSchema,
    };

    /// `Order`, a Relay type, beside the declared types `declared`.
    fn schema_declaring(declared: &[&str]) -> CompiledSchema {
        let id = json!({"name": "id", "field_type": "ID", "nullable": false});
        let mut types = vec![
            json!({"name": "Order", "sql_source": "v_order", "relay": true,
                                    "fields": [id.clone()]}),
        ];
        types.extend(
            declared
                .iter()
                .map(|name| json!({"name": name, "sql_source": "v_other", "fields": [id.clone()]})),
        );
        let doc = json!({"types": types, "queries": [], "mutations": [], "subscriptions": []});
        CompiledSchema::from_json(&doc.to_string(), false).unwrap()
    }

    /// A type declared under a generated name is reported, and the schema is given nothing.
    #[test]
    fn a_declared_generated_name_is_refused_and_nothing_is_given() {
        let mut schema = schema_declaring(&["OrderEdge", "PageInfo"]);
        let before = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            inject_relay_types(&mut schema).unwrap_err(),
            vec![
                GeneratedNameTaken::OfType {
                    declared:   "OrderEdge".into(),
                    relay_type: "Order".into(),
                    with:       ["OrderConnection".into(), "PageInfo".into()],
                },
                GeneratedNameTaken::PageInfo {
                    relay_types: vec!["Order".into()],
                },
            ]
        );
        assert_eq!(serde_json::to_value(&schema).unwrap(), before);
    }

    /// With no generated name taken, each generated type is given once.
    #[test]
    fn each_generated_type_is_given_once() {
        let mut schema = schema_declaring(&["Other"]);
        inject_relay_types(&mut schema).unwrap();
        for name in ["OrderEdge", "OrderConnection", "PageInfo"] {
            assert_eq!(schema.types.iter().filter(|t| t.name == name).count(), 1, "{name}");
        }
    }

    /// The Relay surface is the types generated for the schema's Relay types, and no other.
    #[test]
    fn the_relay_surface_is_the_generated_types() {
        let mut schema = schema_declaring(&["Other"]);
        inject_relay_types(&mut schema).unwrap();
        for name in ["OrderEdge", "OrderConnection", "PageInfo"] {
            assert!(is_relay_surface_type(&schema, name), "{name} is generated");
        }
        for name in ["Order", "Other", "OtherEdge", "OtherConnection"] {
            assert!(!is_relay_surface_type(&schema, name), "{name} is not generated");
        }
    }

    /// Without a Relay type there is no surface: a type declared as `PageInfo` is the
    /// schema's own.
    #[test]
    fn a_schema_without_a_relay_type_has_no_relay_surface() {
        let mut schema = schema_declaring(&["PageInfo"]);
        for ty in &mut schema.types {
            ty.relay = false;
        }
        assert!(!is_relay_surface_type(&schema, "PageInfo"));
    }
}
