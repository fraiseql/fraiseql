//! Under the tenancy runtime, an anonymous request that names no tenant reaches the default
//! tenant only on one of its hosts (`[tenancy.runtime] default_hosts`). Any other host, or
//! none, is answered `421 Misdirected Request` on every transport the binary serves: a
//! removed or mistyped domain never reaches the default tenant's data.
//!
//! Driven over a real socket, as a client speaks to the server: HTTP/1.1, HTTP/1.0 with no
//! `Host`, and prior-knowledge HTTP/2, whose host is its `:authority`.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each case serves its own fresh database → safe in parallel.
#![cfg(feature = "rest")]
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

mod common;

use std::time::Duration;

use common::server_harness::{TestServer, base_config};
use fraiseql_core::schema::{
    CompiledSchema, FieldDefinition, FieldType, McpConfig, QueryDefinition, RestConfig,
    TypeDefinition,
};
use fraiseql_server::server_config::{
    ServerConfig, TenancyRuntimeConfig, TenancyServerConfig, UnmappedHost,
};
use fraiseql_test_support::boot_locks::fresh_database;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

const SCHEMA: &str = "p_uhost";

/// The host the default tenant answers on.
const DEFAULT_HOST: &str = "api.example.test";

/// A host no tenant is served on.
const UNMAPPED_HOST: &str = "gone.example.test";

const MISDIRECTED: &str = "MISDIRECTED_REQUEST";

const QUERY: &str = "{ items { id } }";

/// The audit records written in this process, kept: installed before any request, so it
/// is the process's logger.
#[cfg(feature = "auth")]
mod ledger {
    use std::sync::{Arc, LazyLock, Mutex};

    use fraiseql_auth::audit::logger::{
        AuditEntry, AuditLogger, get_audit_logger, init_audit_logger,
    };

    pub struct Ledger(Mutex<Vec<AuditEntry>>);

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

    /// Install the ledger, and check it is the logger records are written to: a cell that
    /// reads no record would otherwise pass on a logger that keeps none.
    pub fn install() {
        let ledger = Arc::clone(&LEDGER);
        let logger = get_audit_logger();
        assert!(
            std::ptr::addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&ledger)),
            "the ledger is the process's audit logger"
        );
    }

    /// The records whose context contains `needle`.
    pub fn naming(needle: &str) -> Vec<AuditEntry> {
        LEDGER
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.context.as_deref().is_some_and(|c| c.contains(needle)))
            .cloned()
            .collect()
    }
}

fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut item = TypeDefinition::new("Item", format!("{SCHEMA}.v_item"));
    item.fields = vec![FieldDefinition::new("id", FieldType::Int)];
    schema.types.push(item);
    schema.queries.push(
        QueryDefinition::new("items", "Item")
            .returning_list()
            .with_sql_source(format!("{SCHEMA}.v_item")),
    );
    schema.mcp_config = Some(McpConfig {
        enabled: true,
        require_auth: false,
        ..McpConfig::default()
    });
    schema.rest_config = Some(RestConfig {
        enabled: true,
        ..RestConfig::default()
    });
    schema.build_indexes();
    schema
}

fn config(unmapped_host: UnmappedHost) -> ServerConfig {
    ServerConfig {
        tenancy: TenancyServerConfig {
            runtime: TenancyRuntimeConfig {
                enabled: true,
                unmapped_host,
                // Loopback too, for MCP: see `every_transport_misdirects_an_unmapped_host`.
                default_hosts: vec![DEFAULT_HOST.to_string(), "127.0.0.1".to_string()],
            },
            ..TenancyServerConfig::default()
        },
        enable_graphql_incremental: true,
        ..base_config()
    }
}

/// A server over a fresh database holding the view [`schema`] reads. `None` without
/// PostgreSQL.
async fn serve(unmapped_host: UnmappedHost) -> Option<TestServer> {
    serve_schema(unmapped_host, schema()).await
}

async fn serve_schema(unmapped_host: UnmappedHost, schema: CompiledSchema) -> Option<TestServer> {
    #[cfg(feature = "auth")]
    ledger::install();
    let database = fresh_database("unmapped_host").await?;
    let (client, connection) =
        tokio_postgres::connect(&database.url(), tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {SCHEMA};
             CREATE VIEW {SCHEMA}.v_item AS SELECT jsonb_build_object('id', 7) AS data;"
        ))
        .await
        .unwrap();
    Box::pin(TestServer::on_database(Some(database), config(unmapped_host), schema)).await
}

/// The status line and body of a raw HTTP/1 exchange of `request` with `server`.
async fn raw(server: &TestServer, request: &str) -> (u16, String) {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("the server closes the exchange")
        .unwrap();
    let response = String::from_utf8_lossy(&response).into_owned();
    let status = response.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    (status, response)
}

/// A raw HTTP/1 `POST /graphql` of [`QUERY`], with `target` as its request target and
/// `host` as its `Host` header, if any.
async fn post_raw(
    server: &TestServer,
    version: &str,
    target: &str,
    host: Option<&str>,
) -> (u16, String) {
    let body = json!({ "query": QUERY }).to_string();
    let host = host.map_or_else(String::new, |h| format!("Host: {h}\r\n"));
    let request = format!(
        "POST {target} {version}\r\n{host}Content-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    raw(server, &request).await
}

/// `POST /graphql` of [`QUERY`] over HTTP/1.1 with `Host: host`.
async fn graphql(server: &TestServer, host: &str) -> (u16, String) {
    post_raw(server, "HTTP/1.1", "/graphql", Some(host)).await
}

fn assert_misdirected(status: u16, body: &str, label: &str) {
    assert_eq!(status, 421, "{label}: {body}");
    assert!(body.contains(MISDIRECTED), "{label}: {body}");
    assert!(!body.contains("gone.example"), "{label}: the host is never repeated: {body}");
    assert!(!body.contains(r#""id":7"#), "{label}: no data is served: {body}");
}

fn assert_served(status: u16, body: &str, label: &str) {
    assert_eq!(status, 200, "{label}: {body}");
    assert!(body.contains(r#""id":7"#), "{label}: {body}");
}

/// A prior-knowledge HTTP/2 `POST /graphql` of [`QUERY`] whose `:authority` is `authority`,
/// with no `Host` header. Returns the negotiated version too, so a server that stopped
/// speaking h2c fails here rather than passing on HTTP/1.
async fn graphql_h2(server: &TestServer, authority: &str) -> (http::Version, u16, String) {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(stream),
    )
    .await
    .expect("the server speaks prior-knowledge HTTP/2");
    tokio::spawn(connection);
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("http://{authority}/graphql"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(json!({ "query": QUERY }).to_string()))
        .unwrap();
    assert!(request.headers().get(http::header::HOST).is_none(), "the client sends no Host");
    let response = sender.send_request(request).await.unwrap();
    let version = response.version();
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(axum::body::Body::new(response.into_body()), usize::MAX)
        .await
        .unwrap();
    (version, status, String::from_utf8_lossy(&body).into_owned())
}

/// The text of an MCP `tools/call` of the `items` tool on `host`, after the session
/// handshake an agent client performs.
async fn mcp_items(server: &TestServer, host: &str) -> String {
    let client = reqwest::Client::new();
    let url = format!("{}/mcp", server.url);
    let post = |body: Value, session: Option<&str>| {
        let request = client
            .post(&url)
            .header("host", host)
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        match session {
            Some(id) => request.header("mcp-session-id", id),
            None => request,
        }
    };
    let initialize = post(
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "unmapped-host", "version": "0" }
            }
        }),
        None,
    )
    .send()
    .await
    .unwrap();
    let session = initialize
        .headers()
        .get("mcp-session-id")
        .and_then(|id| id.to_str().ok())
        .map(str::to_owned);
    assert!(initialize.status().is_success(), "{}", initialize.text().await.unwrap());
    post(
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        session.as_deref(),
    )
    .send()
    .await
    .unwrap();
    let call = post(
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": { "name": "items", "arguments": {} }
        }),
        session.as_deref(),
    )
    .send()
    .await
    .unwrap();
    call.text().await.unwrap()
}

#[tokio::test]
async fn an_unmapped_host_is_misdirected() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let (status, body) = graphql(&server, UNMAPPED_HOST).await;
    assert_misdirected(status, &body, "/graphql");
}

#[tokio::test]
async fn a_default_host_is_served_whatever_its_case_port_or_dot() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    for host in [DEFAULT_HOST, "API.Example.test.", "api.example.test:8443"] {
        let (status, body) = graphql(&server, host).await;
        assert_served(status, &body, host);
    }
}

/// HTTP/1.0 lets a request carry no `Host`; with no request-target authority either, it
/// names no host at all.
#[tokio::test]
async fn a_request_with_neither_host_nor_authority_is_misdirected() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let (status, body) = post_raw(&server, "HTTP/1.0", "/graphql", None).await;
    assert_misdirected(status, &body, "HTTP/1.0, no Host");
}

/// A request that names a host twice, in its `Host` and its target's authority, is routed
/// by its `Host`: the authority is presented as `Host` only where there is none.
#[tokio::test]
async fn a_host_header_wins_over_a_different_authority() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let target = format!("http://{UNMAPPED_HOST}/graphql");
    let (status, body) = post_raw(&server, "HTTP/1.1", &target, Some(DEFAULT_HOST)).await;
    assert_served(status, &body, "Host default, authority unmapped");
    let target = format!("http://{DEFAULT_HOST}/graphql");
    let (status, body) = post_raw(&server, "HTTP/1.1", &target, Some(UNMAPPED_HOST)).await;
    assert_misdirected(status, &body, "Host unmapped, authority default");
}

#[tokio::test]
async fn an_http2_request_is_routed_by_its_authority() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let (version, status, body) = graphql_h2(&server, DEFAULT_HOST).await;
    assert_eq!(version, http::Version::HTTP_2);
    assert_served(status, &body, "h2c, default authority");
    let (version, status, body) = graphql_h2(&server, UNMAPPED_HOST).await;
    assert_eq!(version, http::Version::HTTP_2);
    assert_misdirected(status, &body, "h2c, unmapped authority");
}

#[tokio::test]
async fn every_transport_misdirects_an_unmapped_host() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let rest = format!(
        "GET /rest/v1/items HTTP/1.1\r\nHost: {UNMAPPED_HOST}\r\nConnection: close\r\n\r\n"
    );
    let (status, body) = raw(&server, &rest).await;
    assert_misdirected(status, &body, "REST");

    let stream = json!({ "query": "{ items @stream(initialCount: 0) { id } }" }).to_string();
    let sse = format!(
        "POST /graphql HTTP/1.1\r\nHost: {UNMAPPED_HOST}\r\nContent-Type: application/json\r\n\
         Accept: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
        stream.len()
    );
    let (status, body) = raw(&server, &sse).await;
    assert_misdirected(status, &body, "@stream over SSE");

    let ws = format!(
        "GET /ws HTTP/1.1\r\nHost: {UNMAPPED_HOST}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
    );
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    socket.write_all(ws.as_bytes()).await.unwrap();
    let mut head = vec![0; 512];
    let n = tokio::time::timeout(Duration::from_secs(10), socket.read(&mut head))
        .await
        .unwrap()
        .unwrap();
    let head = String::from_utf8_lossy(&head[..n]);
    assert!(head.starts_with("HTTP/1.1 421"), "the WebSocket upgrade: {head}");

    // MCP answers a refused call inside the protocol, as it does any refused tool call.
    // An anonymous MCP endpoint (`require_auth = false`) answers loopback hosts only, so
    // the unmapped host here is `localhost`, beside the default `127.0.0.1`.
    let served = mcp_items(&server, "127.0.0.1").await;
    assert!(served.contains(r#"\"id\":7"#) || served.contains(r#""id":7"#), "MCP: {served}");
    let refused = mcp_items(&server, "localhost").await;
    assert!(refused.contains("does not serve the requested host"), "MCP: {refused}");
    assert!(!refused.contains("localhost"), "MCP: {refused}");
    assert!(
        !refused.contains(r#"\"id\":7"#) && !refused.contains(r#""id":7"#),
        "MCP: {refused}"
    );
}

/// An anonymous `X-Tenant-ID` is a hint, resolved as before whatever the host: an
/// unregistered tenant is refused as one, not as a misdirected request.
#[tokio::test]
async fn a_tenant_header_on_an_unmapped_host_keeps_its_handling() {
    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let body = json!({ "query": QUERY }).to_string();
    let request = format!(
        "POST /graphql HTTP/1.1\r\nHost: {UNMAPPED_HOST}\r\nX-Tenant-ID: ghost\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, body) = raw(&server, &request).await;
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains(MISDIRECTED), "{body}");
}

#[tokio::test]
async fn the_default_policy_serves_an_unmapped_host_from_the_default_tenant() {
    let Some(server) = serve(UnmappedHost::Default).await else {
        return;
    };
    let (status, body) = graphql(&server, UNMAPPED_HOST).await;
    assert_served(status, &body, "unmapped_host = \"default\"");
    let (status, body) = post_raw(&server, "HTTP/1.0", "/graphql", None).await;
    assert_served(status, &body, "unmapped_host = \"default\", no Host");
}

/// The refusal is recorded at admission's tenant step, as any request whose tenant does
/// not resolve: the record names the host, for the operator, as the response never does.
#[cfg(feature = "auth")]
#[tokio::test]
async fn a_misdirected_request_is_recorded_at_the_tenant_step() {
    use fraiseql_auth::audit::logger::AuditEventType;

    let Some(server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    let host = "recorded.example.test";
    let (status, body) = graphql(&server, host).await;
    assert_misdirected(status, &body, "/graphql");
    let records = ledger::naming(host);
    let [record] = records.as_slice() else {
        panic!("one record names the host: {records:?}")
    };
    assert_eq!(record.event_type, AuditEventType::AdmissionRefused, "{record:?}");
    assert_eq!(record.operation, "tenant", "{record:?}");
    assert!(!record.success, "{record:?}");
}

/// The host is checked before authentication is asked for: a request on a host this
/// server does not serve learns nothing about what the host would require.
#[tokio::test]
async fn an_unmapped_host_is_misdirected_before_authentication_is_required() {
    let mut schema = schema();
    schema.rest_config.as_mut().unwrap().require_auth = true;
    let Some(server) = serve_schema(UnmappedHost::Refuse, schema).await else {
        return;
    };
    let request = |host: &str| {
        format!("GET /rest/v1/items HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
    };
    let (status, body) = raw(&server, &request(DEFAULT_HOST)).await;
    assert_eq!(status, 401, "a default host still requires authentication: {body}");
    let (status, body) = raw(&server, &request(UNMAPPED_HOST)).await;
    assert_misdirected(status, &body, "REST, require_auth");
}

/// The server says at boot how it answers a host no tenant is served on.
#[tokio::test]
async fn the_host_policy_is_reported_when_the_server_boots() {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().json().with_writer(move || writer.clone()).finish();
    // The test's runtime runs on this thread, so the boot is recorded here.
    let guard = fraiseql_test_support::tracing_capture::set_default(subscriber);
    let Some(_server) = serve(UnmappedHost::Refuse).await else {
        return;
    };
    drop(guard);
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let reported: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["fields"]["unmapped_host"].is_string())
        .collect();
    let [event] = reported.as_slice() else {
        panic!("one boot report: {reported:?}")
    };
    assert_eq!(event["fields"]["unmapped_host"], "Refuse", "{event}");
    assert_eq!(
        event["fields"]["default_hosts"], r#"["127.0.0.1", "api.example.test"]"#,
        "{event}"
    );
}

/// The suite's schema loads with no database.
#[test]
fn the_document_loads_without_a_database() {
    CompiledSchema::from_json(&serde_json::to_string(&schema()).unwrap(), false)
        .unwrap_or_else(|e| panic!("the unmapped-host suite's schema must load: {e}"));
}

/// The suite's server configuration is one the server accepts.
#[test]
fn the_configuration_validates() {
    for policy in [UnmappedHost::Refuse, UnmappedHost::Default] {
        config(policy).validate().unwrap();
    }
    let _: Value = serde_json::to_value(config(UnmappedHost::Refuse).tenancy.runtime).unwrap();
}
