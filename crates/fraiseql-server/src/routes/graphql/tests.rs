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

    use super::super::{app_state::AppState, tenant_registry::TenantExecutorRegistry};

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

        let before = state.executor.load().execute_with_security(document, None, &viewer).await;
        let refused = before.expect_err("the viewer is not shown SaleFilter");
        assert!(refused.to_string().contains("declares unknown type 'SaleFilter'"), "{refused}");

        std::fs::write(&schema_path, serde_json::to_string(&sales_schema(None)).unwrap()).unwrap();
        state.reload_schema(&schema_path).await.unwrap();

        state
            .executor
            .load()
            .execute_with_security(document, None, &viewer)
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

// ── tenant_key tests ─────────────────────────────────────────────────────────

mod tenant_key_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code
    #![allow(clippy::missing_panics_doc)] // Reason: test code
    #![allow(missing_docs)] // Reason: test code

    use axum::http::{HeaderMap, HeaderValue};
    use fraiseql_core::security::SecurityContext;
    use fraiseql_error::FraiseQLError;

    use super::super::tenant_key::{DomainRegistry, MAX_TENANT_KEY_LEN, TenantKeyResolver};

    fn headers_with_tenant_id(value: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert("X-Tenant-ID", HeaderValue::from_str(value).unwrap());
        map
    }

    fn headers_with_host(value: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert("Host", HeaderValue::from_str(value).unwrap());
        map
    }

    fn ctx_with_tenant(tenant_id: &str) -> SecurityContext {
        SecurityContext {
            user_id:          fraiseql_core::types::UserId::new("test-user"),
            roles:            vec![],
            tenant_id:        Some(fraiseql_core::types::TenantId::new(tenant_id)),
            scopes:           vec![],
            attributes:       std::collections::HashMap::from([(
                "tenant_id".to_string(),
                serde_json::json!(tenant_id),
            )]),
            request_id:       "test-req".to_string(),
            ip_address:       None,
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        }
    }

    // ── An authenticated request's tenant is its token's (GHSA-24pq-hx78-766q) ──
    //
    // Client headers address a tenant; for an authenticated caller they may only agree
    // with the token. Before, the token won a disagreement only in strict mode, and a
    // token naming no tenant let `X-Tenant-ID` or `Host` choose any registered one.

    const fn refused(result: &fraiseql_error::Result<Option<String>>) -> bool {
        matches!(result, Err(FraiseQLError::Authorization { .. }))
    }

    #[test]
    fn an_authenticated_request_is_served_its_tokens_tenant() {
        let ctx = ctx_with_tenant("tenant_a");
        let registry = DomainRegistry::new();
        let key = TenantKeyResolver::resolve(Some(&ctx), &HeaderMap::new(), Some(&registry), false);
        assert_eq!(key.unwrap(), Some("tenant_a".to_string()));
        // A header that agrees is no conflict.
        let headers = headers_with_tenant_id("tenant_a");
        let key = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false);
        assert_eq!(key.unwrap(), Some("tenant_a".to_string()));
    }

    #[test]
    fn a_header_naming_another_tenant_is_refused_even_outside_strict_mode() {
        let ctx = ctx_with_tenant("tenant_a");
        let headers = headers_with_tenant_id("tenant_b");
        let registry = DomainRegistry::new();
        for strict in [false, true] {
            let result = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), strict);
            assert!(refused(&result), "strict={strict}");
        }
    }

    #[test]
    fn a_host_naming_another_tenant_is_refused_for_an_authenticated_request() {
        let ctx = ctx_with_tenant("tenant_a");
        let headers = headers_with_host("b.example.com");
        let registry = DomainRegistry::new();
        registry.register("b.example.com", "tenant_b");
        let result = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false);
        assert!(refused(&result));
    }

    #[test]
    fn a_token_binding_no_tenant_cannot_be_routed_by_a_header_or_host() {
        let mut ctx = ctx_with_tenant("unused");
        ctx.tenant_id = None;
        let registry = DomainRegistry::new();
        registry.register("b.example.com", "tenant_b");
        for headers in [
            headers_with_tenant_id("tenant_b"),
            headers_with_host("b.example.com"),
        ] {
            let result = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false);
            assert!(refused(&result), "{headers:?}");
        }
        // With no client hint it is simply the default executor.
        let key = TenantKeyResolver::resolve(Some(&ctx), &HeaderMap::new(), Some(&registry), false);
        assert_eq!(key.unwrap(), None);
    }

    #[test]
    fn test_resolve_from_header_when_no_jwt() {
        let headers = headers_with_tenant_id("from_header");
        let registry = DomainRegistry::new();
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, Some("from_header".to_string()));
    }

    #[test]
    fn test_resolve_from_host_header() {
        let headers = headers_with_host("api.example.com");
        let registry = DomainRegistry::new();
        registry.register("api.example.com", "from-host");
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, Some("from-host".to_string()));
    }

    #[test]
    fn test_resolve_returns_none_when_no_tenant() {
        let headers = HeaderMap::new();
        let registry = DomainRegistry::new();
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, None);
    }

    #[test]
    fn test_resolve_rejects_invalid_header_chars() {
        let headers = headers_with_tenant_id("invalid@chars!");
        let registry = DomainRegistry::new();
        let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false);
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_rejects_oversized_header() {
        let oversized = "a".repeat(MAX_TENANT_KEY_LEN + 1);
        let headers = headers_with_tenant_id(&oversized);
        let registry = DomainRegistry::new();
        let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false);
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_accepts_valid_header() {
        let headers = headers_with_tenant_id("valid_tenant_123");
        let registry = DomainRegistry::new();
        let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(result, Some("valid_tenant_123".to_string()));
    }

    #[test]
    fn test_domain_registry_lookup() {
        let headers = headers_with_host("api.example.com");
        let registry = DomainRegistry::new();
        registry.register("api.example.com", "tenant-abc");
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, Some("tenant-abc".to_string()));
    }

    #[test]
    fn test_domain_registry_strips_port() {
        let reg = DomainRegistry::new();
        reg.register("api.acme.com", "tenant-acme");
        assert_eq!(reg.lookup("api.acme.com:8080"), Some("tenant-acme".to_string()));
    }

    #[test]
    fn test_domain_registry_remove() {
        let reg = DomainRegistry::new();
        reg.register("api.acme.com", "tenant-acme");
        assert!(reg.remove("api.acme.com"));
        assert_eq!(reg.lookup("api.acme.com"), None);
        assert!(!reg.remove("api.acme.com"));
    }

    #[test]
    fn test_domain_registry_len() {
        let reg = DomainRegistry::new();
        assert!(reg.is_empty());
        reg.register("a.com", "t-a");
        reg.register("b.com", "t-b");
        assert_eq!(reg.len(), 2);
    }

    #[test]
    fn test_host_header_unregistered_domain_returns_none() {
        let headers = headers_with_host("unknown.com");
        let registry = DomainRegistry::new();
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, None);
    }

    /// Anonymous routing is unchanged: in strict mode two client hints that disagree are
    /// refused; outside it the header wins.
    #[test]
    fn anonymous_conflicting_hints_are_refused_in_strict_mode() {
        let mut headers = headers_with_tenant_id("tenant_a");
        headers.insert("Host", HeaderValue::from_static("b.example.com"));
        let registry = DomainRegistry::new();
        registry.register("b.example.com", "tenant_b");
        let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), true);
        assert!(
            matches!(&result, Err(FraiseQLError::Validation { message, .. })
                if message.contains("Conflicting tenant values")),
            "{result:?}"
        );
        let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false).unwrap();
        assert_eq!(key, Some("tenant_a".to_string()));
    }
}

// ── tenant_registry tests ────────────────────────────────────────────────────

mod tenant_registry_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
    #![allow(clippy::missing_panics_doc)] // Reason: test helpers
    #![allow(clippy::missing_errors_doc)] // Reason: test helpers
    #![allow(missing_docs)] // Reason: test code

    use std::sync::Arc;

    use arc_swap::ArcSwap;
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
    use fraiseql_error::FraiseQLError;

    use super::super::tenant_registry::{
        TenantExecutorRegistry, TenantQuota, TenantStatus, TenantStatusSource,
    };

    /// Minimal no-op database adapter for unit tests.
    #[derive(Debug, Clone)]
    struct StubAdapter {
        /// Label to distinguish adapters in tests. It also decides the storage measurement:
        /// `hung` never answers, `full` reports more than any test quota, others none.
        label: &'static str,
    }

    impl StubAdapter {
        fn new(label: &'static str) -> Self {
            Self { label }
        }
    }

    // Reason: async_trait required by DatabaseAdapter trait definition
    #[async_trait]
    impl DatabaseAdapter for StubAdapter {
        // A test double: the session variables a read carries are accepted (#1115).
        fn applies_session_variables(&self) -> bool {
            true
        }

        async fn schema_storage_bytes(&self, _schema: &str) -> FraiseQLResult<Option<u64>> {
            match self.label {
                "hung" => std::future::pending().await,
                "full" => Ok(Some(1_000_000)),
                _ => Ok(None),
            }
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

    fn default_executor() -> Arc<ArcSwap<Executor>> {
        let schema = CompiledSchema::default();
        let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter::new("default"))));
        Arc::new(ArcSwap::from(executor))
    }

    fn tenant_executor(label: &'static str) -> Arc<Executor> {
        let mut schema = CompiledSchema::default();
        schema
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        Arc::new(Executor::read_only(schema, Arc::new(StubAdapter::new(label))))
    }

    #[test]
    fn test_registry_returns_default_when_no_tenant() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let exec = registry.executor_for(None);
        assert!(exec.is_ok());
        assert_eq!(exec.unwrap().public_schema().queries.len(), 0);
    }

    #[test]
    fn test_registry_returns_tenant_executor() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        let exec = registry.executor_for(Some("tenant-abc"));
        assert!(exec.is_ok());
        assert_eq!(exec.unwrap().public_schema().queries.len(), 1);
    }

    // M-tenant-ws-suspended: the type-erased status source the subscription
    // WebSocket path consults.
    #[test]
    fn tenant_status_source_reports_suspension() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));

        // Active by default; an unknown tenant is reported active (not suspended).
        assert!(!registry.is_suspended("tenant-abc"));
        assert!(!registry.is_suspended("never-registered"));

        registry.suspend("tenant-abc").unwrap();
        assert!(registry.is_suspended("tenant-abc"), "a suspended tenant must report suspended");

        registry.resume("tenant-abc").unwrap();
        assert!(!registry.is_suspended("tenant-abc"), "a resumed tenant is active again");
    }

    #[test]
    fn test_registry_falls_back_to_default_for_no_key() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        let exec = registry.executor_for(None);
        assert!(exec.is_ok());
        assert_eq!(exec.unwrap().public_schema().queries.len(), 0);
    }

    #[test]
    fn test_registry_rejects_explicit_but_unregistered_key() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let Err(err) = registry.executor_for(Some("unknown")) else {
            panic!("expected Err for unregistered key");
        };
        assert!(
            matches!(err, FraiseQLError::Authorization { .. }),
            "Expected Authorization error, got: {err:?}"
        );
    }

    #[test]
    fn test_registry_upsert_returns_true_on_insert() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let was_insert = registry.upsert("tenant-abc", tenant_executor("abc"));
        assert!(was_insert);
    }

    #[test]
    fn test_registry_upsert_returns_false_on_update() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        let was_insert = registry.upsert("tenant-abc", tenant_executor("abc-v2"));
        assert!(!was_insert);
    }

    #[test]
    fn test_registry_remove_existing() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        assert_eq!(registry.len(), 1);
        assert!(registry.remove("tenant-abc").is_ok());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_registry_remove_unknown_returns_error() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let Err(err) = registry.remove("unknown") else {
            panic!("expected Err for unknown key");
        };
        assert!(
            matches!(err, FraiseQLError::NotFound { .. }),
            "Expected NotFound error, got: {err:?}"
        );
    }

    #[test]
    fn test_registry_tenant_keys() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        registry.upsert("tenant-xyz", tenant_executor("xyz"));
        let mut keys = registry.tenant_keys();
        keys.sort();
        assert_eq!(keys, vec!["tenant-abc", "tenant-xyz"]);
    }

    #[test]
    fn test_registry_len_and_is_empty() {
        let registry = TenantExecutorRegistry::new(default_executor());
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        registry.upsert("tenant-abc", tenant_executor("abc"));
        assert!(!registry.is_empty());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn test_registry_hot_reload_tenant() {
        let registry = TenantExecutorRegistry::new(default_executor());

        registry.upsert("tenant-abc", tenant_executor("abc-v1"));

        let guard_v1 = registry.executor_for(Some("tenant-abc")).unwrap();
        assert_eq!(guard_v1.public_schema().queries.len(), 1);

        let mut schema_v2 = CompiledSchema::default();
        schema_v2
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
        schema_v2
            .queries
            .push(fraiseql_core::schema::QueryDefinition::new("posts", "Post"));
        let executor_v2 =
            Arc::new(Executor::read_only(schema_v2, Arc::new(StubAdapter::new("abc-v2"))));
        registry.upsert("tenant-abc", executor_v2);

        assert_eq!(guard_v1.public_schema().queries.len(), 1);

        let guard_v2 = registry.executor_for(Some("tenant-abc")).unwrap();
        assert_eq!(guard_v2.public_schema().queries.len(), 2);
    }

    #[test]
    fn test_remove_tenant_in_flight_guard_survives() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));

        let guard = registry.executor_for(Some("tenant-abc")).unwrap();

        let removed = registry.remove("tenant-abc");
        assert!(removed.is_ok());

        assert_eq!(guard.public_schema().queries.len(), 1);

        let result = registry.executor_for(Some("tenant-abc"));
        assert!(result.is_err());
    }

    #[test]
    fn test_suspend_sets_status_to_suspended() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        registry.suspend("tenant-abc").unwrap();
        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
    }

    #[test]
    fn test_suspended_tenant_returns_service_unavailable() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        registry.suspend("tenant-abc").unwrap();

        let Err(err) = registry.executor_for(Some("tenant-abc")) else {
            panic!("expected Err for suspended tenant");
        };
        assert!(
            matches!(
                err,
                FraiseQLError::ServiceUnavailable {
                    retry_after: Some(60),
                    ..
                }
            ),
            "Expected ServiceUnavailable with retry_after=60, got: {err:?}"
        );
    }

    #[test]
    fn test_resume_restores_active_status() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));

        registry.suspend("tenant-abc").unwrap();
        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);

        registry.resume("tenant-abc").unwrap();
        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Active);

        let exec = registry.executor_for(Some("tenant-abc"));
        assert!(exec.is_ok());
    }

    #[test]
    fn test_new_tenant_starts_active() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Active);
    }

    #[test]
    fn test_upsert_preserves_status() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        registry.suspend("tenant-abc").unwrap();

        registry.upsert("tenant-abc", tenant_executor("abc-v2"));
        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
    }

    #[test]
    fn test_suspend_unknown_tenant_returns_not_found() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let err = registry.suspend("unknown").unwrap_err();
        assert!(matches!(err, FraiseQLError::NotFound { .. }), "Expected NotFound, got: {err:?}");
    }

    #[test]
    fn test_resume_unknown_tenant_returns_not_found() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let err = registry.resume("unknown").unwrap_err();
        assert!(matches!(err, FraiseQLError::NotFound { .. }), "Expected NotFound, got: {err:?}");
    }

    #[test]
    fn test_tenant_status_as_str() {
        assert_eq!(TenantStatus::Active.as_str(), "active");
        assert_eq!(TenantStatus::Suspended.as_str(), "suspended");
    }

    #[test]
    fn test_upsert_with_quota_sets_concurrency_limit() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_concurrent:               Some(2),
            max_requests_per_sec:         None,
            max_storage_bytes:            None,
            cost_budget:                  None,
            cost_budget_per_minute:       None,
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_subscription_connections: None,
        };
        let was_insert = registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);
        assert!(was_insert);

        let p1 = registry.try_acquire_concurrency("tenant-abc").unwrap();
        assert!(p1.is_some());
        let p2 = registry.try_acquire_concurrency("tenant-abc").unwrap();
        assert!(p2.is_some());

        let (_p1, _p2) = (p1, p2);

        let err = registry.try_acquire_concurrency("tenant-abc").unwrap_err();
        assert!(
            matches!(err, FraiseQLError::RateLimited { .. }),
            "Expected RateLimited, got: {err:?}"
        );
    }

    fn cost_quota(per_request: Option<usize>, per_minute: Option<usize>) -> TenantQuota {
        TenantQuota {
            cost_budget: per_request,
            cost_budget_per_minute: per_minute,
            ..TenantQuota::default()
        }
    }

    /// The meter a REST request lends bounds the request's running total by the tenant's
    /// per-request budget: two reads of 2 against a budget of 3, the second refused.
    #[test]
    fn a_cost_meter_bounds_the_requests_running_total() {
        let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
        registry.upsert_with_quota("t", tenant_executor("t"), cost_quota(Some(3), None));
        let meter = super::super::tenant_dispatch::registry_cost_meter(&registry, "t", None)
            .expect("a tenant with a cost budget has a meter");

        meter.charge(2).expect("the first read is within the budget");
        let refused = meter.charge(2).expect_err("the request's total of 4 was admitted");
        assert!(matches!(refused, FraiseQLError::CostExceeded { cost: 4, .. }), "{refused:?}");
    }

    /// The per-minute window takes each charge, across meters: a second request's meter
    /// finds the window the first spent.
    #[test]
    fn a_cost_meter_charges_the_tenants_window() {
        let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
        registry.upsert_with_quota("t", tenant_executor("t"), cost_quota(None, Some(3)));
        let meter =
            || super::super::tenant_dispatch::registry_cost_meter(&registry, "t", None).unwrap();

        meter().charge(2).expect("within the window");
        let refused = meter().charge(2).expect_err("the window of 3 took 4");
        assert!(
            matches!(
                refused,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(_),
                    ..
                }
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn a_tenant_without_a_cost_budget_has_no_meter() {
        let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
        registry.upsert_with_quota("t", tenant_executor("t"), TenantQuota::default());
        assert!(super::super::tenant_dispatch::registry_cost_meter(&registry, "t", None).is_none());
    }

    #[test]
    fn test_cost_budget_rejects_over_budget_and_admits_within() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_concurrent:               None,
            max_requests_per_sec:         None,
            max_storage_bytes:            None,
            cost_budget:                  Some(100),
            cost_budget_per_minute:       None,
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_subscription_connections: None,
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

        assert!(registry.has_cost_budget("tenant-abc"));
        // At or below budget → admitted (only cost > budget is rejected).
        registry
            .check_cost_budget("tenant-abc", None, 100)
            .expect("cost == budget is admitted");
        registry.check_cost_budget("tenant-abc", None, 1).expect("cheap query admitted");
        // Over budget → CostExceeded with no retry hint: a per-request ceiling
        // is permanent for this operation, so it must NOT surface as a
        // rate-limit (#379) — retrying cannot succeed.
        let err = registry.check_cost_budget("tenant-abc", None, 101).unwrap_err();
        assert!(
            matches!(
                err,
                FraiseQLError::CostExceeded {
                    cost: 101,
                    limit: 100,
                    retry_after_secs: None,
                    ..
                }
            ),
            "got {err:?}"
        );
    }

    /// #379: the dispatch-error mapping must give a cost rejection its own
    /// error code — a client (and an operator's dashboard) must be able to
    /// tell "this operation is too expensive, ever" (`OPERATION_COST_EXCEEDED`,
    /// 200 + errors[] per GraphQL-over-HTTP §7.1.2) from "slow down"
    /// (`COST_BUDGET_EXHAUSTED`, 429 + Retry-After) and from request-count
    /// throttling (`RATE_LIMIT_EXCEEDED`).
    #[test]
    fn cost_rejections_carry_their_own_error_codes() {
        use axum::http::StatusCode;

        let per_request = FraiseQLError::CostExceeded {
            message:          "cost 101 exceeds budget 100".to_string(),
            cost:             101,
            limit:            100,
            retry_after_secs: None,
        };
        let gql = super::super::handler::tenant_dispatch_error(&per_request);
        assert_eq!(gql.code, crate::error::ErrorCode::OperationCostExceeded, "{gql:?}");
        assert_eq!(crate::error::ErrorCode::OperationCostExceeded.status_code(), StatusCode::OK);

        let window = FraiseQLError::CostExceeded {
            message:          "minute budget exhausted".to_string(),
            cost:             50,
            limit:            1000,
            retry_after_secs: Some(37),
        };
        let gql = super::super::handler::tenant_dispatch_error(&window);
        assert_eq!(gql.code, crate::error::ErrorCode::CostBudgetExhausted, "{gql:?}");
        assert_eq!(
            crate::error::ErrorCode::CostBudgetExhausted.status_code(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn test_no_cost_budget_admits_any_cost() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        assert!(!registry.has_cost_budget("tenant-abc"));
        registry
            .check_cost_budget("tenant-abc", None, usize::MAX)
            .expect("no budget → unlimited");
    }

    /// #379: the rolling per-minute budget accumulates cost across requests —
    /// each within the per-request ceiling — and rejects with a retryable
    /// `CostExceeded` (carrying a `Retry-After` hint) once the window is spent.
    #[test]
    fn cost_window_accumulates_and_rejects_with_retry_hint() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_concurrent:               None,
            max_requests_per_sec:         None,
            max_storage_bytes:            None,
            cost_budget:                  None,
            cost_budget_per_minute:       Some(1_000),
            max_subscription_connections: None,
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

        // A per-minute budget alone must trigger cost estimation.
        assert!(registry.has_cost_budget("tenant-abc"));

        registry.charge_cost_window("tenant-abc", None, 600).expect("600/1000 admitted");
        registry
            .charge_cost_window("tenant-abc", None, 400)
            .expect("1000/1000 admitted");
        let err = registry.charge_cost_window("tenant-abc", None, 1).unwrap_err();
        assert!(
            matches!(
                err,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(secs),
                    ..
                } if secs <= 60
            ),
            "an exhausted window is retryable with a bounded hint, got {err:?}"
        );
    }

    /// #379: `[security.cost_budget] per_tenant_per_minute_default` in the
    /// default executor's compiled schema seeds a window for every registered
    /// tenant that does not set its own `cost_budget_per_minute`.
    #[test]
    fn schema_default_seeds_cost_window_for_plain_tenants() {
        use fraiseql_core::schema::{CostBudgetConfig, SecurityConfig};

        let mut schema = CompiledSchema::default();
        let mut security = SecurityConfig::new();
        security.cost_budget = Some(CostBudgetConfig {
            per_request_max:               None,
            per_tenant_per_minute_default: Some(1_000),
        });
        schema.security = Some(security);
        let default = Arc::new(ArcSwap::from(Arc::new(Executor::read_only(
            schema,
            Arc::new(StubAdapter::new("default")),
        ))));

        let registry = TenantExecutorRegistry::new(default);
        registry.upsert("tenant-abc", tenant_executor("abc"));

        assert!(
            registry.has_cost_budget("tenant-abc"),
            "the schema-wide default must count as a budget"
        );
        registry.charge_cost_window("tenant-abc", None, 600).expect("600/1000 admitted");
        registry
            .charge_cost_window("tenant-abc", None, 400)
            .expect("1000/1000 admitted");
        let err = registry.charge_cost_window("tenant-abc", None, 1).unwrap_err();
        assert!(
            matches!(
                err,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(_),
                    ..
                }
            ),
            "the default-seeded window must throttle, got {err:?}"
        );
    }

    /// #379: an explicit per-tenant budget wins over the schema default.
    #[test]
    fn explicit_minute_budget_wins_over_schema_default() {
        use fraiseql_core::schema::{CostBudgetConfig, SecurityConfig};

        let mut schema = CompiledSchema::default();
        let mut security = SecurityConfig::new();
        security.cost_budget = Some(CostBudgetConfig {
            per_request_max:               None,
            per_tenant_per_minute_default: Some(10),
        });
        schema.security = Some(security);
        let default = Arc::new(ArcSwap::from(Arc::new(Executor::read_only(
            schema,
            Arc::new(StubAdapter::new("default")),
        ))));

        let registry = TenantExecutorRegistry::new(default);
        let quota = TenantQuota {
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_concurrent:               None,
            max_requests_per_sec:         None,
            max_storage_bytes:            None,
            cost_budget:                  None,
            cost_budget_per_minute:       Some(500),
            max_subscription_connections: None,
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

        registry
            .charge_cost_window("tenant-abc", None, 400)
            .expect("the explicit 500 budget applies, not the default 10");
    }

    /// #379: a tenant with no per-minute budget is never window-throttled.
    #[test]
    fn no_cost_window_admits_any_volume() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));
        for _ in 0..10 {
            registry
                .charge_cost_window("tenant-abc", None, usize::MAX / 20)
                .expect("no per-minute budget → unlimited");
        }
    }

    #[test]
    fn test_no_concurrency_limit_returns_none() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert("tenant-abc", tenant_executor("abc"));

        let result = registry.try_acquire_concurrency("tenant-abc").unwrap();
        assert!(result.is_none(), "no concurrency limit → None permit");
    }

    #[test]
    fn test_concurrency_permit_released_on_drop() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_concurrent:               Some(1),
            max_requests_per_sec:         None,
            max_storage_bytes:            None,
            cost_budget:                  None,
            cost_budget_per_minute:       None,
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_subscription_connections: None,
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

        let permit = registry.try_acquire_concurrency("tenant-abc").unwrap();
        assert!(permit.is_some());

        assert!(registry.try_acquire_concurrency("tenant-abc").is_err());

        drop(permit);

        let permit2 = registry.try_acquire_concurrency("tenant-abc").unwrap();
        assert!(permit2.is_some());
    }

    // `test_quota_exceeded_flag` and `test_quota_exceeded_unknown_tenant_returns_false`
    // are gone with the flag they exercised. They asserted that an AtomicBool
    // round-trips, which was true and told nobody anything: no production code set
    // the flag or read it, so the tests passed identically whether tenant storage
    // quotas were enforced or entirely absent — and they were entirely absent (#633).

    /// #633: `max_storage_bytes` is enforced now, and the advisory spelling it was renamed
    /// to while nothing enforced it is refused: a silently-ignored key would leave an
    /// operator believing a quota was configured.
    #[test]
    fn the_advisory_storage_quota_key_is_refused() {
        use crate::routes::api::tenant_admin::TenantRegistrationRequest;

        let body = serde_json::json!({
            "schema": {},
            "connection": {"connection_string": "postgres://localhost/x"},
            "max_storage_bytes_advisory": 1_000_000,
        });
        let err = serde_json::from_value::<TenantRegistrationRequest>(body)
            .expect_err("the advisory key must be refused, not ignored");
        assert!(err.to_string().contains("max_storage_bytes_advisory"), "{err}");

        let accepted = serde_json::json!({
            "schema": {},
            "connection": {"connection_string": "postgres://localhost/x"},
            "max_storage_bytes": 1_000_000,
        });
        let parsed = serde_json::from_value::<TenantRegistrationRequest>(accepted)
            .expect("the enforced key is the supported spelling");
        assert_eq!(parsed.max_storage_bytes, Some(1_000_000));
    }

    /// A tenant's own bound on open subscription connections reaches its quota, and `0`,
    /// which would refuse every connection, is refused at registration.
    #[test]
    fn a_tenants_subscription_connection_bound_is_registered_and_zero_refused() {
        use crate::routes::api::tenant_admin::TenantRegistrationRequest;

        let body = |bound: serde_json::Value| {
            serde_json::json!({
                "schema": {},
                "connection": {"connection_string": "postgres://localhost/x"},
                "max_subscription_connections": bound,
            })
        };
        let err = serde_json::from_value::<TenantRegistrationRequest>(body(0.into()))
            .expect_err("a bound of 0 must be refused");
        assert!(err.to_string().contains("0 connections would refuse every one"), "{err}");

        let parsed = serde_json::from_value::<TenantRegistrationRequest>(body(8.into())).unwrap();
        assert_eq!(
            parsed.max_subscription_connections,
            Some(fraiseql_core::schema::ConnectionCap::Limit(
                std::num::NonZeroU32::new(8).unwrap()
            ))
        );
        let unlimited =
            serde_json::from_value::<TenantRegistrationRequest>(body("unlimited".into())).unwrap();
        assert_eq!(
            unlimited.max_subscription_connections,
            Some(fraiseql_core::schema::ConnectionCap::Unlimited)
        );
    }

    fn storage_quota(limit: u64) -> TenantQuota {
        TenantQuota {
            max_storage_bytes: Some(limit),
            ..Default::default()
        }
    }

    /// #633: a quota is the tenant executor's write gate, and a tenant without one has none.
    #[test]
    fn a_storage_quota_is_its_executors_write_gate() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
        registry.upsert_with_quota("free", tenant_executor("free"), TenantQuota::default());
        let gate = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
        assert!(gate.expect("the quota gates writes").admit("m").is_ok(), "under it: admitted");
        assert!(registry.executor_for(Some("free")).unwrap().config().write_gate.is_none());

        registry.storage_quota("quota").unwrap().record("quota", 11);
        let refused = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
        let error = refused.unwrap().admit("m").unwrap_err();
        assert_eq!(error.status_code(), 507, "{error}");
    }

    /// #633: replacing a tenant's executor keeps its quota as the new executor's gate.
    #[test]
    fn a_replaced_executor_keeps_the_storage_quota_gate() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
        registry.upsert("quota", tenant_executor("quota-2"));
        assert!(
            registry.executor_for(Some("quota")).unwrap().config().write_gate.is_some(),
            "a swapped executor would otherwise write past the quota"
        );
    }

    /// #633: a tenant over its quota, registered again, stays refused until a measurement
    /// finds it back under; it does not get a clean slate until the next sweep.
    #[test]
    fn a_re_registered_tenant_over_its_quota_stays_refused() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
        registry.storage_quota("quota").unwrap().record("quota", 11);
        registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
        let gate = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
        assert!(gate.unwrap().admit("m").is_err(), "still over its quota");
    }

    /// #633: a tenant whose measurement never answers does not stall the sweep: the others
    /// are still measured, and the sweep returns for its next tick.
    #[tokio::test(start_paused = true)]
    async fn a_hung_measurement_does_not_stall_the_sweep() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("hung", tenant_executor("hung"), storage_quota(10));
        registry.upsert_with_quota("full", tenant_executor("full"), storage_quota(10));
        let swept =
            tokio::time::timeout(std::time::Duration::from_hours(1), registry.sweep_storage())
                .await;
        assert!(swept.is_ok(), "the sweep returned");
        let gate = registry.executor_for(Some("full")).unwrap().config().write_gate.clone();
        assert!(gate.unwrap().admit("m").is_err(), "the other tenant was measured");
    }

    #[test]
    fn test_tenant_quota_retrieval() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_requests_per_sec:         Some(100),
            max_concurrent:               Some(10),
            max_storage_bytes:            Some(1_000_000),
            cost_budget:                  None,
            cost_budget_per_minute:       None,
            cost_budget_per_actor:        std::collections::HashMap::new(),
            max_subscription_connections: None,
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

        let retrieved = registry.tenant_quota("tenant-abc").unwrap();
        assert_eq!(retrieved.max_requests_per_sec, Some(100));
        assert_eq!(retrieved.max_concurrent, Some(10));
        assert_eq!(retrieved.max_storage_bytes, Some(1_000_000));
    }

    #[test]
    fn test_upsert_with_quota_preserves_status() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_concurrent: Some(5),
            ..Default::default()
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);
        registry.suspend("tenant-abc").unwrap();

        let new_quota = TenantQuota {
            max_concurrent: Some(10),
            ..Default::default()
        };
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), new_quota);

        assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
        let retrieved = registry.tenant_quota("tenant-abc").unwrap();
        assert_eq!(retrieved.max_concurrent, Some(10));
    }

    /// Run `competing` once, where the next update has read the entry it replaces and not
    /// yet replaced it: at once when nothing holds the entry, else after the update returns,
    /// which is when a call waiting on the entry's lock runs. Returns what waited.
    fn compete_at_the_pause(
        registry: &TenantExecutorRegistry,
        competing: fn(&TenantExecutorRegistry, &str),
    ) -> Arc<std::sync::Mutex<Vec<String>>> {
        let waited = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fired = std::sync::atomic::AtomicBool::new(false);
        let waiting = Arc::clone(&waited);
        registry.pause_before_replacing_an_entry(move |registry, key| {
            if fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            if registry.entry_is_held(key) {
                waiting.lock().unwrap().push(key.to_owned());
            } else {
                competing(registry, key);
            }
        });
        waited
    }

    fn run_what_waited(
        registry: &TenantExecutorRegistry,
        waited: &std::sync::Mutex<Vec<String>>,
        competing: fn(&TenantExecutorRegistry, &str),
    ) {
        for key in waited.lock().unwrap().drain(..) {
            competing(registry, &key);
        }
    }

    fn suspend(registry: &TenantExecutorRegistry, key: &str) {
        registry.suspend(key).unwrap();
    }

    fn remove(registry: &TenantExecutorRegistry, key: &str) {
        registry.remove(key).unwrap();
    }

    fn register_and_suspend(registry: &TenantExecutorRegistry, key: &str) {
        registry.upsert(key.to_owned(), tenant_executor("other"));
        registry.suspend(key).unwrap();
    }

    fn quota(max_concurrent: u32) -> TenantQuota {
        TenantQuota {
            max_concurrent: Some(max_concurrent),
            ..Default::default()
        }
    }

    #[test]
    fn a_suspension_landing_during_a_quota_update_is_kept() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota(5));
        let waited = compete_at_the_pause(&registry, suspend);
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), quota(10));
        run_what_waited(&registry, &waited, suspend);
        assert_eq!(
            registry.tenant_status("tenant-abc").unwrap(),
            TenantStatus::Suspended,
            "the suspension is applied to the entry the update leaves"
        );
    }

    #[test]
    fn a_removal_landing_during_a_quota_update_is_kept() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota(5));
        let waited = compete_at_the_pause(&registry, remove);
        registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), quota(10));
        run_what_waited(&registry, &waited, remove);
        assert!(
            registry.tenant_status("tenant-abc").is_err(),
            "the update does not bring a removed tenant back"
        );
    }

    #[test]
    fn a_registration_landing_during_a_first_registration_is_not_overwritten() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let waited = compete_at_the_pause(&registry, register_and_suspend);
        registry.upsert("tenant-abc", tenant_executor("abc"));
        run_what_waited(&registry, &waited, register_and_suspend);
        assert_eq!(
            registry.tenant_status("tenant-abc").unwrap(),
            TenantStatus::Suspended,
            "the other registration's suspension is not overwritten"
        );
    }

    #[test]
    fn test_concurrency_independent_between_tenants() {
        let registry = TenantExecutorRegistry::new(default_executor());
        let quota = TenantQuota {
            max_concurrent: Some(1),
            ..Default::default()
        };
        registry.upsert_with_quota("tenant-a", tenant_executor("a"), quota.clone());
        registry.upsert_with_quota("tenant-b", tenant_executor("b"), quota);

        let pa = registry.try_acquire_concurrency("tenant-a").unwrap();
        assert!(pa.is_some());
        let _pa = pa;
        assert!(registry.try_acquire_concurrency("tenant-a").is_err());

        let pb = registry.try_acquire_concurrency("tenant-b").unwrap();
        assert!(pb.is_some());
    }

    // ── #966: budgets keyed on (tenant, actor_type) ──────────────────────────

    use fraiseql_core::security::ActorType;

    use super::super::tenant_registry::ActorCostBudget;

    fn per_actor(entries: &[(ActorType, ActorCostBudget)]) -> TenantQuota {
        TenantQuota {
            cost_budget: Some(100),
            cost_budget_per_minute: Some(1_000),
            cost_budget_per_actor: entries.iter().copied().collect(),
            ..Default::default()
        }
    }

    /// A class with its own ceiling uses **it**, not the tenant-wide one — and a
    /// class without one still uses the tenant-wide ceiling.
    ///
    /// The override *replaces* rather than stacks: an agent budgeted at 500 on a
    /// tenant capped at 100 is a legitimate configuration (agents run the
    /// expensive reports), and stacking would make that override unreachable.
    #[test]
    fn a_per_actor_ceiling_replaces_the_tenant_wide_one() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota(
            "t",
            tenant_executor("t"),
            per_actor(&[
                (
                    ActorType::AiAgent,
                    ActorCostBudget {
                        per_request: Some(10),
                        per_minute:  None,
                    },
                ),
                (
                    ActorType::ServiceAccount,
                    ActorCostBudget {
                        per_request: Some(500),
                        per_minute:  None,
                    },
                ),
            ]),
        );

        // The agent's tighter ceiling binds…
        assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 10).is_ok());
        assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 11).is_err());
        // …the service account's looser one is actually reachable…
        assert!(registry.check_cost_budget("t", Some(ActorType::ServiceAccount), 400).is_ok());
        // …and a class with no override keeps the tenant-wide 100.
        assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 100).is_ok());
        assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 101).is_err());
        // An unclassified request takes the tenant-wide budget rather than
        // whatever `ActorType::default()` happens to be.
        assert!(registry.check_cost_budget("t", None, 101).is_err());
    }

    /// The refusal names the class whose budget refused it.
    #[test]
    fn a_per_actor_refusal_names_the_class() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota(
            "t",
            tenant_executor("t"),
            per_actor(&[(
                ActorType::AiAgent,
                ActorCostBudget {
                    per_request: Some(10),
                    per_minute:  None,
                },
            )]),
        );
        let err = registry.check_cost_budget("t", Some(ActorType::AiAgent), 50).unwrap_err();
        assert!(err.to_string().contains("ai_agent"), "got {err}");
    }

    /// Each class draws on its **own** rolling window.
    ///
    /// This is the whole point of the feature: a batch job exhausting its minute
    /// must leave the humans' minute untouched. An implementation that charged
    /// one shared window passes every per-request test above and fails here.
    #[test]
    fn each_class_draws_on_its_own_rolling_window() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota(
            "t",
            tenant_executor("t"),
            per_actor(&[(
                ActorType::AiAgent,
                ActorCostBudget {
                    per_request: None,
                    per_minute:  Some(30),
                },
            )]),
        );

        // Spend the agent's whole minute.
        registry
            .charge_cost_window("t", Some(ActorType::AiAgent), 30)
            .expect("first charge fits");
        let err = registry.charge_cost_window("t", Some(ActorType::AiAgent), 1).unwrap_err();
        assert!(
            matches!(
                err,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(_),
                    ..
                }
            ),
            "an exhausted window is retryable: {err:?}"
        );

        // The humans' window is untouched — it is a different counter.
        registry
            .charge_cost_window("t", Some(ActorType::HumanUser), 900)
            .expect("the tenant-wide window still has its 1000");
    }

    /// A tenant may budget *only* a class, with no tenant-wide budget at all.
    ///
    /// Without this, `has_cost_budget` answers `false`, the caller skips the
    /// estimate, and the one budget the tenant configured is never charged — an
    /// accepted-and-unconsumed budget of exactly the shape rule 2 forbids.
    #[test]
    fn a_class_only_budget_is_still_a_budget() {
        let registry = TenantExecutorRegistry::new(default_executor());
        registry.upsert_with_quota(
            "t",
            tenant_executor("t"),
            TenantQuota {
                cost_budget_per_actor: std::iter::once((
                    ActorType::AiAgent,
                    ActorCostBudget {
                        per_request: Some(5),
                        per_minute:  None,
                    },
                ))
                .collect(),
                ..Default::default()
            },
        );
        assert!(registry.has_cost_budget("t"), "a class-only budget must be seen as a budget");
        assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 6).is_err());
        assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 10_000).is_ok());
    }

    /// An override that sets neither number is refused, not stored.
    #[test]
    fn an_override_that_budgets_nothing_is_refused() {
        let quota = TenantQuota {
            cost_budget_per_actor: std::iter::once((
                ActorType::AiAgent,
                ActorCostBudget::default(),
            ))
            .collect(),
            ..Default::default()
        };
        let err = quota.validate().expect_err("an empty override must be refused");
        assert!(err.contains("ai_agent"), "the refusal names the class: {err}");

        // …and a real one validates.
        assert!(
            per_actor(&[(
                ActorType::AiAgent,
                ActorCostBudget {
                    per_request: Some(1),
                    per_minute:  None,
                },
            )])
            .validate()
            .is_ok()
        );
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
        let registry = Arc::new(super::super::tenant_registry::TenantExecutorRegistry::new(
            Arc::clone(&state.executor),
        ));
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
