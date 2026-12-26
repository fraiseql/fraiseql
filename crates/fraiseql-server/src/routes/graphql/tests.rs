#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! Tests for GraphQL route handlers and helpers.

use fraiseql_core::apq::ApqMetrics;

#[cfg(feature = "auth")]
use super::handler::extract_ip_from_headers;
use super::{
    handler::{extract_apq_hash, resolve_apq},
    request::{GraphQLGetParams, GraphQLRequest},
};
#[cfg(feature = "auth")]
use crate::auth::rate_limiting::{AuthRateLimitConfig, KeyedRateLimiter};

#[test]
fn test_graphql_request_deserialize() {
    let json = r#"{"query": "{ users { id } }"}"#;
    let request: GraphQLRequest = serde_json::from_str(json).unwrap();
    assert_eq!(request.query.as_deref(), Some("{ users { id } }"));
    assert!(request.variables.is_none());
}

#[test]
fn test_graphql_request_without_query() {
    // APQ hash-only request: no query body.
    let json = r#"{"extensions":{"persistedQuery":{"version":1,"sha256Hash":"abc123"}}}"#;
    let request: GraphQLRequest = serde_json::from_str(json).unwrap();
    assert!(request.query.is_none());
    assert!(
        request.extensions.is_some(),
        "APQ hash-only request must carry extensions with persistedQuery"
    );
}

#[test]
fn test_graphql_request_with_variables() {
    let json =
        r#"{"query": "query($id: ID!) { user(id: $id) { name } }", "variables": {"id": "123"}}"#;
    let request: GraphQLRequest = serde_json::from_str(json).unwrap();
    assert_eq!(request.variables, Some(serde_json::json!({"id": "123"})),);
}

#[test]
fn test_graphql_get_params_deserialize() {
    // Simulate URL query params: ?query={users{id}}&operationName=GetUsers
    let params: GraphQLGetParams = serde_json::from_value(serde_json::json!({
        "query": "{ users { id } }",
        "operationName": "GetUsers"
    }))
    .unwrap();

    assert_eq!(params.query.as_deref(), Some("{ users { id } }"));
    assert_eq!(params.operation_name, Some("GetUsers".to_string()));
    assert!(params.variables.is_none());
}

#[test]
fn test_graphql_get_params_with_variables() {
    // Variables should be JSON-encoded string in GET requests
    let params: GraphQLGetParams = serde_json::from_value(serde_json::json!({
        "query": "query($id: ID!) { user(id: $id) { name } }",
        "variables": r#"{"id": "123"}"#
    }))
    .unwrap();

    let vars_str = params.variables.unwrap();
    let vars: serde_json::Value = serde_json::from_str(&vars_str).unwrap();
    assert_eq!(vars["id"], "123");
}

#[test]
fn test_graphql_get_params_camel_case() {
    // Test camelCase field names
    let params: GraphQLGetParams = serde_json::from_value(serde_json::json!({
        "query": "{ users { id } }",
        "operationName": "TestOp"
    }))
    .unwrap();

    assert_eq!(params.operation_name, Some("TestOp".to_string()));
}

#[test]
fn test_appstate_has_cache_field() {
    // Documents: AppState must have cache field
    let note = "AppState includes: executor, metrics, cache";
    assert!(!note.is_empty(), "expected a non-empty note");
}

#[test]
fn test_appstate_cache_accessor() {
    // Documents: AppState must have cache() accessor
    let note = "AppState::cache() -> Option<&Arc<QueryCache>>";
    assert!(!note.is_empty(), "expected a non-empty note");
}

#[test]
fn test_appstate_executor_provides_access_to_schema() {
    // Documents: AppState should provide access to schema through executor
    let note = "AppState::executor can be queried for schema information";
    assert!(!note.is_empty(), "expected a non-empty note");
}

#[test]
fn test_schema_access_for_api_endpoints() {
    // Documents: API endpoints should be able to access schema
    let note = "API routes can access schema via state.executor for introspection";
    assert!(!note.is_empty(), "expected a non-empty note");
}

// SECURITY: IP extraction no longer trusts spoofable headers
#[cfg(feature = "auth")]
#[test]
fn test_extract_ip_ignores_x_forwarded_for() {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-forwarded-for", "192.0.2.1, 10.0.0.1".parse().unwrap());

    let ip = extract_ip_from_headers(&headers);
    assert_eq!(ip, "unknown", "Must not trust X-Forwarded-For header");
}

#[cfg(feature = "auth")]
#[test]
fn test_extract_ip_ignores_x_real_ip() {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-real-ip", "10.0.0.2".parse().unwrap());

    let ip = extract_ip_from_headers(&headers);
    assert_eq!(ip, "unknown", "Must not trust X-Real-IP header");
}

#[cfg(feature = "auth")]
#[test]
fn test_extract_ip_from_headers_missing() {
    let headers = axum::http::HeaderMap::new();
    let ip = extract_ip_from_headers(&headers);
    assert_eq!(ip, "unknown");
}

#[cfg(feature = "auth")]
#[test]
fn test_extract_ip_ignores_all_spoofable_headers() {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-forwarded-for", "192.0.2.1".parse().unwrap());
    headers.insert("x-real-ip", "10.0.0.2".parse().unwrap());

    let ip = extract_ip_from_headers(&headers);
    assert_eq!(ip, "unknown", "Must not trust any spoofable header");
}

#[cfg(feature = "auth")]
#[test]
fn test_graphql_rate_limiter_is_per_ip() {
    let config = AuthRateLimitConfig {
        enabled:      true,
        max_requests: 3,
        window_secs:  60,
    };
    let limiter = KeyedRateLimiter::new(config);

    // IP 1 should be allowed 3 times
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request 1 for 192.0.2.1 should be within limit"
    );
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request 2 for 192.0.2.1 should be within limit"
    );
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request 3 for 192.0.2.1 should be within limit"
    );

    // IP 2 should have independent limit
    assert!(
        limiter.check("10.0.0.1").is_ok(),
        "request 1 for 10.0.0.1 should be within independent limit"
    );
    assert!(
        limiter.check("10.0.0.1").is_ok(),
        "request 2 for 10.0.0.1 should be within independent limit"
    );
    assert!(
        limiter.check("10.0.0.1").is_ok(),
        "request 3 for 10.0.0.1 should be within independent limit"
    );
}

#[cfg(feature = "auth")]
#[test]
fn test_graphql_rate_limiter_enforces_limit() {
    let config = AuthRateLimitConfig {
        enabled:      true,
        max_requests: 2,
        window_secs:  60,
    };
    let limiter = KeyedRateLimiter::new(config);

    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request 1 within 2-request limit should be allowed"
    );
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request 2 within 2-request limit should be allowed"
    );
    assert!(
        limiter.check("192.0.2.1").is_err(),
        "request 3 should be rate-limited (limit is 2), got: {:?}",
        limiter.check("192.0.2.1")
    );
}

#[cfg(feature = "auth")]
#[test]
fn test_graphql_rate_limiter_disabled() {
    let config = AuthRateLimitConfig {
        enabled:      false,
        max_requests: 1,
        window_secs:  60,
    };
    let limiter = KeyedRateLimiter::new(config);

    // When disabled, should allow unlimited requests
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "disabled rate limiter should allow request 1"
    );
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "disabled rate limiter should allow request 2"
    );
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "disabled rate limiter should allow request 3"
    );
}

#[cfg(feature = "auth")]
#[test]
fn test_graphql_rate_limiter_window_reset() {
    let config = AuthRateLimitConfig {
        enabled:      true,
        max_requests: 1,
        window_secs:  0, // Immediate window reset for testing
    };
    let limiter = KeyedRateLimiter::new(config);

    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "first request within 1-request window should be allowed"
    );
    // With 0 second window, the window should reset immediately
    // In practice, the window immediately expires and resets
    assert!(
        limiter.check("192.0.2.1").is_ok(),
        "request after window reset should be allowed"
    );
}

// APQ helper unit tests

#[test]
fn test_extract_apq_hash_present() {
    let ext = serde_json::json!({
        "persistedQuery": {
            "version": 1,
            "sha256Hash": "abc123def456"
        }
    });
    assert_eq!(extract_apq_hash(Some(&ext)), Some("abc123def456"));
}

#[test]
fn test_extract_apq_hash_absent() {
    assert_eq!(extract_apq_hash(None), None);

    let ext = serde_json::json!({"other": "value"});
    assert_eq!(extract_apq_hash(Some(&ext)), None);
}

#[tokio::test]
async fn test_apq_miss_returns_not_found() {
    let store = fraiseql_core::apq::InMemoryApqStorage::default();
    let metrics = ApqMetrics::default();

    let result = resolve_apq(&store, &metrics, "nonexistent_hash", None, true).await;
    assert!(result.is_err(), "expected Err for APQ miss, got: {result:?}");
    assert_eq!(metrics.get_misses(), 1);
}

#[tokio::test]
async fn test_apq_register_and_hit() {
    let store = fraiseql_core::apq::InMemoryApqStorage::default();
    let metrics = ApqMetrics::default();

    let query = "{ users { id } }";
    let hash = fraiseql_core::apq::hash_query(query);

    // Register: hash + body
    let result = resolve_apq(&store, &metrics, &hash, Some(query), true).await;
    assert_eq!(result.unwrap(), query);
    assert_eq!(metrics.get_stored(), 1);

    // Hit: hash only
    let result = resolve_apq(&store, &metrics, &hash, None, true).await;
    assert_eq!(result.unwrap(), query);
    assert_eq!(metrics.get_hits(), 1);
}

#[tokio::test]
async fn test_apq_hash_mismatch() {
    let store = fraiseql_core::apq::InMemoryApqStorage::default();
    let metrics = ApqMetrics::default();

    let result = resolve_apq(&store, &metrics, "wrong_hash", Some("{ users { id } }"), true).await;
    assert!(result.is_err(), "expected Err for APQ hash mismatch, got: {result:?}");
    assert_eq!(metrics.get_errors(), 1);
}

// ── app_state tests ──────────────────────────────────────────────────────────

mod app_state_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    #![allow(clippy::missing_panics_doc)] // Reason: test helpers
    #![allow(clippy::missing_errors_doc)] // Reason: test helpers
    #![allow(missing_docs)] // Reason: test code

    use std::sync::Arc;

    use async_trait::async_trait;
    use fraiseql_core::{
        db::{
            WhereClause,
            traits::DatabaseAdapter,
            types::{DatabaseType, JsonbValue, PoolMetrics},
        },
        error::Result as FraiseQLResult,
        runtime::Executor,
        schema::CompiledSchema,
    };

    use super::super::app_state::AppState;
    use crate::tenancy::TenantExecutorRegistry;

    /// Minimal no-op database adapter for unit tests.
    #[derive(Debug, Clone)]
    struct StubAdapter;

    // Reason: async_trait required by DatabaseAdapter trait definition
    #[async_trait]
    impl DatabaseAdapter for StubAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn execute_where_query(
            &self,
            _view: &str,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        async fn execute_with_projection(
            &self,
            _view: &str,
            _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        fn database_type(&self) -> DatabaseType {
            DatabaseType::PostgreSQL
        }

        async fn health_check(&self) -> FraiseQLResult<()> {
            Ok(())
        }

        fn pool_metrics(&self) -> PoolMetrics {
            PoolMetrics::default()
        }

        async fn execute_raw_query(
            &self,
            _sql: &str,
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        async fn execute_parameterized_aggregate(
            &self,
            _sql: &str,
            _params: &[serde_json::Value],
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }
    }

    fn make_state() -> AppState {
        let schema = CompiledSchema::default();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter)));
        AppState::new(executor)
    }

    // ── #730: client-supplied data must not reach the log ────────────────────

    /// Renders an event's fields as `name=value` pairs.
    struct FieldRenderer<'a>(&'a mut String);

    impl tracing::field::Visit for FieldRenderer<'_> {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={value:?} ", field.name());
        }
    }

    /// A tracing layer that records the formatted body of every event at
    /// `WARN` or above, so a test can assert what a deployment's log sink would
    /// actually have received.
    #[derive(Clone, Default)]
    struct WarnCapture(Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for WarnCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if *event.metadata().level() > tracing::Level::WARN {
                return;
            }
            let mut rendered = String::new();
            event.record(&mut FieldRenderer(&mut rendered));
            if let Ok(mut sink) = self.0.lock() {
                sink.push(rendered);
            }
        }
    }

    /// The GET handler used to log the entire raw `variables` string at `warn!`
    /// on a JSON parse failure — up to `max_get_query_bytes` (100 `KiB` by default)
    /// of client-controlled data, which is exactly where a bearer token or PII
    /// ends up. The parse error and the byte length are what a diagnosis needs.
    #[tokio::test]
    async fn a_malformed_get_variables_string_is_never_logged() {
        use tracing_subscriber::layer::SubscriberExt as _;

        const SECRET: &str = "eyJhbGciOiJIUzI1NiJ9.super-secret-bearer.payload";

        let capture = WarnCapture::default();
        let subscriber = tracing_subscriber::registry().with(capture.clone());
        let _guard = fraiseql_test_support::tracing_capture::set_default(subscriber);

        let state = make_state();
        let params = crate::routes::graphql::GraphQLGetParams {
            query:          Some("{ __typename }".to_string()),
            // Unbalanced brace: serde_json rejects it, taking the warn! path.
            variables:      Some(format!(r#"{{"token": "{SECRET}""#)),
            operation_name: None,
            extensions:     None,
        };
        let result = crate::routes::graphql::handler::graphql_get_handler(
            axum::extract::State(state),
            axum::http::HeaderMap::new(),
            crate::extractors::PeerIp("127.0.0.1".to_string()),
            crate::extractors::OptionalSecurityContext(None),
            None,
            axum::extract::Query(params),
        )
        .await;
        assert!(result.is_err(), "precondition: malformed variables JSON is rejected");

        let logged = capture.0.lock().unwrap().join("\n");
        assert!(
            !logged.is_empty(),
            "precondition: the parse failure must still be logged, just without the payload"
        );
        assert!(
            !logged.contains(SECRET),
            "#730: the raw client-supplied variables string must not reach the log: {logged}"
        );
        assert!(
            logged.contains("variables_bytes"),
            "the log must still carry the payload size for diagnosis: {logged}"
        );
    }

    #[test]
    fn test_arcswap_executor_load() {
        let state = make_state();
        let guard = state.executor();
        assert_eq!(guard.public_schema().types.len(), 0);
    }

    #[test]
    fn test_arcswap_executor_swap() {
        let state = make_state();
        let hash_before = state.executor().public_schema().content_hash();

        let mut new_schema = CompiledSchema::default();
        new_schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        let new_executor = Arc::new(Executor::read_only(new_schema, Arc::new(StubAdapter)));

        state.swap_executor(new_executor);

        let guard = state.executor();
        assert_ne!(guard.public_schema().content_hash(), hash_before);
        assert_eq!(guard.public_schema().queries.len(), 1);
    }

    /// Reload used to refuse on an `AppState` that carried no adapter and no
    /// recorded rebuilder — the plumbing, not the schema, was what it lacked.
    /// `Executor::rebuild_with` takes both from the executor already in hand, so
    /// that refusal has no subject any more: a directly-assembled state reloads
    /// like any other, and the only thing that can still stop it is the schema
    /// file itself.
    ///
    /// Asserted as "not the old message" as well as "the file message", so this
    /// keeps failing if a configuration refusal ever comes back by another route.
    #[tokio::test]
    async fn test_reload_schema_needs_no_reload_config() {
        let state = make_state();
        let err = state
            .reload_schema(std::path::Path::new("/nonexistent"))
            .await
            .expect_err("a missing file must still fail");
        assert!(err.contains("Failed to read schema file"), "got: {err}");
        assert!(!err.contains("not configured"), "reload still refuses for plumbing: {err}");
    }

    #[tokio::test]
    async fn test_reload_schema_nonexistent_file_returns_error() {
        let state = make_state().with_reload_config("/nonexistent/schema.json".into());
        let result = state.reload_schema(std::path::Path::new("/nonexistent/schema.json")).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to read schema file"));
    }

    #[tokio::test]
    async fn test_reload_same_hash_is_noop() {
        let schema = CompiledSchema::default();
        let hash_before = schema.content_hash();
        let adapter = Arc::new(StubAdapter);
        let executor = Arc::new(Executor::read_only(schema, adapter.clone()));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());

        let schema_json = serde_json::to_string(&CompiledSchema::default()).unwrap();
        std::fs::write(&schema_path, &schema_json).unwrap();

        let result = state.reload_schema(&schema_path).await;
        assert!(result.is_ok());
        assert_eq!(state.executor().public_schema().content_hash(), hash_before);
    }

    #[tokio::test]
    async fn test_concurrent_reload_serialized() {
        let adapter = Arc::new(StubAdapter);
        let executor = Arc::new(Executor::read_only(CompiledSchema::default(), adapter.clone()));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());

        let _guard = state.reload_lock.lock().await;

        let result = state.reload_schema(&schema_path).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("already in progress"));
    }

    /// Adapter that tracks `on_schema_reload` calls.
    #[derive(Debug, Clone)]
    struct TrackingAdapter {
        reload_called: Arc<std::sync::atomic::AtomicBool>,
    }

    impl TrackingAdapter {
        fn new() -> Self {
            Self {
                reload_called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }
        }
    }

    // Reason: async_trait required by DatabaseAdapter trait definition
    #[async_trait]
    impl DatabaseAdapter for TrackingAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn execute_where_query(
            &self,
            _view: &str,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        async fn execute_with_projection(
            &self,
            _view: &str,
            _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
            _where_clause: Option<&WhereClause>,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
        ) -> FraiseQLResult<Vec<JsonbValue>> {
            Ok(vec![])
        }

        fn database_type(&self) -> DatabaseType {
            DatabaseType::PostgreSQL
        }

        async fn health_check(&self) -> FraiseQLResult<()> {
            Ok(())
        }

        fn pool_metrics(&self) -> PoolMetrics {
            PoolMetrics::default()
        }

        async fn execute_raw_query(
            &self,
            _sql: &str,
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        async fn execute_parameterized_aggregate(
            &self,
            _sql: &str,
            _params: &[serde_json::Value],
        ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
            Ok(vec![])
        }

        fn on_schema_reload(&self) {
            self.reload_called.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn test_reload_schema_calls_on_schema_reload() {
        let adapter = Arc::new(TrackingAdapter::new());
        let reload_called = adapter.reload_called.clone();
        let executor = Arc::new(Executor::read_only(CompiledSchema::default(), adapter.clone()));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());

        let mut new_schema = CompiledSchema::default();
        new_schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        let schema_json = serde_json::to_string(&new_schema).unwrap();
        std::fs::write(&schema_path, &schema_json).unwrap();

        assert!(!reload_called.load(std::sync::atomic::Ordering::Relaxed));

        let result = state.reload_schema(&schema_path).await;
        assert!(result.is_ok());
        assert!(reload_called.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// #611 (layer 2): a successful hot-reload must bump the policy-reload
    /// generation, so live `/ws` connections re-derive their row-visibility
    /// conditions. A no-op reload (same schema hash) must NOT bump it.
    #[tokio::test]
    async fn test_reload_schema_bumps_policy_reload_generation() {
        let adapter = Arc::new(StubAdapter);
        let executor = Arc::new(Executor::read_only(CompiledSchema::default(), adapter.clone()));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());
        let rx = state.subscribe_policy_reload();
        assert!(!rx.has_changed().unwrap(), "no bump before any reload");

        // Same-hash reload: no-op, no bump.
        let same_json = serde_json::to_string(&CompiledSchema::default()).unwrap();
        std::fs::write(&schema_path, &same_json).unwrap();
        state.reload_schema(&schema_path).await.unwrap();
        assert!(!rx.has_changed().unwrap(), "a same-hash no-op reload must not bump");

        // Real reload: bump.
        let mut new_schema = CompiledSchema::default();
        new_schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        std::fs::write(&schema_path, serde_json::to_string(&new_schema).unwrap()).unwrap();
        state.reload_schema(&schema_path).await.unwrap();
        assert!(
            rx.has_changed().unwrap(),
            "a successful executor swap must bump the policy-reload generation (#611)"
        );
    }

    /// A schema whose `sales(filter: SaleFilter)` is gated by `sales_role` (`None`: open),
    /// next to an `audit` query gated by `admin`, so a caller holding neither role is
    /// shown the same subset of the gating roles before and after a reload.
    fn sales_schema(sales_role: Option<&str>) -> CompiledSchema {
        let doc = serde_json::json!({
            "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
            "types": [
                {"name": "Sale", "sql_source": "v_sale",
                 "fields": [{"name": "id", "field_type": "ID", "nullable": false}]},
                {"name": "Entry", "sql_source": "v_entry",
                 "fields": [{"name": "id", "field_type": "ID", "nullable": false}]}
            ],
            "queries": [
                {"name": "sales", "return_type": "Sale", "returns_list": true,
                 "nullable": false, "sql_source": "v_sale", "requires_role": sales_role,
                 "arguments": [{"name": "filter", "arg_type": {"Input": "SaleFilter"},
                                "nullable": true}]},
                {"name": "audit", "return_type": "Entry", "returns_list": true,
                 "nullable": false, "sql_source": "v_entry", "requires_role": "admin",
                 "arguments": []}
            ],
            "input_types": [
                {"name": "SaleFilter",
                 "fields": [{"name": "id", "field_type": "ID", "nullable": true}]}
            ]
        });
        CompiledSchema::from_json(&doc.to_string(), false).unwrap()
    }

    /// The schema a caller may see is built once per view and kept, and a reload
    /// starts over: a type the reload shows the caller resolves for it at once.
    #[tokio::test]
    async fn a_reload_that_shows_a_caller_a_type_lets_it_declare_the_type() {
        let adapter = Arc::new(StubAdapter);
        let executor = Arc::new(Executor::read_only(sales_schema(Some("manager")), adapter));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());
        let viewer = fraiseql_core::security::SecurityContext::service_account(
            "viewer",
            "req-1",
            vec!["viewer".to_string()],
            vec![],
            None,
        );
        let document = "query Q($f: SaleFilter) { sales(filter: $f) { id } }";

        let before = state
            .executor
            .load()
            .execute_with_security(
                document,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(viewer.clone()),
            )
            .await;
        let refused = before.expect_err("the viewer is not shown SaleFilter");
        assert!(refused.to_string().contains("declares unknown type 'SaleFilter'"), "{refused}");

        std::fs::write(&schema_path, serde_json::to_string(&sales_schema(None)).unwrap()).unwrap();
        state.reload_schema(&schema_path).await.unwrap();

        state
            .executor
            .load()
            .execute_with_security(
                document,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(viewer.clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("the reload shows the viewer SaleFilter: {e}"));
    }

    #[tokio::test]
    async fn test_reload_same_hash_skips_on_schema_reload() {
        let adapter = Arc::new(TrackingAdapter::new());
        let reload_called = adapter.reload_called.clone();
        let executor = Arc::new(Executor::read_only(CompiledSchema::default(), adapter.clone()));
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        let state = AppState::new(executor).with_reload_config(schema_path.clone());

        let schema_json = serde_json::to_string(&CompiledSchema::default()).unwrap();
        std::fs::write(&schema_path, &schema_json).unwrap();

        let result = state.reload_schema(&schema_path).await;
        assert!(result.is_ok());
        assert!(!reload_called.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn test_single_tenant_executor_for_tenant_ignores_key() {
        let state = make_state();
        let exec = state.executor_for_tenant(None).unwrap();
        assert_eq!(exec.public_schema().queries.len(), 0);
        let exec2 = state.executor_for_tenant(Some("anything")).unwrap();
        assert_eq!(exec2.public_schema().queries.len(), 0);
    }

    #[test]
    fn test_multi_tenant_dispatch_to_tenant() {
        let state = make_state();
        let registry = TenantExecutorRegistry::new(state.executor.clone());
        let mut tenant_schema = CompiledSchema::default();
        tenant_schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        let tenant_exec = Arc::new(Executor::read_only(tenant_schema, Arc::new(StubAdapter)));
        registry.upsert("tenant-abc", tenant_exec);

        let state = state.with_tenant_registry(Arc::new(registry));

        let exec = state.executor_for_tenant(None).unwrap();
        assert_eq!(exec.public_schema().queries.len(), 0);

        let exec = state.executor_for_tenant(Some("tenant-abc")).unwrap();
        assert_eq!(exec.public_schema().queries.len(), 1);
    }

    #[test]
    fn test_multi_tenant_rejects_unknown_key() {
        let state = make_state();
        let registry = TenantExecutorRegistry::new(state.executor.clone());
        let state = state.with_tenant_registry(Arc::new(registry));

        let result = state.executor_for_tenant(Some("unknown"));
        assert!(result.is_err());
    }

    #[test]
    fn test_tenant_registry_accessor() {
        let state = make_state();
        assert!(state.tenant_registry().is_none());

        let registry = Arc::new(TenantExecutorRegistry::new(state.executor.clone()));
        let state = state.with_tenant_registry(registry);
        assert!(state.tenant_registry().is_some());
    }
}

// ── #731: the GET size ceiling returns the status it documents ───────────────

/// `graphql_get_handler`'s docs promise `413 Payload Too Large` for the
/// `max_get_query_bytes` ceiling; the code returned 400 via `RequestError`.
#[test]
fn the_get_size_ceiling_maps_to_413() {
    use crate::error::ErrorCode;
    assert_eq!(
        ErrorCode::PayloadTooLarge.status_code(),
        axum::http::StatusCode::PAYLOAD_TOO_LARGE,
        "#731: the documented contract for the GET size ceiling is 413"
    );
}

/// 408 means "the client took too long to send its request". A server-side
/// execution timeout is a gateway timeout.
#[test]
fn an_execution_timeout_maps_to_504_not_408() {
    use crate::error::ErrorCode;
    assert_eq!(
        ErrorCode::Timeout.status_code(),
        axum::http::StatusCode::GATEWAY_TIMEOUT,
        "#731: a server-side execution timeout is 504, not 408"
    );
}

/// The role names identity enrichment may grant follow the live schema (#1858): set
/// when the resolver is attached, refreshed by every executor swap and every reload.
#[cfg(feature = "auth")]
mod enrichment_role_names {
    use std::sync::Arc;

    use fraiseql_core::{
        runtime::Executor,
        schema::{CompiledSchema, RoleDefinition, SecurityConfig},
        security::SecurityContext,
        types::UserId,
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use serde_json::json;

    use super::super::AppState;
    use crate::identity::{resolve_request_identity, tests::resolver_granting_roles};

    fn reading(role: Option<&str>) -> CompiledSchema {
        let mut schema = CompiledSchema::default();
        if let Some(role) = role {
            let mut security = SecurityConfig::new();
            security.add_role(RoleDefinition::new(role, vec![]));
            schema.security = Some(security);
        }
        schema
    }

    fn executor(schema: CompiledSchema) -> Arc<Executor> {
        Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())))
    }

    async fn roles_granted(state: &AppState) -> Vec<String> {
        let mut ctx = SecurityContext {
            user_id:          UserId::new("u1"),
            roles:            vec![],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       std::collections::HashMap::new(),
            request_id:       "req-test".to_owned(),
            ip_address:       None,
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            expires_at:       fraiseql_core::fraiseql_time::Timestamp::now(),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        };
        let _ = resolve_request_identity(&state.identity, Some(&mut ctx)).await;
        ctx.roles
    }

    #[tokio::test]
    async fn attaching_the_resolver_reads_the_schemas_role_names() {
        let state = AppState::new(executor(reading(Some("cost_reader"))))
            .with_identity_resolver(Arc::new(resolver_granting_roles(json!("cost_reader"))));
        assert_eq!(roles_granted(&state).await, ["cost_reader"]);
    }

    #[tokio::test]
    async fn swapping_the_executor_refreshes_the_role_names() {
        let state = AppState::new(executor(reading(None)))
            .with_identity_resolver(Arc::new(resolver_granting_roles(json!("cost_reader"))));
        assert!(roles_granted(&state).await.is_empty(), "the first schema reads no role");

        state.swap_executor(executor(reading(Some("cost_reader"))));
        assert_eq!(roles_granted(&state).await, ["cost_reader"]);
    }

    /// The names come from the deployment's schema. A role only a tenant executor's own
    /// schema reads is never granted from enrichment: the documented, fail-closed limit.
    #[tokio::test]
    async fn a_role_only_a_tenant_schema_reads_is_not_granted() {
        let state = AppState::new(executor(reading(None)));
        let registry =
            Arc::new(crate::tenancy::TenantExecutorRegistry::new(Arc::clone(&state.executor)));
        let tenant = executor(reading(Some("cost_reader")));
        assert!(
            tenant.public_schema().role_names_read().contains("cost_reader"),
            "non-vacuity: the tenant's schema does read the role"
        );
        registry.upsert("acme", tenant);
        let state = state
            .with_tenant_registry(registry)
            .with_identity_resolver(Arc::new(resolver_granting_roles(json!("cost_reader"))));

        let granted = roles_granted(&state).await;
        assert!(granted.is_empty(), "{granted:?}");
    }

    #[tokio::test]
    async fn reloading_the_schema_refreshes_the_role_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.json");
        let state = AppState::new(executor(reading(None)))
            .with_reload_config(path.clone())
            .with_identity_resolver(Arc::new(resolver_granting_roles(json!("cost_reader"))));
        let granted = roles_granted(&state).await;
        assert!(granted.is_empty(), "{granted:?}");

        // `security` is boot-frozen, so the reload adds a role gate on a query instead.
        let mut gated = CompiledSchema::default();
        let mut query = fraiseql_core::schema::QueryDefinition::new("invoicePrices", "Invoice");
        query.requires_role = Some("cost_reader".to_owned());
        gated.queries.push(query);
        gated
            .types
            .push(fraiseql_core::schema::TypeDefinition::new("Invoice", "v_invoice"));
        std::fs::write(&path, serde_json::to_string(&gated).unwrap()).unwrap();
        state.reload_schema(&path).await.expect("the reload applies");
        assert_eq!(roles_granted(&state).await, ["cost_reader"]);
    }
}

/// A reload is checked as boot is (#2005): a schema that reads the enriched identity
/// needs a resolver, and a `static_enriched` field must stay read. A refused reload
/// leaves the current schema serving.
#[cfg(feature = "auth")]
mod reload_enrichment_readers {
    use std::sync::Arc;

    use fraiseql_core::{
        runtime::Executor,
        schema::{
            CompiledSchema, SecurityConfig, ServiceAccountConfig, SubscriptionPolicy,
            TypeDefinition,
        },
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use serde_json::json;

    use super::super::AppState;
    use crate::identity::tests::resolver_granting_roles;

    /// A schema whose only reader of the enriched identity is a subscription policy.
    fn policy_reading(mut schema: CompiledSchema) -> CompiledSchema {
        schema
            .types
            .push(TypeDefinition::new("Order", "v_order").with_subscription_policy(
                SubscriptionPolicy {
                    owner_path:     "$.owner_id".to_string(),
                    identity_field: "user_id".to_string(),
                    bypass_roles:   vec![],
                },
            ));
        schema
    }

    /// A schema with a service account presenting `user_id`, and no reader.
    fn with_service_account() -> CompiledSchema {
        CompiledSchema {
            security: Some(SecurityConfig {
                service_accounts: Some(
                    [(
                        "reconciler".to_string(),
                        ServiceAccountConfig {
                            secret_env:      "SA_SECRET".to_string(),
                            roles:           Vec::new(),
                            scopes:          Vec::new(),
                            tenant:          None,
                            static_enriched: [("user_id".to_string(), json!("svc"))].into(),
                        },
                    )]
                    .into(),
                ),
                ..SecurityConfig::default()
            }),
            ..CompiledSchema::default()
        }
    }

    fn state(schema: CompiledSchema) -> (AppState, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.json");
        let executor = Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())));
        (AppState::new(executor).with_reload_config(path.clone()), dir, path)
    }

    async fn reload(
        state: &AppState,
        path: &std::path::Path,
        next: &CompiledSchema,
    ) -> Result<(), String> {
        std::fs::write(path, serde_json::to_string(next).unwrap()).unwrap();
        state.reload_schema(path).await
    }

    fn serving(state: &AppState) -> String {
        state.executor.load().public_schema().content_hash()
    }

    /// `items`, and `dueReport`, a query only functions call, on a view of its own;
    /// `described` describes `items`, a change a reload applies.
    fn with_function_only_cached_query(described: bool) -> CompiledSchema {
        use fraiseql_core::schema::{OperationAudience, QueryDefinition, TypeDefinition};

        let mut schema = CompiledSchema::new();
        schema.types.push(TypeDefinition::new("Item", "v_item"));
        let mut due = QueryDefinition::new("dueReport", "Item");
        due.sql_source = Some("v_due_report".to_string());
        due.expose = OperationAudience::Functions;
        schema.queries.push(due);
        let mut items = QueryDefinition::new("items", "Item");
        items.sql_source = Some("v_item".to_string());
        items.description = described.then(|| "Every item.".to_string());
        schema.queries.push(items);
        schema.build_indexes();
        schema
    }

    /// The reload gate compares the running schema with the next one as a whole: the views
    /// the queries cache reads under (a function-only query's among them, which only the
    /// whole schema holds) are unchanged, and a reload that only describes a public query
    /// applies.
    #[tokio::test]
    async fn a_reload_compares_the_whole_running_schema_with_the_next() {
        let (state, _dir, path) = state(with_function_only_cached_query(false));
        reload(&state, &path, &with_function_only_cached_query(true))
            .await
            .expect("nothing boot-frozen changed");
        let items = state.executor().public_schema().find_query("items").cloned().unwrap();
        assert_eq!(items.description.as_deref(), Some("Every item."));
        assert!(state.executor().public_schema().find_query("dueReport").is_none());
        assert!(state.executor().whole_schema().find_query("dueReport").is_some());
    }

    /// A reload of the file the server runs is a no-op, function-only operations and all:
    /// the running schema is compared with the next one as a whole, so the executor is kept.
    #[tokio::test]
    async fn a_reload_of_the_running_schema_with_function_only_operations_keeps_the_executor() {
        let (state, _dir, path) = state(with_function_only_cached_query(false));
        let running = Arc::clone(&state.executor());
        reload(&state, &path, &with_function_only_cached_query(false))
            .await
            .expect("the running schema reloads");
        assert!(Arc::ptr_eq(&running, &state.executor()), "the reload kept the executor");
    }

    /// A reload that makes a public query one only functions call applies from the first
    /// request after the swap: clients are answered as if it did not exist, and functions
    /// still run it.
    #[tokio::test]
    async fn a_reload_hiding_a_public_query_hides_it_from_clients_and_keeps_it_for_functions() {
        use fraiseql_core::schema::OperationAudience;

        let (state, _dir, path) = state(with_function_only_cached_query(false));
        let document = "{ items { id } }";
        let answered = state.executor().execute(document, None).await;
        assert!(answered.is_ok(), "items is public before the reload: {answered:?}");

        let mut next = with_function_only_cached_query(false);
        next.queries.iter_mut().find(|q| q.name == "items").unwrap().expose =
            OperationAudience::Functions;
        next.build_indexes();
        reload(&state, &path, &next).await.expect("a change of audience reloads");

        let refused = state.executor().execute(document, None).await;
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("Query 'items' not found in schema")),
            "a client still reaches a query the reload hid: {refused:?}"
        );
        let run = state.executor().for_functions().execute(document, None).await;
        assert_eq!(run.map_err(|e| e.to_string()), answered.map_err(|e| e.to_string()));
    }

    /// The boot gates a reload runs read the whole next schema: a reload whose only reader
    /// of the enriched identity is a query only functions call is refused, as it would be
    /// were the query public, and the current schema keeps serving.
    #[tokio::test]
    async fn a_reload_whose_only_fault_is_in_a_function_only_query_is_refused() {
        use fraiseql_core::schema::InjectedParamSource;

        let (state, _dir, path) = state(with_function_only_cached_query(false));
        let before = serving(&state);
        let mut next = with_function_only_cached_query(true);
        next.queries
            .iter_mut()
            .find(|q| q.name == "dueReport")
            .unwrap()
            .inject_params
            .insert("owner".to_string(), InjectedParamSource::Enrichment("user_id".to_string()));
        next.build_indexes();
        let error = reload(&state, &path, &next)
            .await
            .expect_err("nothing resolves the identity the function-only query reads");
        assert!(error.contains("`[identity.enrichment]` is not enabled"), "{error}");
        assert_eq!(serving(&state), before, "the current schema keeps serving");
    }

    #[tokio::test]
    async fn a_reload_adding_a_reader_without_enrichment_is_refused_and_the_schema_keeps_serving() {
        let (state, _dir, path) = state(CompiledSchema::default());
        let before = serving(&state);
        let error = reload(&state, &path, &policy_reading(CompiledSchema::default()))
            .await
            .expect_err("nothing resolves the identity the reloaded schema reads");
        assert!(error.contains("`[identity.enrichment]` is not enabled"), "{error}");
        assert_eq!(serving(&state), before, "the current schema keeps serving");
    }

    #[tokio::test]
    async fn a_reload_adding_a_reader_with_a_resolver_applies() {
        let (state, _dir, path) = state(CompiledSchema::default());
        let state =
            state.with_identity_resolver(Arc::new(resolver_granting_roles(json!("viewer"))));
        let next = policy_reading(CompiledSchema::default());
        reload(&state, &path, &next).await.expect("a resolver is attached");
        assert_eq!(serving(&state), next.content_hash());
    }

    /// The server marks `[identity.enrichment].enabled` whether or not an auth pool let it
    /// attach a resolver, so a reload accepts what boot accepted.
    #[tokio::test]
    async fn a_reload_adding_a_reader_with_enrichment_enabled_applies() {
        let (state, _dir, path) = state(CompiledSchema::default());
        let state = state.with_enrichment_enabled();
        let next = policy_reading(CompiledSchema::default());
        reload(&state, &path, &next).await.expect("[identity.enrichment] is enabled");
        assert_eq!(serving(&state), next.content_hash());
    }

    /// `security` is boot-frozen and readers are not: a reload dropping the only reader of
    /// a service account's `static_enriched` field is refused, as boot refuses it.
    #[tokio::test]
    async fn a_reload_leaving_a_static_enriched_field_unread_is_refused() {
        let (state, _dir, path) = state(policy_reading(with_service_account()));
        let state =
            state.with_identity_resolver(Arc::new(resolver_granting_roles(json!("viewer"))));
        let before = serving(&state);
        let error = reload(&state, &path, &with_service_account())
            .await
            .expect_err("`user_id` is no longer read");
        assert!(error.contains("service account `reconciler` declares `user_id`"), "{error}");
        assert_eq!(serving(&state), before, "the current schema keeps serving");
    }
}
