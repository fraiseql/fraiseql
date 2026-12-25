//! Every Arrow Flight call the server refuses for its credential or its identity leaves one
//! audit record, as an HTTP request does: the same kinds, words and steps, naming the
//! client the call came from and never a byte of what it presented.
//!
//! Driven through `Server::serve_with_shutdown`, the binary's entry (Flight does not start
//! on `serve_on_listener`), with Flight on a port of its own. The server trusts proxy
//! headers from loopback, so each cell names its own client in `x-forwarded-for` and reads
//! only the records naming it; one cell runs with no proxy trusted. Bearers come from the
//! shared ES256 test issuer.
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`).
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** binds ephemeral ports → run `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::sync::{Arc, LazyLock, Mutex};

use fraiseql_arrow::{
    ExchangeMessage, RequestType,
    arrow_flight::{
        Action, FlightData, HandshakeRequest, flight_service_client::FlightServiceClient,
    },
    tonic::{Code, Request, Status, transport::Endpoint},
};
use fraiseql_auth::audit::logger::{AuditEntry, AuditLogger, init_audit_logger};
use fraiseql_core::schema::{
    CompiledSchema, FieldDefinition, FieldType, QueryDefinition, RateLimitingSecurityConfig,
    TypeDefinition,
};
use fraiseql_server::{
    middleware::ServerRateLimitingConfig,
    server_config::ServerConfig,
    token_revocation::{InMemoryRevocationStore, TokenRevocationManager},
};
use fraiseql_test_support::{
    issuer::{Claims, TestIssuer},
    try_database_url,
};
use futures::StreamExt as _;

mod common;

use crate::common::test_issuer::oidc_config;

const SUBJECT: &str = "flight-refusal-user";
/// The tenant claim a bearer whose session is ended carries, which its record names.
const TENANT: &str = "flight-refusal-tenant";
const SCHEMA: &str = "flight_refusal_audit";
/// The proxy every cell's calls come through: the test's own loopback.
const PROXY: &str = "127.0.0.1/32";
/// Many tokens a second: a budget no cell spends.
const UNLIMITED: u32 = 1_000_000;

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

fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut note = TypeDefinition::new("Note", format!("{SCHEMA}.v_note"));
    note.fields = vec![FieldDefinition::new("id", FieldType::Int)];
    schema.types.push(note);
    schema.queries.push(
        QueryDefinition::new("notes", "Note")
            .returning_list()
            .with_sql_source(format!("{SCHEMA}.v_note")),
    );
    schema.build_indexes();
    schema
}

async fn provision(url: &str) {
    let pool = sqlx::PgPool::connect(url).await.unwrap();
    for statement in [
        format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
        format!("CREATE SCHEMA {SCHEMA}"),
        format!(
            "CREATE VIEW {SCHEMA}.v_note AS \
             SELECT g AS id, jsonb_build_object('id', g) AS data FROM generate_series(1, 2) g"
        ),
    ] {
        // Reason: test SQL built from names and values this test defines.
        sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&pool).await.unwrap();
    }
}

/// How the server reads a call's client.
#[derive(Clone, Copy)]
enum Proxy {
    /// Loopback is a trusted proxy; the address budget is `per_ip` a second.
    Trusted { per_ip: u32 },
    /// No proxy header is believed.
    Untrusted,
}

/// A running mount, the revocation manager it enforces, and the issuer its bearers come
/// from.
struct Rig {
    flight:     String,
    revocation: Arc<TokenRevocationManager>,
    issuer:     TestIssuer,
    _shutdown:  tokio::sync::oneshot::Sender<()>,
}

async fn serve(url: &str, proxy: Proxy) -> Rig {
    LazyLock::force(&LEDGER);
    // Read when the Flight service is built.
    std::env::set_var("FLIGHT_SESSION_SECRET", "flight-refusal-audit-session-secret");
    provision(url).await;
    let issuer = TestIssuer::start().await;
    let revocation = Arc::new(TokenRevocationManager::new(
        Arc::new(InMemoryRevocationStore::new()),
        false,
        false,
        86_400,
    ));

    // Both ports are the system's choice, read back from the server once it binds them: a
    // port taken by binding and releasing a socket could be bound by another test first.
    let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let rate_limiting = match proxy {
        Proxy::Trusted { per_ip } => Some(ServerRateLimitingConfig {
            policy:                RateLimitingSecurityConfig {
                enabled: true,
                requests_per_second: per_ip,
                requests_per_second_per_user: Some(UNLIMITED),
                burst_size: 1,
                trust_proxy_headers: true,
                trusted_proxy_cidrs: Some(vec![PROXY.to_string()]),
                ..RateLimitingSecurityConfig::default()
            },
            cleanup_interval_secs: 300,
        }),
        Proxy::Untrusted => None,
    };
    let config = ServerConfig {
        cors_enabled: false,
        bind_addr: any_port,
        database_url: url.to_string(),
        flight_bind_addr: any_port,
        auth: Some(oidc_config(&issuer, true)),
        rate_limiting,
        ..ServerConfig::default()
    };
    let server = Box::pin(fraiseql_server::build_server(config, schema().into()))
        .await
        .unwrap()
        .with_revocation_manager(Arc::clone(&revocation));
    let bound = server.bound_addresses();

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_with_shutdown(async {
                let _ = rx.await;
            })
            .await
    });
    let within = std::time::Duration::from_secs(10);
    let flight_addr = bound.flight_within(within).await.expect("Flight binds a port within 10s");

    Rig {
        flight: format!("http://{flight_addr}"),
        revocation,
        issuer,
        _shutdown: tx,
    }
}

/// Now, in seconds since the epoch.
fn now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

impl Rig {
    /// A bearer for [`SUBJECT`] with `jti`, valid until `expires` seconds from now.
    fn mint(&self, jti: &str, expires: i64) -> String {
        let claims: Claims = self
            .issuer
            .claims()
            .set("sub", SUBJECT)
            .set("jti", jti)
            .set("iat", now() - 60)
            .set("exp", now() + expires);
        self.issuer.mint(&claims)
    }

    /// A bearer as [`Self::mint`] makes, carrying the tenant claim [`TENANT`].
    fn mint_in_tenant(&self, jti: &str, expires: i64) -> String {
        let claims: Claims = self
            .issuer
            .claims()
            .set("sub", SUBJECT)
            .set("jti", jti)
            .set("tenant_id", TENANT)
            .set("iat", now() - 60)
            .set("exp", now() + expires);
        self.issuer.mint(&claims)
    }

    async fn client(&self) -> FlightServiceClient<fraiseql_arrow::tonic::transport::Channel> {
        let channel = Endpoint::from_shared(self.flight.clone()).unwrap().connect().await.unwrap();
        FlightServiceClient::new(channel)
    }

    /// The handshake answering `payload`, from `client` through the proxy: the session
    /// token, or the refusal.
    async fn handshake(&self, payload: &str, client: &str) -> Result<String, Status> {
        self.handshake_bytes(payload.as_bytes(), client).await
    }

    /// The handshake answering a `payload` of any bytes, from `client` through the proxy.
    async fn handshake_bytes(&self, payload: &[u8], client: &str) -> Result<String, Status> {
        let mut request = Request::new(futures::stream::iter([HandshakeRequest {
            protocol_version: 0,
            payload:          payload.to_vec().into(),
        }]));
        forwarded(&mut request, client);
        let mut answers = self.client().await.handshake(request).await?.into_inner();
        let session = answers.next().await.expect("the handshake answered nothing")?.payload;
        Ok(String::from_utf8(session.to_vec()).unwrap())
    }

    /// `do_action` `HealthCheck` with `authorization` (none when `None`), from `client`.
    async fn health_check(&self, authorization: Option<&str>, client: &str) -> Result<(), Status> {
        let mut request = Request::new(Action {
            r#type: "HealthCheck".to_string(),
            body:   Vec::new().into(),
        });
        if let Some(value) = authorization {
            request.metadata_mut().insert("authorization", value.parse().unwrap());
        }
        forwarded(&mut request, client);
        let mut answers = self.client().await.do_action(request).await?.into_inner();
        while let Some(answer) = answers.next().await {
            answer?;
        }
        Ok(())
    }
}

/// `request` as a proxy hands it on for `client`.
fn forwarded<T>(request: &mut Request<T>, client: &str) {
    request.metadata_mut().insert("x-forwarded-for", client.parse().unwrap());
}

/// The refusal records whose client is `peer_ip`.
fn records_from(peer_ip: &str) -> Vec<AuditEntry> {
    let named = format!("peer_ip=\"{peer_ip}\"");
    LEDGER
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| {
            !entry.success
                && entry
                    .context
                    .as_deref()
                    .is_some_and(|context| context.split("; ").any(|field| field == named))
        })
        .cloned()
        .collect()
}

/// The one record naming `peer_ip`, as `(event, secret, step, reason)`, after checking
/// that no byte of `secrets` is in it.
fn the_record_from(peer_ip: &str, secrets: &[&str]) -> (String, String, String, Option<String>) {
    let records = records_from(peer_ip);
    assert_eq!(records.len(), 1, "one record names {peer_ip}: {records:?}");
    let record = &records[0];
    let serialized = serde_json::to_string(record).unwrap();
    for secret in secrets {
        assert!(!serialized.contains(secret), "the record carries `{secret}`: {serialized}");
    }
    (
        record.event_type.as_str().to_string(),
        record.secret_type.as_str().to_string(),
        record.operation.clone(),
        record.error_message.clone(),
    )
}

/// The principal the one record naming `peer_ip` names: its subject, and whether its context
/// names the tenant [`TENANT`].
fn the_principal_from(peer_ip: &str) -> (Option<String>, bool) {
    let records = records_from(peer_ip);
    assert_eq!(records.len(), 1, "one record names {peer_ip}: {records:?}");
    let tenant = format!("tenant=\"{TENANT}\"");
    let names_tenant = records[0]
        .context
        .as_deref()
        .is_some_and(|context| context.split("; ").any(|field| field == tenant));
    (records[0].subject.clone(), names_tenant)
}

/// A valid bearer's ended session is recorded naming its principal and that principal's
/// tenant; every other refusal names no principal.
fn assert_names_the_principal(peer_ip: &str, ended: bool) {
    let expected = if ended {
        (Some(SUBJECT.to_string()), true)
    } else {
        (None, false)
    };
    assert_eq!(the_principal_from(peer_ip), expected, "{peer_ip}");
}

/// An authentication failure at `authenticate`, of a `secret`, for `reason`.
fn auth_failure(secret: &str, reason: &str) -> (String, String, String, Option<String>) {
    (
        "auth_failure".to_string(),
        secret.to_string(),
        "authenticate".to_string(),
        Some(reason.to_string()),
    )
}

fn url_or_skip(test: &str) -> Option<String> {
    let url = try_database_url();
    if url.is_none() {
        eprintln!("SKIP {test}: DATABASE_URL not set");
    }
    url
}

fn assert_unauthenticated<T: std::fmt::Debug>(outcome: Result<T, Status>, what: &str) {
    let status = outcome.expect_err(what);
    assert_eq!(status.code(), Code::Unauthenticated, "{what}: {status}");
}

/// The handshake's own refusals: no bearer, a payload that is not one, a payload with a byte
/// outside visible ASCII (not UTF-8, not ASCII, a control byte, a trailing line break), a
/// token that does not validate, one past its validity, one revoked. Each is one record
/// naming its client, as presenting a bearer token; the ended session's names its
/// principal and tenant too.
#[tokio::test]
async fn each_handshake_refusal_is_recorded_once_naming_its_client() {
    let Some(url) = url_or_skip("each_handshake_refusal_is_recorded_once_naming_its_client") else {
        return;
    };
    let rig = serve(&url, Proxy::Trusted { per_ip: UNLIMITED }).await;
    let revoked = rig.mint_in_tenant("p3d-jti-revoked", 3600);
    rig.revocation.revoke("p3d-jti-revoked", 3600).await.unwrap();
    let expired = rig.mint("p3d-jti-expired", -3600);
    let kept = rig.mint("p3d-jti-non-ascii", 3600);
    let bearer = |token: &str| format!("Bearer {token}").into_bytes();
    let cases: [(&str, Vec<u8>, &str, &str); 12] = [
        ("198.51.100.11", Vec::new(), "", "Authentication required"),
        (
            "198.51.100.12",
            b"Basic p3d-flight-marker-basic".to_vec(),
            "p3d-flight-marker-basic",
            MALFORMED,
        ),
        // Not UTF-8: once decoded lossily into a token that did not validate.
        (
            "198.51.100.16",
            [b"Bearer ".as_slice(), &[0xff, 0xfe], kept.as_bytes()].concat(),
            &kept,
            MALFORMED,
        ),
        // UTF-8, but not ASCII.
        ("198.51.100.17", bearer(&format!("{kept}\u{e9}")), &kept, MALFORMED),
        // ASCII, but a control byte inside the token.
        ("198.51.100.18", bearer(&kept.replacen('.', "\u{1}.", 1)), &kept, MALFORMED),
        // A token that validates, followed by a line break: no header value carries one.
        ("198.51.100.19", bearer(&format!("{kept}\r\n")), &kept, MALFORMED),
        // The edges of visible ASCII: DEL is outside it; a tab is inside it, so a tab after
        // the scheme is another scheme, and one inside a credential reaches the validator.
        ("198.51.100.41", bearer(&format!("{kept}\u{7f}")), &kept, MALFORMED),
        ("198.51.100.42", format!("Bearer\t{kept}").into_bytes(), &kept, MALFORMED),
        (
            "198.51.100.43",
            bearer("p3d-flight-marker\tinner"),
            "p3d-flight-marker\tinner",
            "Token is invalid",
        ),
        (
            "198.51.100.13",
            bearer("p3d-flight-marker-not-a-token"),
            "p3d-flight-marker-not-a-token",
            "Token is invalid",
        ),
        ("198.51.100.14", bearer(&expired), &expired, "Token has expired"),
        ("198.51.100.15", bearer(&revoked), &revoked, "Token has been revoked"),
    ];
    for (client, payload, secret, reason) in &cases {
        let refused = rig.handshake_bytes(payload, client).await;
        if *reason == MALFORMED {
            let refused = refused.expect_err(client);
            assert_eq!(
                (refused.code(), refused.message()),
                (Code::Unauthenticated, "Invalid authentication format"),
                "{client}"
            );
        } else {
            assert_unauthenticated(refused, client);
        }
        let secrets: &[&str] = if secret.is_empty() { &[] } else { &[secret] };
        assert_eq!(the_record_from(client, secrets), auth_failure("jwt_token", reason), "{client}");
        assert_names_the_principal(client, *secret == revoked.as_str());
    }
}

/// What a payload that is not a bearer credential is recorded as.
const MALFORMED: &str = "Invalid Authorization header format";

/// A session call's refusals: no session, a header that is not one, a session that does
/// not validate, a session whose bearer was revoked after it opened. Each is one record
/// naming its client, as presenting a session token; the ended session's names its
/// principal and tenant too.
#[tokio::test]
async fn each_session_refusal_is_recorded_once_naming_its_client() {
    let Some(url) = url_or_skip("each_session_refusal_is_recorded_once_naming_its_client") else {
        return;
    };
    let rig = serve(&url, Proxy::Trusted { per_ip: UNLIMITED }).await;

    let no_session = "198.51.100.21";
    assert_unauthenticated(rig.health_check(None, no_session).await, no_session);
    assert_eq!(
        the_record_from(no_session, &[]),
        auth_failure("session_token", "Authentication required")
    );

    let not_bearer = "198.51.100.22";
    let basic = "Basic p3d-flight-marker-session-basic";
    assert_unauthenticated(rig.health_check(Some(basic), not_bearer).await, not_bearer);
    assert_eq!(
        the_record_from(not_bearer, &["p3d-flight-marker-session-basic"]),
        auth_failure("session_token", "Invalid Authorization header format")
    );

    let invalid = "198.51.100.23";
    let garbage = "Bearer p3d-flight-marker-not-a-session";
    assert_unauthenticated(rig.health_check(Some(garbage), invalid).await, invalid);
    assert_eq!(
        the_record_from(invalid, &["p3d-flight-marker-not-a-session"]),
        auth_failure("session_token", "Token is invalid")
    );

    let ended = "198.51.100.24";
    let session = rig
        .handshake(&format!("Bearer {}", rig.mint_in_tenant("p3d-jti-ended", 3600)), ended)
        .await;
    let session = session.unwrap();
    rig.revocation.revoke("p3d-jti-ended", 3600).await.unwrap();
    assert_unauthenticated(
        rig.health_check(Some(&format!("Bearer {session}")), ended).await,
        ended,
    );
    assert_eq!(
        the_record_from(ended, &[&session]),
        auth_failure("session_token", "Token has been revoked")
    );
    for (client, is_ended) in [
        (no_session, false),
        (not_bearer, false),
        (invalid, false),
        (ended, true),
    ] {
        assert_names_the_principal(client, is_ended);
    }
}

/// The control: a handshake and a session call that are admitted write no record.
#[tokio::test]
async fn an_admitted_handshake_and_call_write_no_record() {
    let Some(url) = url_or_skip("an_admitted_handshake_and_call_write_no_record") else {
        return;
    };
    let rig = serve(&url, Proxy::Trusted { per_ip: UNLIMITED }).await;
    let client = "198.51.100.31";
    let session = rig
        .handshake(&format!("Bearer {}", rig.mint("p3d-jti-kept", 3600)), client)
        .await
        .unwrap();
    rig.health_check(Some(&format!("Bearer {session}")), client).await.unwrap();
    assert!(records_from(client).is_empty(), "{:?}", records_from(client));
}

/// Behind a trusted proxy, the record and the address budget name the same client: the
/// forwarded one. A client's second handshake is refused as over its budget; another
/// client behind the same proxy still has its own.
#[tokio::test]
async fn behind_a_trusted_proxy_the_record_and_the_charge_name_the_forwarded_client() {
    let Some(url) =
        url_or_skip("behind_a_trusted_proxy_the_record_and_the_charge_name_the_forwarded_client")
    else {
        return;
    };
    // One token a second: each attempt is checked only if it finished inside the refill.
    for attempt in 0..5_u8 {
        let rig = serve(&url, Proxy::Trusted { per_ip: 1 }).await;
        let (first, second) = (format!("198.51.100.4{attempt}"), format!("198.51.100.5{attempt}"));
        let start = std::time::Instant::now();
        let refused = rig.handshake("Bearer p3d-flight-marker-charged", &first).await;
        let again = rig.handshake("Bearer p3d-flight-marker-charged", &first).await;
        let other = rig.handshake("Bearer p3d-flight-marker-charged", &second).await;
        if start.elapsed() >= std::time::Duration::from_secs(1) {
            continue;
        }
        assert_unauthenticated(refused, "the first client's handshake");
        let again = again.expect_err("the first client's second handshake");
        assert_eq!(again.code(), Code::ResourceExhausted, "{again}");
        assert_unauthenticated(other, "a second client behind the same proxy");
        assert_eq!(
            the_record_from(&first, &["p3d-flight-marker-charged"]),
            auth_failure("jwt_token", "Token is invalid")
        );
        assert_eq!(
            the_record_from(&second, &["p3d-flight-marker-charged"]),
            auth_failure("jwt_token", "Token is invalid")
        );
        return;
    }
    panic!("every attempt took a refill period or longer: the charge was never checked");
}

/// With no proxy trusted, a forwarded header names nobody: the record names the peer.
#[tokio::test]
async fn from_an_untrusted_peer_the_record_names_the_peer() {
    let Some(url) = url_or_skip("from_an_untrusted_peer_the_record_names_the_peer") else {
        return;
    };
    let rig = serve(&url, Proxy::Untrusted).await;
    let before = records_from("127.0.0.1").len();
    assert_unauthenticated(rig.health_check(None, "198.51.100.61").await, "untrusted");
    assert!(records_from("198.51.100.61").is_empty());
    assert_eq!(records_from("127.0.0.1").len(), before + 1);
}

/// An exchange carries requests with no headers of their own: one refused once the
/// exchange's session has ended is recorded as from the client that opened it, naming its
/// principal and tenant.
#[tokio::test]
async fn a_refused_exchange_request_is_recorded_as_from_the_client_that_opened_it() {
    let Some(url) =
        url_or_skip("a_refused_exchange_request_is_recorded_as_from_the_client_that_opened_it")
    else {
        return;
    };
    let rig = serve(&url, Proxy::Trusted { per_ip: UNLIMITED }).await;
    let client = "198.51.100.71";
    let session = rig
        .handshake(&format!("Bearer {}", rig.mint_in_tenant("p3d-jti-exchange", 3600)), client)
        .await
        .unwrap();

    let (send, carried) = tokio::sync::mpsc::channel::<FlightData>(4);
    let mut request = Request::new(tokio_stream::wrappers::ReceiverStream::new(carried));
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {session}").parse().unwrap());
    forwarded(&mut request, client);
    let mut answers = rig.client().await.do_exchange(request).await.unwrap().into_inner();
    assert!(records_from(client).is_empty(), "the opening call was admitted");

    rig.revocation.revoke("p3d-jti-exchange", 3600).await.unwrap();
    let message = ExchangeMessage::Request {
        correlation_id: "p3d-carried".to_string(),
        request_type:   RequestType::Query {
            query:     "{ notes { id } }".to_string(),
            variables: None,
        },
    };
    send.send(FlightData {
        app_metadata: message.to_json_bytes().unwrap().into(),
        ..Default::default()
    })
    .await
    .unwrap();
    // Bounded: an exchange that keeps serving the carried request never ends on its own,
    // since this test holds the sender open.
    let ended = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            match answers.next().await {
                Some(Ok(_)) => {},
                Some(Err(status)) => break status,
                None => panic!("the exchange ended without refusing the carried request"),
            }
        }
    })
    .await
    .expect("the exchange kept serving the carried request after its bearer was revoked");
    assert_eq!(ended.code(), Code::Unauthenticated, "{ended}");
    assert_eq!(
        the_record_from(client, &[&session]),
        auth_failure("session_token", "Token has been revoked")
    );
    assert_names_the_principal(client, true);
}

/// The document this suite serves loads, checked with no database.
#[test]
fn the_document_loads_without_a_database() {
    CompiledSchema::from_json(&serde_json::to_string(&schema()).unwrap(), false).unwrap();
}
