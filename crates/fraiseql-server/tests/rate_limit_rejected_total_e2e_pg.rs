//! `fraiseql_rate_limit_rejected_total{scope}`: every request a rate limit refuses is
//! counted once, on the budget that refused it, whichever transport carried it.
//!
//! The counter is process-wide, so every test here takes [`SERIAL`] and reads the three
//! scopes before and after: a delta in this binary is this test's own. The in-memory
//! limiter has no clock seam, so how many calls a bucket of one token refuses depends on
//! timing; each test counts the refusals it was answered and asserts the counter moved by
//! exactly that many.
//!
//! gRPC's cell is in `grpc_transport_e2e_test`, next to the service builder it needs.
//!
//! The served cases build the server as the binary does, through `build_server`, on a
//! database of their own; no request reads from it.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** serialized on [`SERIAL`].
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

mod common;

use std::{net::SocketAddr, time::Duration};

use fraiseql_arrow::arrow_flight::{HandshakeRequest, flight_service_client::FlightServiceClient};
use fraiseql_core::schema::{CompiledSchema, RateLimitingSecurityConfig};
use fraiseql_server::{
    build_server,
    middleware::{
        RateLimitConfig, RateLimiter, ServerRateLimitingConfig,
        rate_limit::{RejectedScope, rate_limit_rejected_total},
    },
    server_config::ServerConfig,
};
use fraiseql_test_support::{
    boot_locks::{FreshDatabase, fresh_database},
    issuer::TestIssuer,
};
use tokio::sync::Mutex;
use tonic::{Code, transport::Channel};

/// Held by every test: the counter is the whole process's.
static SERIAL: Mutex<()> = Mutex::const_new(());

/// Calls each test makes against a bucket of one token: enough that at least one is
/// refused however slow the machine.
const CALLS: usize = 6;
const METRICS_TOKEN: &str = "rate-limit-rejected-metrics-token-0123456789";
const ADMIN_TOKEN: &str = "rate-limit-rejected-admin-token-0123456789";
/// Failed admin credentials a peer may spend before the admin plane refuses it.
const ADMIN_FAILURES: u32 = 3;
const SESSION_SECRET: &str = "rate-limit-rejected-flight-session-key";

/// Every scope's count, in [`RejectedScope::ALL`] order.
fn counts() -> [u64; 4] {
    RejectedScope::ALL.map(rate_limit_rejected_total)
}

/// Assert that `scope` moved by `refused` since `before` and the other scopes did not.
fn assert_moved(before: [u64; 4], scope: RejectedScope, refused: u64) {
    let after = counts();
    for ((each, now), then) in RejectedScope::ALL.into_iter().zip(after).zip(before) {
        let want = if each == scope { refused } else { 0 };
        assert_eq!(
            now - then,
            want,
            "scope {}: {refused} refusals by {} answered",
            each.label(),
            scope.label(),
        );
    }
}

/// One token per bucket, one a second, for the address and the user.
fn one_token() -> RateLimitConfig {
    RateLimitConfig {
        enabled: true,
        rps_per_ip: 1,
        rps_per_user: 1,
        burst_size: 1,
        ..RateLimitConfig::default()
    }
}

// ── The dispatcher, one scope at a time ────────────────────────────────────────

#[tokio::test]
async fn an_address_refusal_is_counted_on_the_address_scope_only() {
    let _serial = SERIAL.lock().await;
    let limiter = RateLimiter::new(one_token());
    let before = counts();
    let mut refused = 0;
    for _ in 0..CALLS {
        refused += u64::from(!limiter.check_ip_limit("198.51.100.1").await.allowed);
    }
    assert!(refused > 0, "{CALLS} calls on one token, none refused");
    assert_moved(before, RejectedScope::Ip, refused);
}

#[tokio::test]
async fn a_user_refusal_is_counted_on_the_user_scope_only() {
    let _serial = SERIAL.lock().await;
    let limiter = RateLimiter::new(one_token());
    let before = counts();
    let mut refused = 0;
    for _ in 0..CALLS {
        refused += u64::from(!limiter.check_user_limit("rejected-user").await.allowed);
    }
    assert!(refused > 0, "{CALLS} calls on one token, none refused");
    assert_moved(before, RejectedScope::User, refused);
}

#[tokio::test]
async fn a_path_refusal_is_counted_on_the_path_scope_only() {
    let _serial = SERIAL.lock().await;
    let rule = RateLimitingSecurityConfig {
        auth_start_max_requests: 1,
        auth_start_window_secs: 3600,
        ..RateLimitingSecurityConfig::DEFAULT
    };
    let limiter = RateLimiter::new(one_token()).with_path_rules_from_security(&rule);
    let before = counts();
    let mut refused = 0;
    for _ in 0..CALLS {
        let checked = limiter.check_path_limit("/auth/start", "198.51.100.2").await;
        refused += u64::from(!checked.allowed);
    }
    // One token an hour: every call after the first is refused.
    assert_eq!(refused, CALLS as u64 - 1);
    assert_moved(before, RejectedScope::Path, refused);
}

// ── The served transports ──────────────────────────────────────────────────────

struct Served {
    http:   String,
    flight: FlightServiceClient<Channel>,
    client: reqwest::Client,
    _stop:  tokio::sync::oneshot::Sender<()>,
    _idp:   TestIssuer,
    _db:    FreshDatabase,
}

/// The server serving HTTP and Flight as the binary does: one token a second per client
/// address, proxy headers believed from loopback so each test names its own client, and
/// the admin plane refusing a peer after [`ADMIN_FAILURES`] failed credentials. `None`
/// when there is no PostgreSQL.
async fn served() -> Option<Served> {
    let db = fresh_database("rate_limit_rejected").await?;
    // Read when the Flight service is built.
    std::env::set_var("FLIGHT_SESSION_SECRET", SESSION_SECRET);
    let idp = TestIssuer::start().await;
    // Both ports are chosen here, ones the system just handed out and released: the
    // binary's entry point binds them itself, and the Flight port it bound is not public.
    let free_port = || {
        let any_port: SocketAddr = "127.0.0.1:0".parse().unwrap();
        std::net::TcpListener::bind(any_port).unwrap().local_addr().unwrap()
    };
    let (http_addr, flight_addr) = (free_port(), free_port());
    let config = ServerConfig {
        cors_enabled: false,
        database_url: db.url(),
        bind_addr: http_addr,
        flight_bind_addr: flight_addr,
        auth: Some(common::test_issuer::oidc_config(&idp, false)),
        metrics_enabled: true,
        metrics_token: Some(METRICS_TOKEN.to_string()),
        admin_api_enabled: true,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        admin_auth_max_failures: ADMIN_FAILURES,
        rate_limiting: Some(ServerRateLimitingConfig {
            policy:                RateLimitingSecurityConfig {
                enabled: true,
                requests_per_second: 1,
                burst_size: 1,
                trust_proxy_headers: true,
                trusted_proxy_cidrs: Some(vec!["127.0.0.1/32".to_string()]),
                ..RateLimitingSecurityConfig::DEFAULT
            },
            cleanup_interval_secs: 300,
        }),
        ..ServerConfig::default()
    };
    let server = Box::pin(build_server(config, schema().into())).await.unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_with_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .expect("the server serves");
    });
    let endpoint =
        tonic::transport::Endpoint::from_shared(format!("http://{flight_addr}")).unwrap();
    let mut waits = 0;
    let channel = loop {
        match endpoint.connect().await {
            Ok(channel) => break channel,
            Err(_) if waits < 500 => {
                waits += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            },
            Err(e) => panic!("Flight did not listen on {flight_addr} within 10s: {e}"),
        }
    };
    Some(Served {
        http:   format!("http://{http_addr}"),
        flight: FlightServiceClient::new(channel),
        client: reqwest::Client::new(),
        _stop:  stop,
        _idp:   idp,
        _db:    db,
    })
}

/// A schema with one list query, `orders`, over `v_order`.
fn schema() -> CompiledSchema {
    CompiledSchema::from_json(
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
    .unwrap()
}

/// A Flight handshake from `client` with a bearer no issuer signed: charged to the
/// address before its credential is read.
async fn handshake_from(served: &mut Served, client: &str) -> Result<(), tonic::Status> {
    let mut request = tonic::Request::new(tokio_stream::iter(vec![HandshakeRequest {
        protocol_version: 0,
        payload:          b"Bearer not-a-token".to_vec().into(),
    }]));
    request.metadata_mut().insert("x-forwarded-for", client.parse().unwrap());
    let mut answers = served.flight.handshake(request).await?.into_inner();
    answers.message().await?;
    Ok(())
}

#[tokio::test]
async fn an_http_refusal_is_counted() {
    let _serial = SERIAL.lock().await;
    let Some(served) = Box::pin(served()).await else {
        return;
    };

    let before = counts();
    let mut refused = 0;
    for _ in 0..CALLS {
        let answer = served
            .client
            .post(format!("{}/graphql", served.http))
            .header("x-forwarded-for", "198.51.100.3")
            .json(&serde_json::json!({ "query": "{ orders { id } }" }))
            .send()
            .await
            .unwrap();
        refused += u64::from(answer.status() == reqwest::StatusCode::TOO_MANY_REQUESTS);
    }
    assert!(refused > 0, "{CALLS} HTTP requests on one token, none refused");
    assert_moved(before, RejectedScope::Ip, refused);
}

#[tokio::test]
async fn a_flight_refusal_is_counted() {
    let _serial = SERIAL.lock().await;
    let Some(mut served) = Box::pin(served()).await else {
        return;
    };

    let before = counts();
    let mut refused = 0;
    for _ in 0..CALLS {
        let answer = handshake_from(&mut served, "198.51.100.4").await;
        refused += u64::from(answer.is_err_and(|status| status.code() == Code::ResourceExhausted));
    }
    assert!(refused > 0, "{CALLS} Flight handshakes on one token, none refused");
    assert_moved(before, RejectedScope::Ip, refused);
}

/// The admin plane's failure budget: the request that spends its last failure and every
/// request after it are refused, and each is counted on the admin scope. Each request
/// names its own forwarded client, so the per-address request budget refuses none; the
/// admin budget is the transport peer's.
#[tokio::test]
async fn an_admin_failure_refusal_is_counted() {
    let _serial = SERIAL.lock().await;
    let Some(served) = Box::pin(served()).await else {
        return;
    };

    let before = counts();
    let mut refused = 0;
    for client in 0..CALLS {
        let answer = served
            .client
            .get(format!("{}/api/v1/admin/cache/stats", served.http))
            .header("x-forwarded-for", format!("198.51.100.{}", 10 + client))
            .bearer_auth("rate-limit-rejected-wrong-admin-token-0123")
            .send()
            .await
            .unwrap();
        refused += u64::from(answer.status() == reqwest::StatusCode::TOO_MANY_REQUESTS);
    }
    // The first failures are answered 403; the one that spends the budget and every
    // later one, 429.
    assert_eq!(refused, (CALLS as u64) - u64::from(ADMIN_FAILURES) + 1);
    assert_moved(before, RejectedScope::Admin, refused);
}

#[tokio::test]
async fn metrics_lists_every_scope_with_its_count() {
    let _serial = SERIAL.lock().await;
    let Some(served) = Box::pin(served()).await else {
        return;
    };
    let body = served
        .client
        .get(format!("{}/metrics", served.http))
        .header("x-forwarded-for", "198.51.100.5")
        .bearer_auth(METRICS_TOKEN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        body.contains("# TYPE fraiseql_rate_limit_rejected_total counter"),
        "no TYPE line:\n{body}"
    );
    for scope in RejectedScope::ALL {
        let series = format!(
            "fraiseql_rate_limit_rejected_total{{scope=\"{}\"}} {}",
            scope.label(),
            rate_limit_rejected_total(scope)
        );
        assert!(body.lines().any(|line| line == series), "no `{series}` in:\n{body}");
    }
}
