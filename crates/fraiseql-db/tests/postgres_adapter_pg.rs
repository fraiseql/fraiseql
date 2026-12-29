//! PostgreSQL adapter integration tests.
//!
//! These run against a live PostgreSQL with the seeded fixtures. They live in `tests/`, where
//! `cargo test --lib` cannot reach them, so a database-free run never trips over them
//! whatever features it enables.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` (and
//! `STANDBY_DATABASE_URL` / `FAILOVER_STANDBY_DATABASE_URL` for the replica tests).

#![cfg(all(feature = "postgres", feature = "test-postgres"))]
#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::items_after_statements)] // Reason: test helpers declared near their use
#![allow(clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use fraiseql_db::{
    WhereClause, WhereOperator, Writer as _,
    postgres::*,
    traits::{DatabaseAdapter, ProjectionRequest},
    types::{DatabaseType, DescribedType, ReadRouting},
};
use fraiseql_error::FraiseQLError;
use serde_json::json;

// Test DB URL from the `fraiseql_test_support` env-URL harness (`DATABASE_URL`), so this
// suite runs against a Dagger-bound service (local == CI) instead of a hardcoded host.
fn test_db_url() -> String {
    fraiseql_test_support::database_url()
}

// Helper to create test adapter
async fn create_test_adapter() -> PostgresAdapter {
    PostgresAdapter::new(&test_db_url())
        .await
        .expect("Failed to create test adapter - is PostgreSQL running? Use: docker compose -f docker-compose.test.yml up -d postgres-test")
}

// ========================================================================
// Connection & Adapter Tests
// ========================================================================

#[tokio::test]
async fn test_adapter_creation() {
    let adapter = create_test_adapter().await;
    let metrics = adapter.pool_metrics();
    assert!(metrics.total_connections > 0);
    assert_eq!(adapter.database_type(), DatabaseType::PostgreSQL);
}

#[tokio::test]
async fn test_adapter_with_custom_pool_size() {
    let adapter = PostgresAdapter::with_pool_size(&test_db_url(), 5)
        .await
        .expect("Failed to create adapter");

    // Pool starts with 1 connection and grows on demand up to max_size
    let metrics = adapter.pool_metrics();
    assert!(metrics.total_connections >= 1, "Pool should have at least 1 connection");
    assert!(metrics.total_connections <= 5, "Pool should not exceed max_size of 5");
}

#[tokio::test]
async fn test_health_check() {
    let adapter = create_test_adapter().await;
    adapter.health_check().await.expect("Health check failed");
}

#[tokio::test]
async fn test_pool_metrics() {
    let adapter = create_test_adapter().await;
    let metrics = adapter.pool_metrics();

    assert!(metrics.total_connections > 0);
    assert!(metrics.idle_connections <= metrics.total_connections);
    assert_eq!(metrics.active_connections, metrics.total_connections - metrics.idle_connections);
}

// ========================================================================
// Simple Query Tests (No WHERE Clause)
// ========================================================================

#[tokio::test]
async fn test_query_all_users() {
    let adapter = create_test_adapter().await;

    let results = adapter
        .execute_where_query("v_user", None, None, None, None)
        .await
        .expect("Failed to query users");

    assert_eq!(results.len(), 5, "Should have 5 test users");

    // Verify JSONB structure
    let first_user = results[0].as_value();
    assert!(first_user.get("id").is_some());
    assert!(first_user.get("email").is_some());
    assert!(first_user.get("name").is_some());
}

#[tokio::test]
async fn test_query_all_posts() {
    let adapter = create_test_adapter().await;

    let results = adapter
        .execute_where_query("v_post", None, None, None, None)
        .await
        .expect("Failed to query posts");

    assert_eq!(results.len(), 4, "Should have 4 test posts");

    // Verify nested author object
    let first_post = results[0].as_value();
    assert!(first_post.get("author").is_some());
    assert!(first_post["author"].get("name").is_some());
}

// ========================================================================
// WHERE Clause Tests - Comparison Operators
// ========================================================================

#[tokio::test]
async fn test_where_eq() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["email".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("alice@example.com"),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), 1);
    assert_eq!(results[0].as_value()["email"], "alice@example.com");
}

#[tokio::test]
async fn test_where_neq() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["role".to_string()],
        operator: WhereOperator::Neq,
        value:    json!("user"),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    // Should return admin and moderator (not regular users)
    assert!(results.len() >= 2);
    for result in &results {
        assert_ne!(result.as_value()["role"], "user");
    }
}

#[tokio::test]
async fn test_where_gt() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["age".to_string()],
        operator: WhereOperator::Gt,
        value:    json!(30),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert!(!results.is_empty(), "Should return at least one result");
    assert_eq!(results.len(), 1, "Should return exactly 1 user (Charlie with age 35)");

    for result in &results {
        let age = result.as_value()["age"].as_i64().unwrap();
        assert!(age > 30, "Age should be > 30, but got {}", age);
    }
}

#[tokio::test]
async fn test_where_gte() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["age".to_string()],
        operator: WhereOperator::Gte,
        value:    json!(30),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    for result in &results {
        let age = result.as_value()["age"].as_i64().unwrap();
        assert!(age >= 30);
    }
}

// ========================================================================
// WHERE Clause Tests - String Operators
// ========================================================================

#[tokio::test]
async fn test_where_icontains() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["email".to_string()],
        operator: WhereOperator::Icontains,
        value:    json!("example.com"),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert!(results.len() >= 3);
    for result in &results {
        let email = result.as_value()["email"].as_str().unwrap();
        assert!(email.to_lowercase().contains("example.com"));
    }
}

#[tokio::test]
async fn test_where_startswith() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["name".to_string()],
        operator: WhereOperator::Startswith,
        value:    json!("Alice"),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), 1);
    assert!(results[0].as_value()["name"].as_str().unwrap().starts_with("Alice"));
}

// ========================================================================
// WHERE Clause Tests - Logical Operators
// ========================================================================

#[tokio::test]
async fn test_where_and() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["active".to_string()],
            operator: WhereOperator::Eq,
            value:    json!(true),
        },
        WhereClause::Field {
            path:     vec!["age".to_string()],
            operator: WhereOperator::Gte,
            value:    json!(25),
        },
    ]);

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    for result in &results {
        assert_eq!(result.as_value()["active"], true);
        let age = result.as_value()["age"].as_i64().unwrap();
        assert!(age >= 25);
    }
}

#[tokio::test]
async fn test_where_or() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Or(vec![
        WhereClause::Field {
            path:     vec!["role".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("admin"),
        },
        WhereClause::Field {
            path:     vec!["role".to_string()],
            operator: WhereOperator::Eq,
            value:    json!("moderator"),
        },
    ]);

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert!(results.len() >= 2);
    for result in &results {
        let role = result.as_value()["role"].as_str().unwrap();
        assert!(role == "admin" || role == "moderator");
    }
}

#[tokio::test]
async fn test_where_not() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Not(Box::new(WhereClause::Field {
        path:     vec!["active".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    }));

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    for result in &results {
        assert_ne!(result.as_value()["active"], json!(true));
    }
}

// ========================================================================
// WHERE Clause Tests - Array Operators
// ========================================================================

#[tokio::test]
async fn test_where_in() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["role".to_string()],
        operator: WhereOperator::In,
        value:    json!(["admin", "moderator"]),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert!(results.len() >= 2);
    for result in &results {
        let role = result.as_value()["role"].as_str().unwrap();
        assert!(role == "admin" || role == "moderator");
    }
}

// ========================================================================
// Pagination Tests
// ========================================================================

#[tokio::test]
async fn test_limit() {
    let adapter = create_test_adapter().await;

    let results = adapter
        .execute_where_query("v_user", None, Some(2), None, None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), 2);
}

#[tokio::test]
async fn test_offset() {
    let adapter = create_test_adapter().await;

    let results_all = adapter
        .execute_where_query("v_user", None, None, None, None)
        .await
        .expect("Failed to execute query");

    let results_offset = adapter
        .execute_where_query("v_user", None, None, Some(2), None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results_offset.len(), results_all.len() - 2);
}

#[tokio::test]
async fn test_limit_and_offset() {
    let adapter = create_test_adapter().await;

    let results = adapter
        .execute_where_query("v_user", None, Some(2), Some(1), None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), 2);
}

// ========================================================================
// Nested Object Tests
// ========================================================================

#[tokio::test]
async fn test_nested_object_query() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["metadata".to_string(), "city".to_string()],
        operator: WhereOperator::Eq,
        value:    json!("Paris"),
    };

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    assert!(!results.is_empty());
    for result in &results {
        assert_eq!(result.as_value()["metadata"]["city"], "Paris");
    }
}

// ========================================================================
// Complex Query Tests
// ========================================================================

#[tokio::test]
async fn test_complex_nested_where() {
    let adapter = create_test_adapter().await;

    // (active = true) AND ((role = 'admin') OR (age >= 30))
    let where_clause = WhereClause::And(vec![
        WhereClause::Field {
            path:     vec!["active".to_string()],
            operator: WhereOperator::Eq,
            value:    json!(true),
        },
        WhereClause::Or(vec![
            WhereClause::Field {
                path:     vec!["role".to_string()],
                operator: WhereOperator::Eq,
                value:    json!("admin"),
            },
            WhereClause::Field {
                path:     vec!["age".to_string()],
                operator: WhereOperator::Gte,
                value:    json!(30),
            },
        ]),
    ]);

    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), None, None, None)
        .await
        .expect("Failed to execute query");

    for result in &results {
        assert_eq!(result.as_value()["active"], true);
        let role = result.as_value()["role"].as_str().unwrap();
        let age = result.as_value()["age"].as_i64().unwrap();
        assert!(role == "admin" || age >= 30);
    }
}

// ========================================================================
// Error Handling Tests
// ========================================================================

#[tokio::test]
async fn test_invalid_view_name() {
    let adapter = create_test_adapter().await;

    let result = adapter.execute_where_query("v_nonexistent", None, None, None, None).await;

    assert!(
        matches!(result, Err(FraiseQLError::Database { .. })),
        "expected Database error for nonexistent view, got: {result:?}"
    );
}

#[tokio::test]
async fn test_invalid_connection_string() {
    let result =
        PostgresAdapter::new("postgresql://invalid:invalid@localhost:9999/nonexistent").await;

    assert!(
        matches!(result, Err(FraiseQLError::ConnectionPool { .. })),
        "expected ConnectionPool error for invalid connection string, got: {result:?}"
    );
}

// ========================================================================
// Parameterized Query Tests (LIMIT/OFFSET with parameters)
// ========================================================================

#[tokio::test]
async fn test_parameterized_limit_only() {
    let adapter = create_test_adapter().await;

    // Test that LIMIT is parameterized (not interpolated)
    let results = adapter
        .execute_where_query("v_user", None, Some(3), None, None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), 3, "Should return exactly 3 results with parameterized LIMIT");
}

#[tokio::test]
async fn test_parameterized_offset_only() {
    let adapter = create_test_adapter().await;

    let results_all = adapter
        .execute_where_query("v_user", None, None, None, None)
        .await
        .expect("Failed to execute query");

    let offset_val = 1;
    let results_offset = adapter
        .execute_where_query("v_user", None, None, Some(offset_val), None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results_offset.len(), results_all.len() - offset_val as usize);
}

#[tokio::test]
async fn test_parameterized_limit_and_offset() {
    let adapter = create_test_adapter().await;

    // Query with both LIMIT and OFFSET parameterized
    let limit_val = 2;
    let offset_val = 1;
    let results = adapter
        .execute_where_query("v_user", None, Some(limit_val), Some(offset_val), None)
        .await
        .expect("Failed to execute query");

    assert_eq!(results.len(), limit_val as usize, "Should return exactly {} results", limit_val);
}

#[tokio::test]
async fn test_parameterized_limit_with_where_clause() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["active".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    };

    // Parameterized LIMIT with WHERE clause
    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), Some(2), None, None)
        .await
        .expect("Failed to execute query");

    assert!(results.len() <= 2);
    for result in &results {
        assert_eq!(result.as_value()["active"], true);
    }
}

#[tokio::test]
async fn test_parameterized_limit_and_offset_with_where_clause() {
    let adapter = create_test_adapter().await;

    let where_clause = WhereClause::Field {
        path:     vec!["active".to_string()],
        operator: WhereOperator::Eq,
        value:    json!(true),
    };

    // Parameterized LIMIT and OFFSET with WHERE clause
    let results = adapter
        .execute_where_query("v_user", Some(&where_clause), Some(2), Some(1), None)
        .await
        .expect("Failed to execute query");

    assert!(results.len() <= 2);
    for result in &results {
        assert_eq!(result.as_value()["active"], true);
    }
}

// ========================================================================
// Mutation Timing Tests
// ========================================================================

#[tokio::test]
async fn test_mutation_timing_disabled_by_default() {
    let adapter = create_test_adapter().await;
    assert!(!adapter.mutation_timing_enabled());
}

#[tokio::test]
async fn test_mutation_timing_with_builder() {
    let adapter = create_test_adapter().await.with_mutation_timing("fraiseql.started_at");
    assert!(adapter.mutation_timing_enabled());
}

#[tokio::test]
async fn test_mutation_timing_custom_variable() {
    let adapter = create_test_adapter().await.with_mutation_timing("app.custom_timer");
    assert!(adapter.mutation_timing_enabled());
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn test_execute_function_call_with_timing_disabled() {
    let adapter = create_test_adapter().await;

    // Calling a nonexistent function should produce a Database error,
    // not a timing-related error — verifying the non-timing path is taken.
    let result = adapter
        .execute_write(&fraiseql_db::WriteRequest::new("fn_nonexistent", &[]), &|_| Ok(()))
        .await;
    assert!(
        matches!(result, Err(FraiseQLError::Database { .. })),
        "expected Database error for nonexistent function (timing disabled), got: {result:?}"
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn test_execute_function_call_with_timing_enabled() {
    let adapter = create_test_adapter().await.with_mutation_timing("fraiseql.started_at");

    // Calling a nonexistent function should still produce a Database error,
    // but the timing transaction wrapping should not cause a different error type.
    let result = adapter
        .execute_write(&fraiseql_db::WriteRequest::new("fn_nonexistent", &[]), &|_| Ok(()))
        .await;
    assert!(
        matches!(result, Err(FraiseQLError::Database { .. })),
        "expected Database error for nonexistent function (timing enabled), got: {result:?}"
    );
}

// #413: proves the live tokio-postgres driver populates `sql_state` with the exact
// SQLSTATE class the HTTP error-mapper keys on (class 22 = client-input data
// exception). The unit tests cover the 22xxx/23xxx → 400 classification; this closes
// the gap that the *premise* (the class actually arrives) holds against real Postgres.
#[tokio::test]
async fn execute_raw_query_surfaces_sqlstate_22p02_for_malformed_cast() {
    let adapter = create_test_adapter().await;
    let result = adapter.execute_raw_query("SELECT 'not-a-uuid'::uuid").await;
    match result {
        Err(FraiseQLError::Database { sql_state, .. }) => {
            assert_eq!(
                sql_state.as_deref(),
                Some("22P02"),
                "a malformed uuid cast must surface SQLSTATE 22P02 (class 22 → HTTP 400)"
            );
        },
        other => panic!("expected Database error carrying sql_state, got: {other:?}"),
    }
}

// #888: `tokio_postgres::Error`'s `Display` for a server-side failure is the literal
// string `db error` — the half that names the relation, column or constraint lives on
// the `DbError` behind `as_db_error()`. These two drive real Postgres failures through
// the two query paths the adapter exposes and require the server's own text.

#[tokio::test]
async fn execute_raw_query_names_the_missing_relation() {
    let adapter = create_test_adapter().await;
    let result = adapter.execute_raw_query("SELECT data FROM v_p09_no_such_relation").await;
    match result {
        Err(FraiseQLError::Database {
            message, sql_state, ..
        }) => {
            assert_eq!(sql_state.as_deref(), Some("42P01"), "expected undefined_table SQLSTATE");
            assert!(
                message.contains("v_p09_no_such_relation"),
                "the error must name the relation Postgres reported as missing, \
                 not just `db error`; got: {message}"
            );
        },
        other => panic!("expected Database error for a missing relation, got: {other:?}"),
    }
}

#[tokio::test]
async fn parameterized_aggregate_names_the_missing_relation() {
    let adapter = create_test_adapter().await;
    let result = adapter
        .execute_parameterized_aggregate(
            "SELECT count(*) FROM tb_p09_no_such_relation WHERE data->>'k' = $1",
            &[json!("v")],
        )
        .await;
    match result {
        Err(FraiseQLError::Database {
            message, sql_state, ..
        }) => {
            assert_eq!(sql_state.as_deref(), Some("42P01"), "expected undefined_table SQLSTATE");
            assert!(
                message.contains("tb_p09_no_such_relation"),
                "the aggregate path must carry Postgres' own message too; got: {message}"
            );
        },
        other => panic!("expected Database error for a missing relation, got: {other:?}"),
    }
}

// ========================================================================
// Pool Pre-warming Tests (Issue #183)
// ========================================================================

#[tokio::test]
async fn pool_prewarms_to_min_size() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            5,
            max_size:            20,
            timeout_secs:        None,
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter should be created");

    let metrics = adapter.pool_metrics();
    assert!(
        metrics.idle_connections >= 5,
        "expected >=5 idle connections after pre-warm, got {}",
        metrics.idle_connections
    );
}

#[tokio::test]
async fn pool_prewarm_zero_min_size_creates_one_connection() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            10,
            timeout_secs:        None,
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter should be created");

    let metrics = adapter.pool_metrics();
    assert_eq!(
        metrics.idle_connections, 1,
        "expected exactly 1 idle connection with min_size=0"
    );
}

#[tokio::test]
async fn pool_prewarm_min_capped_at_max() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            100,
            max_size:            3,
            timeout_secs:        None,
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter should not panic when min_size > max_size");

    let metrics = adapter.pool_metrics();
    assert!(
        metrics.idle_connections <= 3,
        "idle connections ({}) should not exceed max_size (3)",
        metrics.idle_connections
    );
}

#[tokio::test]
async fn pool_timeout_causes_fast_failure_when_exhausted() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            1,
            max_size:            1,
            timeout_secs:        Some(1),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter created");

    // Hold the single connection so the pool is exhausted.
    let _held = adapter.pool().get().await.expect("first get ok");

    let start = std::time::Instant::now();
    let result = test_hooks::acquire_connection_with_retry(&adapter).await;
    let elapsed = start.elapsed();

    assert!(result.is_err(), "should fail when pool exhausted");
    // Should fail within ~2s (1s timeout + no retry for Timeout errors).
    assert!(elapsed.as_secs() < 3, "timeout should fail fast, took {}s", elapsed.as_secs());
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("timeout") || err_msg.contains("busy"),
        "error should mention exhaustion, got: {err_msg}"
    );
}

#[tokio::test]
async fn acquire_does_not_retry_on_timeout_error() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            1,
            max_size:            1,
            timeout_secs:        Some(1),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter created");

    let _hold = adapter.pool().get().await.unwrap();

    let err = test_hooks::acquire_connection_with_retry(&adapter).await.unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("timeout") || msg.contains("busy"),
        "error should mention exhaustion, got: {msg}"
    );
}

// ========================================================================
// Panic surface: NULL / non-JSONB `data` column (audit H34)
// ========================================================================

// A backing view that projects a NULL `data` cell (e.g. an unmatched LEFT JOIN)
// must surface a `FraiseQLError::Database`, not panic the request task via
// `Row::get` (the PostgreSQL adapter was the drifted outlier — every other
// backend degraded to JSON null).
#[tokio::test]
async fn execute_raw_null_data_column_errors_instead_of_panicking() {
    let adapter = create_test_adapter().await;
    let result =
        test_hooks::execute_raw(&adapter, "SELECT NULL::jsonb AS data", ReadRouting::Any).await;
    match result {
        Err(FraiseQLError::Database { message, .. }) => {
            assert!(
                message.contains("NULL `data`"),
                "expected a NULL-data Database error naming the column, got: {message}"
            );
        },
        other => panic!("expected FraiseQLError::Database for NULL data, got: {other:?}"),
    }
}

// A `data` column that is not JSONB must surface a Database error, not panic on
// a `Row::get` type mismatch.
#[tokio::test]
async fn execute_raw_non_jsonb_data_column_errors_instead_of_panicking() {
    let adapter = create_test_adapter().await;
    let result = test_hooks::execute_raw(&adapter, "SELECT 42 AS data", ReadRouting::Any).await;
    assert!(
        matches!(result, Err(FraiseQLError::Database { .. })),
        "expected FraiseQLError::Database for a non-JSONB data column, got: {result:?}"
    );
}

// ── H35: row_to_map must not null NUMERIC / UUID / timestamp columns ──────────

// The headline drift bug: a `SUM(numeric)` aggregate (and any raw NUMERIC, UUID,
// or timestamp column) fell through `row_to_map`'s type ladder to `Null`. The
// query below uses only literals so it is seed-independent.
#[tokio::test]
async fn row_to_map_renders_numeric_uuid_and_timestamp() {
    let adapter = create_test_adapter().await;
    let rows = adapter
        .execute_raw_query(
            "SELECT \
               SUM(v)::numeric                              AS revenue, \
               '550e8400-e29b-41d4-a716-446655440000'::uuid AS uid, \
               '2024-01-15T10:30:00Z'::timestamptz          AS ts \
             FROM (VALUES (100.50::numeric), (200.25::numeric)) t(v)",
        )
        .await
        .expect("query failed");
    let row = &rows[0];

    // NUMERIC aggregate is a JSON number, not null.
    assert_eq!(row["revenue"], json!(300.75), "NUMERIC SUM must not be null");
    // UUID renders as its canonical string, not null.
    assert_eq!(
        row["uid"],
        json!("550e8400-e29b-41d4-a716-446655440000"),
        "UUID must not be null"
    );
    // timestamptz renders as ISO 8601 text, not null.
    assert!(
        row["ts"].as_str().is_some_and(|s| s.starts_with("2024-01-15")),
        "timestamptz must render as ISO text, got: {:?}",
        row["ts"]
    );
}

// A `SMALLINT`/`int2` column must decode to a JSON number, not null. The
// headline symptom: `app.mutation_response.http_status` is `SMALLINT`, so a
// failed mutation's `MutationError.httpStatus` arrived absent because the value
// fell through `row_to_map`'s integer ladder (which started at `i32`/`int4`) to
// `Null`. Literal cast keeps the fixture seed-independent.
#[tokio::test]
async fn row_to_map_renders_smallint() {
    let adapter = create_test_adapter().await;
    let rows = adapter
        .execute_raw_query("SELECT 404::int2 AS http_status")
        .await
        .expect("query failed");
    let row = &rows[0];

    assert_eq!(row["http_status"], json!(404), "SMALLINT/int2 must not be null");
}

// A PostgreSQL `ENUM` column must decode to its text label, not null. The headline
// symptom: `app.mutation_response.error_class` is the `app.mutation_error_class`
// ENUM, so a failed mutation's `error_class` fell through `row_to_map`'s type ladder
// (`String: FromSql` rejects a custom enum OID) to `Null`, and the parser then
// rejected the whole row with "succeeded=false requires error_class" — the typed
// error arm was never reached (#472).
#[tokio::test]
async fn row_to_map_renders_enum() {
    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query(
            "DO $$ BEGIN CREATE TYPE row_to_map_enum_t AS ENUM ('not_found', 'conflict'); \
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
        )
        .await
        .expect("create enum type failed");
    let rows = adapter
        .execute_raw_query("SELECT 'not_found'::row_to_map_enum_t AS c_enum")
        .await
        .expect("query failed");

    assert_eq!(
        rows[0]["c_enum"],
        json!("not_found"),
        "ENUM column must decode to its text label, not null"
    );
}

// Cross-type conformance: one table of (SQL expression → expected JSON), so the
// next time a type drifts back to a silent null a shared test fails. Each column
// is a literal cast, keeping the fixture seed-independent.
#[tokio::test]
async fn row_to_map_type_conformance() {
    let adapter = create_test_adapter().await;
    let rows = adapter
        .execute_raw_query(
            "SELECT \
               7::int2                                      AS c_smallint, \
               1::int4                                      AS c_int, \
               9000000000::int8                             AS c_bigint, \
               1.5::float8                                  AS c_float, \
               true                                         AS c_bool, \
               'hi'::text                                   AS c_text, \
               42.42::numeric                               AS c_numeric, \
               '11111111-2222-3333-4444-555555555555'::uuid AS c_uuid, \
               '2030-06-13T08:00:00Z'::timestamptz          AS c_tstz, \
               '2030-06-13 08:00:00'::timestamp             AS c_ts, \
               '2030-06-13'::date                           AS c_date, \
               '08:00:00.25'::time                          AS c_time, \
               '08:00:00+02'::timetz                        AS c_timetz, \
               ARRAY['a','b']::text[]                       AS c_textarr, \
               '{\"k\":1}'::jsonb                            AS c_jsonb, \
               NULL::text                                   AS c_null",
        )
        .await
        .expect("query failed");
    let r = &rows[0];

    assert_eq!(r["c_smallint"], json!(7));
    assert_eq!(r["c_int"], json!(1));
    assert_eq!(r["c_bigint"], json!(9_000_000_000i64));
    assert_eq!(r["c_float"], json!(1.5));
    assert_eq!(r["c_bool"], json!(true));
    assert_eq!(r["c_text"], json!("hi"));
    assert_eq!(r["c_numeric"], json!(42.42));
    assert_eq!(r["c_uuid"], json!("11111111-2222-3333-4444-555555555555"));
    assert!(r["c_tstz"].as_str().is_some_and(|s| s.starts_with("2030-06-13")));
    assert!(r["c_ts"].as_str().is_some_and(|s| s.starts_with("2030-06-13")));
    assert_eq!(r["c_date"], json!("2030-06-13"));
    assert_eq!(r["c_time"], json!("08:00:00.25"));
    assert_eq!(r["c_timetz"], json!("08:00:00+02"));
    assert_eq!(r["c_textarr"], json!(["a", "b"]));
    assert_eq!(r["c_jsonb"], json!({"k": 1}));
    assert_eq!(r["c_null"], serde_json::Value::Null);
}

/// Each type `decode_cell` does not decode, with a value distinctive enough that a message
/// quoting it would show: its type's name, the text in its refusal's reason, and the cast.
const REFUSED: &[(&str, &str, &str, &str)] = &[
    ("'7 days 03:47:11'::interval", "interval", "IntervalStyle", "to_char"),
    ("'\\xfeedc0de4711'::bytea", "bytea", "bytea_output", "encode(col"),
    ("98765.43::money", "money", "lc_monetary", "::numeric"),
    ("'pg_proc'::regclass", "regclass", "search_path", "::oid"),
    ("'pg_catalog.int4'::regtype", "regtype", "search_path", "::oid"),
    ("'(31.5,47.25)'::point", "point", "extra_float_digits", "coordinates"),
    ("'<(31.5,47.25),9.75>'::circle", "circle", "extra_float_digits", "coordinates"),
    ("'zebra quokka'::tsvector", "tsvector", "text-search", "::text"),
    ("'zebra & quokka'::tsquery", "tsquery", "text-search", "::text"),
    ("'[4711,4799)'::int4range", "int4range", "TimeZone", "lower(col)"),
    ("tstzrange('2047-11-11', '2047-12-12')", "tstzrange", "TimeZone", "lower(col)"),
    ("'{[4711,4799)}'::int4multirange", "int4multirange", "TimeZone", "lower(col)"),
    ("ROW(4711, 'quokka')", "record", "composite", "to_jsonb(col)"),
    ("'4711 4712'::int2vector", "int2vector", "system type", "::text"),
    ("ARRAY['\\xfeedc0de4711'::bytea]", "bytea[]", "bytea_output", "encode(col"),
];

/// Each type `decode_cell` decodes beyond the scalars and temporals, and arrays: values
/// chosen for the edges of each one's text.
const DECODED: &[&str] = &[
    // float4: the shortest text that reads back, the signed zero, the ends, the specials.
    "1.1::float4",
    "(1.0/3)::float4",
    "47::float4",
    "-2.5::float4",
    "0::float4",
    "'-0'::float4",
    "1e30::float4",
    "1.5e-40::float4",
    "1e-45::float4",
    "3.4028235e38::float4",
    "-3.4028235e38::float4",
    "'NaN'::float4",
    "'Infinity'::float4",
    "'-Infinity'::float4",
    // float8: the same edges, a whole value, the ends and the smallest subnormal.
    "1.1::float8",
    "(1.0/3)::float8",
    "47::float8",
    "-2.5::float8",
    "0::float8",
    "'-0'::float8",
    "1e20::float8",
    "1e300::float8",
    "5e-324::float8",
    "1.7976931348623157e308::float8",
    "-1.7976931348623157e308::float8",
    "'NaN'::float8",
    "'Infinity'::float8",
    "'-Infinity'::float8",
    // oid
    "0::oid",
    "4711::oid",
    "4294967295::oid",
    // "char": ASCII, a control byte, the empty byte, high bytes.
    "'a'::\"char\"",
    "' '::\"char\"",
    "E'\\001'::\"char\"",
    "''::\"char\"",
    "'\\200'::\"char\"",
    "'\\377'::\"char\"",
    // inet and cidr: whole and partial prefixes, every IPv6 compression shape.
    "'203.0.113.47'::inet",
    "'203.0.113.47/27'::inet",
    "'0.0.0.0/0'::inet",
    "'::'::inet",
    "'::1'::inet",
    "'::2'::inet",
    "'1::'::inet",
    "'1:0:0:2:0:0:0:3'::inet",
    "'1:0:2:0:3:0:4:0'::inet",
    "'1:0:0:2:0:0:3:4'::inet",
    "'2001:db8:0:0:1:0:0:1/128'::inet",
    "'2001:db8::1/64'::inet",
    "'fe80::1:2:3:4'::inet",
    "'::1.2.3.4'::inet",
    "'::ffff:1.2.3.4'::inet",
    "'::ffff:0.0.0.0'::inet",
    "'::ffff:0:0'::inet",
    "'::1:0:0:0'::inet",
    "'10.1/16'::cidr",
    "'0.0.0.0/0'::cidr",
    "'203.0.113.47/32'::cidr",
    "'fe80::/64'::cidr",
    "'::/0'::cidr",
    "'0:0:0:0:0:ffff:0:0/96'::cidr",
    // macaddr, macaddr8
    "'08:00:2B:01:02:03'::macaddr",
    "'00:00:00:00:00:00'::macaddr",
    "'08:00:2b:01:02:03:04:05'::macaddr8",
    // bit, varbit: under a byte, across bytes, empty.
    "B'1011'::bit(4)",
    "B'10110011101'::bit(11)",
    "B''::varbit",
    "B'1'::varbit",
    "B'1011001110101100'::varbit",
    // pg_lsn
    "'0/0'::pg_lsn",
    "'47/11004711'::pg_lsn",
    "'FFFFFFFF/FFFFFFFF'::pg_lsn",
    // xml: elements, text, entities, a declaration, non-ASCII.
    "'<a/>'::xml",
    "'<a b=\"c\">x &amp; y</a>'::xml",
    "'text only'::xml",
    "'<?xml version=\"1.0\"?><a/>'::xml",
    "'<?xml version=\"1.0\" encoding=\"UTF-8\"?><a>é</a>'::xml",
    "xmlparse(content 'é<b/>')",
    // Arrays: empty, a lower bound, dimensions, NULL elements, each element kind.
    "ARRAY[4711, 4712]",
    "'{}'::int[]",
    "'[0:1]={1,2}'::int[]",
    "ARRAY[[1, 2], [3, 4]]",
    "ARRAY[[[1]], [[2]]]",
    "ARRAY[NULL::int, 1]",
    "ARRAY[[NULL::int]]",
    "ARRAY['a', NULL, 'c']",
    "ARRAY[['a', 'b'], ['c', 'd']]",
    "ARRAY['a'::varchar]",
    "ARRAY[1::int2, 2]",
    "ARRAY[9000000000::int8]",
    "ARRAY[1.5, 2.25]::numeric[]",
    "ARRAY[1.5::float8, -0.25]",
    "ARRAY[47::float8, 'NaN', '-Infinity', '-0']",
    "ARRAY[true, false]",
    "ARRAY['11111111-2222-3333-4444-555555555555'::uuid]",
    "ARRAY['{\"k\": 1}'::jsonb, '[1]']",
    "ARRAY['{\"k\": 1}'::json]",
    "ARRAY['2030-01-02'::date]",
    "ARRAY['10:00:00.5'::time, '24:00:00']",
    "ARRAY['08:00:00+02'::timetz]",
    "ARRAY[47.11::float4, 'NaN']",
    "ARRAY[4711::oid]",
    "ARRAY['a'::\"char\"]",
    "ARRAY['203.0.113.47/27'::inet, '::1']",
    "ARRAY['08:00:2b:01:02:03'::macaddr]",
    "ARRAY[B'101'::varbit]",
    "ARRAY['0/16B6C50'::pg_lsn]",
];

/// Each value of [`DECODED`] decodes to what `to_jsonb` writes for it, in the same row:
/// the document path's rendering, at the session's default settings.
#[tokio::test]
async fn a_cell_decodes_to_what_to_jsonb_writes_for_it() {
    let adapter = create_test_adapter().await;
    for value in DECODED {
        let rows = adapter
            .execute_raw_query(&format!(
                "SELECT x AS cell, to_jsonb(x) AS oracle FROM (SELECT {value} AS x) AS v"
            ))
            .await
            .unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(rows[0]["cell"], rows[0]["oracle"], "{value}");
    }
}

/// Domains over a scalar decoded by each kind of decoder, an enum, pgvector's `vector`, an
/// array and another domain, and one over `interval`, which is not decoded.
async fn create_domains(adapter: &PostgresAdapter) {
    for statement in [
        "CREATE EXTENSION IF NOT EXISTS vector",
        "DO $$ BEGIN CREATE TYPE p_domain_mood AS ENUM ('ok', 'sad'); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_int AS int4; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_numeric AS numeric; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_inet AS inet; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_of_mood AS p_domain_mood; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_vector AS vector(3); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_texts AS text[]; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_of_domain AS p_domain_int; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_domain_span AS interval; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
    ] {
        adapter.execute_raw_query(statement).await.expect(statement);
    }
}

/// An array of a domain decodes to what `to_jsonb` writes for it, as an array of the domain's
/// base type does: PostgreSQL describes a domain column by its base type, but an array of a
/// domain by the domain. Each array is cast whole: an element of the base type beside one of
/// the domain makes the array the base type's.
#[tokio::test]
async fn an_array_of_a_domain_decodes_to_what_to_jsonb_writes_for_it() {
    let adapter = create_test_adapter().await;
    create_domains(&adapter).await;
    for value in [
        "ARRAY[5, -7]::p_domain_int[]",
        "ARRAY[1.25, 10]::p_domain_numeric[]",
        "ARRAY['10.0.0.1', '2001:db8::/32']::p_domain_inet[]",
        "ARRAY['sad', 'ok']::p_domain_of_mood[]",
        "ARRAY['[1,2,3]']::p_domain_vector[]",
        // `ARRAY[...]` cannot build an array of a domain over an array; its literal can.
        r#"'{"{a,b}","{c}"}'::p_domain_texts[]"#,
        "ARRAY[7, 8]::p_domain_of_domain[]",
    ] {
        let rows = adapter
            .execute_raw_query(&format!(
                "SELECT x AS cell, to_jsonb(x) AS oracle FROM (SELECT {value} AS x) AS v"
            ))
            .await
            .unwrap_or_else(|e| panic!("{value}: {e}"));
        assert_eq!(rows[0]["cell"], rows[0]["oracle"], "{value}");
    }
}

/// An array of a domain over `interval` is refused as an array of `interval` is, for the
/// interval's reason, on a read and on a described read; the type is named as written.
#[tokio::test]
async fn an_array_of_a_domain_over_a_type_not_decoded_is_refused_for_the_types_reason() {
    let adapter = create_test_adapter().await;
    create_domains(&adapter).await;
    let sql = "SELECT ARRAY['1 day']::p_domain_span[] AS c_span";
    let refused = adapter.execute_raw_query(sql).await;
    let Err(FraiseQLError::Database { message, .. }) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(message.contains("p_domain_span[]"), "{message}");
    assert!(message.contains("IntervalStyle"), "{message}");
    let read = adapter
        .execute_described_query(&format!("SELECT c_span FROM ({sql}) AS v WHERE false"))
        .await
        .expect("a read with no rows is described");
    match &read.columns[0].kind {
        DescribedType::Undecodable { pg_type, reason } => {
            assert!(pg_type.contains("p_domain_span[]"), "{pg_type}");
            assert!(reason.contains("IntervalStyle"), "{reason}");
        },
        other => panic!("described as {other:?}"),
    }
}

/// The scalar types every read decodes, beyond [`DECODED`]'s: the ones a document's columns
/// most often hold.
const DECODED_SCALARS: &[&str] = &[
    "7::int2",
    "1::int4",
    "9000000000::int8",
    "1.5::float8",
    "true",
    "'hi'::text",
    "'hi'::varchar",
    "'h'::char(1)",
    "'hi'::name",
    "42.42::numeric",
    "'11111111-2222-3333-4444-555555555555'::uuid",
    "'2030-06-13T08:00:00Z'::timestamptz",
    "'2030-06-13 08:00:00'::timestamp",
    "'2030-06-13'::date",
    "'08:00:00.25'::time",
    "'08:00:00+02'::timetz",
    "'{\"k\":1}'::jsonb",
    "'{\"k\":1}'::json",
];

/// Exactly one scalar decoder accepts the type of each value a read decodes, an array's
/// element type included, and an enum's, a domain's and pgvector's: the decoders are tried
/// in turn, so their order must decide no value.
#[tokio::test]
async fn exactly_one_scalar_decoder_accepts_each_decoded_type() {
    let adapter = create_test_adapter().await;
    for statement in [
        "CREATE EXTENSION IF NOT EXISTS vector",
        "DO $$ BEGIN CREATE TYPE p_decoder_mood AS ENUM ('ok', 'sad'); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "DO $$ BEGIN CREATE DOMAIN p_decoder_posint AS int4 CHECK (VALUE > 0); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
    ] {
        adapter.execute_raw_query(statement).await.expect(statement);
    }
    let named = [
        "'ok'::p_decoder_mood",
        "ARRAY['sad'::p_decoder_mood]",
        "5::p_decoder_posint",
        "ARRAY[5::p_decoder_posint]",
    ];
    let values = DECODED_SCALARS
        .iter()
        .chain(DECODED)
        .chain(&named)
        .map(ToString::to_string)
        .chain(pgvector_values());
    for value in values {
        let columns =
            test_hooks::scalar_decoders_per_column(&adapter, &format!("SELECT {value} AS x"))
                .await
                .unwrap_or_else(|e| panic!("{value}: {e}"));
        let (pg_type, decoders) = &columns[0];
        assert_eq!(decoders.len(), 1, "{value} ({pg_type}): accepted by {decoders:?}");
    }
}

/// A `NULL` of a type that is not decoded is `null` on a read that does not describe its
/// columns, an array's included: no value is refused. Described, the same column is
/// `Undecodable`, by its type alone.
#[tokio::test]
async fn a_null_of_a_type_not_decoded_reads_as_null_and_is_described_as_undecodable() {
    let adapter = create_test_adapter().await;
    let sql = "SELECT NULL::interval AS a, NULL::interval[] AS b, NULL::bytea AS c";
    let rows = adapter.execute_raw_query(sql).await.expect("a NULL is never refused");
    for column in ["a", "b", "c"] {
        assert_eq!(rows[0][column], serde_json::Value::Null, "{column}");
    }
    let read = adapter.execute_described_query(sql).await.expect("a NULL is never refused");
    assert_eq!(read.rows[0].get("a"), Some(&serde_json::Value::Null));
    for column in &read.columns {
        assert!(
            matches!(column.kind, DescribedType::Undecodable { .. }),
            "{}: {:?}",
            column.name,
            column.kind
        );
    }
}

/// An array whose element type is not decoded is refused though it holds no element: the
/// type decides, not the value.
#[tokio::test]
async fn an_empty_array_of_a_type_not_decoded_is_refused() {
    let adapter = create_test_adapter().await;
    let refused = adapter.execute_raw_query("SELECT '{}'::interval[] AS c_stored").await;
    let Err(FraiseQLError::Database { message, .. }) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert!(
        message.starts_with("column `c_stored` of PostgreSQL type `interval[]` is not decoded: "),
        "{message}"
    );
}

/// A read with no rows is described by its columns' types alone, by the same table that
/// decodes their cells: each type of [`DECODED`] is described as decoded, and each type of
/// [`REFUSED`] as undecodable, naming its type and the reason its cells are refused.
#[tokio::test]
async fn a_read_with_no_rows_is_described_as_its_cells_are_decoded() {
    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query("CREATE EXTENSION IF NOT EXISTS vector")
        .await
        .expect("CREATE EXTENSION vector (the rig image ships pgvector)");
    let describe = |value: String| {
        let adapter = &adapter;
        async move {
            let read = adapter
                .execute_described_query(&format!(
                    "SELECT x FROM (SELECT {value} AS x) AS v WHERE false"
                ))
                .await
                .unwrap_or_else(|e| panic!("{value}: {e}"));
            assert!(read.rows.is_empty(), "{value}");
            read.columns
                .into_iter()
                .next()
                .unwrap_or_else(|| panic!("{value}: no column"))
                .kind
        }
    };
    for value in DECODED.iter().map(ToString::to_string).chain(pgvector_values()) {
        let kind = describe(value.clone()).await;
        assert!(!matches!(kind, DescribedType::Undecodable { .. }), "{value}: {kind:?}");
    }
    for (value, pg_type, reason, _) in REFUSED {
        match describe((*value).to_string()).await {
            DescribedType::Undecodable {
                pg_type: described,
                reason: why,
            } => {
                assert_eq!(described, *pg_type, "{value}");
                assert!(why.contains(reason), "{value}: {why}");
            },
            other => panic!("{value}: described as {other:?}"),
        }
    }
    for (value, expected) in [
        ("1::int2", DescribedType::Int2),
        ("1::int4", DescribedType::Int4),
        ("1::int8", DescribedType::Int8),
        ("1::float4", DescribedType::Float4),
        ("1::float8", DescribedType::Float8),
        ("true", DescribedType::Bool),
        ("'{}'::jsonb", DescribedType::Json),
        ("ARRAY[1]", DescribedType::Json),
        ("'a'::text", DescribedType::Text),
        ("'2030-06-13'::date", DescribedType::Text),
    ] {
        assert_eq!(describe(value.to_string()).await, expected, "{value}");
    }
}

/// pgvector values, chosen for the edges of their text: each notation threshold, the ends of
/// `float4`, `-0`, a half's rounding and subnormals, a sparse vector's empty and last
/// entries, and arrays of each.
fn pgvector_values() -> Vec<String> {
    let wide: Vec<String> =
        (0..1536).map(|i| format!("{}", f64::from(i).mul_add(0.001_3, -1.0))).collect();
    [
        "'[1]'::vector",
        "'[1.1,0.3333333333,-2.5,0]'::vector",
        "'[-0]'::vector",
        "'[100000,123456,99999.99,1e6,1234567,12345678,16777217]'::vector",
        "'[0.0001,0.000123,0.00001,1.5e-5]'::vector",
        "'[3.4028235e38,-3.4028235e38,1.17549435e-38,1e-45,7e22]'::vector",
        "'[0.1,0.2,0.3,1e-7,1e-10]'::vector",
        "'[1.1,0.3333333333,-2.5,65504,6e-8,0.000061035156,0.00006,1e-5]'::halfvec",
        "'[-0,0]'::halfvec",
        "'{}/1'::sparsevec",
        "'{1:1.1,3:0.3333333333,5:-2.5}/6'::sparsevec",
        "'{1:1e6,100000:1.5e-5}/100000'::sparsevec",
        "ARRAY['[1,2]'::vector, NULL, '[-0]']",
        "ARRAY['[1.1]'::halfvec]",
        "ARRAY['{2:3,4:1.5}/4'::sparsevec]",
    ]
    .into_iter()
    .map(str::to_string)
    .chain([format!("'[{}]'::vector", wide.join(","))])
    .collect()
}

/// Each pgvector value decodes to what `to_jsonb` writes for it, at the session's default
/// `extra_float_digits` and at 0 and 3: pgvector's text does not follow that setting, so
/// neither does the decoded cell.
#[tokio::test]
async fn a_pgvector_cell_decodes_to_what_to_jsonb_writes_at_any_extra_float_digits() {
    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query("CREATE EXTENSION IF NOT EXISTS vector")
        .await
        .expect("CREATE EXTENSION vector (the rig image ships pgvector)");
    for value in pgvector_values() {
        let sql =
            format!("SELECT x AS cell, to_jsonb(x) AS oracle FROM (SELECT {value} AS x) AS v");
        let rows = adapter.execute_raw_query(&sql).await.unwrap_or_else(|e| panic!("{value}: {e}"));
        assert!(rows[0]["cell"].is_string() || rows[0]["cell"].is_array(), "{value}");
        assert_eq!(rows[0]["cell"], rows[0]["oracle"], "{value}");
        for digits in ["0", "3"] {
            let rows = adapter
                .execute_parameterized_aggregate_with_session(
                    &sql,
                    &[],
                    &[("extra_float_digits", digits)],
                    ReadRouting::Primary,
                )
                .await
                .unwrap_or_else(|e| panic!("{value} at {digits}: {e}"));
            assert_eq!(
                rows[0]["cell"], rows[0]["oracle"],
                "{value} at extra_float_digits {digits}"
            );
        }
    }
}

/// A composite named `vector` or `halfvec` in another schema is a composite, refused as one:
/// the pgvector reader reads only a base type of that name. The `vector` has no attributes,
/// so its binary form, a zero count, would also read as an empty vector if the name alone
/// were enough.
#[tokio::test]
async fn a_composite_named_vector_is_not_read_as_a_pgvector_value() {
    let adapter = create_test_adapter().await;
    for statement in [
        "DROP SCHEMA IF EXISTS vector_shadow CASCADE",
        "CREATE SCHEMA vector_shadow",
        "CREATE TYPE vector_shadow.vector AS ()",
        "CREATE TYPE vector_shadow.halfvec AS (a int, b int)",
    ] {
        adapter.execute_raw_query(statement).await.expect("provision the shadow types");
    }
    let refused = [
        (
            "vector",
            adapter.execute_raw_query("SELECT ROW()::vector_shadow.vector AS c").await,
        ),
        (
            "halfvec",
            adapter.execute_raw_query("SELECT ROW(1, 2)::vector_shadow.halfvec AS c").await,
        ),
    ];
    let _ = adapter.execute_raw_query("DROP SCHEMA IF EXISTS vector_shadow CASCADE").await;
    for (name, read) in refused {
        let Err(FraiseQLError::Database { message, .. }) = read else {
            panic!("{name}: expected a refusal, got {read:?}");
        };
        let prefix = format!(
            "column `c` of PostgreSQL type `vector_shadow.{name}` is not decoded: a composite"
        );
        assert!(message.starts_with(&prefix), "{message}");
    }
}

/// A type of the user's named as a built-in the decoder refuses by name gets its own handling,
/// not the built-in's: the names in the refusal table are `pg_catalog`'s. A composite named
/// `interval` is refused as a composite and a range named `point` as a range. An enum named
/// `money` is served as its label, and a domain named `bytea` over `int4` as its number:
/// PostgreSQL describes a domain's column by its base type.
#[tokio::test]
async fn a_user_type_named_as_a_refused_built_in_gets_its_own_handling() {
    let adapter = create_test_adapter().await;
    for statement in [
        "DROP SCHEMA IF EXISTS builtin_shadow CASCADE",
        "CREATE SCHEMA builtin_shadow",
        "CREATE TYPE builtin_shadow.interval AS (a int)",
        "CREATE TYPE builtin_shadow.point AS RANGE (subtype = int4)",
        "CREATE DOMAIN builtin_shadow.bytea AS int4",
        "CREATE TYPE builtin_shadow.money AS ENUM ('kept')",
    ] {
        adapter.execute_raw_query(statement).await.expect("provision the shadow types");
    }
    let read = |sql: &'static str| adapter.execute_raw_query(sql);
    let refused = [
        (
            "interval",
            "a composite",
            read("SELECT ROW(1)::builtin_shadow.interval AS c").await,
        ),
        ("point", "a range", read("SELECT builtin_shadow.point(1, 5) AS c").await),
    ];
    let enum_label = read("SELECT 'kept'::builtin_shadow.money AS c").await;
    let domain = read("SELECT 5::builtin_shadow.bytea AS c").await;
    let _ = adapter.execute_raw_query("DROP SCHEMA IF EXISTS builtin_shadow CASCADE").await;
    for (name, reason, read) in refused {
        let Err(FraiseQLError::Database { message, .. }) = read else {
            panic!("{name}: expected a refusal, got {read:?}");
        };
        let prefix = format!(
            "column `c` of PostgreSQL type `builtin_shadow.{name}` is not decoded: {reason}"
        );
        assert!(message.starts_with(&prefix), "{message}");
    }
    assert_eq!(enum_label.expect("an enum is decoded")[0]["c"], "kept");
    assert_eq!(domain.expect("a domain is decoded as its base type")[0]["c"], 5);
}

/// An aggregate over a `float4` column is served, as `to_jsonb` writes its value.
#[tokio::test]
async fn an_aggregate_of_a_float4_is_served() {
    let adapter = create_test_adapter().await;
    let rows = adapter
        .execute_parameterized_aggregate(
            "SELECT max(x) AS top, min(x) AS bottom FROM (VALUES (1.1::float4), ($1::float4)) AS v(x)",
            &[json!(-2.5)],
        )
        .await
        .expect("an aggregate of a float4");
    assert_eq!(rows[0]["top"], json!(1.1));
    assert_eq!(rows[0]["bottom"], json!(-2.5));
}

/// A row-shaped read, the gRPC transport's source, serves an array column and a pgvector
/// column (as its text) under JSON fields and a `float4` column under a float field,
/// collected and streamed alike.
#[tokio::test]
async fn a_row_read_serves_an_array_and_a_float4_column() {
    use fraiseql_db::{dialect::RowViewColumnType, types::ColumnSpec};
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query("CREATE EXTENSION IF NOT EXISTS vector")
        .await
        .expect("CREATE EXTENSION vector (the rig image ships pgvector)");
    let view = "v_decoded_row_read";
    for stmt in [
        format!("DROP VIEW IF EXISTS {view}"),
        format!(
            "CREATE VIEW {view} AS SELECT 1 AS id, ARRAY[[4711, NULL], [4712, 4713]] AS ns, \
             47.25::float4 AS weight, '[1.5,-0.25,1e6]'::vector(3) AS embedding"
        ),
    ] {
        adapter.execute_raw_query(&stmt).await.expect("row-read fixture DDL");
    }
    let columns = [
        ColumnSpec {
            name:        "ns".to_string(),
            column_type: RowViewColumnType::Json,
        },
        ColumnSpec {
            name:        "weight".to_string(),
            column_type: RowViewColumnType::Float64,
        },
        ColumnSpec {
            name:        "embedding".to_string(),
            column_type: RowViewColumnType::Json,
        },
    ];
    let collected = adapter
        .execute_row_query(view, &columns, None, Some("id"), None, None)
        .await
        .expect("a row read of an array and a float4");
    let streamed: Vec<_> = adapter
        .stream_row_query(view, &columns, None, Some("id"), None, None)
        .await
        .expect("open the streaming row read")
        .map(|row| row.expect("row"))
        .collect()
        .await;
    assert_eq!(
        format!("{collected:?}"),
        r#"[[Json("[[4711,null],[4712,4713]]"), Float64(47.25), Text("[1.5,-0.25,1e+06]")]]"#
    );
    assert_eq!(format!("{streamed:?}"), format!("{collected:?}"));
    let _ = adapter.execute_raw_query(&format!("DROP VIEW IF EXISTS {view}")).await;
}

/// A cell of a type `decode_cell` does not decode refuses the read, naming the column, its
/// type and why, and how to cast it. It is never served as `null`, and the refusal never
/// carries the value: neither the server's own text of it nor a fragment of its literal.
#[tokio::test]
async fn a_cell_of_a_type_not_decoded_refuses_the_read_by_name_never_by_value() {
    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query("CREATE EXTENSION IF NOT EXISTS vector")
        .await
        .expect("CREATE EXTENSION vector (the rig image ships pgvector)");
    for (value, pg_type, reason, cast) in REFUSED {
        let text = adapter
            .execute_raw_query(&format!("SELECT ({value})::text AS text"))
            .await
            .expect("the value's text")[0]["text"]
            .as_str()
            .expect("text")
            .to_string();
        let refused = adapter
            .execute_raw_query(&format!(
                "SELECT 1 AS id, {value} AS c_stored, 'x'::text AS c_after"
            ))
            .await;
        let Err(FraiseQLError::Database { message, .. }) = refused else {
            panic!("{value}: expected a refusal, got {refused:?}");
        };
        assert!(
            message.starts_with(&format!(
                "column `c_stored` of PostgreSQL type `{pg_type}` is not decoded: "
            )),
            "{value}: {message}"
        );
        assert!(message.contains(reason), "{value}: {message}");
        assert!(
            message.contains(&format!("cast it in the view (`{cast}")) || message.contains(cast),
            "{value}: {message}"
        );
        assert!(!message.contains(&text), "{value}: the refusal quotes {text:?}: {message}");
        for fragment in [
            "4711", "47.11", "31.5", "98765", "feedc0de", "quokka", "47:11", "pg_proc", "2047",
        ] {
            assert!(
                !message.contains(fragment),
                "{value}: the refusal quotes {fragment:?}: {message}"
            );
        }
    }
}

/// A SQL `NULL` is `null` whatever its type: only a present value is refused.
#[tokio::test]
async fn a_null_of_a_type_not_decoded_is_null() {
    let adapter = create_test_adapter().await;
    adapter
        .execute_raw_query("CREATE EXTENSION IF NOT EXISTS vector")
        .await
        .expect("CREATE EXTENSION vector (the rig image ships pgvector)");
    let columns: Vec<String> = REFUSED
        .iter()
        .enumerate()
        .map(|(i, (value, ..))| format!("CASE WHEN false THEN {value} END AS c{i}"))
        .collect();
    let rows = adapter
        .execute_raw_query(&format!("SELECT {}", columns.join(", ")))
        .await
        .expect("a row of NULLs is decoded");
    assert_eq!(rows[0].len(), REFUSED.len());
    assert!(rows[0].values().all(serde_json::Value::is_null), "{:?}", rows[0]);
}

/// A write function whose result row holds a cell of a type not decoded is refused, and its
/// transaction rolls back: the row it wrote is not there afterwards.
#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn a_write_whose_result_is_not_decoded_is_refused_and_rolled_back() {
    let adapter = create_test_adapter().await;
    for statement in [
        "CREATE TABLE IF NOT EXISTS undecoded_write_probe (id int PRIMARY KEY)",
        "TRUNCATE undecoded_write_probe",
        "CREATE OR REPLACE FUNCTION fn_undecoded_write_probe(p_id int) \
         RETURNS TABLE (id int, avatar bytea) LANGUAGE sql AS $$ \
           INSERT INTO undecoded_write_probe VALUES (p_id) \
           RETURNING undecoded_write_probe.id, '\\xfeedc0de'::bytea $$",
    ] {
        adapter.execute_raw_query(statement).await.expect("provision the probe");
    }
    // Decoded as JSON numbers, and with its documents' `Decimal`s kept as digits: two paths.
    let decimals = fraiseql_db::traits::WriteDecimals::new(std::sync::Arc::default());
    let args = [json!(4711)];
    for decimals in [None, Some(&decimals)] {
        let request = fraiseql_db::WriteRequest::new("fn_undecoded_write_probe", &args)
            .with_decimals(decimals);
        let written = adapter.execute_write(&request, &|_| Ok(())).await;
        let Err(FraiseQLError::Database { message, .. }) = written else {
            panic!("{}: expected a refusal, got {written:?}", decimals.is_some());
        };
        assert!(
            message.starts_with("column `avatar` of PostgreSQL type `bytea` is not decoded: "),
            "{message}"
        );
        assert!(!message.contains("feedc0de"), "{message}");
        let left = adapter
            .execute_raw_query("SELECT count(*)::int AS n FROM undecoded_write_probe")
            .await
            .expect("count");
        assert_eq!(left[0]["n"], json!(0), "the refused write committed its row");
    }
}

/// A `time` or `timetz` cell decodes to the text PostgreSQL writes for it, compared against
/// the server's own `::text` of the same value in the same row: every fraction width, the
/// ends of the day (`24:00:00` included), and zones with minutes and seconds.
#[tokio::test]
async fn a_time_cell_decodes_to_the_text_postgresql_writes() {
    let adapter = create_test_adapter().await;
    let times = [
        "00:00:00",
        "00:00:00.000001",
        "12:34:56",
        "12:34:56.1",
        "12:34:56.12",
        "12:34:56.123",
        "12:34:56.1234",
        "12:34:56.12345",
        "12:34:56.123456",
        "12:34:56.100000",
        "23:59:59.999999",
        "24:00:00",
    ];
    let zones = [
        "+00",
        "+02",
        "-05",
        "+05:30",
        "-03:30",
        "+05:30:15",
        "-15:59",
        "+15:59:59",
    ];
    let mut values: Vec<String> = times.iter().map(|t| format!("'{t}'::time")).collect();
    values.extend(
        times
            .iter()
            .flat_map(|t| zones.iter().map(move |z| format!("'{t}{z}'::timetz"))),
    );
    for value in values {
        let rows = adapter
            .execute_raw_query(&format!("SELECT {value} AS cell, ({value})::text AS text"))
            .await
            .expect("query failed");
        assert_eq!(rows[0]["cell"], rows[0]["text"], "{value}");
    }
}

// ── #980: NUMERIC values rust_decimal could not represent must not be null ────

// The old NUMERIC branch decoded through `rust_decimal::Decimal`, whose 96-bit
// mantissa caps at 28-29 significant digits and which has no NaN or Infinity —
// so a wider value, a tiny exponent, or a NaN failed `try_get` and fell through
// the type ladder to `Null`, silently.
#[tokio::test]
async fn row_to_map_renders_numeric_beyond_decimal_range_and_nan() {
    let adapter = create_test_adapter().await;
    let rows = adapter
        .execute_raw_query(
            "SELECT \
               12345678901234567890123456789012345678901234567890.5::numeric AS wide, \
               1e-40::numeric      AS tiny, \
               'NaN'::numeric      AS nan, \
               'Infinity'::numeric AS inf",
        )
        .await
        .expect("query failed");
    let r = &rows[0];

    assert!(!r["wide"].is_null(), "a 50-digit NUMERIC must not decode to null");
    assert!(!r["tiny"].is_null(), "1e-40::numeric must not decode to null");
    assert_eq!(r["nan"], json!("NaN"), "NUMERIC NaN must decode as the text PostgreSQL prints");
    assert_eq!(r["inf"], json!("Infinity"), "NUMERIC Infinity must decode as text, not null");
}

// ── #980: the NUMERIC decoder must agree with PostgreSQL's own rendering ──────

// Differential property test: for every corpus value, decode the binary NUMERIC
// through `PgNumericText` and compare against `value::text` computed by the
// same server in the same round trip. PostgreSQL is the reference
// implementation — hand-rolled formatting on money-shaped data is this repo's
// recurring defect class (#719, #832, #833), so the decoder is proven against
// the engine rather than against our own expectations.
#[tokio::test]
async fn numeric_decode_matches_postgres_own_text_rendering() {
    // Deterministic corpus: curated edge shapes plus seeded pseudo-random
    // values, so a failure names a reproducible input.
    let mut corpus: Vec<String> = [
        "0",
        "0.000",
        "-0.000",
        "0.1",
        "-0.1",
        "1",
        "-1",
        "9999",
        "10000",
        "10001",
        "99999999",
        "1.5",
        "1.500",
        "1.0001",
        "123.4567",
        "0.00001",
        "0.000000001",
        "0.9999",
        "9999.9999",
        "10000.0001",
        "10000000001",
        "1.00000001",
        "123.000",
        "007.5",
        "1e10",
        "1e-10",
        "1.5e30",
        "2e-40",
        "-12345678901234567890123456789012345678901234567890.09876543210987654321",
        "99999999999999999999999999999999999999999999999999999999999999999999999999999999",
        "0.00000000000000000000000000000000000000000000000000000000000000000000000000000001",
        "NaN",
        "Infinity",
        "-Infinity",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    corpus.extend(pseudo_random_decimal_strings(1500));

    let (client, connection) = tokio_postgres::connect(&test_db_url(), tokio_postgres::NoTls)
        .await
        .expect("failed to connect for the NUMERIC differential test");
    let connection_task = tokio::spawn(connection);

    // `$1::text::numeric` (not `$1::numeric`) so the parameter binds as text and
    // the cast happens server-side — binding a bare `$1::numeric` would make the
    // driver infer a NUMERIC parameter and reject the string.
    let stmt = client
        .prepare("SELECT $1::text::numeric AS bin, ($1::text::numeric)::text AS txt")
        .await
        .expect("prepare failed");

    for input in &corpus {
        let row = client
            .query_one(&stmt, &[input])
            .await
            .unwrap_or_else(|e| panic!("query failed for input {input}: {e}"));
        let ours = test_hooks::decode_numeric(&row, "bin")
            .unwrap_or_else(|e| panic!("decode failed for input {input}: {e}"));
        let oracle: String = row.try_get("txt").expect("text column");
        assert_eq!(
            ours, oracle,
            "decoder disagrees with PostgreSQL's own text rendering for input {input}"
        );
    }

    connection_task.abort();
}

// Seeded xorshift64 generator of decimal strings spanning the interesting
// space: 0-45 integer digits, 0-45 fraction digits, both signs, leading and
// trailing zeros occurring naturally. Deterministic so every CI failure is
// reproducible from the assertion message alone.
fn pseudo_random_decimal_strings(count: usize) -> Vec<String> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        let int_len = usize::try_from(next() % 46).unwrap();
        let frac_len = usize::try_from(next() % 46).unwrap();
        if int_len == 0 && frac_len == 0 {
            continue;
        }
        let mut s = String::new();
        if next() % 2 == 0 {
            s.push('-');
        }
        if int_len == 0 {
            s.push('0');
        } else {
            for _ in 0..int_len {
                s.push(char::from(b'0' + u8::try_from(next() % 10).unwrap()));
            }
        }
        if frac_len > 0 {
            s.push('.');
            for _ in 0..frac_len {
                s.push(char::from(b'0' + u8::try_from(next() % 10).unwrap()));
            }
        }
        out.push(s);
    }
    out
}

// ── #832 (PostgreSQL half): relay ORDER BY must use the storage key ─────────
//
// The offset path renders ORDER BY through `render_order_by_columns`, which
// converts the camelCase GraphQL field name to its snake_case JSONB storage
// key and applies the declared type's cast. The relay path hand-built
// `data->>'{c.field}'` from the RAW field name instead, so `orderBy:
// {createdAt: DESC}` extracted a key that does not exist: NULL for every row,
// all rows tie, and the page came back in primary-key order with the requested
// sort silently dropped. It also skipped the cast, so a numeric field sorted
// lexicographically ("9" after "10").

/// Seeds a table whose JSONB `data` carries `snake_case` keys — the convention
/// the projection generator, the WHERE parser and the offset ORDER BY renderer
/// all use — and returns the view name.
async fn setup_relay_order_fixture(adapter: &PostgresAdapter, suffix: &str) -> String {
    let table = format!("tb_relay_order_{suffix}");
    let view = format!("v_relay_order_{suffix}");
    // `execute_raw_query` sends one statement per call (simple query protocol
    // rejects the multi-statement form here), so issue them individually.
    for stmt in [
        format!("DROP VIEW IF EXISTS {view}"),
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (pk BIGSERIAL PRIMARY KEY, data JSONB NOT NULL)"),
        format!(
            "INSERT INTO {table} (data) VALUES \
             ('{{\"id\":\"a\",\"created_at\":\"2024-01-01\",\"amount\":9}}'), \
             ('{{\"id\":\"b\",\"created_at\":\"2024-03-01\",\"amount\":100}}'), \
             ('{{\"id\":\"c\",\"created_at\":\"2024-02-01\",\"amount\":10}}')"
        ),
        format!("CREATE VIEW {view} AS SELECT pk, data FROM {table}"),
    ] {
        adapter.execute_raw_query(&stmt).await.expect("apply relay fixture DDL");
    }
    view
}

async fn drop_relay_order_fixture(adapter: &PostgresAdapter, suffix: &str) {
    let _ = adapter
        .execute_raw_query(&format!("DROP VIEW IF EXISTS v_relay_order_{suffix}"))
        .await;
    let _ = adapter
        .execute_raw_query(&format!("DROP TABLE IF EXISTS tb_relay_order_{suffix}"))
        .await;
}

#[tokio::test]
async fn relay_order_by_camel_case_field_reaches_the_snake_case_storage_key() {
    use fraiseql_db::{OrderByClause, OrderDirection, traits::RelayDatabaseAdapter};

    let adapter = create_test_adapter().await;
    let view = setup_relay_order_fixture(&adapter, "camel").await;

    // GraphQL sends the camelCase name; the JSONB key is `created_at`.
    let clauses = [OrderByClause::new(
        "createdAt".to_string(),
        OrderDirection::Desc,
    )];
    let page = adapter
        .execute_relay_page(&view, "pk", None, None, 10, true, None, Some(&clauses), false)
        .await
        .expect("relay page");

    let ids: Vec<String> = page
        .rows
        .iter()
        .map(|r| r.data["id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        ids,
        vec!["b", "c", "a"],
        "newest-first by created_at; a camelCase orderBy must not be silently dropped"
    );
    drop_relay_order_fixture(&adapter, "camel").await;
}

#[tokio::test]
async fn relay_order_by_numeric_field_sorts_numerically_not_lexicographically() {
    use fraiseql_db::{OrderByClause, OrderDirection, traits::RelayDatabaseAdapter};

    let adapter = create_test_adapter().await;
    let view = setup_relay_order_fixture(&adapter, "numeric").await;

    // Declared Numeric → the cast must be applied, or "10" sorts before "9".
    let mut clause = OrderByClause::new("amount".to_string(), OrderDirection::Asc);
    clause.field_type = fraiseql_db::types::sql_hints::ScalarFieldType::Numeric;
    let page = adapter
        .execute_relay_page(&view, "pk", None, None, 10, true, None, Some(&[clause]), false)
        .await
        .expect("relay page");

    let amounts: Vec<i64> = page
        .rows
        .iter()
        .map(|r| r.data["amount"].as_i64().unwrap_or_default())
        .collect();
    assert_eq!(
        amounts,
        vec![9, 10, 100],
        "a Numeric orderBy must sort numerically; lexicographic order would be 10, 100, 9"
    );
    drop_relay_order_fixture(&adapter, "numeric").await;
}

// ========================================================================
// Read replica routing (#407)
// ========================================================================
//
// A real streaming replica is not available in the test rig, so a second,
// independent database stands in for a replica with unbounded lag: whatever is
// seeded there at setup is all a replica-routed read can ever see. That makes
// routing *observable*: a row marker says which database served the read, and a
// write that appears in a subsequent read can only have come from the primary.

/// Derive a URL for `db` on the same server as `base` (the rig URL).
fn url_for_db(base: &str, db: &str) -> String {
    assert!(!base.contains('?'), "rig URL is expected to carry no query string");
    let slash = base.rfind('/').expect("connection URL has a path segment");
    format!("{}/{db}", &base[..slash])
}

/// Admin connection to `url` for fixture DDL (simple-query protocol, so
/// multi-statement batches are fine).
async fn rr_admin_connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("admin connection to test server");
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            tracing::warn!(error = %e, "rr admin connection error");
        }
    });
    client
}

/// Create the primary/replica database pair for one test, with a marker row
/// telling us which database served a read. Returns `(primary_url, replica_url)`.
async fn rr_fixture(test_tag: &str) -> (String, String) {
    let base = test_db_url();
    let admin = rr_admin_connect(&base).await;

    let primary_db = format!("rr407_{test_tag}_primary");
    let replica_db = format!("rr407_{test_tag}_replica");
    for db in [&primary_db, &replica_db] {
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
            .await
            .expect("drop scratch db");
        admin
            .batch_execute(&format!("CREATE DATABASE {db}"))
            .await
            .expect("create scratch db");
    }

    let primary_url = url_for_db(&base, &primary_db);
    let replica_url = url_for_db(&base, &replica_db);

    let primary = rr_admin_connect(&primary_url).await;
    primary
        .batch_execute(
            "CREATE TABLE tb_rr_item (id int PRIMARY KEY, label text NOT NULL);
             INSERT INTO tb_rr_item VALUES (1, 'from-primary');
             CREATE VIEW v_rr_item AS
               SELECT jsonb_build_object('id', id, 'label', label) AS data FROM tb_rr_item;
             CREATE FUNCTION fn_rr_insert(p jsonb) RETURNS jsonb LANGUAGE plpgsql AS $$
             BEGIN
               INSERT INTO tb_rr_item (id, label) VALUES ((p->>'id')::int, p->>'label');
               RETURN jsonb_build_object('status', 'ok');
             END $$;",
        )
        .await
        .expect("primary fixture DDL");

    let replica = rr_admin_connect(&replica_url).await;
    replica
        .batch_execute(
            "CREATE TABLE tb_rr_item (id int PRIMARY KEY, label text NOT NULL);
             INSERT INTO tb_rr_item VALUES (1, 'from-replica');
             CREATE VIEW v_rr_item AS
               SELECT jsonb_build_object('id', id, 'label', label) AS data FROM tb_rr_item;",
        )
        .await
        .expect("replica fixture DDL");

    (primary_url, replica_url)
}

/// Build an adapter over the fixture pair with the given pin window.
async fn rr_adapter(
    primary_url: &str,
    replica_url: &str,
    pin_after_write: std::time::Duration,
) -> PostgresAdapter {
    PostgresAdapter::with_pool_config(
        primary_url,
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls: vec![replica_url.to_string()],
                pin_after_write,
                // No staleness budget: these tests assert *where* a read is
                // served, and the stand-in replica reports no lag at all.
                max_lag: None,
                health_probe_interval: std::time::Duration::from_secs(1),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("replica-routed adapter should boot")
}

/// The label of the single `id = 1` row `v_rr_item` serves — the marker for
/// which database answered.
async fn rr_read_marker(adapter: &PostgresAdapter) -> String {
    let rows = adapter
        .execute_where_query(
            "v_rr_item",
            Some(&WhereClause::Field {
                path:     vec!["id".to_string()],
                operator: WhereOperator::Eq,
                value:    json!(1),
            }),
            None,
            None,
            None,
        )
        .await
        .expect("marker read");
    assert_eq!(rows.len(), 1, "exactly one marker row expected");
    rows[0].as_value()["label"].as_str().expect("label marker").to_string()
}

#[tokio::test]
async fn reads_route_to_replica_when_no_recent_write() {
    let (primary_url, replica_url) = rr_fixture("route").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    assert_eq!(
        rr_read_marker(&adapter).await,
        "from-replica",
        "with replicas configured and no writes yet, a compiled read must be served by \
         the replica"
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn writes_route_to_primary_with_replicas_configured() {
    let (primary_url, replica_url) = rr_fixture("writes").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    adapter
        .execute_write(
            &fraiseql_db::WriteRequest::new(
                "fn_rr_insert",
                &[json!({"id": 2, "label": "written"})],
            ),
            &|_| Ok(()),
        )
        .await
        .expect("mutation through the replica-routed adapter");

    // The write must exist on the primary and must NOT have touched the replica.
    let primary = rr_admin_connect(&primary_url).await;
    let n: i64 = primary
        .query_one("SELECT count(*) FROM tb_rr_item WHERE id = 2", &[])
        .await
        .expect("primary count")
        .get(0);
    assert_eq!(n, 1, "the mutation must land on the primary");

    let replica = rr_admin_connect(&replica_url).await;
    let n: i64 = replica
        .query_one("SELECT count(*) FROM tb_rr_item WHERE id = 2", &[])
        .await
        .expect("replica count")
        .get(0);
    assert_eq!(n, 0, "the mutation must never execute on a replica");
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn read_after_write_cannot_serve_the_stale_replica_row() {
    let (primary_url, replica_url) = rr_fixture("raw").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    // Sanity: before the write, reads are replica-served (the routing is live —
    // without this, a broken router that always reads the primary would pass
    // the assertion below for the wrong reason).
    assert_eq!(rr_read_marker(&adapter).await, "from-replica");

    adapter
        .execute_write(
            &fraiseql_db::WriteRequest::new(
                "fn_rr_insert",
                &[json!({"id": 2, "label": "own-write"})],
            ),
            &|_| Ok(()),
        )
        .await
        .expect("mutation");

    // The replica never receives the write (it simulates unbounded lag), so
    // this row can only come back if the post-write pin routed the read to the
    // primary: the read-your-writes guarantee.
    let rows = adapter
        .execute_where_query(
            "v_rr_item",
            Some(&WhereClause::Field {
                path:     vec!["id".to_string()],
                operator: WhereOperator::Eq,
                value:    json!(2),
            }),
            None,
            None,
            None,
        )
        .await
        .expect("read-after-write");
    assert_eq!(
        rows.len(),
        1,
        "a client must read its own write immediately after a mutation; an empty result \
         means the read was served by the lagging replica"
    );
    assert_eq!(rows[0].as_value()["label"], json!("own-write"));
}

#[tokio::test]
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn reads_return_to_the_replica_after_the_pin_expires() {
    let (primary_url, replica_url) = rr_fixture("expiry").await;
    let adapter =
        rr_adapter(&primary_url, &replica_url, std::time::Duration::from_millis(300)).await;

    adapter
        .execute_write(
            &fraiseql_db::WriteRequest::new(
                "fn_rr_insert",
                &[json!({"id": 2, "label": "written"})],
            ),
            &|_| Ok(()),
        )
        .await
        .expect("mutation");

    // Inside the window: pinned to primary.
    assert_eq!(rr_read_marker(&adapter).await, "from-primary");

    // Sleeping past a fixed lower bound is deterministic for expiry (the pin can
    // only be *shorter* than the sleep, never longer).
    tokio::time::sleep(std::time::Duration::from_millis(900)).await;
    assert_eq!(
        rr_read_marker(&adapter).await,
        "from-replica",
        "the primary pin must expire so read load returns to the replicas"
    );
}

/// A write through the replica-routed adapter, made in `principal`'s scope.
#[allow(clippy::disallowed_methods)] // Reason: the adapter's own test, which drives its write directly
async fn rr_write_as(adapter: &PostgresAdapter, principal: &str, id: i32) {
    fraiseql_db::with_write_pin_principal(principal, async {
        adapter
            .execute_write(
                &fraiseql_db::WriteRequest::new(
                    "fn_rr_insert",
                    &[json!({"id": id, "label": "written"})],
                ),
                &|_| Ok(()),
            )
            .await
            .expect("mutation")
    })
    .await;
}

/// The read-your-writes pin is kept per principal: while A writes, B's reads stay
/// on the replica. Before, one write by anyone pinned every read to the primary.
#[tokio::test]
async fn another_principals_writes_leave_reads_on_the_replica() {
    const READS: i32 = 20;
    let (primary_url, replica_url) = rr_fixture("principal").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    let mut from_replica = 0;
    for id in 0..READS {
        rr_write_as(&adapter, "tenant\u{0}alice", 100 + id).await;
        let marker =
            fraiseql_db::with_write_pin_principal("tenant\u{0}bob", rr_read_marker(&adapter)).await;
        if marker == "from-replica" {
            from_replica += 1;
        }
    }
    assert_eq!(
        from_replica, READS,
        "B's reads must not be pinned by A's writes: {from_replica}/{READS} served by the replica"
    );
}

/// The property the pin exists for holds per principal: A reads its own write.
#[tokio::test]
async fn a_principals_read_after_its_own_write_is_served_by_the_primary() {
    let (primary_url, replica_url) = rr_fixture("ownread").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    assert_eq!(
        fraiseql_db::with_write_pin_principal("tenant\u{0}alice", rr_read_marker(&adapter)).await,
        "from-replica",
        "routing is live before the write"
    );
    rr_write_as(&adapter, "tenant\u{0}alice", 2).await;
    assert_eq!(
        fraiseql_db::with_write_pin_principal("tenant\u{0}alice", rr_read_marker(&adapter)).await,
        "from-primary",
        "a principal's read right after its own write must be served by the primary"
    );
}

/// A read with no principal cannot tell whose write it would miss: any write pins it.
#[tokio::test]
async fn a_read_with_no_principal_is_pinned_by_any_principals_write() {
    let (primary_url, replica_url) = rr_fixture("unscoped").await;
    let adapter = rr_adapter(&primary_url, &replica_url, std::time::Duration::from_secs(30)).await;

    rr_write_as(&adapter, "tenant\u{0}alice", 2).await;
    assert_eq!(rr_read_marker(&adapter).await, "from-primary");
}

#[tokio::test]
async fn replica_pool_carries_the_tenant_search_path() {
    let (primary_url, replica_url) = rr_fixture("sp").await;

    // A same-named probe view in a tenant schema on BOTH databases; only the
    // search path decides which schema resolves, and only the routing decides
    // which database. The view also projects the *established*
    // (`pg_settings.reset_val`) search path — the #809 guard: a session-level
    // SET cannot fake it.
    let probe_ddl = |origin: &str| {
        format!(
            "CREATE SCHEMA tenant_rr;
             CREATE VIEW tenant_rr.v_rr_probe AS
               SELECT jsonb_build_object(
                 'origin', '{origin}',
                 'established_path',
                 (SELECT reset_val FROM pg_settings WHERE name = 'search_path')
               ) AS data;"
        )
    };
    rr_admin_connect(&primary_url)
        .await
        .batch_execute(&probe_ddl("primary"))
        .await
        .unwrap();
    rr_admin_connect(&replica_url)
        .await
        .batch_execute(&probe_ddl("replica"))
        .await
        .unwrap();

    let adapter = PostgresAdapter::with_pool_config(
        &primary_url,
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         Some(SearchPath::new(["tenant_rr", "public"]).unwrap()),
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls:                  vec![replica_url.clone()],
                pin_after_write:       std::time::Duration::from_secs(30),
                max_lag:               None,
                health_probe_interval: std::time::Duration::from_secs(1),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter with search path + replica");

    let rows = adapter
        .execute_where_query("v_rr_probe", None, None, None, None)
        .await
        .expect("probe read resolves through the search path");
    assert_eq!(rows.len(), 1);
    let probe = rows[0].as_value().clone();
    assert_eq!(probe["origin"], json!("replica"), "an unpinned read must be replica-served");
    let established = probe["established_path"].as_str().unwrap_or_default();
    assert!(
        established.contains("tenant_rr"),
        "the replica pool's connections must carry the tenant search path in their \
         ESTABLISHED (startup) settings, not a session SET; got: {established}"
    );
}

#[tokio::test]
async fn unreachable_replica_refuses_to_boot() {
    let (primary_url, _replica_url) = rr_fixture("boot").await;

    let result = PostgresAdapter::with_pool_config(
        &primary_url,
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(2),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                // Port 9 (discard) on loopback: reliably connection-refused.
                urls:                  vec![
                    "postgres://nobody:nothing@127.0.0.1:9/nowhere".to_string(),
                ],
                pin_after_write:       std::time::Duration::from_secs(5),
                max_lag:               None,
                health_probe_interval: std::time::Duration::from_secs(1),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await;

    match result {
        Err(e) => {
            let msg = e.to_string();
            assert!(
                msg.contains("unreachable at boot"),
                "the refusal must say which replica failed and why; got: {msg}"
            );
        },
        Ok(_) => panic!(
            "an adapter with an unreachable configured replica must refuse to boot, not \
             silently serve every read from the primary"
        ),
    }
}

#[tokio::test]
async fn empty_replica_url_list_is_refused() {
    let (primary_url, _replica_url) = rr_fixture("empty").await;

    let result = PostgresAdapter::with_pool_config(
        &primary_url,
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(2),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls:                  vec![],
                pin_after_write:       std::time::Duration::from_secs(5),
                max_lag:               None,
                health_probe_interval: std::time::Duration::from_secs(1),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await;

    assert!(
        matches!(result, Err(FraiseQLError::Validation { .. })),
        "an empty replica URL list is an inert configuration and must be refused loudly"
    );
}

// ========================================================================
// Bounded staleness against a REAL streaming standby (#957)
// ========================================================================
//
// Everything above stands a second independent database in for a replica. That
// shape is enough to observe *which* server answered, but it reports no
// replication lag at all — `pg_is_in_recovery()` is false there, so
// `pg_last_wal_replay_lsn()` is NULL — and a staleness budget proven against it
// would be proven against a server that can never be stale.
//
// These tests run against `STANDBY_DATABASE_URL`: a real streaming standby of
// the rig's primary (`postgres-standby-test` locally, `pgStandbyService` in
// Dagger). Lag is induced deterministically with `pg_wal_replay_pause()`, which
// stops replay while the walreceiver keeps streaming — exactly the shape of a
// standby that has fallen behind.
//
// The discriminator is `pg_is_in_recovery()` evaluated *inside the view*: a
// physical standby is byte-identical to its primary once caught up, so a marker
// row cannot say which server answered, but the recovery flag always can.

/// URL of the real streaming standby. Panics when unset — see
/// [`fraiseql_test_support::standby_database_url`] for why this must not skip.
fn standby_db_url() -> String {
    fraiseql_test_support::standby_database_url()
}

/// Create this test's probe view on the primary and wait for the standby to
/// replay it. Returns an admin client on the standby.
async fn bs_fixture(tag: &str) -> tokio_postgres::Client {
    let primary = rr_admin_connect(&test_db_url()).await;
    let standby = rr_admin_connect(&standby_db_url()).await;

    // A previous run that panicked between pause and resume would leave replay
    // stopped, and every later assertion would then read a standby frozen for
    // reasons of its own. Resuming is a no-op when nothing is paused.
    standby
        .simple_query("SELECT pg_wal_replay_resume()")
        .await
        .expect("resume replay");
    // Likewise a run that panicked while the standby was kept from receiving: allowing a
    // login that is already allowed changes nothing.
    bs_set_replication_login(&primary, &bs_replication_role(&standby).await, true)
        .await
        .expect("allow the replication login");

    primary
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS v_rr957_{tag};
             DROP TABLE IF EXISTS tb_rr957_{tag};
             CREATE TABLE tb_rr957_{tag} (id int PRIMARY KEY, label text NOT NULL);
             INSERT INTO tb_rr957_{tag} VALUES (1, 'seed');
             CREATE VIEW v_rr957_{tag} AS
               SELECT jsonb_build_object(
                 'id', 1,
                 -- Evaluated by whichever server runs the query: this is the
                 -- only reliable way to tell a physical standby from its
                 -- primary, since their contents are identical when caught up.
                 'origin', CASE WHEN pg_is_in_recovery() THEN 'replica' ELSE 'primary' END,
                 'rows', (SELECT count(*) FROM tb_rr957_{tag})
               ) AS data;"
        ))
        .await
        .expect("primary fixture DDL");

    bs_wait_replayed(&primary, &standby).await;
    standby
}

/// Drop this test's fixture from the primary and make sure replay is running.
async fn bs_cleanup(tag: &str, standby: &tokio_postgres::Client) {
    standby
        .simple_query("SELECT pg_wal_replay_resume()")
        .await
        .expect("resume replay");
    rr_admin_connect(&test_db_url())
        .await
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS v_rr957_{tag}; DROP TABLE IF EXISTS tb_rr957_{tag};"
        ))
        .await
        .expect("fixture cleanup");
}

/// Block until the standby has replayed everything the primary has written so far.
///
/// The target is the primary's own position, read here, after the caller's writes. The
/// standby's receive position cannot stand in for it: a standby that has replayed all it
/// received, and has not yet received the caller's writes, reads as caught up.
async fn bs_wait_replayed(primary: &tokio_postgres::Client, standby: &tokio_postgres::Client) {
    let written: String = primary
        .query_one("SELECT pg_current_wal_lsn()::text", &[])
        .await
        .expect("primary lsn read")
        .get(0);
    for _ in 0..200 {
        let row = standby
            .query_one(
                "SELECT coalesce(pg_last_wal_replay_lsn() >= $1::text::pg_lsn, false)",
                &[&written],
            )
            .await
            .expect("standby lsn read");
        if row.get::<_, bool>(0) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the standby never replayed the primary's writes up to {written}");
}

/// The role the standby connects to its primary as, read from the standby's own
/// `primary_conninfo`, so the rig's scripts stay the one place that names it.
async fn bs_replication_role(standby: &tokio_postgres::Client) -> String {
    let conninfo: String = standby
        .query_one("SELECT current_setting('primary_conninfo')", &[])
        .await
        .expect("standby primary_conninfo read")
        .get(0);
    conninfo
        .split_whitespace()
        .find_map(|setting| setting.strip_prefix("user="))
        .map(|role| role.trim_matches('\'').to_string())
        .expect("the standby's primary_conninfo names the role it connects as")
}

/// Allow or refuse new connections by the replication role. A connection already
/// streaming is not affected.
async fn bs_set_replication_login(
    primary: &tokio_postgres::Client,
    role: &str,
    allowed: bool,
) -> Result<(), tokio_postgres::Error> {
    let login = if allowed { "LOGIN" } else { "NOLOGIN" };
    primary
        .batch_execute(&format!("ALTER ROLE \"{}\" {login}", role.replace('"', "\"\"")))
        .await
}

/// Keep the standby from receiving WAL: refuse its role a new connection, end the one it
/// streams through, and return once the primary reports its slot idle. Replay is not
/// paused; the standby simply has nothing new to replay.
async fn bs_stop_wal_receipt(
    primary: &tokio_postgres::Client,
    standby: &tokio_postgres::Client,
    role: &str,
) -> Result<(), tokio_postgres::Error> {
    let slot: String = standby
        .query_one("SELECT current_setting('primary_slot_name')", &[])
        .await?
        .get(0);
    bs_set_replication_login(primary, role, false).await?;
    primary
        .execute(
            "SELECT pg_terminate_backend(active_pid) FROM pg_replication_slots \
             WHERE slot_name = $1 AND active",
            &[&slot],
        )
        .await?;
    for _ in 0..200 {
        let streaming: bool = primary
            .query_one(
                "SELECT coalesce(bool_or(active), false) FROM pg_replication_slots \
                 WHERE slot_name = $1",
                &[&slot],
            )
            .await?
            .get(0);
        if !streaming {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the primary still streams to the slot {slot} after its sender was ended");
}

/// The fixture's wait must cover writes the standby has not received yet. Here the standby
/// is kept from receiving, the primary writes, and the wait has to hold: replay is not
/// paused and the standby has replayed all it received, which is the state a wait that
/// looks only at the standby takes for caught up.
#[tokio::test]
async fn the_replay_wait_holds_until_the_standby_has_received_the_primarys_writes() {
    let tag = "replay_wait";
    let standby = bs_fixture(tag).await;
    let primary = rr_admin_connect(&test_db_url()).await;
    let role = bs_replication_role(&standby).await;
    let rows_on_the_standby = || async {
        standby
            .query_one(&format!("SELECT count(*) FROM tb_rr957_{tag}"), &[])
            .await
            .map(|row| row.get::<_, i64>(0))
    };

    // Everything that can fail while the login is refused reports here, so the login is
    // allowed again before any assertion.
    let while_cut: Result<(bool, i64), tokio_postgres::Error> = async {
        bs_stop_wal_receipt(&primary, &standby, &role).await?;
        primary
            .batch_execute(&format!("INSERT INTO tb_rr957_{tag} VALUES (2, 'unreceived');"))
            .await?;
        let held = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            bs_wait_replayed(&primary, &standby),
        )
        .await
        .is_err();
        Ok((held, rows_on_the_standby().await?))
    }
    .await;
    bs_set_replication_login(&primary, &role, true)
        .await
        .expect("allow the replication login");
    let (held, rows_while_cut) = while_cut.expect("write while the standby receives nothing");

    bs_wait_replayed(&primary, &standby).await;
    let rows_after = rows_on_the_standby().await.expect("standby row count");
    bs_cleanup(tag, &standby).await;

    assert_eq!(rows_while_cut, 1, "the standby must not have the row written while it was cut");
    assert!(held, "the wait returned while the standby had not received the primary's write");
    assert_eq!(rows_after, 2, "once the wait returns, the standby holds the primary's write");
}

/// Adapter over primary + the real standby, with the given staleness budget.
async fn bs_adapter(
    max_lag: Option<std::time::Duration>,
    probe_interval: std::time::Duration,
) -> PostgresAdapter {
    PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls: vec![standby_db_url()],
                // The fixtures are written through admin connections rather than
                // the mutation pipeline, so no pin is ever armed; zero states
                // that read-your-writes is not what these tests exercise.
                pin_after_write: std::time::Duration::ZERO,
                max_lag,
                health_probe_interval: probe_interval,
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter over the real standby should boot")
}

/// Which server answered a read through `adapter`: `"primary"` or `"replica"`.
///
/// Only valid while the replica is genuinely in recovery — see
/// [`bs_read_label`], which the failover test uses instead.
async fn bs_read_origin(adapter: &PostgresAdapter, tag: &str) -> String {
    bs_probe_field(adapter, tag, "origin").await
}

/// The stored `label` a read through `adapter` came back with — the discriminator
/// that still works once a replica has been promoted and the two databases can
/// hold different values.
async fn bs_read_label(adapter: &PostgresAdapter, tag: &str) -> String {
    bs_probe_field(adapter, tag, "label").await
}

async fn bs_probe_field(adapter: &PostgresAdapter, tag: &str, field: &str) -> String {
    let rows = adapter
        .execute_where_query(&format!("v_rr957_{tag}"), None, None, None, None)
        .await
        .expect("probe read");
    assert_eq!(rows.len(), 1, "the probe view yields exactly one row");
    rows[0].as_value()[field].as_str().expect("probe marker").to_string()
}

#[tokio::test]
async fn a_caught_up_standby_serves_reads_inside_the_lag_budget() {
    let tag = "inside";
    let standby = bs_fixture(tag).await;
    let adapter =
        bs_adapter(Some(std::time::Duration::from_secs(5)), std::time::Duration::from_millis(100))
            .await;

    // Nothing is eligible until a probe has produced a reading — "not measured
    // yet" is not "zero lag" — so the first reads legitimately land on the
    // primary. Wait for the gate to open rather than assuming a cadence.
    let mut origin = String::new();
    for _ in 0..100 {
        origin = bs_read_origin(&adapter, tag).await;
        if origin == "replica" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(
        origin, "replica",
        "a standby that has replayed everything it received reports zero lag, and must \
         therefore serve reads while a staleness budget is configured"
    );
    bs_cleanup(tag, &standby).await;
}

#[tokio::test]
async fn a_standby_past_the_lag_budget_stops_serving_reads() {
    let tag = "past";
    let standby = bs_fixture(tag).await;
    let budget = std::time::Duration::from_millis(600);
    let adapter = bs_adapter(Some(budget), std::time::Duration::from_millis(100)).await;

    // Sanity, and the half that makes the assertion below mean something: while
    // the standby is caught up it serves the read. Without this, an adapter that
    // had simply stopped using replicas would pass the over-budget assertion for
    // entirely the wrong reason.
    let mut caught_up_origin = String::new();
    for _ in 0..100 {
        caught_up_origin = bs_read_origin(&adapter, tag).await;
        if caught_up_origin == "replica" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(caught_up_origin, "replica", "the caught-up standby must serve reads first");

    // Stop replay and keep the primary writing: the walreceiver goes on
    // streaming, so the standby holds a consistent — and steadily older —
    // snapshot. This is a real lagging standby, not a mocked LSN.
    standby
        .simple_query("SELECT pg_wal_replay_pause()")
        .await
        .expect("pause replay");
    let primary = rr_admin_connect(&test_db_url()).await;
    primary
        .batch_execute(&format!("INSERT INTO tb_rr957_{tag} VALUES (2, 'after-pause');"))
        .await
        .expect("write past the pause");

    // Wait for the standby to fall outside the budget, then assert the routing.
    // Polling for the condition rather than sleeping a guessed interval keeps
    // this deterministic: lag grows with wall-clock while replay is stopped.
    let mut origin = String::new();
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        origin = bs_read_origin(&adapter, tag).await;
        if origin == "primary" {
            break;
        }
    }

    assert_eq!(
        origin, "primary",
        "a standby whose measured replay lag exceeds max_lag must stop serving reads; \
         serving them anyway is the bounded-staleness guarantee being reported and not kept"
    );

    // And the point of it all: the read that moved to the primary sees the row
    // the standby has not replayed.
    let rows = adapter
        .execute_where_query(&format!("v_rr957_{tag}"), None, None, None, None)
        .await
        .expect("probe read");
    assert_eq!(
        rows[0].as_value()["rows"],
        json!(2),
        "the primary-served read must see the write the lagging standby is missing"
    );

    bs_cleanup(tag, &standby).await;
}

#[tokio::test]
async fn a_replica_whose_lag_cannot_be_measured_is_never_eligible() {
    // The plain-database stand-in is exactly the state a promoted replica is in:
    // reachable, queryable, and outside recovery, so `pg_last_wal_replay_lsn()`
    // is NULL and there is no lag to compare against a budget. Unknown staleness
    // must route to the primary — reading it as zero is the fail-open.
    let (primary_url, replica_url) = rr_fixture("unmeasurable").await;
    let adapter = PostgresAdapter::with_pool_config(
        &primary_url,
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls:                  vec![replica_url.clone()],
                pin_after_write:       std::time::Duration::ZERO,
                max_lag:               Some(std::time::Duration::from_mins(1)),
                health_probe_interval: std::time::Duration::from_millis(100),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter with an unmeasurable replica still boots");

    // Generous: a budget of 60 s against a replica that would report zero lag if
    // it could is the most favourable case an implementation reading "unknown"
    // as "fine" could hope for.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(
        rr_read_marker(&adapter).await,
        "from-primary",
        "a replica that cannot report replication lag must never satisfy a staleness \
         budget, however generous the budget is"
    );
}

/// Read `v_rr957_<tag>` through `adapter` with an explicit per-query routing.
async fn bs_read_origin_routed(
    adapter: &PostgresAdapter,
    tag: &str,
    routing: fraiseql_db::types::ReadRouting,
) -> String {
    let rows = adapter
        .execute_where_query_arc_with_session(
            &format!("v_rr957_{tag}"),
            None,
            None,
            None,
            None,
            &[],
            routing,
        )
        .await
        .expect("routed probe read");
    assert_eq!(rows.len(), 1, "the probe view yields exactly one row");
    rows[0].as_value()["origin"].as_str().expect("origin marker").to_string()
}

#[tokio::test]
async fn a_query_routed_to_the_primary_never_reads_a_replica() {
    let tag = "routing";
    let standby = bs_fixture(tag).await;
    // No server-wide budget and no pin: everything about this test comes from the
    // per-query annotation, so a passing assertion cannot be some other rule's doing.
    let adapter = bs_adapter(None, std::time::Duration::from_millis(100)).await;

    // The control: with `any`, the standby serves the read. Without this half, an
    // adapter that had simply stopped using replicas would satisfy the assertion
    // below for entirely the wrong reason.
    assert_eq!(
        bs_read_origin_routed(&adapter, tag, fraiseql_db::types::ReadRouting::Any).await,
        "replica",
        "with no routing override, an unpinned read is replica-served"
    );

    // Same adapter, same view, same instant — only the annotation differs.
    assert_eq!(
        bs_read_origin_routed(&adapter, tag, fraiseql_db::types::ReadRouting::Primary).await,
        "primary",
        "read_routing = primary must keep the query off replicas entirely; a replica \
         cannot promise freshness, which is the only reason to ask for the primary"
    );

    bs_cleanup(tag, &standby).await;
}

/// The relay twin of [`a_query_routed_to_the_primary_never_reads_a_replica`]: a relay
/// page with no session variables takes the adapter's fast path, which must keep the
/// query's routing.
#[tokio::test]
async fn a_relay_page_routed_to_the_primary_never_reads_a_replica() {
    use fraiseql_db::traits::RelayDatabaseAdapter;

    let tag = "relay_routing";
    let relay_view = format!("v_rr957_{tag}_page");
    let primary = rr_admin_connect(&test_db_url()).await;
    // A run that panicked after creating the page view would block the fixture's DROP VIEW.
    primary
        .batch_execute(&format!("DROP VIEW IF EXISTS {relay_view};"))
        .await
        .expect("drop a leftover page view");
    let standby = bs_fixture(tag).await;
    // A relay page reads a cursor column; the probe view has only `data`.
    primary
        .batch_execute(&format!(
            "CREATE VIEW {relay_view} AS SELECT 1 AS pk, data FROM v_rr957_{tag};"
        ))
        .await
        .expect("relay page view");
    bs_wait_replayed(&primary, &standby).await;
    let adapter = bs_adapter(None, std::time::Duration::from_millis(100)).await;

    let origin = |routing| {
        let adapter = &adapter;
        let relay_view = &relay_view;
        async move {
            let page = adapter
                .execute_relay_page_with_session(
                    relay_view,
                    "pk",
                    None,
                    None,
                    10,
                    true,
                    None,
                    None,
                    false,
                    &[],
                    routing,
                    None,
                )
                .await
                .expect("routed relay page");
            assert_eq!(page.rows.len(), 1, "the probe view yields exactly one row");
            page.rows[0].as_value()["origin"].as_str().expect("origin marker").to_string()
        }
    };

    // The control: with `any`, the standby serves the page.
    assert_eq!(
        origin(fraiseql_db::types::ReadRouting::Any).await,
        "replica",
        "with no routing override, an unpinned relay page is replica-served"
    );
    assert_eq!(
        origin(fraiseql_db::types::ReadRouting::Primary).await,
        "primary",
        "a relay page routed to the primary must not read a replica"
    );

    primary
        .batch_execute(&format!("DROP VIEW IF EXISTS {relay_view};"))
        .await
        .expect("drop the page view");
    bs_cleanup(tag, &standby).await;
}

/// The aggregate twin of [`a_query_routed_to_the_primary_never_reads_a_replica`]: an
/// aggregate with no session variables, read by either entry point, keeps the query's
/// routing.
#[tokio::test]
async fn an_aggregate_routed_to_the_primary_never_reads_a_replica() {
    let tag = "aggregate_routing";
    let standby = bs_fixture(tag).await;
    let adapter = bs_adapter(None, std::time::Duration::from_millis(100)).await;
    let sql = format!("SELECT data->>'origin' AS origin FROM v_rr957_{tag}");

    for exact in [false, true] {
        let origin = |routing| {
            let (adapter, sql) = (&adapter, &sql);
            async move {
                let rows = if exact {
                    adapter.execute_parameterized_aggregate_exact(sql, &[], &[], routing, &[]).await
                } else {
                    adapter
                        .execute_parameterized_aggregate_with_session(sql, &[], &[], routing)
                        .await
                }
                .expect("routed aggregate");
                rows[0]["origin"].as_str().expect("origin marker").to_string()
            }
        };
        // The control: with `any`, the standby serves the aggregate.
        assert_eq!(
            origin(fraiseql_db::types::ReadRouting::Any).await,
            "replica",
            "exact: {exact}: with no routing override, an aggregate is replica-served"
        );
        assert_eq!(
            origin(fraiseql_db::types::ReadRouting::Primary).await,
            "primary",
            "exact: {exact}: an aggregate routed to the primary must not read a replica"
        );
    }

    bs_cleanup(tag, &standby).await;
}

#[tokio::test]
async fn a_query_routed_to_a_replica_ignores_the_read_your_writes_pin() {
    let tag = "pin";
    let standby = bs_fixture(tag).await;
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls:                  vec![standby_db_url()],
                // Long enough that nothing expires during the test.
                pin_after_write:       std::time::Duration::from_mins(5),
                max_lag:               None,
                health_probe_interval: std::time::Duration::from_millis(100),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("pinning adapter should boot");

    // Arm the pin the way the mutation pipeline does.
    test_hooks::mark_write(&adapter);

    assert_eq!(
        bs_read_origin_routed(&adapter, tag, fraiseql_db::types::ReadRouting::Any).await,
        "primary",
        "inside the pin window an unannotated read is primary-served — read-your-writes"
    );
    assert_eq!(
        bs_read_origin_routed(
            &adapter,
            tag,
            fraiseql_db::types::ReadRouting::Replica { max_lag_ms: None }
        )
        .await,
        "replica",
        "read_routing = replica opts out of the pin: the pin exists so a client reads \
         its own writes, and this query has declared that is not what it is for"
    );

    bs_cleanup(tag, &standby).await;
}

#[tokio::test]
async fn a_per_query_lag_budget_overrides_the_servers() {
    let tag = "budget";
    let standby = bs_fixture(tag).await;
    // Server-wide budget generous enough that it alone would keep the standby in
    // rotation; the per-query budget is what has to exclude it.
    let adapter =
        bs_adapter(Some(std::time::Duration::from_mins(5)), std::time::Duration::from_millis(100))
            .await;

    let mut origin = String::new();
    for _ in 0..100 {
        origin = bs_read_origin(&adapter, tag).await;
        if origin == "replica" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(origin, "replica", "under the server's budget, the standby serves reads");

    // Stop replay and write, so the standby holds a measurably older snapshot —
    // still far inside the server's 300 s budget.
    standby
        .simple_query("SELECT pg_wal_replay_pause()")
        .await
        .expect("pause replay");
    rr_admin_connect(&test_db_url())
        .await
        .batch_execute(&format!("INSERT INTO tb_rr957_{tag} VALUES (2, 'after-pause');"))
        .await
        .expect("write past the pause");

    // A query that declares it tolerates only 300 ms must fall to the primary long
    // before the server's budget would have excluded anything.
    let tight = fraiseql_db::types::ReadRouting::Replica {
        max_lag_ms: Some(300),
    };
    let mut routed = String::new();
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        routed = bs_read_origin_routed(&adapter, tag, tight).await;
        if routed == "primary" {
            break;
        }
    }
    assert_eq!(
        routed, "primary",
        "a per-query max_lag_ms must be enforced against the measured lag; ignoring it \
         in favour of the server's looser budget is the override being accepted and \
         dropped"
    );

    // And the server's own budget still holds for everyone else — proving the
    // tighter number came from the annotation and not from a global change.
    assert_eq!(
        bs_read_origin(&adapter, tag).await,
        "replica",
        "an unannotated query keeps the server's budget, which this lag is well inside"
    );

    bs_cleanup(tag, &standby).await;
}

/// Refuse a failover standby that a previous run of
/// [`a_replica_promoted_by_a_failover_stops_serving_reads`] already promoted.
///
/// `pg_promote()` is one-way, so a second run in the same rig finds a plain writable server.
/// Asked through the server's `postgres` database, which every server has: a database
/// created on the primary after the promotion never reached it, and connecting to that one
/// fails with "does not exist", far from the cause.
async fn assert_failover_rig_in_recovery(failover_url: &str) {
    let mut config: tokio_postgres::Config = failover_url.parse().expect("failover standby URL");
    config.dbname("postgres");
    let (client, connection) = config
        .connect(tokio_postgres::NoTls)
        .await
        .expect("admin connection to the failover standby");
    tokio::spawn(connection);
    let in_recovery: bool = client
        .query_one("SELECT pg_is_in_recovery()", &[])
        .await
        .expect("failover standby recovery state")
        .get(0);
    assert!(
        in_recovery,
        "the failover standby is not in recovery — a previous run of this test already \
         promoted it, and promotion is one-way. Re-clone it with `make db-failover-reset` \
         (CI legs start from a fresh container and never hit this)."
    );
}

#[tokio::test]
async fn a_replica_promoted_by_a_failover_stops_serving_reads() {
    // Runs against its own standby — `FAILOVER_STANDBY_DATABASE_URL` — because
    // `pg_promote()` is one-way. Sharing the bounded-staleness standby would make
    // those tests' meaning depend on which one libtest ran first.
    let failover_url = fraiseql_test_support::db::failover_standby_database_url();
    assert_failover_rig_in_recovery(&failover_url).await;
    let tag = "failover";

    let primary = rr_admin_connect(&test_db_url()).await;
    // `pg_is_in_recovery()` cannot be the discriminator here, the way it is for
    // the bounded-staleness tests: after promotion it is false on the *replica*
    // too, so a read served by the promoted server would report "primary" and
    // the assertion would pass while doing exactly the wrong thing. The label is
    // a stored value, and once promoted the replica is writable — so the test
    // can give the two servers genuinely different contents, which is the
    // divergence the promotion causes in the first place.
    primary
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS v_rr957_{tag};
             DROP TABLE IF EXISTS tb_rr957_{tag};
             CREATE TABLE tb_rr957_{tag} (id int PRIMARY KEY, label text NOT NULL);
             INSERT INTO tb_rr957_{tag} VALUES (1, 'shared');
             CREATE VIEW v_rr957_{tag} AS
               SELECT jsonb_build_object(
                 'id', 1,
                 'origin', CASE WHEN pg_is_in_recovery() THEN 'replica' ELSE 'primary' END,
                 'label', (SELECT label FROM tb_rr957_{tag} WHERE id = 1)
               ) AS data;"
        ))
        .await
        .expect("primary fixture DDL");

    let standby = rr_admin_connect(&failover_url).await;
    bs_wait_replayed(&primary, &standby).await;

    // No staleness budget: the point is that a promoted replica stops serving
    // whether or not one is configured. With `max_lag` set, "no measurable lag"
    // would exclude it anyway and the test would prove nothing about promotion.
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            5,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            max_streaming_reads: None,
            read_replicas:       Some(fraiseql_db::postgres::ReadReplicaConfig {
                urls:                  vec![failover_url.clone()],
                pin_after_write:       std::time::Duration::ZERO,
                max_lag:               None,
                health_probe_interval: std::time::Duration::from_millis(100),
            }),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter over the failover standby should boot");

    assert_eq!(
        bs_read_origin(&adapter, tag).await,
        "replica",
        "while it is still a standby, the replica serves reads"
    );

    // A real failover, not a simulated one.
    standby
        .simple_query("SELECT pg_promote(wait => true)")
        .await
        .expect("promote the standby");
    for _ in 0..100 {
        let row = standby.query_one("SELECT pg_is_in_recovery()", &[]).await.expect("recovery");
        if !row.get::<_, bool>(0) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Diverge the two databases, which is now possible precisely because the
    // promoted server accepts writes. Reading `promoted-replica` back can only
    // mean the read was served by it.
    standby
        .batch_execute(&format!(
            "UPDATE tb_rr957_{tag} SET label = 'promoted-replica' WHERE id = 1;"
        ))
        .await
        .expect("write to the promoted replica");

    // The boot health check ran once, before any of this. Only a periodic probe
    // can notice, and noticing has to change the routing: reads from a promoted
    // server diverge from the primary in *both* directions, which is not a
    // staleness a budget could bound.
    let mut label = String::new();
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        label = bs_read_label(&adapter, tag).await;
        if label == "shared" {
            break;
        }
    }
    assert_eq!(
        label, "shared",
        "a replica promoted out of recovery by a failover must stop serving reads; reading \
         `promoted-replica` back means the server answering is a now-independent database, \
         which is the failure a boot-time health check structurally cannot catch"
    );

    // The promoted standby's slot is now inactive and would retain WAL on the
    // primary for the rest of the run.
    primary
        .simple_query("SELECT pg_drop_replication_slot('fraiseql_failover')")
        .await
        .expect("drop the orphaned replication slot");
    primary
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS v_rr957_{tag}; DROP TABLE IF EXISTS tb_rr957_{tag};"
        ))
        .await
        .expect("fixture cleanup");
}

// ========================================================================
// Streaming reads (#958)
// ========================================================================

/// A `data JSONB` view of `rows` sequential items, plus the raw table name so a
/// test can write to it mid-stream.
async fn setup_stream_fixture(adapter: &PostgresAdapter, tag: &str, rows: i32) -> (String, String) {
    let table = format!("tb_stream_{tag}");
    let view = format!("v_stream_{tag}");
    for stmt in [
        format!("DROP VIEW IF EXISTS {view}"),
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (pk BIGSERIAL PRIMARY KEY, data JSONB NOT NULL)"),
        format!(
            "INSERT INTO {table} (data) \
             SELECT jsonb_build_object('n', g) FROM generate_series(1, {rows}) g"
        ),
        format!("CREATE VIEW {view} AS SELECT pk, data FROM {table} ORDER BY pk"),
    ] {
        adapter.execute_raw_query(&stmt).await.expect("apply stream fixture DDL");
    }
    (view, table)
}

async fn drop_stream_fixture(adapter: &PostgresAdapter, tag: &str) {
    let _ = adapter.execute_raw_query(&format!("DROP VIEW IF EXISTS v_stream_{tag}")).await;
    let _ = adapter
        .execute_raw_query(&format!("DROP TABLE IF EXISTS tb_stream_{tag}"))
        .await;
}

/// Every row arrives, in order, across more buffer refills than the pump holds.
///
/// `rows` is deliberately several times `STREAM_BUFFER_ROWS`: a delivery that fit
/// inside one buffer would pass whether or not the consumer's progress ever
/// re-opens the channel, which is the part that makes this bounded rather than
/// merely late.
#[tokio::test]
async fn streaming_read_delivers_every_row_in_order() {
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    let (view, _) = setup_stream_fixture(&adapter, "order", 500).await;

    let stream = adapter
        .stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any)
        .await
        .expect("open the streaming read");
    let got: Vec<i64> = stream
        .map(|r| r.expect("row").into_value()["n"].as_i64().expect("n"))
        .collect()
        .await;

    assert_eq!(got, (1..=500).collect::<Vec<i64>>());
    drop_stream_fixture(&adapter, "order").await;
}

/// Session variables land on the connection that runs the streamed read (#329).
///
/// The view reads `current_setting` itself, so this asserts the variable reached
/// the *streaming* transaction rather than that some connection somewhere had it:
/// a streamed read under RLS that lost its session variables would return another
/// tenant's rows, and would look exactly like a working export.
#[tokio::test]
async fn streaming_read_applies_session_variables() {
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    let view = "v_stream_sessionvar";
    adapter
        .execute_raw_query(&format!(
            "CREATE OR REPLACE VIEW {view} AS SELECT jsonb_build_object('who', \
             current_setting('fraiseql.probe', true)) AS data"
        ))
        .await
        .expect("create session-var probe view");

    let stream = adapter
        .stream_with_projection(
            &ProjectionRequest::new(view),
            &[("fraiseql.probe", "tenant-a")],
            ReadRouting::Any,
        )
        .await
        .expect("open the streaming read");
    let got: Vec<serde_json::Value> = stream.map(|r| r.expect("row").into_value()).collect().await;

    assert_eq!(got, vec![json!({"who": "tenant-a"})]);
    let _ = adapter.execute_raw_query(&format!("DROP VIEW IF EXISTS {view}")).await;
}

/// The delivery is one snapshot: rows written after it starts are not in it.
///
/// This is the property paginated re-execution cannot have at any batch size, and
/// the reason this code exists. The write lands *between* two reads of the same
/// stream, so a second statement would see it and the portal must not.
#[tokio::test]
async fn streaming_read_is_one_snapshot() {
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    let (view, table) = setup_stream_fixture(&adapter, "snapshot", 200).await;

    let mut stream = adapter
        .stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any)
        .await
        .expect("open the streaming read");

    let first = stream.next().await.expect("first row").expect("row");
    assert_eq!(first.into_value()["n"], json!(1));

    // A concurrent writer, on its own connection, appends beyond the fixture.
    adapter
        .execute_raw_query(&format!(
            "INSERT INTO {table} (data) SELECT jsonb_build_object('n', g) \
             FROM generate_series(1000, 1099) g"
        ))
        .await
        .expect("concurrent insert");

    let rest = stream.count().await;
    assert_eq!(
        rest + 1,
        200,
        "the stream must deliver the snapshot it opened with; seeing the 100 rows \
         inserted mid-delivery would mean the read is re-executing, not streaming"
    );
    drop_stream_fixture(&adapter, "snapshot").await;
}

/// Streaming reads are capped below the pool, so exports cannot evict every
/// ordinary request from it.
#[tokio::test]
async fn streaming_reads_are_bounded_by_their_own_slot_count() {
    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            8,
            timeout_secs:        Some(5),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: Some(1),
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter should be created");
    let (view, _) = setup_stream_fixture(&adapter, "bound", 300).await;

    let held = adapter
        .stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any)
        .await
        .expect("first streaming read takes the only slot");

    // The pool has seven free connections, so anything that blocks here is the
    // slot and not the pool.
    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(500),
        adapter.stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any),
    )
    .await;
    assert!(
        blocked.is_err(),
        "a second streaming read must wait for a slot while the first holds the only one"
    );

    drop(held);
    let after = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        adapter.stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any),
    )
    .await
    .expect("the slot must be released when the stream is dropped");
    assert!(after.is_ok(), "the released slot must be usable: {:?}", after.err());

    // Load-bearing: an open streaming read holds ACCESS SHARE on the view for the
    // life of its transaction, so the DDL below waits on it — indefinitely, since
    // nothing else would ever consume this stream.
    drop(after);
    drop_stream_fixture(&adapter, "bound").await;
}

/// Abandoning a stream mid-delivery returns its connection to the pool.
///
/// The pool holds exactly one connection here, so a leaked one is not a slow
/// path — it is every later query failing on the acquisition timeout.
#[tokio::test]
async fn abandoned_stream_returns_its_connection() {
    use futures::StreamExt as _;

    let adapter = PostgresAdapter::with_pool_config(
        &test_db_url(),
        PoolPrewarmConfig {
            min_size:            0,
            max_size:            1,
            timeout_secs:        Some(10),
            search_path:         None,
            tls:                 PostgresTlsConfig::default(),
            read_replicas:       None,
            max_streaming_reads: None,
            vector_scan:         VectorScanConfig::default(),
        },
    )
    .await
    .expect("adapter should be created");

    let view = {
        let seeder = create_test_adapter().await;
        setup_stream_fixture(&seeder, "abandon", 300).await.0
    };

    let mut stream = adapter
        .stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any)
        .await
        .expect("open the streaming read");
    stream.next().await.expect("first row").expect("row");
    drop(stream);

    let rows = adapter
        .execute_where_query(&view, None, Some(1), None, None)
        .await
        .expect("the abandoned stream's connection must come back to the pool");
    assert_eq!(rows.len(), 1);

    let seeder = create_test_adapter().await;
    drop_stream_fixture(&seeder, "abandon").await;
}

/// An open stream has **not** finished reading — the result set is not materialised.
///
/// Every other property here (all the rows, in order, one snapshot, session
/// variables) is equally true of a read that collects into a `Vec` and replays it,
/// which is exactly what the trait's default does and what a wrapping adapter that
/// forgets to forward silently reverts to. The observable difference is that a
/// streamed read is *still running*: its transaction is open and holding
/// `ACCESS SHARE` on the view while the consumer has taken one row.
///
/// So the lock is the assertion. A buffering implementation has no transaction left
/// to hold one.
#[tokio::test]
async fn an_open_streaming_read_still_holds_its_transaction() {
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    let (view, _) = setup_stream_fixture(&adapter, "lockprobe", 500).await;

    let mut stream = adapter
        .stream_with_projection(&ProjectionRequest::new(&view), &[], ReadRouting::Any)
        .await
        .expect("open the streaming read");
    stream.next().await.expect("first row").expect("row");

    let held = adapter
        .execute_raw_query(&format!(
            "SELECT count(*) AS n FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
             WHERE c.relname = '{view}' AND l.mode = 'AccessShareLock'"
        ))
        .await
        .expect("probe pg_locks");
    let n = held[0]["n"].as_i64().expect("lock count");
    assert!(
        n > 0,
        "a streamed read that has delivered one row of 500 must still be reading — no \
         lock on {view} means the result set was materialised and replayed"
    );

    drop(stream);
    drop_stream_fixture(&adapter, "lockprobe").await;
}

/// The column-shaped streaming read decodes the same values its collecting sibling
/// does — the gRPC transport encodes positionally against the declared columns.
#[tokio::test]
async fn streaming_row_query_decodes_typed_columns() {
    use fraiseql_db::{dialect::RowViewColumnType, types::ColumnSpec};
    use futures::StreamExt as _;

    let adapter = create_test_adapter().await;
    let view = "v_stream_rowquery";
    for stmt in [
        format!("DROP VIEW IF EXISTS {view}"),
        format!(
            "CREATE VIEW {view} AS SELECT * FROM (VALUES (1, 'alice'), (2, 'bob')) t(id, name)"
        ),
    ] {
        adapter.execute_raw_query(&stmt).await.expect("row-query fixture DDL");
    }

    let columns = [
        ColumnSpec {
            name:        "id".to_string(),
            column_type: RowViewColumnType::Int32,
        },
        ColumnSpec {
            name:        "name".to_string(),
            column_type: RowViewColumnType::Text,
        },
    ];

    let streamed = adapter
        .stream_row_query(view, &columns, None, Some("id"), None, None)
        .await
        .expect("open the streaming row read");
    let streamed: Vec<_> = streamed.map(|r| r.expect("row")).collect().await;

    let collected = adapter
        .execute_row_query(view, &columns, None, Some("id"), None, None)
        .await
        .expect("collecting row read");

    assert_eq!(format!("{streamed:?}"), format!("{collected:?}"));
    assert_eq!(streamed.len(), 2);

    let _ = adapter.execute_raw_query(&format!("DROP VIEW IF EXISTS {view}")).await;
}

// ========================================================================
// Read statement cache (#1557)
// ========================================================================
//
// Each test owns a one-connection adapter and a TEMP relation on that connection's session,
// so the backend it inspects (`pg_prepared_statements` is per session) is the one its reads
// ran on, and no other test can touch either.

/// A one-connection adapter with a TEMP `rsc_doc (id int, data jsonb)` of three rows.
async fn statement_cache_fixture() -> PostgresAdapter {
    let adapter = PostgresAdapter::with_pool_size(&test_db_url(), 1)
        .await
        .expect("one-connection adapter");
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE TEMP TABLE rsc_doc (id int, data jsonb); \
             INSERT INTO rsc_doc SELECT i, jsonb_build_object('id', i) \
             FROM generate_series(1, 3) i",
        )
        .await
        .unwrap();
    adapter
}

/// The most times any one prepared statement on the adapter's connection has executed.
async fn most_executions_of_one_statement(adapter: &PostgresAdapter) -> i64 {
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT coalesce(max(generic_plans + custom_plans), 0) FROM pg_prepared_statements",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn a_repeated_read_runs_one_prepared_statement() {
    let adapter = statement_cache_fixture().await;
    for _ in 0..5 {
        let rows = adapter
            .execute_where_query("rsc_doc", None, Some(10), None, None)
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
    }
    assert_eq!(most_executions_of_one_statement(&adapter).await, 5);
}

#[tokio::test]
async fn a_repeated_read_with_session_variables_runs_one_prepared_statement() {
    let adapter = statement_cache_fixture().await;
    for _ in 0..5 {
        let rows = adapter
            .execute_where_query_arc_with_session(
                "rsc_doc",
                None,
                Some(10),
                None,
                None,
                &[("app.tenant", "t1")],
                ReadRouting::Any,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 3);
    }
    assert_eq!(most_executions_of_one_statement(&adapter).await, 5);
}

/// `id IN (1, …, n)`: a distinct statement for each n.
fn ids_up_to(n: usize) -> WhereClause {
    WhereClause::Field {
        path:     vec!["id".to_string()],
        operator: WhereOperator::In,
        value:    serde_json::Value::Array((1..=n).map(|i| json!(i)).collect()),
    }
}

/// Assert the adapter's connection holds no more prepared statements than the cap.
async fn assert_statements_held_under_cap(adapter: &PostgresAdapter) {
    let client = adapter.pool().get().await.unwrap();
    let held: i64 = client
        .query_one("SELECT count(*) FROM pg_prepared_statements", &[])
        .await
        .unwrap()
        .get(0);
    // The probe itself is prepared while it runs.
    let cap = i64::try_from(READ_STATEMENT_CACHE_CAP).unwrap();
    assert!(held <= cap + 1, "{held} statements prepared on one connection, cap {cap}");
}

#[tokio::test]
async fn a_client_minting_read_shapes_cannot_grow_the_statement_cache_past_its_cap() {
    let adapter = statement_cache_fixture().await;
    // Exactly one past the cap: the read that must empty the cache rather than grow it is the
    // last one, so the count below sees the boundary, not a later refill.
    for n in 1..=READ_STATEMENT_CACHE_CAP + 1 {
        let rows = adapter
            .execute_where_query("rsc_doc", Some(&ids_up_to(n)), None, None, None)
            .await
            .unwrap();
        assert_eq!(rows.len(), n.min(3));
    }
    assert_statements_held_under_cap(&adapter).await;
}

#[tokio::test]
async fn read_shapes_with_session_variables_cannot_grow_the_statement_cache_past_its_cap() {
    let adapter = statement_cache_fixture().await;
    // Exactly one past the cap: the read that must empty the cache rather than grow it is the
    // last one, so the count below sees the boundary, not a later refill.
    for n in 1..=READ_STATEMENT_CACHE_CAP + 1 {
        let rows = adapter
            .execute_where_query_arc_with_session(
                "rsc_doc",
                Some(&ids_up_to(n)),
                None,
                None,
                None,
                &[("app.tenant", "t1")],
                ReadRouting::Any,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), n.min(3));
    }
    assert_statements_held_under_cap(&adapter).await;
}

/// Change `rsc_doc.data` from `jsonb` to `json` under the adapter's cached read statement: the
/// rows read the same, but a statement prepared before the change returns another type.
async fn change_the_data_column_type(adapter: &PostgresAdapter) {
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute("ALTER TABLE rsc_doc ALTER COLUMN data TYPE json USING data::json")
        .await
        .unwrap();
}

#[tokio::test]
async fn a_read_survives_its_relation_changing_type_under_the_cached_statement() {
    let adapter = statement_cache_fixture().await;
    let read = || adapter.execute_where_query("rsc_doc", None, Some(10), None, None);
    assert_eq!(read().await.unwrap().len(), 3);
    change_the_data_column_type(&adapter).await;
    let rows = read().await.expect("the read after the change");
    assert_eq!(rows.len(), 3);
}

#[tokio::test]
async fn a_read_with_session_variables_survives_its_relation_changing_type() {
    let adapter = statement_cache_fixture().await;
    let read = || {
        adapter.execute_where_query_arc_with_session(
            "rsc_doc",
            None,
            Some(10),
            None,
            None,
            &[("app.tenant", "t1")],
            ReadRouting::Any,
        )
    };
    assert_eq!(read().await.unwrap().len(), 3);
    change_the_data_column_type(&adapter).await;
    let rows = read().await.expect("the read after the change");
    assert_eq!(rows.len(), 3);
}

/// Five reads with three session variables on `adapter`, returning the last read's rows.
async fn read_five_times_with_three_session_variables(
    adapter: &PostgresAdapter,
    view: &str,
) -> std::sync::Arc<Vec<fraiseql_db::types::JsonbValue>> {
    let mut rows = None;
    for _ in 0..5 {
        rows = Some(
            adapter
                .execute_where_query_arc_with_session(
                    view,
                    None,
                    Some(10),
                    None,
                    None,
                    &[("app.a", "1"), ("app.b", "2"), ("app.c", "3")],
                    ReadRouting::Any,
                )
                .await
                .unwrap(),
        );
    }
    rows.unwrap()
}

#[tokio::test]
async fn session_variables_are_set_by_one_prepared_statement_per_request() {
    let adapter = statement_cache_fixture().await;
    read_five_times_with_three_session_variables(&adapter, "rsc_doc").await;
    let executions: Vec<i64> = adapter
        .pool()
        .get()
        .await
        .unwrap()
        .query(
            "SELECT generic_plans + custom_plans FROM pg_prepared_statements \
             WHERE generic_plans + custom_plans > 1 ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    // The read, and the one statement that set all three variables: each ran once a request
    // (this probe, planned once, is filtered out).
    assert_eq!(executions, [5, 5]);
}

#[tokio::test]
async fn every_session_variable_of_a_request_is_visible_to_its_read() {
    let adapter = statement_cache_fixture().await;
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE TEMP VIEW rsc_settings AS SELECT jsonb_build_object( \
               'a', current_setting('app.a', true), \
               'b', current_setting('app.b', true), \
               'c', current_setting('app.c', true)) AS data",
        )
        .await
        .unwrap();
    let rows = read_five_times_with_three_session_variables(&adapter, "rsc_settings").await;
    assert_eq!(rows[0].as_value(), &json!({"a": "1", "b": "2", "c": "3"}));
}

// ========================================================================
// Page first, then detoast each returned row once (#1554)
// ========================================================================
//
// A one-connection adapter over a TEMP `pf_doc` of 30 rows inserted in an order that is not
// their `id` order. Each document carries a ~12 KB `body` of hex text, compressed and stored out
// of line, so detoasting it reads toast blocks.

async fn page_first_fixture() -> PostgresAdapter {
    let adapter = PostgresAdapter::with_pool_size(&test_db_url(), 1)
        .await
        .expect("one-connection adapter");
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .batch_execute(
            "CREATE TEMP TABLE pf_doc (id int NOT NULL UNIQUE, data jsonb NOT NULL); \
             INSERT INTO pf_doc \
               SELECT n, jsonb_build_object( \
                 'id', n, 'grp', n % 3, \
                 'rank', CASE WHEN n % 5 = 0 THEN NULL ELSE n % 7 END, \
                 'body', (SELECT string_agg(md5(n::text || '-' || g::text), '') \
                          FROM generate_series(1, 400) g)) \
               FROM (SELECT (i * 7) % 30 + 1 AS n FROM generate_series(0, 29) i) s; \
             CREATE TEMP TABLE pf_doc_ext (id int NOT NULL UNIQUE, data jsonb NOT NULL); \
             ALTER TABLE pf_doc_ext ALTER COLUMN data SET STORAGE EXTERNAL; \
             INSERT INTO pf_doc_ext SELECT id, data FROM pf_doc; \
             CREATE TEMP SEQUENCE pf_ticks; \
             CREATE FUNCTION pg_temp.pf_tick() RETURNS bigint VOLATILE LANGUAGE sql \
               AS 'SELECT nextval(''pf_ticks'')'; \
             ANALYZE pf_doc; ANALYZE pf_doc_ext",
        )
        .await
        .unwrap();
    adapter
}

/// The template the differential reads, and the reference single `SELECT` it must equal.
const PF_TEMPLATE: &str =
    "jsonb_build_object('id', data->'id', 'grp', data->'grp', 'rank', data->'rank')";

fn page_first_hint(template: &str) -> fraiseql_db::types::SqlProjectionHint {
    fraiseql_db::types::SqlProjectionHint::new(DatabaseType::PostgreSQL, template.to_string(), 0)
        .reading_only_the_document()
}

fn identity_order() -> fraiseql_db::OrderByClause {
    fraiseql_db::OrderByClause::identity("id".to_string(), Some("id".to_string()))
}

#[tokio::test]
async fn a_paged_read_returns_what_the_single_select_returns() {
    use fraiseql_db::{OrderByClause, OrderDirection};
    let adapter = page_first_fixture().await;
    let hint = page_first_hint(PF_TEMPLATE);
    let orders: [(Vec<OrderByClause>, &str); 3] = [
        (vec![identity_order()], "id ASC"),
        (
            vec![
                OrderByClause::new("grp".to_string(), OrderDirection::Asc),
                identity_order(),
            ],
            "data->>'grp' ASC, id ASC",
        ),
        (
            vec![
                OrderByClause::new("rank".to_string(), OrderDirection::Desc),
                identity_order(),
            ],
            "data->>'rank' DESC, id ASC",
        ),
    ];
    let filters = [
        (None, ""),
        (
            Some(WhereClause::Field {
                path:     vec!["grp".to_string()],
                operator: WhereOperator::Eq,
                value:    json!(1),
            }),
            " WHERE (data->>'grp')::numeric = 1",
        ),
    ];
    let pages = [
        (Some(5), None),
        (Some(5), Some(0)),
        (Some(5), Some(10)),
        (Some(5), Some(8)),
        (Some(5), Some(40)),
        (None, Some(7)),
    ];
    for (order, order_sql) in &orders {
        for (filter, where_sql) in &filters {
            for (limit, offset) in pages {
                let served = DatabaseAdapter::execute_with_projection(
                    &adapter,
                    "pf_doc",
                    Some(&hint),
                    filter.as_ref(),
                    limit,
                    offset,
                    Some(order),
                )
                .await
                .unwrap();
                let reference = format!(
                    "SELECT {PF_TEMPLATE} FROM pf_doc{where_sql} ORDER BY {order_sql}{}{}",
                    limit.map_or(String::new(), |l| format!(" LIMIT {l}")),
                    offset.map_or(String::new(), |o| format!(" OFFSET {o}")),
                );
                // The adapter's one connection, taken only for the reference query.
                let expected: Vec<serde_json::Value> = adapter
                    .pool()
                    .get()
                    .await
                    .unwrap()
                    .query(&reference, &[])
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| r.get(0))
                    .collect();
                let served: Vec<&serde_json::Value> = served.iter().map(|r| r.as_value()).collect();
                let expected: Vec<&serde_json::Value> = expected.iter().collect();
                assert_eq!(served, expected, "{reference}");
            }
        }
    }
}

#[tokio::test]
async fn a_page_projects_only_the_rows_it_returns() {
    let adapter = page_first_fixture().await;
    let hint = page_first_hint("jsonb_build_object('id', data->'id', 'tick', pg_temp.pf_tick())");
    let rows = DatabaseAdapter::execute_with_projection(
        &adapter,
        "pf_doc",
        Some(&hint),
        None,
        Some(5),
        Some(10),
        Some(&[identity_order()]),
    )
    .await
    .unwrap();
    let ids: Vec<i64> = rows.iter().map(|r| r.as_value()["id"].as_i64().unwrap()).collect();
    assert_eq!(ids, [11, 12, 13, 14, 15]);
    let ticks: i64 = adapter
        .pool()
        .get()
        .await
        .unwrap()
        .query_one("SELECT pg_sequence_last_value('pf_ticks')", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(ticks, 5, "the ten skipped rows were projected too");
}

/// Toast blocks `relation` has read so far, as this connection's flushed statistics report them.
async fn toast_blocks_read(adapter: &PostgresAdapter, relation: &str) -> i64 {
    let client = adapter.pool().get().await.unwrap();
    // The pending counts of the previous statements reach shared memory when the backend next
    // goes idle; the snapshot is cleared so this read sees them.
    client.query("SELECT pg_stat_force_next_flush()", &[]).await.unwrap();
    client.query("SELECT pg_stat_clear_snapshot()", &[]).await.unwrap();
    client
        .query_one(
            "SELECT coalesce(toast_blks_hit, 0) + coalesce(toast_blks_read, 0) \
             FROM pg_statio_all_tables WHERE relid = $1::text::regclass",
            &[&relation],
        )
        .await
        .unwrap()
        .get(0)
}

/// The toast blocks a five-row page of `relation` reads, and the cost of reading each of those
/// five documents exactly once.
async fn page_and_single_read_toast_blocks(relation: &str) -> (i64, i64) {
    let adapter = page_first_fixture().await;
    // Three extractions from the toasted document: without a detoasted copy, each one reads
    // the whole value from the toast relation again.
    let hint = page_first_hint(
        "jsonb_build_object('id', data->'id', 'grp', data->'grp', 'rank', data->'rank')",
    );

    let before = toast_blocks_read(&adapter, relation).await;
    DatabaseAdapter::execute_with_projection(
        &adapter,
        relation,
        Some(&hint),
        None,
        Some(5),
        Some(10),
        Some(&[identity_order()]),
    )
    .await
    .unwrap();
    let page = toast_blocks_read(&adapter, relation).await - before;

    let before = toast_blocks_read(&adapter, relation).await;
    adapter
        .pool()
        .get()
        .await
        .unwrap()
        .query(
            &format!("SELECT length(data::text) FROM {relation} WHERE id BETWEEN 11 AND 15"),
            &[],
        )
        .await
        .unwrap();
    let once = toast_blocks_read(&adapter, relation).await - before;
    assert!(once > 0, "{relation}'s documents must be stored out of line");
    (page, once)
}

#[tokio::test]
async fn each_returned_row_is_detoasted_once() {
    // Compressed and out of line (the default storage for this document), and out of line
    // uncompressed (`EXTERNAL`): each arm of the copy predicate has a relation of its own.
    for relation in ["pf_doc", "pf_doc_ext"] {
        let (page, once) = page_and_single_read_toast_blocks(relation).await;
        assert_eq!(
            page, once,
            "{relation}: toast blocks read by the page, against one read per row"
        );
    }
}

// ========================================================================
// Objects built as `json`, in selection order (#1563)
// ========================================================================

/// A projection built as `json` (`JSON_OBJECT`) carries the same values as the `jsonb` one it
/// replaced: only key order may differ, so the two are compared as parsed values.
#[tokio::test]
async fn a_projection_built_as_json_carries_the_values_the_jsonb_one_did() {
    use fraiseql_db::projection_generator::{PostgresProjectionGenerator, ProjectionField};
    let adapter = PostgresAdapter::with_pool_size(&test_db_url(), 1)
        .await
        .expect("one-connection adapter");
    let client = adapter.pool().get().await.unwrap();
    client
        .batch_execute(
            r#"CREATE TEMP TABLE json_values (n int, data jsonb);
               INSERT INTO json_values VALUES
                 (1, '{"s": "q\"\\\n é", "nul": null, "b": true, "d": 1.50, "e": 1e3,
                       "big": 12345678901234567890.123, "i": 7, "arr": [1, "x", null],
                       "obj": {"zed": 1, "ab": {"k": [true]}}}'),
                 (2, '{}'),
                 (3, '{"obj": null, "s": ""}');"#,
        )
        .await
        .unwrap();
    let fields = vec![
        ProjectionField::scalar("s"),
        ProjectionField::native("nul"),
        ProjectionField::native("b"),
        ProjectionField::native("d"),
        ProjectionField::native("e"),
        ProjectionField::native("big"),
        ProjectionField::native("i"),
        ProjectionField::composite("arr"),
        ProjectionField::composite_with_sub_fields(
            "obj",
            vec![
                ProjectionField::native("zed"),
                ProjectionField::composite("ab"),
            ],
        ),
    ];
    let built = PostgresProjectionGenerator::new()
        .generate_typed_projection_sql(&fields)
        .unwrap();
    let reference = "jsonb_build_object('s', \"data\"->>'s', 'nul', \"data\"->'nul', \
                     'b', \"data\"->'b', 'd', \"data\"->'d', 'e', \"data\"->'e', \
                     'big', \"data\"->'big', 'i', \"data\"->'i', 'arr', \"data\"->'arr', \
                     'obj', CASE WHEN jsonb_typeof(\"data\"->'obj') = 'object' THEN \
                     jsonb_build_object('zed', \"data\"->'obj'->'zed', 'ab', \"data\"->'obj'->'ab') END)";
    let rows = |sql: String| {
        let client = &client;
        async move {
            client
                .query(&sql, &[])
                .await
                .unwrap()
                .iter()
                .map(|r| r.get::<_, serde_json::Value>(0))
                .collect::<Vec<_>>()
        }
    };
    let as_json = rows(format!("SELECT {built} FROM json_values ORDER BY n")).await;
    let as_jsonb = rows(format!("SELECT {reference} FROM json_values ORDER BY n")).await;
    assert_eq!(as_json.len(), 3);
    assert_eq!(as_json, as_jsonb, "{built}");
}

/// A page counted against its bound (#1314) keeps the document in the order its projection
/// built it, at every depth: the count is appended without a jsonb `||`, which would sort the
/// keys (#1563).
#[tokio::test]
async fn a_counted_page_keeps_its_documents_key_order() {
    use fraiseql_db::traits::{MATCHED_KEY, ProjectionRequest};
    let adapter = page_first_fixture().await;
    // `zz` before `a`, `yy` before `b`: the reverse of jsonb's order at both depths.
    let hint = fraiseql_db::types::SqlProjectionHint::new(
        DatabaseType::PostgreSQL,
        "JSON_OBJECT('zz' VALUE \"data\"->'id', 'a' VALUE JSON_OBJECT('yy' VALUE 1, 'b' VALUE 2 \
         RETURNING json) RETURNING json)"
            .to_string(),
        0,
    );
    let order = [identity_order()];
    let rows = adapter
        .execute_with_projection_arc_with_session(
            &ProjectionRequest {
                view:          "pf_doc",
                projection:    Some(&hint),
                where_clause:  None,
                order_by:      Some(&order),
                limit:         Some(3),
                offset:        None,
                matched_up_to: Some(100),
                source_args:   None,
                decimals:      None,
                scalar_keys:   None,
            },
            &[],
            ReadRouting::Any,
        )
        .await
        .unwrap();
    let first = rows[0].as_value().as_object().unwrap();
    assert_eq!(first.keys().collect::<Vec<_>>(), ["zz", "a", MATCHED_KEY]);
    assert_eq!(first["a"].as_object().unwrap().keys().collect::<Vec<_>>(), ["yy", "b"]);
    assert_eq!(first[MATCHED_KEY], json!(30));
}

/// A projected page read as text is copied knowing the scalar keys the request names: what
/// it noted is what rows built for those keys note of the same text, and it answers for them.
#[tokio::test]
async fn a_page_read_as_text_is_copied_for_the_scalar_keys_it_names() {
    use fraiseql_db::{RawRows, ScalarKind, traits::ProjectionRequest};
    let adapter = page_first_fixture().await;
    let hint = fraiseql_db::types::SqlProjectionHint::new(
        DatabaseType::PostgreSQL,
        "JSON_OBJECT('n' VALUE 1.5, 'm' VALUE 7 RETURNING json)".to_string(),
        0,
    );
    let scalar_keys: [(&[u8], ScalarKind); 2] =
        [(b"m", ScalarKind::Int), (b"n", ScalarKind::Float)];
    let rows = adapter
        .execute_with_projection_raw_with_session(
            &ProjectionRequest {
                view:          "pf_doc",
                projection:    Some(&hint),
                where_clause:  None,
                order_by:      None,
                limit:         Some(2),
                offset:        None,
                matched_up_to: None,
                source_args:   None,
                decimals:      None,
                scalar_keys:   Some(&scalar_keys),
            },
            &[],
            ReadRouting::Any,
        )
        .await
        .unwrap()
        .expect("a projected page is answered as text");
    let mut expected = RawRows::with_scalar_keys(&scalar_keys);
    for i in 0..rows.rows().len() {
        expected.push(rows.row(i).unwrap());
    }
    assert_eq!(rows.rows().len(), 2);
    assert_eq!(rows, expected);
    assert!(!rows.has_wrong_kind_under(&scalar_keys));
    assert!(rows.has_wrong_kind_under(&[(b"n", ScalarKind::Int)]));
}
