//! A served server records one client's refused requests up to the count its schema sets
//! per window, and one summary of the rest: written by the server's sweep once the window
//! closes, or by its graceful shutdown.
//!
//! The process's limiter is the one the server configures when it is built, so this binary
//! is its own process: each case builds its server, takes [`SERIAL`], and names its own
//! client in `x-forwarded-for` (loopback is a trusted proxy). The records are read from
//! the process's audit logger, set once to [`LEDGER`].
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`).
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** serialized on [`SERIAL`].
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

mod common;

use std::{
    num::NonZeroU32,
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use fraiseql_auth::audit::logger::{AuditEntry, AuditLogger, init_audit_logger};
use fraiseql_core::schema::{
    CompiledSchema, EnterpriseSecurityConfig, RateLimitingSecurityConfig, SecurityConfig,
};
use fraiseql_server::{
    build_server, middleware::ServerRateLimitingConfig, server_config::ServerConfig,
};
use fraiseql_test_support::issuer::TestIssuer;

use crate::common::test_issuer::oidc_config;

/// The records a client writes in a window.
const PER_WINDOW: u32 = 3;
/// The refusals past it each case sends.
const OVER: u32 = 2;
const METRICS_TOKEN: &str = "audit-refusal-limit-metrics-token-0123456789";
/// Many tokens a second: a request-rate budget no case spends.
const UNLIMITED: u32 = 1_000_000;

/// Held by every case: the limiter and its metric are the process's.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The process's audit trail: every record the server writes.
struct Ledger(Mutex<Vec<AuditEntry>>);

impl AuditLogger for Ledger {
    fn log_entry(&self, entry: AuditEntry) {
        self.0.lock().unwrap().push(entry);
    }
}

static LEDGER: LazyLock<Arc<Ledger>> = LazyLock::new(|| {
    let ledger = Arc::new(Ledger(Mutex::new(Vec::new())));
    init_audit_logger(ledger.clone());
    ledger
});

/// The records naming `client`, as `(step, error)`.
fn records_from(client: &str) -> Vec<(String, Option<String>)> {
    let named = format!("peer_ip=\"{client}\"");
    LEDGER
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| entry.context.as_deref().is_some_and(|c| c.contains(&named)))
        .map(|entry| {
            assert_eq!(entry.event_type.as_str(), "auth_failure", "{entry:?}");
            (entry.operation.clone(), entry.error_message.clone())
        })
        .collect()
}

/// `client`'s summaries' errors, and how many of its records are not summaries.
fn split(client: &str) -> (Vec<Option<String>>, usize) {
    let records = records_from(client);
    let summaries: Vec<_> = records
        .iter()
        .filter(|(step, _)| step == "summary")
        .map(|(_, e)| e.clone())
        .collect();
    (summaries.clone(), records.len() - summaries.len())
}

/// One list query; no request reads it.
fn schema(window_seconds: u32) -> CompiledSchema {
    let mut schema = CompiledSchema::from_json(
        &serde_json::json!({
            "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
            "types": [{"name": "Order", "sql_source": "v_order",
                       "fields": [{"name": "id", "field_type": "ID", "nullable": false}]}],
            "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                         "nullable": false, "sql_source": "v_order", "arguments": []}]
        })
        .to_string(),
        false,
    )
    .unwrap();
    schema.security = Some(SecurityConfig {
        enterprise: Some(EnterpriseSecurityConfig {
            audit_logging_enabled:        true,
            audit_refusals_per_window:    NonZeroU32::new(PER_WINDOW).unwrap(),
            audit_refusal_window_seconds: NonZeroU32::new(window_seconds).unwrap(),
        }),
        ..SecurityConfig::default()
    });
    schema
}

/// A served server, and how to stop it and wait until it has stopped.
struct Served {
    http:    String,
    client:  reqwest::Client,
    stop:    tokio::sync::oneshot::Sender<()>,
    serving: tokio::task::JoinHandle<()>,
    _idp:    TestIssuer,
}

impl Served {
    /// Stop the server gracefully, and wait for it.
    async fn shut_down(self) {
        let _ = self.stop.send(());
        tokio::time::timeout(Duration::from_secs(30), self.serving)
            .await
            .expect("the server stops within 30s")
            .unwrap();
    }

    /// `n` requests from `client` with a bearer no issuer signed, each refused.
    async fn refuse(&self, client: &str, n: u32) {
        for _ in 0..n {
            let answer = self
                .client
                .post(format!("{}/graphql", self.http))
                .header("x-forwarded-for", client)
                .bearer_auth("not-a-token")
                .json(&serde_json::json!({ "query": "{ orders { id } }" }))
                .send()
                .await
                .unwrap();
            assert!(answer.status().is_client_error(), "refused: {}", answer.status());
        }
    }

    /// The process's count of records not written, as `/metrics` reads it.
    async fn suppressed(&self) -> u64 {
        let body = self
            .client
            .get(format!("{}/metrics", self.http))
            .bearer_auth(METRICS_TOKEN)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let series = "fraiseql_audit_records_suppressed_total{event_type=\"auth_failure\"} ";
        body.lines()
            .find_map(|line| line.strip_prefix(series))
            .unwrap_or_else(|| panic!("no {series}line:\n{body}"))
            .parse()
            .unwrap()
    }
}

/// The server built as the binary builds it, with `window_seconds`. `None` when there is no
/// PostgreSQL.
async fn served(test: &str, window_seconds: u32) -> Option<Served> {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("SKIP {test}: DATABASE_URL not set");
        return None;
    };
    LazyLock::force(&LEDGER);
    // Read when the Flight service is built.
    std::env::set_var("FLIGHT_SESSION_SECRET", "audit-refusal-limit-flight-session-key");
    let idp = TestIssuer::start().await;
    let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        bind_addr: any_port,
        #[cfg(feature = "arrow")]
        flight_bind_addr: any_port,
        database_url: url,
        auth: Some(oidc_config(&idp, false)),
        metrics_enabled: true,
        metrics_token: Some(METRICS_TOKEN.to_string()),
        rate_limiting: Some(ServerRateLimitingConfig {
            policy:                RateLimitingSecurityConfig {
                enabled: true,
                requests_per_second: UNLIMITED,
                requests_per_second_per_user: Some(UNLIMITED),
                burst_size: UNLIMITED,
                trust_proxy_headers: true,
                trusted_proxy_cidrs: Some(vec!["127.0.0.1/32".to_string()]),
                ..RateLimitingSecurityConfig::default()
            },
            cleanup_interval_secs: 300,
        }),
        ..ServerConfig::default()
    };
    let server = Box::pin(build_server(config, schema(window_seconds).into())).await.unwrap();
    let bound = server.bound_addresses();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve_with_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .expect("the server serves");
    });
    let http = bound.http_within(Duration::from_secs(10)).await.expect("HTTP binds within 10s");
    Some(Served {
        http: format!("http://{http}"),
        client: reqwest::Client::new(),
        stop,
        serving,
        _idp: idp,
    })
}

/// Refusals past the schema's count are not written and are counted on `/metrics`; the
/// graceful shutdown writes their one summary. The window outlasts the test, so no sweep
/// writes it first.
#[tokio::test]
async fn a_graceful_shutdown_writes_the_summary_of_refusals_past_the_count() {
    let _serial = SERIAL.lock().await;
    let Some(served) = Box::pin(served("shutdown", 3_600)).await else {
        return;
    };
    let client = "198.51.100.21";
    let before = served.suppressed().await;
    served.refuse(client, PER_WINDOW + OVER).await;
    assert_eq!(split(client), (Vec::new(), PER_WINDOW as usize), "the first are written");
    assert_eq!(served.suppressed().await - before, u64::from(OVER));

    served.shut_down().await;
    let summary = Some(format!("{OVER} refusals suppressed"));
    assert_eq!(split(client), (vec![summary], PER_WINDOW as usize));
}

/// The server sweeps closed windows once a window: their summary is written with no
/// further refusal and no shutdown.
#[tokio::test]
async fn the_sweep_writes_the_summary_of_a_closed_window() {
    let _serial = SERIAL.lock().await;
    let Some(served) = Box::pin(served("sweep", 5)).await else {
        return;
    };
    let client = "198.51.100.22";
    served.refuse(client, PER_WINDOW + OVER).await;
    let summary = Some(format!("{OVER} refusals suppressed"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while split(client).0.is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(split(client), (vec![summary], PER_WINDOW as usize), "swept within 20s");
    served.shut_down().await;
}

/// The document this suite serves loads, checked with no database.
#[test]
fn the_document_loads_without_a_database() {
    CompiledSchema::from_json(&serde_json::to_string(&schema(1)).unwrap(), false).unwrap();
}
