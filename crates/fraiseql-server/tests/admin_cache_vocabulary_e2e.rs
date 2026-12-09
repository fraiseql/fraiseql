#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
#![allow(clippy::missing_panics_doc)] // Reason: test functions, panics are expected
#![allow(missing_docs)] // Reason: test code does not require documentation
//! #941 — the admin API's three cache endpoints must agree with each other.
//!
//! The issue is a three-curl repro against a live server with `cache_enabled = true`
//! and no Arrow Flight cache:
//!
//! ```text
//! GET  /api/v1/admin/config       → {"cache_enabled":"true","cache_status":"active"}
//! GET  /api/v1/admin/cache/stats  → {"cache_enabled":false,"message":"Cache is not configured"}
//! POST /api/v1/admin/cache/clear  → 500 {"error":"… Cache not configured"}
//! ```
//!
//! Two caches shared one vocabulary: `config` reported the query result cache (the one
//! serving GraphQL), while `stats` and `clear` could see only the Arrow Flight cache.
//! An operator following runbook 04 got a 500 from an endpoint whose sibling said the
//! cache was active.
//!
//! This runs the same three requests through `serve_on_listener` — the shipped entry
//! point — and additionally proves the clear is *real*: a warmed entry is gone
//! afterwards, observed as an adapter call, not as a success message.
//!
//! **Execution engine:** in-memory (no database required)
//! **Infrastructure:** none
//! **Parallelism:** safe (ephemeral port per test)
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use fraiseql_core::{
    db::{
        DatabaseAdapter, DatabaseType, WhereClause,
        types::{JsonbValue, OrderByClause, PoolMetrics},
    },
    error::Result as FraiseQLResult,
    schema::{CompiledSchema, QueryDefinition, SqlProjectionHint, TypeDefinition},
};
use fraiseql_server::{Server, server_config::ServerConfig};

const ADMIN_TOKEN: &str = "an-admin-token-that-is-long-enough";

/// Counts every query that reaches the database.
#[derive(Debug, Clone)]
struct CountingAdapter {
    calls: Arc<AtomicU64>,
}

#[async_trait]
impl DatabaseAdapter for CountingAdapter {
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
        _order_by: Option<&[OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![JsonbValue::new(serde_json::json!({"id": 1}))])
    }

    async fn execute_with_projection(
        &self,
        _view: &str,
        _projection: Option<&SqlProjectionHint>,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![JsonbValue::new(serde_json::json!({"id": 1}))])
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
    ) -> FraiseQLResult<Vec<HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> FraiseQLResult<Vec<HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }
}

// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait::async_trait]
impl fraiseql_core::db::traits::Writer for CountingAdapter {
    async fn execute_write(
        &self,
        request: &fraiseql_core::db::traits::WriteRequest<'_>,
        gate: fraiseql_core::db::traits::MutationRowGate<'_>,
    ) -> std::result::Result<
        Vec<std::collections::HashMap<String, serde_json::Value>>,
        fraiseql_core::error::FraiseQLError,
    > {
        let _ = (request, gate);
        Err(fraiseql_core::error::FraiseQLError::Unsupported {
            message: "this test double does not write".to_string(),
        })
    }
}

/// One cacheable query over `v_price`, backing the `Price` type.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::default();
    schema.types.push(TypeDefinition::new("Price", "v_price"));
    let mut query = QueryDefinition::new("prices", "Price");
    query.sql_source = Some("v_price".to_string());
    query.cache_ttl_seconds = Some(300);
    schema.queries.push(query);
    schema
}

fn admin_config() -> ServerConfig {
    ServerConfig {
        cache_enabled: true,
        admin_api_enabled: true,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        // #874: production validate() refuses cors_enabled = true with empty origins
        cors_enabled: false,
        ..ServerConfig::default()
    }
}

struct Client {
    port: u16,
    http: reqwest::Client,
}

impl Client {
    async fn get_json(&self, path: &str) -> serde_json::Value {
        self.http
            .get(format!("http://127.0.0.1:{}{path}", self.port))
            .header("Authorization", format!("Bearer {ADMIN_TOKEN}"))
            .send()
            .await
            .expect("GET")
            .json()
            .await
            .expect("JSON body")
    }

    async fn post_json(&self, path: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        let resp = self
            .http
            .post(format!("http://127.0.0.1:{}{path}", self.port))
            .header("Authorization", format!("Bearer {ADMIN_TOKEN}"))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .expect("POST");
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(serde_json::Value::Null))
    }

    async fn graphql(&self, query: &str) -> serde_json::Value {
        self.http
            .post(format!("http://127.0.0.1:{}/graphql", self.port))
            .header("Content-Type", "application/json")
            .body(serde_json::json!({ "query": query }).to_string())
            .send()
            .await
            .expect("POST /graphql")
            .json()
            .await
            .expect("JSON body")
    }
}

/// Find the `caches[]` entry for one cache name.
fn cache_entry<'a>(data: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    data["caches"]
        .as_array()
        .unwrap_or_else(|| panic!("response must carry a caches array; got: {data}"))
        .iter()
        .find(|c| c["cache"] == name)
        .unwrap_or_else(|| panic!("no `{name}` entry in: {data}"))
}

#[tokio::test]
async fn the_three_admin_cache_endpoints_agree() {
    let calls = Arc::new(AtomicU64::new(0));
    let adapter = CountingAdapter {
        calls: Arc::clone(&calls),
    };

    let server = Server::new(admin_config(), schema(), Arc::new(adapter), None)
        .await
        .expect("Server::new");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = Client {
        port,
        http: reqwest::Client::new(),
    };

    // curl 1 — config says the cache is active.
    let config = client.get_json("/api/v1/admin/config").await;
    assert_eq!(
        config["data"]["config"]["cache_enabled"], "true",
        "precondition: config must report the cache active; got: {config}"
    );
    assert_eq!(config["data"]["config"]["cache_status"], "active");

    // curl 2 — stats must agree. This is the assertion the issue is about: it used to
    // answer `cache_enabled: false, "Cache is not configured"` on this exact server.
    let stats = client.get_json("/api/v1/admin/cache/stats").await;
    let result_cache = cache_entry(&stats["data"], "query_result");
    assert_eq!(
        result_cache["configured"], true,
        "stats must see the cache config reports active (#941); got: {stats}"
    );

    // Warm one entry, and prove it is warm by the adapter count.
    let body = client.graphql("query { prices { id } }").await;
    assert!(body.get("data").is_some(), "the query must succeed; got: {body}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "first query reaches the adapter");
    let _ = client.graphql("query { prices { id } }").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "second query is served from cache");

    let stats = client.get_json("/api/v1/admin/cache/stats").await;
    assert_eq!(
        cache_entry(&stats["data"], "query_result")["entries_count"],
        1,
        "stats must count the warmed entry; got: {stats}"
    );

    // curl 3 — clear must succeed AND actually clear. `entries_cleared` is a claim;
    // the adapter count is the evidence.
    let (status, cleared) = client
        .post_json("/api/v1/admin/cache/clear", serde_json::json!({"scope": "all"}))
        .await;
    assert_eq!(
        status, 200,
        "clear must not 500 on a server whose cache is active; got: {cleared}"
    );
    assert_eq!(
        cache_entry(&cleared["data"], "query_result")["entries_cleared"],
        1,
        "clear must report the entry it dropped; got: {cleared}"
    );

    let _ = client.graphql("query { prices { id } }").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "after a clear the next query must reach the adapter again — otherwise the \
         endpoint reported a success it did not perform"
    );

    let _ = tx.send(());
    let _ = handle.await;
}

/// An `entity` clear invalidates without counting (#1778): the query result cache refuses
/// each entry reading the type's view on its next read rather than dropping it, so it
/// reports no count, and says it served the scope rather than that it could not.
#[tokio::test]
async fn an_entity_clear_invalidates_the_query_result_cache_without_counting() {
    let calls = Arc::new(AtomicU64::new(0));
    let adapter = CountingAdapter {
        calls: Arc::clone(&calls),
    };
    let server = Server::new(admin_config(), schema(), Arc::new(adapter), None)
        .await
        .expect("Server::new");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = Client {
        port,
        http: reqwest::Client::new(),
    };

    let _ = client.graphql("query { prices { id } }").await;
    let _ = client.graphql("query { prices { id } }").await;
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the second query is served from cache");

    let (status, cleared) = client
        .post_json(
            "/api/v1/admin/cache/clear",
            serde_json::json!({"scope": "entity", "entity_type": "Price"}),
        )
        .await;
    assert_eq!(status, 200, "got: {cleared}");
    let entry = cache_entry(&cleared["data"], "query_result");
    assert_eq!(entry["configured"], true);
    assert!(entry["entries_cleared"].is_null(), "nothing is counted; got: {cleared}");
    assert!(entry["note"].is_null(), "a note says the scope was not served; got: {cleared}");
    let message = cleared["data"]["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Invalidated query_result"),
        "the message must say the cache was invalidated; got: {cleared}"
    );

    let _ = client.graphql("query { prices { id } }").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "after an entity clear the next query must reach the adapter again"
    );

    let _ = tx.send(());
    let _ = handle.await;
}

/// The cache holds the reads of every query, a query only functions call included: an
/// `entity` clear names the type such a query alone returns, and its view is invalidated
/// as any other's. Clients are not shown the type; the operator's endpoint is.
#[tokio::test]
async fn an_entity_clear_names_a_type_only_a_function_only_query_returns() {
    let mut schema = schema();
    schema.types.push(TypeDefinition::new("DueInvoice", "v_due_invoice"));
    let mut due = QueryDefinition::new("dueInvoices", "DueInvoice");
    due.sql_source = Some("v_due_invoice".to_string());
    due.expose = fraiseql_core::schema::OperationAudience::Functions;
    schema.queries.push(due);
    let adapter = CountingAdapter {
        calls: Arc::new(AtomicU64::new(0)),
    };
    let server = Server::new(admin_config(), schema, Arc::new(adapter), None)
        .await
        .expect("Server::new");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = Client {
        port,
        http: reqwest::Client::new(),
    };

    let (status, cleared) = client
        .post_json(
            "/api/v1/admin/cache/clear",
            serde_json::json!({"scope": "entity", "entity_type": "DueInvoice"}),
        )
        .await;
    assert_eq!(status, 200, "got: {cleared}");
    let entry = cache_entry(&cleared["data"], "query_result");
    assert!(entry["note"].is_null(), "the type's view was not found; got: {cleared}");
    let message = cleared["data"]["message"].as_str().unwrap_or_default();
    assert!(message.starts_with("Invalidated query_result"), "got: {cleared}");

    let _ = tx.send(());
    let _ = handle.await;
}

/// The other half of the vocabulary: with the cache off, every endpoint says so.
#[tokio::test]
async fn with_the_cache_off_every_endpoint_says_so() {
    let calls = Arc::new(AtomicU64::new(0));
    let config = ServerConfig {
        cache_enabled: false,
        ..admin_config()
    };
    let server = Server::new(
        config,
        schema(),
        Arc::new(CountingAdapter {
            calls: Arc::clone(&calls),
        }),
        None,
    )
    .await
    .expect("Server::new");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = Client {
        port,
        http: reqwest::Client::new(),
    };

    let config = client.get_json("/api/v1/admin/config").await;
    assert_eq!(config["data"]["config"]["cache_enabled"], "false");

    let stats = client.get_json("/api/v1/admin/cache/stats").await;
    assert_eq!(
        cache_entry(&stats["data"], "query_result")["configured"],
        false,
        "stats must agree with config that there is no cache; got: {stats}"
    );

    // A clear against an absent cache is not an error — it is an honest "nothing here".
    let (status, cleared) = client
        .post_json("/api/v1/admin/cache/clear", serde_json::json!({"scope": "all"}))
        .await;
    assert_eq!(status, 200, "clearing an absent cache is not a server error; got: {cleared}");
    let entry = cache_entry(&cleared["data"], "query_result");
    assert_eq!(entry["configured"], false);
    assert!(
        entry["entries_cleared"].is_null(),
        "an absent cache must report no count rather than a successful clear of zero; got: {cleared}"
    );

    let _ = tx.send(());
    let _ = handle.await;
}

const METRICS_TOKEN: &str = "a-metrics-token-that-is-long-enough";

/// The value of one unlabelled series in a Prometheus text body.
fn series(body: &str, name: &str) -> Option<f64> {
    body.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.trim().parse().ok())
}

/// #1583 — `/metrics` reports the counts the result cache keeps, the ones the admin stats
/// read, under the names the shipped dashboards query.
///
/// `/metrics` rendered collector fields no production code fed, so a busy cache scraped as
/// 0 hits and 0 misses forever, and under names (`fraiseql_cache_hits`) the dashboards
/// (`fraiseql_cache_hits_total`) and docs did not use.
#[tokio::test]
async fn metrics_report_the_cache_counts_the_admin_stats_report() {
    let calls = Arc::new(AtomicU64::new(0));
    let adapter = CountingAdapter {
        calls: Arc::clone(&calls),
    };
    let config = ServerConfig {
        metrics_enabled: true,
        metrics_token: Some(METRICS_TOKEN.to_string()),
        ..admin_config()
    };
    let server = Server::new(config, schema(), Arc::new(adapter), None)
        .await
        .expect("Server::new");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = Client {
        port,
        http: reqwest::Client::new(),
    };

    // One miss, then two hits.
    for _ in 0..3 {
        let body = client.graphql("query { prices { id } }").await;
        assert!(body.get("data").is_some(), "the query must succeed; got: {body}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "precondition: two reads served from cache");

    let stats = client.get_json("/api/v1/admin/cache/stats").await;
    let result_cache = cache_entry(&stats["data"], "query_result");
    assert_eq!(
        (result_cache["hits"].as_u64(), result_cache["misses"].as_u64()),
        (Some(2), Some(1))
    );

    let metrics = client
        .http
        .get(format!("http://127.0.0.1:{port}/metrics"))
        .header("Authorization", format!("Bearer {METRICS_TOKEN}"))
        .send()
        .await
        .expect("GET /metrics")
        .text()
        .await
        .expect("text body");
    assert_eq!(series(&metrics, "fraiseql_cache_hits_total"), Some(2.0), "{metrics}");
    assert_eq!(series(&metrics, "fraiseql_cache_misses_total"), Some(1.0), "{metrics}");
    assert_eq!(series(&metrics, "fraiseql_cache_entries"), Some(1.0), "{metrics}");

    // The JSON metrics and Studio's summary read the same counts.
    let json: serde_json::Value = client
        .http
        .get(format!("http://127.0.0.1:{port}/metrics/json"))
        .header("Authorization", format!("Bearer {METRICS_TOKEN}"))
        .send()
        .await
        .expect("GET /metrics/json")
        .json()
        .await
        .expect("JSON body");
    let ratio = json["cache_hit_ratio"].as_f64().unwrap_or_else(|| panic!("{json}"));
    assert!((ratio - 2.0 / 3.0).abs() < 1e-9, "{json}");
    let summary = client.get_json("/admin/v1/metrics/summary").await;
    let rate = summary["cache"]["hit_rate"].as_f64().unwrap_or_else(|| panic!("{summary}"));
    assert!((rate - 2.0 / 3.0).abs() < 1e-9, "{summary}");
    assert_eq!(summary["cache"]["entries"], 1, "{summary}");

    // Every result-cache series a shipped dashboard queries is one this server emits.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for dashboard in [
        "resources/fraiseql-dashboard.json",
        "../../deploy/grafana/fraiseql-dashboard.json",
    ] {
        let text = std::fs::read_to_string(root.join(dashboard)).expect("dashboard");
        let queried: std::collections::BTreeSet<&str> = text
            .match_indices("fraiseql_cache_")
            .map(|(at, _)| {
                let end = text[at..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .map_or(text.len(), |n| at + n);
                &text[at..end]
            })
            .collect();
        assert!(!queried.is_empty(), "{dashboard} queries the result cache");
        for name in queried {
            assert!(series(&metrics, name).is_some(), "{dashboard} queries {name}, not emitted");
        }
    }

    let _ = tx.send(());
    let _ = handle.await;
}
