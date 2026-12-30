#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::collections::BTreeMap;

use super::*;

#[test]
fn test_is_fact_table() {
    assert!(FactTableDetector::is_fact_table("tf_sales"));
    assert!(FactTableDetector::is_fact_table("tf_events"));
    assert!(FactTableDetector::is_fact_table("tf_api_requests"));
    assert!(!FactTableDetector::is_fact_table("ta_sales_by_day"));
    assert!(!FactTableDetector::is_fact_table("td_products"));
    assert!(!FactTableDetector::is_fact_table("v_user"));
    assert!(!FactTableDetector::is_fact_table("tb_user"));
}

#[test]
fn test_validate_valid_fact_table() {
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                super::FactRowScope::Server,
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
            paths: vec![],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: BTreeMap::new(),
    };

    FactTableDetector::validate(&metadata)
        .unwrap_or_else(|e| panic!("expected Ok for valid fact table: {e}"));
}

#[test]
fn test_validate_missing_measures() {
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                super::FactRowScope::Server,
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

    let result = FactTableDetector::validate(&metadata);
    let err = result.expect_err("expected Err for missing measures");
    assert!(err.to_string().contains("at least one measure"), "unexpected error: {err}");
}

#[test]
fn test_validate_non_numeric_measure() {
    let metadata = FactTableMetadata {
        table_name:               "tf_sales".to_string(),
        type_name:                None,
        row_scope:                super::FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "category".to_string(),
            sql_type:   SqlType::Text, // Wrong type for measure!
            nullable:   false,
            additivity: crate::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "dimensions".to_string(),
            paths: vec![],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: BTreeMap::new(),
    };

    let result = FactTableDetector::validate(&metadata);
    let err = result.expect_err("expected Err for non-numeric measure");
    assert!(err.to_string().contains("must be numeric"), "unexpected error: {err}");
}

#[test]
fn test_from_columns() {
    let columns = vec![
        ("id", SqlType::BigInt, false),
        ("revenue", SqlType::Decimal, false),
        ("quantity", SqlType::Int, false),
        ("dimensions", SqlType::Jsonb, false),
        ("customer_id", SqlType::Uuid, false),
        ("occurred_at", SqlType::TimestampTz, false),
    ];

    let metadata = FactTableDetector::from_columns("tf_sales".to_string(), columns).unwrap();

    assert_eq!(metadata.measures.len(), 2);
    assert_eq!(metadata.measures[0].name, "revenue");
    assert_eq!(metadata.measures[1].name, "quantity");
    assert_eq!(metadata.dimensions.name, "dimensions");
    assert_eq!(metadata.denormalized_filters.len(), 2);
    assert_eq!(metadata.denormalized_filters[0].name, "customer_id");
    assert_eq!(metadata.denormalized_filters[1].name, "occurred_at");
}

#[test]
fn test_sql_type_from_str_postgres() {
    assert_eq!(SqlType::from_str_postgres("integer"), SqlType::Int);
    assert_eq!(SqlType::from_str_postgres("BIGINT"), SqlType::BigInt);
    assert_eq!(SqlType::from_str_postgres("decimal"), SqlType::Decimal);
    assert_eq!(SqlType::from_str_postgres("FLOAT"), SqlType::Float);
    assert_eq!(SqlType::from_str_postgres("jsonb"), SqlType::Jsonb);
    assert_eq!(SqlType::from_str_postgres("text"), SqlType::Text);
    assert_eq!(SqlType::from_str_postgres("uuid"), SqlType::Uuid);
    assert_eq!(SqlType::from_str_postgres("timestamptz"), SqlType::TimestampTz);
}

/// #1929: a `timestamp` and a `timestamptz` are two types, in every spelling.
#[test]
fn a_timestamp_and_a_timestamptz_are_two_types() {
    for naive in ["timestamp", "TIMESTAMP", "timestamp without time zone"] {
        for zoned in ["timestamptz", "timestamp with time zone", "TIMESTAMPTZ"] {
            assert_ne!(
                SqlType::from_str_postgres(naive),
                SqlType::from_str_postgres(zoned),
                "{naive} / {zoned}"
            );
        }
    }
}

/// #1929: an artifact naming the type that covered both does not load: it would load as
/// one of the two whichever the column was.
#[test]
fn an_artifact_naming_the_one_timestamp_type_does_not_load() {
    let loaded = serde_json::from_str::<SqlType>("\"Timestamp\"");
    assert!(loaded.is_err(), "{loaded:?}");
}

#[test]
fn test_sql_type_from_str_mysql() {
    assert_eq!(SqlType::from_str_mysql("INT"), SqlType::Int);
    assert_eq!(SqlType::from_str_mysql("bigint"), SqlType::BigInt);
    assert_eq!(SqlType::from_str_mysql("DECIMAL"), SqlType::Decimal);
    assert_eq!(SqlType::from_str_mysql("double"), SqlType::Float);
    assert_eq!(SqlType::from_str_mysql("json"), SqlType::Json);
    assert_eq!(SqlType::from_str_mysql("VARCHAR"), SqlType::Text);
}

#[test]
fn test_sql_type_from_str_sqlite() {
    assert_eq!(SqlType::from_str_sqlite("INTEGER"), SqlType::BigInt);
    assert_eq!(SqlType::from_str_sqlite("real"), SqlType::Float);
    assert_eq!(SqlType::from_str_sqlite("TEXT"), SqlType::Text);
}

#[test]
fn test_sql_type_from_str_sqlserver() {
    assert_eq!(SqlType::from_str_sqlserver("INT"), SqlType::Int);
    assert_eq!(SqlType::from_str_sqlserver("BIGINT"), SqlType::BigInt);
    assert_eq!(SqlType::from_str_sqlserver("decimal"), SqlType::Decimal);
    assert_eq!(SqlType::from_str_sqlserver("float"), SqlType::Float);
    assert_eq!(SqlType::from_str_sqlserver("NVARCHAR"), SqlType::Text);
    assert_eq!(SqlType::from_str_sqlserver("uniqueidentifier"), SqlType::Uuid);
}

#[test]
fn test_is_numeric_type() {
    assert!(FactTableDetector::is_numeric_type(&SqlType::Int));
    assert!(FactTableDetector::is_numeric_type(&SqlType::BigInt));
    assert!(FactTableDetector::is_numeric_type(&SqlType::Decimal));
    assert!(FactTableDetector::is_numeric_type(&SqlType::Float));
    assert!(!FactTableDetector::is_numeric_type(&SqlType::Text));
    assert!(!FactTableDetector::is_numeric_type(&SqlType::Jsonb));
    assert!(!FactTableDetector::is_numeric_type(&SqlType::Uuid));
}

// =============================================================================
// Calendar Dimension Tests
// =============================================================================

#[test]
fn test_detect_calendar_dimensions() {
    let columns = vec![
        ("revenue".to_string(), "decimal".to_string(), false),
        ("data".to_string(), "jsonb".to_string(), false),
        ("date_info".to_string(), "jsonb".to_string(), false),
        ("month_info".to_string(), "jsonb".to_string(), false),
        ("occurred_at".to_string(), "timestamptz".to_string(), false),
    ];

    let indexed = std::collections::HashSet::new();
    let calendar_dims = FactTableDetector::detect_calendar_dimensions(&columns, &indexed).unwrap();

    assert_eq!(calendar_dims.len(), 1);
    assert_eq!(calendar_dims[0].source_column, "occurred_at");
    assert_eq!(calendar_dims[0].granularities.len(), 2); // date_info, month_info

    // Verify date_info buckets
    let date_info = &calendar_dims[0].granularities[0];
    assert_eq!(date_info.column_name, "date_info");
    assert_eq!(date_info.buckets.len(), 5); // day, week, month, quarter, year

    assert_eq!(date_info.buckets[0].json_key, "date");
    assert_eq!(
        date_info.buckets[0].bucket_type,
        crate::compiler::aggregate_types::TemporalBucket::Day
    );
    assert_eq!(date_info.buckets[0].data_type, "date");

    // Verify month_info buckets
    let month_info = &calendar_dims[0].granularities[1];
    assert_eq!(month_info.column_name, "month_info");
    assert_eq!(month_info.buckets.len(), 3); // month, quarter, year
}

#[test]
fn test_infer_calendar_buckets_date_info() {
    let buckets = FactTableDetector::infer_calendar_buckets("date_info");
    assert_eq!(buckets.len(), 5);

    assert_eq!(buckets[0].json_key, "date");
    assert_eq!(buckets[0].bucket_type, crate::compiler::aggregate_types::TemporalBucket::Day);

    assert_eq!(buckets[1].json_key, "week");
    assert_eq!(buckets[1].bucket_type, crate::compiler::aggregate_types::TemporalBucket::Week);

    assert_eq!(buckets[2].json_key, "month");
    assert_eq!(buckets[2].bucket_type, crate::compiler::aggregate_types::TemporalBucket::Month);

    assert_eq!(buckets[3].json_key, "quarter");
    assert_eq!(
        buckets[3].bucket_type,
        crate::compiler::aggregate_types::TemporalBucket::Quarter
    );

    assert_eq!(buckets[4].json_key, "year");
    assert_eq!(buckets[4].bucket_type, crate::compiler::aggregate_types::TemporalBucket::Year);
}

#[test]
fn test_infer_calendar_buckets_month_info() {
    let buckets = FactTableDetector::infer_calendar_buckets("month_info");
    assert_eq!(buckets.len(), 3);

    assert_eq!(buckets[0].json_key, "month");
    assert_eq!(buckets[1].json_key, "quarter");
    assert_eq!(buckets[2].json_key, "year");
}

#[test]
fn test_infer_calendar_buckets_year_info() {
    let buckets = FactTableDetector::infer_calendar_buckets("year_info");
    assert_eq!(buckets.len(), 1);

    assert_eq!(buckets[0].json_key, "year");
    assert_eq!(buckets[0].bucket_type, crate::compiler::aggregate_types::TemporalBucket::Year);
}

/// A `semester_info` column's `semester` key is a semester bucket, not a second quarter.
#[test]
fn a_semester_info_column_serves_the_semester_bucket() {
    use crate::compiler::aggregate_types::TemporalBucket;

    let buckets: Vec<(String, TemporalBucket)> =
        FactTableDetector::infer_calendar_buckets("semester_info")
            .into_iter()
            .map(|b| (b.json_key, b.bucket_type))
            .collect();
    assert_eq!(
        buckets,
        [
            ("semester".to_string(), TemporalBucket::Semester),
            ("year".to_string(), TemporalBucket::Year),
        ]
    );
}

#[test]
fn test_infer_calendar_buckets_unknown() {
    let buckets = FactTableDetector::infer_calendar_buckets("unknown_info");
    assert_eq!(buckets.len(), 0);
}

#[test]
fn test_no_calendar_columns() {
    let columns = vec![
        ("revenue".to_string(), "decimal".to_string(), false),
        ("occurred_at".to_string(), "timestamptz".to_string(), false),
    ];

    let indexed = std::collections::HashSet::new();
    let calendar_dims = FactTableDetector::detect_calendar_dimensions(&columns, &indexed).unwrap();

    assert_eq!(calendar_dims.len(), 0); // No calendar columns detected
}

#[test]
fn test_calendar_detection_json_type() {
    // Test MySQL/SQLite JSON type (not just PostgreSQL JSONB)
    let columns = vec![
        ("revenue".to_string(), "decimal".to_string(), false),
        ("date_info".to_string(), "json".to_string(), false), // MySQL/SQLite
        ("occurred_at".to_string(), "timestamp".to_string(), false),
    ];

    let indexed = std::collections::HashSet::new();
    let calendar_dims = FactTableDetector::detect_calendar_dimensions(&columns, &indexed).unwrap();

    assert_eq!(calendar_dims.len(), 1);
    assert_eq!(calendar_dims[0].granularities.len(), 1); // date_info
    assert_eq!(calendar_dims[0].granularities[0].column_name, "date_info");
}

#[test]
fn test_single_date_info_column() {
    // Test that a single date_info column is detected and used
    let columns = vec![
        ("revenue".to_string(), "decimal".to_string(), false),
        ("data".to_string(), "jsonb".to_string(), false),
        ("date_info".to_string(), "jsonb".to_string(), false), // Only this calendar column
        ("occurred_at".to_string(), "timestamptz".to_string(), false),
    ];

    let indexed = std::collections::HashSet::new();
    let calendar_dims = FactTableDetector::detect_calendar_dimensions(&columns, &indexed).unwrap();

    assert_eq!(calendar_dims.len(), 1);
    assert_eq!(calendar_dims[0].source_column, "occurred_at");
    assert_eq!(calendar_dims[0].granularities.len(), 1); // Only date_info

    // Verify date_info provides all 5 buckets
    let date_info = &calendar_dims[0].granularities[0];
    assert_eq!(date_info.column_name, "date_info");
    assert_eq!(date_info.buckets.len(), 5); // day, week, month, quarter, year

    // Can query any of these buckets from the single date_info column
    assert_eq!(date_info.buckets[0].json_key, "date"); // day bucket
    assert_eq!(date_info.buckets[1].json_key, "week"); // week bucket
    assert_eq!(date_info.buckets[2].json_key, "month"); // month bucket
    assert_eq!(date_info.buckets[3].json_key, "quarter"); // quarter bucket
    assert_eq!(date_info.buckets[4].json_key, "year"); // year bucket
}

// =============================================================================
// Test Helpers
// =============================================================================

/// Helper to find a path by name, returning a proper error instead of panicking
fn find_path_by_name<'a>(paths: &'a [DimensionPath], name: &str) -> Option<&'a DimensionPath> {
    paths.iter().find(|p| p.name == name)
}

// =============================================================================
// Dimension Path Extraction Tests
// =============================================================================

#[test]
fn test_extract_dimension_paths_simple() {
    let sample = serde_json::json!({
        "category": "electronics",
        "region": "north",
        "priority": 1
    });

    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "dimensions", DatabaseType::PostgreSQL);

    assert_eq!(paths.len(), 3);

    // Check category path
    let category = find_path_by_name(&paths, "category").expect("category path");
    assert_eq!(category.json_path, "dimensions->>'category'");
    assert_eq!(category.data_type, "string");

    // Check region path
    let region = find_path_by_name(&paths, "region").expect("region path");
    assert_eq!(region.json_path, "dimensions->>'region'");
    assert_eq!(region.data_type, "string");

    // Check priority path (integer)
    let priority = find_path_by_name(&paths, "priority").expect("priority path");
    assert_eq!(priority.json_path, "dimensions->>'priority'");
    assert_eq!(priority.data_type, "integer");
}

#[test]
fn test_extract_dimension_paths_nested() {
    let sample = serde_json::json!({
        "customer": {
            "region": "north",
            "tier": "gold"
        },
        "product": "laptop"
    });

    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "data", DatabaseType::PostgreSQL);

    // Should have: customer (object), customer_region, customer_tier, product
    assert!(paths.iter().any(|p| p.name == "customer"));
    assert!(paths.iter().any(|p| p.name == "customer_region"));
    assert!(paths.iter().any(|p| p.name == "customer_tier"));
    assert!(paths.iter().any(|p| p.name == "product"));

    // Check nested path syntax
    let customer_region =
        find_path_by_name(&paths, "customer_region").expect("customer_region path");
    assert_eq!(customer_region.json_path, "data->'customer'->>'region'");
}

#[test]
fn test_extract_dimension_paths_various_types() {
    let sample = serde_json::json!({
        "name": "test",
        "count": 42,
        "price": 19.99,
        "active": true,
        "tags": ["a", "b"],
        "metadata": {}
    });

    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "dimensions", DatabaseType::PostgreSQL);

    // Check type inference
    let name = paths.iter().find(|p| p.name == "name").unwrap();
    assert_eq!(name.data_type, "string");

    let count = paths.iter().find(|p| p.name == "count").unwrap();
    assert_eq!(count.data_type, "integer");

    let price = paths.iter().find(|p| p.name == "price").unwrap();
    assert_eq!(price.data_type, "float");

    let active = paths.iter().find(|p| p.name == "active").unwrap();
    assert_eq!(active.data_type, "boolean");

    let tags = paths.iter().find(|p| p.name == "tags").unwrap();
    assert_eq!(tags.data_type, "array");

    let metadata = paths.iter().find(|p| p.name == "metadata").unwrap();
    assert_eq!(metadata.data_type, "object");
}

#[test]
fn test_generate_json_path_postgres() {
    // Top-level
    assert_eq!(
        FactTableDetector::generate_json_path(
            "dimensions",
            &["category"],
            DatabaseType::PostgreSQL
        ),
        "dimensions->>'category'"
    );

    // Nested
    assert_eq!(
        FactTableDetector::generate_json_path(
            "data",
            &["customer", "region"],
            DatabaseType::PostgreSQL
        ),
        "data->'customer'->>'region'"
    );

    // Deeply nested
    assert_eq!(
        FactTableDetector::generate_json_path("data", &["a", "b", "c"], DatabaseType::PostgreSQL),
        "data->'a'->'b'->>'c'"
    );
}

#[test]
fn test_infer_json_type() {
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!(null)), "string");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!(true)), "boolean");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!(42)), "integer");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!(1.5)), "float");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!("hello")), "string");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!([1, 2, 3])), "array");
    assert_eq!(FactTableDetector::infer_json_type(&serde_json::json!({"a": 1})), "object");
}

#[test]
fn test_extract_paths_depth_limit() {
    // Create deeply nested structure
    let sample = serde_json::json!({
        "level1": {
            "level2": {
                "level3": {
                    "level4": {
                        "level5": "too deep"
                    }
                }
            }
        }
    });

    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "data", DatabaseType::PostgreSQL);

    // Should stop at depth 3 (level1, level2, level3, level4 but not level5)
    assert!(paths.iter().any(|p| p.name == "level1"));
    assert!(paths.iter().any(|p| p.name == "level1_level2"));
    assert!(paths.iter().any(|p| p.name == "level1_level2_level3"));
    assert!(paths.iter().any(|p| p.name == "level1_level2_level3_level4"));
    // level5 should NOT be extracted due to depth limit
    assert!(!paths.iter().any(|p| p.name.contains("level5")));
}

#[test]
fn test_extract_paths_empty_object() {
    let sample = serde_json::json!({});
    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "dimensions", DatabaseType::PostgreSQL);
    assert!(paths.is_empty(), "{paths:?}");
}

#[test]
fn test_extract_paths_non_object() {
    // Array at root level
    let sample = serde_json::json!([1, 2, 3]);
    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "dimensions", DatabaseType::PostgreSQL);
    assert!(paths.is_empty(), "{paths:?}");

    // Scalar at root level
    let sample = serde_json::json!("just a string");
    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "dimensions", DatabaseType::PostgreSQL);
    assert!(paths.is_empty(), "{paths:?}");
}

// ==================== Explicit Fact Table Declaration Tests ====================

#[test]
fn test_aggregation_strategy_serialization() {
    // Test incremental
    let incremental_json = serde_json::json!("incremental");
    let strategy: AggregationStrategy = serde_json::from_value(incremental_json).unwrap();
    assert_eq!(strategy, AggregationStrategy::Incremental);

    // Test accumulating_snapshot
    let accum_json = serde_json::json!("accumulating_snapshot");
    let strategy: AggregationStrategy = serde_json::from_value(accum_json).unwrap();
    assert_eq!(strategy, AggregationStrategy::AccumulatingSnapshot);

    // Test periodic_snapshot
    let periodic_json = serde_json::json!("periodic_snapshot");
    let strategy: AggregationStrategy = serde_json::from_value(periodic_json).unwrap();
    assert_eq!(strategy, AggregationStrategy::PeriodicSnapshot);
}

#[test]
fn test_aggregation_strategy_default() {
    let strategy = AggregationStrategy::default();
    assert_eq!(strategy, AggregationStrategy::Incremental);
}

#[test]
fn test_aggregation_strategy_equality() {
    assert_eq!(AggregationStrategy::Incremental, AggregationStrategy::Incremental);
    assert_ne!(AggregationStrategy::Incremental, AggregationStrategy::AccumulatingSnapshot);
}

#[test]
fn test_fact_table_declaration_basic() {
    let decl = FactTableDeclaration {
        name:        "tf_sales".to_string(),
        measures:    vec!["amount".to_string(), "quantity".to_string()],
        dimensions:  vec!["product_id".to_string(), "region_id".to_string()],
        primary_key: "id".to_string(),
        metadata:    None,
    };

    assert_eq!(decl.name, "tf_sales");
    assert_eq!(decl.measures.len(), 2);
    assert_eq!(decl.dimensions.len(), 2);
    assert_eq!(decl.primary_key, "id");
    assert!(decl.metadata.is_none());
}

#[test]
fn test_fact_table_declaration_with_metadata() {
    let metadata = FactTableDeclarationMetadata {
        aggregation_strategy: AggregationStrategy::Incremental,
        grain: vec!["date".to_string(), "product".to_string()],
        snapshot_date_column: None,
        is_slowly_changing_dimension: false,
    };

    let decl = FactTableDeclaration {
        name:        "tf_events".to_string(),
        measures:    vec!["count".to_string()],
        dimensions:  vec!["user_id".to_string(), "event_type".to_string()],
        primary_key: "id".to_string(),
        metadata:    Some(metadata),
    };

    assert!(decl.metadata.is_some());
    let meta = decl.metadata.unwrap();
    assert_eq!(meta.aggregation_strategy, AggregationStrategy::Incremental);
    assert_eq!(meta.grain.len(), 2);
}

#[test]
fn test_fact_table_declaration_periodic_snapshot() {
    let metadata = FactTableDeclarationMetadata {
        aggregation_strategy: AggregationStrategy::PeriodicSnapshot,
        grain: vec!["date".to_string()],
        snapshot_date_column: Some("snapshot_date".to_string()),
        is_slowly_changing_dimension: false,
    };

    let decl = FactTableDeclaration {
        name:        "tf_inventory".to_string(),
        measures:    vec!["quantity_on_hand".to_string()],
        dimensions:  vec!["warehouse_id".to_string()],
        primary_key: "id".to_string(),
        metadata:    Some(metadata),
    };

    assert_eq!(decl.name, "tf_inventory");
    let meta = decl.metadata.unwrap();
    assert_eq!(meta.aggregation_strategy, AggregationStrategy::PeriodicSnapshot);
    assert_eq!(meta.snapshot_date_column, Some("snapshot_date".to_string()));
}

#[test]
fn test_fact_table_declaration_json_serialization() {
    let json_str = r#"{
        "name": "tf_sales",
        "measures": ["amount", "quantity"],
        "dimensions": ["product_id"],
        "primary_key": "id",
        "metadata": {
            "aggregation_strategy": "incremental",
            "grain": ["date", "product"],
            "is_slowly_changing_dimension": false
        }
    }"#;

    let decl: FactTableDeclaration = serde_json::from_str(json_str).unwrap();

    assert_eq!(decl.name, "tf_sales");
    assert_eq!(decl.measures.len(), 2);
    assert!(decl.metadata.is_some());

    let meta = decl.metadata.unwrap();
    assert_eq!(meta.aggregation_strategy, AggregationStrategy::Incremental);
}

#[test]
fn test_fact_table_declaration_json_roundtrip() {
    let original = FactTableDeclaration {
        name:        "tf_orders".to_string(),
        measures:    vec!["amount".to_string()],
        dimensions:  vec!["customer_id".to_string()],
        primary_key: "id".to_string(),
        metadata:    Some(FactTableDeclarationMetadata {
            aggregation_strategy: AggregationStrategy::AccumulatingSnapshot,
            grain: vec!["order_id".to_string()],
            snapshot_date_column: None,
            is_slowly_changing_dimension: false,
        }),
    };

    // Serialize
    let json = serde_json::to_string(&original).unwrap();

    // Deserialize
    let deserialized: FactTableDeclaration = serde_json::from_str(&json).unwrap();

    // Verify roundtrip
    assert_eq!(original, deserialized);
}

#[test]
fn test_fact_table_declaration_metadata_default_strategy() {
    let json_str = r#"{
        "name": "tf_events",
        "measures": ["count"],
        "dimensions": ["event_type"],
        "primary_key": "id",
        "metadata": {
            "grain": ["date"]
        }
    }"#;

    let decl: FactTableDeclaration = serde_json::from_str(json_str).unwrap();
    let meta = decl.metadata.unwrap();

    // Should default to Incremental
    assert_eq!(meta.aggregation_strategy, AggregationStrategy::default());
}

#[test]
fn test_multiple_fact_table_declarations() {
    let declarations = [
        FactTableDeclaration {
            name:        "tf_sales".to_string(),
            measures:    vec!["amount".to_string()],
            dimensions:  vec!["product_id".to_string()],
            primary_key: "id".to_string(),
            metadata:    None,
        },
        FactTableDeclaration {
            name:        "tf_events".to_string(),
            measures:    vec!["count".to_string()],
            dimensions:  vec!["user_id".to_string()],
            primary_key: "id".to_string(),
            metadata:    None,
        },
    ];

    assert_eq!(declarations.len(), 2);
    assert_eq!(declarations[0].name, "tf_sales");
    assert_eq!(declarations[1].name, "tf_events");
}

#[test]
fn test_fact_table_declaration_large_grain() {
    let metadata = FactTableDeclarationMetadata {
        aggregation_strategy: AggregationStrategy::Incremental,
        grain: vec![
            "date".to_string(),
            "product".to_string(),
            "region".to_string(),
            "customer".to_string(),
        ],
        snapshot_date_column: None,
        is_slowly_changing_dimension: false,
    };

    let decl = FactTableDeclaration {
        name:        "tf_sales_detailed".to_string(),
        measures:    vec!["amount".to_string(), "quantity".to_string()],
        dimensions:  vec![
            "date_id".to_string(),
            "product_id".to_string(),
            "region_id".to_string(),
            "customer_id".to_string(),
        ],
        primary_key: "id".to_string(),
        metadata:    Some(metadata),
    };

    let meta = decl.metadata.unwrap();
    assert_eq!(meta.grain.len(), 4);
    assert_eq!(decl.dimensions.len(), 4);
}

// ==================== Measure Column Tests ====================

#[test]
fn a_measure_reads_its_declared_column() {
    let json_str = r#"{
        "table_name": "mv_daily_sales",
        "measures": [{"name": "volume", "sql_type": "BigInt", "nullable": false,
                      "column": "volume_total"}],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": []
    }"#;

    let ft: FactTableMetadata = serde_json::from_str(json_str).unwrap();
    let volume = ft.measure("volume").unwrap();
    assert_eq!(volume.column.as_deref(), Some("volume_total"));
    assert_eq!(volume.sql(), r#""volume_total""#);
}

#[test]
fn a_measure_without_a_column_reads_its_name() {
    let json_str = r#"{
        "table_name": "tf_sales",
        "measures": [{"name": "revenue", "sql_type": "Decimal", "nullable": false}],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": []
    }"#;

    let ft: FactTableMetadata = serde_json::from_str(json_str).unwrap();
    assert_eq!(ft.measure("revenue").unwrap().sql(), "revenue");
    let json = serde_json::to_value(&ft).unwrap();
    assert!(json["measures"][0].get("column").is_none(), "{json}");
}

#[test]
fn a_measure_column_roundtrips() {
    let ft = FactTableMetadata {
        table_name:               "mv_daily_sales".to_string(),
        type_name:                None,
        row_scope:                super::FactRowScope::Server,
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
            paths: vec![],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: BTreeMap::new(),
    };

    let json = serde_json::to_string(&ft).unwrap();
    let deserialized: FactTableMetadata = serde_json::from_str(&json).unwrap();
    assert_eq!(ft, deserialized);
}

/// A measure's `column` is interpolated into SQL: one identifier, or the table is refused.
#[test]
fn a_column_that_is_not_one_identifier_is_a_violation() {
    let table = |column: &str| {
        serde_json::from_value::<FactTableMetadata>(serde_json::json!({
            "table_name": "tf_sales",
            "measures": [{"name": "volume", "sql_type": "BigInt", "nullable": false,
                          "column": column}],
            "dimensions": {"name": "data", "paths": []},
            "denormalized_filters": []
        }))
        .unwrap()
    };
    for hostile in [
        r#"volume") FROM tf_sales; --"#,
        "volume total",
        "public.volume",
        "1volume",
        "",
        &"v".repeat(64),
    ] {
        let violations = table(hostile).column_violations();
        assert_eq!(violations.len(), 1, "{hostile:?}: {violations:?}");
        assert!(violations[0].contains("`volume`"), "{violations:?}");
    }
    for fine in ["volume_total", "_v", "VolumeTotal", &"v".repeat(63)] {
        assert!(table(fine).column_violations().is_empty(), "{fine:?}");
    }
}

// ==================== Native Dimension Mapping Tests ====================

#[test]
fn test_fact_table_with_native_dimension_mapping() {
    let json_str = r#"{
        "table_name": "mv_daily_sales",
        "measures": [],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": [],
        "calendar_dimensions": [],
        "native_dimension_mapping": {
            "dimensions.category.id": "category_id",
            "dimensions.region.code": "region_code"
        }
    }"#;

    let ft: FactTableMetadata = serde_json::from_str(json_str).unwrap();
    assert_eq!(
        ft.native_dimension_mapping.get("dimensions.category.id"),
        Some(&"category_id".to_string())
    );
    assert_eq!(
        ft.native_dimension_mapping.get("dimensions.region.code"),
        Some(&"region_code".to_string())
    );
    assert_eq!(ft.native_dimension_mapping.len(), 2);
}

#[test]
fn test_native_dimension_mapping_backward_compat_absent() {
    let json_str = r#"{
        "table_name": "tf_sales",
        "measures": [{"name": "revenue", "sql_type": "Decimal", "nullable": false}],
        "dimensions": {"name": "data", "paths": []},
        "denormalized_filters": [],
        "calendar_dimensions": []
    }"#;

    let ft: FactTableMetadata = serde_json::from_str(json_str).unwrap();
    assert!(ft.native_dimension_mapping.is_empty());
}

#[test]
fn test_native_dimension_mapping_roundtrip() {
    let ft = FactTableMetadata {
        table_name:               "mv_daily_sales".to_string(),
        type_name:                None,
        row_scope:                super::FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: BTreeMap::from([(
            "dimensions.category.id".to_string(),
            "category_id".to_string(),
        )]),
    };

    let json = serde_json::to_string(&ft).unwrap();
    let deserialized: FactTableMetadata = serde_json::from_str(&json).unwrap();
    assert_eq!(ft, deserialized);
}

/// #825 — with several JSONB columns, the dimensions column must be chosen by
/// role, not ordinal position. The documented calendar pattern appends
/// `*_info` JSONB columns AFTER the real dimensions column, and the old
/// last-JSONB-wins loop deterministically picked the wrong one.
#[test]
fn test_from_columns_dimensions_by_role_not_position() {
    let metadata = FactTableDetector::from_columns(
        "tf_sales".to_string(),
        vec![
            ("id", SqlType::Int, false),
            ("revenue", SqlType::Decimal, false),
            ("data", SqlType::Jsonb, true),
            ("date_info", SqlType::Jsonb, false),
            ("month_info", SqlType::Jsonb, false),
            ("year_info", SqlType::Jsonb, false),
        ],
    )
    .expect("calendar layout must introspect");

    assert_eq!(
        metadata.dimensions.name, "data",
        "the dimensions column is `data`, not the last JSONB column in DDL order"
    );
}

/// #825 — a conventional name (`data`/`dimensions`) wins when several
/// non-calendar JSONB candidates exist.
#[test]
fn test_from_columns_prefers_conventional_dimension_name() {
    let metadata = FactTableDetector::from_columns(
        "tf_events".to_string(),
        vec![
            ("id", SqlType::Int, false),
            ("count", SqlType::Int, false),
            ("dimensions", SqlType::Jsonb, true),
            ("payload", SqlType::Jsonb, true),
        ],
    )
    .expect("conventional name resolves the ambiguity");

    assert_eq!(metadata.dimensions.name, "dimensions");
}

/// #825 — several non-calendar JSONB candidates and no conventional name is a
/// reported ambiguity, never a silent order-dependent pick.
#[test]
fn test_from_columns_ambiguous_dimensions_is_an_error() {
    let err = FactTableDetector::from_columns(
        "tf_events".to_string(),
        vec![
            ("id", SqlType::Int, false),
            ("count", SqlType::Int, false),
            ("payload", SqlType::Jsonb, true),
            ("attributes", SqlType::Jsonb, true),
        ],
    )
    .expect_err("ambiguous dimension candidates must be reported");

    let msg = err.to_string();
    assert!(
        msg.contains("payload") && msg.contains("attributes"),
        "the error must name the ambiguous candidates: {msg}"
    );
}

fn path(json_path: &str) -> DimensionPath {
    DimensionPath {
        name:      "p".to_string(),
        json_path: json_path.to_string(),
        data_type: "string".to_string(),
    }
}

/// #1517: a declared path is read where it says, so its `json_path` is parsed.
#[test]
fn a_dimension_path_parses_to_its_json_keys() {
    let cases: [(&str, &[&str]); 4] = [
        ("data->>'segment'", &["segment"]),
        ("data->'machine'->'model'->>'category'", &["machine", "model", "category"]),
        (" data -> 'a' ->> 'b' ", &["a", "b"]),
        ("data->>'it''s'", &["it's"]),
    ];
    for (json_path, keys) in cases {
        assert_eq!(path(json_path).segments("data").unwrap(), keys, "{json_path}");
    }
}

#[test]
fn a_dimension_path_of_another_shape_is_refused() {
    for json_path in [
        "data->'a'",         // no final ->>
        "other->>'a'",       // another column
        "data2->>'a'",       // a column that only starts with the name
        "(data->>'a')::int", // an expression
        "data->>'a' || 'x'", // trailing text
        "data->>a",          // unquoted key
        "data->>''",         // empty key
        "data->>'a'->>'b'",  // ->> before the end
        "data->>'unterminated",
    ] {
        let err = path(json_path).segments("data").expect_err(json_path).to_string();
        assert!(err.contains("json_path") && err.contains(json_path), "{json_path}: {err}");
    }
}

/// #1517: what `introspect facts` detects, load must accept, at the keys it was found under.
/// A key holding a quote or a dot used to come out unreadable (an unescaped `'`) or split
/// into keys that do not exist (`a.b` read as `a` then `b`).
#[test]
fn detected_dimension_paths_parse_back_to_the_keys_found() {
    let sample = serde_json::json!({"it's": {"a.b": "x"}, "plain": "y"});
    let paths =
        FactTableDetector::extract_dimension_paths(&sample, "data", DatabaseType::PostgreSQL);
    let mut found: Vec<Vec<String>> = paths.iter().map(|p| p.segments("data").unwrap()).collect();
    found.sort();
    assert_eq!(
        found,
        vec![
            vec!["it's".to_string()],
            vec!["it's".to_string(), "a.b".to_string()],
            vec!["plain".to_string()]
        ]
    );
}
