#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
use super::*;
use crate::compiler::fact_table::{DimensionColumn, FilterColumn, MeasureColumn, SqlType};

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

/// Parse and plan a client `variables` object exactly as the runtime does
/// (`WindowQueryParser::parse` -> `WindowPlanner::plan`).
fn plan_from_query(query: &serde_json::Value, metadata: &FactTableMetadata) -> WindowExecutionPlan {
    let request = crate::runtime::WindowQueryParser::parse(query, metadata)
        .expect("window query should parse");
    WindowPlanner::plan(request, metadata).expect("window plan should succeed")
}

// =============================================================================
// Test Helpers
// =============================================================================

/// Helper to serialize test objects without panicking
fn serialize_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("serialization should succeed for test objects")
}

/// Helper to deserialize test JSON without panicking
fn deserialize_json<'a, T: serde::Deserialize<'a>>(json: &'a str) -> T {
    serde_json::from_str(json).expect("deserialization should succeed for valid test JSON")
}

// =============================================================================
// Tests
// =============================================================================

#[test]
fn test_window_function_type_serialization() {
    let func = WindowFunctionType::RowNumber;
    let json = serialize_json(&func);
    assert_eq!(json, r#"{"type":"row_number"}"#);
}

#[test]
fn test_frame_type_serialization() {
    let frame_type = FrameType::Rows;
    let json = serialize_json(&frame_type);
    assert_eq!(json, r#""ROWS""#);
}

#[test]
fn test_frame_boundary_unbounded() {
    let boundary = FrameBoundary::UnboundedPreceding;
    let json = serialize_json(&boundary);
    assert!(json.contains("unbounded_preceding"));
}

#[test]
fn test_frame_boundary_n_preceding() {
    let boundary = FrameBoundary::NPreceding { n: 5 };
    let json = serialize_json(&boundary);
    assert!(json.contains("n_preceding"));
    assert!(json.contains("\"n\":5"));
}

#[test]
fn test_parse_row_number_query() {
    let metadata = create_test_metadata();
    let query = serde_json::json!({
        "select": [{"type": "measure", "name": "revenue", "alias": "revenue"}],
        "windows": [{
            "function": {"type": "row_number"},
            "alias": "rank",
            "partitionBy": [{"type": "dimension", "path": "category"}],
            "orderBy": [{"field": "revenue", "direction": "DESC"}]
        }]
    });

    let plan = plan_from_query(&query, &metadata);

    assert_eq!(plan.table, "tf_sales");
    assert_eq!(plan.windows.len(), 1);
    assert_eq!(plan.windows[0].alias, "rank");
    assert!(matches!(plan.windows[0].function, WindowFunctionType::RowNumber));
}

#[test]
fn test_parse_lag_function() {
    let metadata = create_test_metadata();
    let query = serde_json::json!({
        "windows": [{
            "function": {
                "type": "lag",
                "field": "revenue",
                "offset": 1,
                "default": 0
            },
            "alias": "prev_revenue",
            "orderBy": [{"field": "occurred_at"}]
        }]
    });

    let plan = plan_from_query(&query, &metadata);

    match &plan.windows[0].function {
        WindowFunctionType::Lag {
            field,
            offset,
            default,
        } => {
            assert_eq!(field, "revenue");
            assert_eq!(*offset, 1);
            assert!(default.is_some());
        },
        _ => panic!("Expected LAG function"),
    }
}

// =============================================================================
// WindowPlanner Tests (High-Level -> Low-Level conversion)
// =============================================================================

#[test]
fn test_window_planner_basic_request() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![
            WindowSelectColumn::Measure {
                name:  "revenue".to_string(),
                alias: "revenue".to_string(),
            },
            WindowSelectColumn::Dimension {
                path:  "category".to_string(),
                alias: "category".to_string(),
            },
        ],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::RowNumber,
            alias:        "rank".to_string(),
            partition_by: vec![PartitionByColumn::Dimension {
                path: "category".to_string(),
            }],
            order_by:     vec![WindowOrderBy {
                field:     "revenue".to_string(),
                direction: OrderDirection::Desc,
                nulls:     None,
            }],
            frame:        None,
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        Some(100),
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    assert_eq!(plan.table, "tf_sales");
    assert_eq!(plan.select.len(), 2);
    assert_eq!(plan.select[0].expression, "revenue");
    assert_eq!(plan.select[0].alias, "revenue");
    assert_eq!(plan.select[1].expression, "dimensions->>'category'");
    assert_eq!(plan.select[1].alias, "category");

    assert_eq!(plan.windows.len(), 1);
    assert_eq!(plan.windows[0].alias, "rank");
    assert!(matches!(plan.windows[0].function, WindowFunctionType::RowNumber));
    assert_eq!(plan.windows[0].partition_by, vec!["dimensions->>'category'"]);
    assert_eq!(plan.windows[0].order_by.len(), 1);
    assert_eq!(plan.windows[0].order_by[0].field, "revenue");
    assert_eq!(plan.windows[0].order_by[0].direction, OrderDirection::Desc);

    assert_eq!(plan.limit, Some(100));
}

#[test]
fn test_window_planner_running_sum() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Measure {
            name:  "revenue".to_string(),
            alias: "revenue".to_string(),
        }],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::RunningSum {
                measure: "revenue".to_string(),
            },
            alias:        "running_total".to_string(),
            partition_by: vec![],
            order_by:     vec![WindowOrderBy {
                field:     "occurred_at".to_string(),
                direction: OrderDirection::Asc,
                nulls:     None,
            }],
            frame:        Some(WindowFrame {
                frame_type: FrameType::Rows,
                start:      FrameBoundary::UnboundedPreceding,
                end:        FrameBoundary::CurrentRow,
                exclusion:  None,
            }),
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    assert_eq!(plan.windows.len(), 1);
    match &plan.windows[0].function {
        WindowFunctionType::Sum { field } => {
            assert_eq!(field, "revenue");
        },
        _ => panic!("Expected Sum function"),
    }
    assert_eq!(plan.windows[0].alias, "running_total");
    assert!(plan.windows[0].frame.is_some());
}

/// A measure stored under another column is read from it, quoted, wherever a window
/// reads it: selected, through a value function, as a running aggregate, as a partition,
/// and as an ordering key.
#[test]
fn a_window_reads_a_measure_from_its_declared_column() {
    let mut metadata = create_test_metadata();
    metadata.measures[0].column = Some("revenue_total".to_string());
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Measure {
            name:  "revenue".to_string(),
            alias: "revenue".to_string(),
        }],
        windows:      vec![
            WindowFunctionRequest {
                function:     WindowFunctionSpec::RunningSum {
                    measure: "revenue".to_string(),
                },
                alias:        "running_total".to_string(),
                partition_by: vec![PartitionByColumn::Measure {
                    name: "revenue".to_string(),
                }],
                order_by:     vec![WindowOrderBy {
                    field:     "revenue".to_string(),
                    direction: OrderDirection::Asc,
                    nulls:     None,
                }],
                frame:        None,
            },
            WindowFunctionRequest {
                function:     WindowFunctionSpec::Lag {
                    field:   "revenue".to_string(),
                    offset:  1,
                    default: None,
                },
                alias:        "previous".to_string(),
                partition_by: vec![],
                order_by:     vec![],
                frame:        None,
            },
        ],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");
    let column = r#""revenue_total""#;
    assert_eq!(plan.select[0].expression, column);
    assert!(
        matches!(&plan.windows[0].function, WindowFunctionType::Sum { field } if field == column),
        "{:?}",
        plan.windows[0].function
    );
    assert_eq!(plan.windows[0].partition_by, vec![column.to_string()]);
    assert_eq!(plan.windows[0].order_by[0].field, column);
    assert!(
        matches!(&plan.windows[1].function, WindowFunctionType::Lag { field, .. } if field == column),
        "{:?}",
        plan.windows[1].function
    );
}

#[test]
fn test_window_planner_filter_column() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Filter {
            name:  "occurred_at".to_string(),
            alias: "date".to_string(),
        }],
        windows:      vec![],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    assert_eq!(plan.select.len(), 1);
    assert_eq!(plan.select[0].expression, "occurred_at");
    assert_eq!(plan.select[0].alias, "date");
}

#[test]
fn test_window_planner_invalid_measure() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Measure {
            name:  "nonexistent".to_string(),
            alias: "alias".to_string(),
        }],
        windows:      vec![],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let err =
        WindowPlanner::plan(request, &metadata).expect_err("expected Err for invalid measure name");
    assert!(err.to_string().contains("not found"), "unexpected error: {err}");
}

#[test]
fn test_window_planner_invalid_filter() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Filter {
            name:  "nonexistent_filter".to_string(),
            alias: "alias".to_string(),
        }],
        windows:      vec![],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let err =
        WindowPlanner::plan(request, &metadata).expect_err("expected Err for invalid filter name");
    assert!(err.to_string().contains("not found"), "unexpected error: {err}");
}

#[test]
fn test_window_planner_lag_function() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::Lag {
                field:   "revenue".to_string(),
                offset:  1,
                default: Some(serde_json::json!(0)),
            },
            alias:        "prev_revenue".to_string(),
            partition_by: vec![],
            order_by:     vec![WindowOrderBy {
                field:     "occurred_at".to_string(),
                direction: OrderDirection::Asc,
                nulls:     None,
            }],
            frame:        None,
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    match &plan.windows[0].function {
        WindowFunctionType::Lag {
            field,
            offset,
            default,
        } => {
            assert_eq!(field, "revenue"); // measure stays as-is
            assert_eq!(*offset, 1);
            assert!(default.is_some());
        },
        _ => panic!("Expected Lag function"),
    }
}

#[test]
fn test_window_planner_dimension_field_in_lag() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::Lag {
                field:   "category".to_string(), // dimension path
                offset:  1,
                default: None,
            },
            alias:        "prev_category".to_string(),
            partition_by: vec![],
            order_by:     vec![WindowOrderBy {
                field:     "occurred_at".to_string(),
                direction: OrderDirection::Asc,
                nulls:     None,
            }],
            frame:        None,
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    match &plan.windows[0].function {
        WindowFunctionType::Lag { field, .. } => {
            // dimension gets converted to JSONB extraction
            assert_eq!(field, "dimensions->>'category'");
        },
        _ => panic!("Expected Lag function"),
    }
}

#[test]
fn test_window_planner_partition_by_filter() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::RowNumber,
            alias:        "rank".to_string(),
            partition_by: vec![PartitionByColumn::Filter {
                name: "customer_id".to_string(),
            }],
            order_by:     vec![],
            frame:        None,
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    assert_eq!(plan.windows[0].partition_by, vec!["customer_id"]);
}

#[test]
fn test_window_planner_final_order_by() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![],
        windows:      vec![],
        where_clause: None,
        order_by:     vec![
            WindowOrderBy {
                field:     "revenue".to_string(),
                direction: OrderDirection::Desc,
                nulls:     None,
            },
            WindowOrderBy {
                field:     "category".to_string(), // dimension
                direction: OrderDirection::Asc,
                nulls:     None,
            },
        ],
        limit:        None,
        offset:       None,
    };

    let plan = WindowPlanner::plan(request, &metadata).expect("window plan should succeed");

    assert_eq!(plan.order_by.len(), 2);
    assert_eq!(plan.order_by[0].field, "revenue");
    assert_eq!(plan.order_by[0].direction, OrderDirection::Desc);
    assert_eq!(plan.order_by[1].field, "dimensions->>'category'");
    assert_eq!(plan.order_by[1].direction, OrderDirection::Asc);
}

#[test]
fn test_window_request_serialization() {
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![WindowSelectColumn::Measure {
            name:  "revenue".to_string(),
            alias: "revenue".to_string(),
        }],
        windows:      vec![WindowFunctionRequest {
            function:     WindowFunctionSpec::RowNumber,
            alias:        "rank".to_string(),
            partition_by: vec![],
            order_by:     vec![],
            frame:        None,
        }],
        where_clause: None,
        order_by:     vec![],
        limit:        Some(10),
        offset:       None,
    };

    // Should serialize without panic
    let json = serialize_json(&request);
    assert!(json.contains("tf_sales"));
    assert!(json.contains("revenue"));
    assert!(json.contains("row_number"));

    // Should deserialize back
    let deserialized: WindowRequest = deserialize_json(&json);
    assert_eq!(deserialized.table_name, "tf_sales");
    assert_eq!(deserialized.limit, Some(10));
}

#[test]
fn test_window_function_spec_serialization() {
    let spec = WindowFunctionSpec::RunningSum {
        measure: "revenue".to_string(),
    };
    let json = serialize_json(&spec);
    assert!(json.contains("running_sum"));
    assert!(json.contains("revenue"));

    let spec2 = WindowFunctionSpec::Ntile { n: 4 };
    let json2 = serialize_json(&spec2);
    assert!(json2.contains("ntile"));
    assert!(json2.contains('4'));
}

/// `resolve_field_to_sql` must reject fields whose names contain characters outside the
/// GraphQL identifier set (`[_A-Za-z][_0-9A-Za-z]*`).  Such names are embedded as
/// single-quoted JSONB keys and would break the SQL structure if accepted.
#[test]
fn test_resolve_field_rejects_injection_in_order_by() {
    let metadata = create_test_metadata();
    let request = WindowRequest {
        table_name:   "tf_sales".to_string(),
        select:       vec![],
        windows:      vec![],
        where_clause: None,
        order_by:     vec![WindowOrderBy {
            // Contains a single quote — must be rejected.
            field:     "x'; DROP TABLE t; --".to_string(),
            direction: OrderDirection::Asc,
            nulls:     None,
        }],
        limit:        None,
        offset:       None,
    };

    let result = WindowPlanner::plan(request, &metadata);
    assert!(result.is_err(), "injection attempt in orderBy field must be rejected");
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("invalid characters"),
        "error should mention invalid characters: {msg}"
    );
}

// =============================================================================
// #794 / #795 — SQL injection on the LIVE window path
//
// These drive the same three calls the shipped binary makes —
// `WindowQueryParser::parse` -> `WindowPlanner::plan` -> `WindowSqlGenerator::generate`
// — with the payloads verbatim from the issue bodies. They are deliberately *not*
// written against `WindowFunctionPlanner`, a second planner that consulted a schema
// allowlist but that nothing in the shipped binary called: testing that one is
// what let this ship. #881 has since deleted it, so every test here drives the live
// chain by construction.
// =============================================================================

#[cfg(test)]
mod live_path_injection {
    use super::*;
    use crate::runtime::{WindowQueryParser, window::WindowSqlGenerator};

    /// Everything a client controls arrives as the raw `variables` JSON object.
    fn plan_from_variables(variables: &serde_json::Value) -> Result<WindowExecutionPlan> {
        let metadata = create_test_metadata();
        let request = WindowQueryParser::parse(variables, &metadata)?;
        WindowPlanner::plan(request, &metadata)
    }

    fn sql_from_variables(variables: &serde_json::Value) -> Result<String> {
        let plan = plan_from_variables(variables)?;
        Ok(WindowSqlGenerator::new(crate::backend::DatabaseType::PostgreSQL)
            .generate(&plan)?
            .raw_sql)
    }

    /// #794 sink 3: `alias` on a measure select is cloned through untouched and emitted
    /// by `write!(sql, "{} AS {}", …)`. The issue's payload appends a whole scalar
    /// subquery against `pg_authid`.
    #[test]
    fn measure_alias_cannot_smuggle_a_subquery() {
        let variables = serde_json::json!({
            "select": [{
                "type":  "measure",
                "name":  "revenue",
                "alias": "c, (SELECT string_agg(rolname, ',') FROM pg_authid) AS leak"
            }]
        });

        let result = sql_from_variables(&variables);

        assert!(
            result.is_err(),
            "a measure alias carrying a subquery must be rejected, got SQL: {:?}",
            result.ok()
        );
    }

    /// #794 sink 1: the Dimension select arm builds `format!("{}->>'{}'", …, path)` with
    /// no charset check, so a quote in `path` breaks out of the JSONB key literal.
    #[test]
    fn dimension_path_cannot_break_out_of_the_jsonb_key() {
        let variables = serde_json::json!({
            "select": [{
                "type":  "dimension",
                "path":  "category'||(SELECT rolname FROM pg_authid LIMIT 1)||'",
                "alias": "d"
            }]
        });

        let result = sql_from_variables(&variables);

        assert!(
            result.is_err(),
            "a dimension path containing a quote must be rejected, got SQL: {:?}",
            result.ok()
        );
    }

    /// #794 sink 3: the window-function `alias` reaches `write!(sql, " AS {}", …)`.
    #[test]
    fn window_function_alias_cannot_smuggle_a_subquery() {
        let variables = serde_json::json!({
            "select":  [],
            "windows": [{
                "function": {"type": "row_number"},
                "alias":    "rank, (SELECT current_user) AS whoami"
            }]
        });

        let result = sql_from_variables(&variables);

        assert!(
            result.is_err(),
            "a window alias carrying a subquery must be rejected, got SQL: {:?}",
            result.ok()
        );
    }

    /// #794 sink 2: `PartitionByColumn::Dimension` repeats the unvalidated `format!`.
    #[test]
    fn partition_by_dimension_path_cannot_break_out_of_the_jsonb_key() {
        let variables = serde_json::json!({
            "select":  [],
            "windows": [{
                "function":    {"type": "row_number"},
                "alias":       "rank",
                "partitionBy": [{"type": "dimension", "path": "x'||(SELECT version())||'"}]
            }]
        });

        let result = sql_from_variables(&variables);

        assert!(
            result.is_err(),
            "a partitionBy dimension path containing a quote must be rejected, got SQL: {:?}",
            result.ok()
        );
    }

    /// #795: the FROM target came from the client's `table` key, never reconciled against the
    /// fact table the root field already resolved. A subquery substituted the relation outright;
    /// naming a different table also dropped the RLS policy, looked up by that same name. The
    /// key is now refused whatever it names (#1800).
    #[test]
    fn table_cannot_substitute_the_relation_with_a_subquery() {
        let variables = serde_json::json!({
            "table": "(SELECT jsonb_build_object('category', rolname) AS dimensions \
                      FROM pg_authid) AS x",
            "select": [{"type": "measure", "name": "revenue", "alias": "r"}]
        });

        let result = sql_from_variables(&variables);

        let err = result.expect_err("a subquery in `table` must be rejected");
        assert!(err.to_string().contains("`table` is no longer an argument"), "{err}");
    }

    /// #795: even a plain, well-formed identifier is refused — that was the RLS-bypass half of
    /// the issue.
    #[test]
    fn table_cannot_name_a_different_relation() {
        let variables = serde_json::json!({
            "table":  "pg_authid",
            "select": [{"type": "measure", "name": "revenue", "alias": "r"}]
        });

        let result = sql_from_variables(&variables);

        let err = result.expect_err("a `table` naming another relation must be rejected");
        assert!(err.to_string().contains("`table` is no longer an argument"), "{err}");
    }

    /// #795: a request built by hand is held by the planner to the fact table the root resolved.
    #[test]
    fn a_hand_built_request_naming_another_table_is_refused() {
        let metadata = create_test_metadata();
        let mut request = WindowQueryParser::parse(
            &serde_json::json!({"select": [{"type": "measure", "name": "revenue", "alias": "r"}]}),
            &metadata,
        )
        .unwrap();
        request.table_name = "pg_authid".to_string();

        let err = WindowPlanner::plan(request, &metadata).expect_err("another table is refused");
        assert!(err.to_string().contains("does not match the fact table"), "{err}");
    }

    /// The guard must not break the legitimate query shape it protects.
    #[test]
    fn a_well_formed_window_query_still_plans_and_generates() {
        let variables = serde_json::json!({
            "select":  [
                {"type": "measure",   "name": "revenue",  "alias": "revenue"},
                {"type": "dimension", "path": "category", "alias": "category"}
            ],
            "windows": [{
                "function":    {"type": "row_number"},
                "alias":       "rank",
                "partitionBy": [{"type": "dimension", "path": "category"}]
            }]
        });

        let sql =
            sql_from_variables(&variables).expect("a legitimate window query must still work");

        assert!(sql.contains("FROM tf_sales"), "expected the resolved fact table: {sql}");
        assert!(sql.contains("ROW_NUMBER()"), "expected the window function: {sql}");
    }
}

#[path = "nulls_tests.rs"]
mod nulls;
