//! `GET /rest/v1/{resource}/stream` end to end, against a real observer runtime (#1309).
//!
//! **The defect this suite exists for.** The endpoint's live branch subscribed to
//! `RestState.event_transport`, an `Option<Arc<dyn EventTransport>>` that was `None` at
//! its only construction site. Populating it would not have produced a working stream:
//! `EventTransport::subscribe` is a **competing consumer** on all three transports —
//! `InMemoryTransport` hands out one mpsc receiver behind a mutex,
//! `PostgresNotifyTransport` calls `record_dispatched` on every batch it hands over, and
//! `NatsTransport` builds every subscriber on the same durable consumer name. So each
//! open browser tab would have taken events *away from the observer executor*, and
//! observers would have stopped firing for whatever a client happened to receive. That is
//! strictly worse than the honest `501` the endpoint used to return, and no test could
//! have seen it, because nothing could reach the branch.
//!
//! The stream now hangs off the `EventBridge`'s broadcast fan-out, which sits
//! *downstream* of the executor: the observer runtime holds the single transport
//! subscription, processes each event, and only then forwards. A reader here cannot
//! starve the executor no matter how many readers there are.
//!
//! **The mandated acceptance test is `an_open_stream_does_not_stop_the_observer_from_firing`**:
//! open a stream, write one change-log row, and assert both that the stream delivered it
//! *and* that the observer's webhook fired for the same event. A suite that asserted only
//! the first would pass on the competing-consumer wiring this issue is about.
//!
//! **Execution engine:** none · **Infrastructure:** `PostgreSQL` (`DATABASE_URL`),
//! a `wiremock` webhook (needs the outbound bypass — see `require_outbound_bypass`)
//! **Parallelism:** safe (unique entity type per test, ephemeral ports), but the suite
//! shares the observer schema DDL → run `--test-threads=1`.

#![cfg(all(feature = "observers", feature = "rest"))]
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are the failure mechanism
#![allow(clippy::missing_panics_doc)] // Reason: test helpers, panics are expected
#![allow(missing_docs)] // Reason: test code
#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: test diagnostics
#![allow(clippy::doc_markdown)] // Reason: test comments reference identifiers
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

mod observer_test_helpers;

use std::{sync::Arc, time::Duration};

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    runtime::{Executor, subscription::SubscriptionManager},
    schema::RestConfig,
    security::{OidcConfig, OidcValidator},
};
use fraiseql_server::{
    api_key::{ApiKeyAuthenticator, ApiKeyConfig, postgres::PgApiKeyStore},
    identity::{EnrichmentQueryConfig, IdentityResolver},
    middleware::{OidcAuthState, TenantClaim, oidc_auth_middleware},
    observers::runtime::{ObserverRuntime, ObserverRuntimeConfig, decimal_documents},
    routes::{
        graphql::AppState,
        rest::{RestMountConfig, resource::RestRouteTable, rest_query_router},
    },
    subscriptions::{EntityEventFanout, EventBridge, EventBridgeConfig},
    token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
};
use fraiseql_test_support::{issuer::TestIssuer, try_database_url};
use fraiseql_test_utils::schema_builder::{
    TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder,
};
use observer_test_helpers::*;
use uuid::Uuid;

/// How long to wait for one SSE frame. Generous: the runtime polls the change log
/// every 50 ms and the webhook round-trips through wiremock.
const FRAME_TIMEOUT: Duration = Duration::from_secs(15);

/// The full production wiring, assembled the way `server/lifecycle.rs` and
/// `server/routing/state.rs` do it between them: one fan-out handle, given to the
/// `EventBridge` that publishes into it and to the `AppState` the REST mount reads it
/// from.
struct Rig {
    runtime:       ObserverRuntime,
    bridge_handle: tokio::task::JoinHandle<()>,
    base_url:      String,
    /// The REST resource name derived for `entity_type`, discovered from the route
    /// table rather than assumed — a hard-coded `/orders/stream` would go quietly
    /// 404 if the derivation ever renamed it, and a 404 is not distinguishable from
    /// "the stream delivered nothing" by a test that only waits for a frame.
    resource:      String,
    /// The bearer each request carries, on a rig mounted behind the auth layer.
    bearer:        Option<String>,
    /// The API key each request carries, on a rig that admits by key.
    api_key:       Option<String>,
}

/// A rig mounted behind the auth layer the server puts in front of the REST mount: an
/// issuer it trusts, and the revocation manager both the layer and the handlers consult.
struct SignIn {
    issuer:      TestIssuer,
    revocation:  Arc<TokenRevocationManager>,
    /// The actor table `[identity.enrichment]` resolves the reader from, when enabled. Its
    /// answer is never cached, so each check reads the table.
    actor_table: Option<String>,
    /// Whether the actor table's `role` column grants the reader its roles.
    roles:       bool,
}

/// The subject the signed-in rig's bearer names.
const SUBJECT: &str = "stream-reader";

impl Rig {
    async fn start(pool: &sqlx::PgPool, entity_type: &str) -> Self {
        Self::start_with(pool, entity_type, |_| {}).await
    }

    /// [`start_with`](Self::start_with), admitting by the Postgres-stored API keys of
    /// `store`, each looked up again at every re-check; the stream presents `key`.
    async fn start_with_api_key(
        pool: &sqlx::PgPool,
        entity_type: &str,
        store: PgApiKeyStore,
        key: String,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
    ) -> Self {
        let authenticator = ApiKeyAuthenticator::from_config(&ApiKeyConfig {
            enabled:        true,
            header:         "x-api-key".into(),
            hash_algorithm: "sha256".into(),
            storage:        "postgres".into(),
            static_keys:    vec![],
        })
        .expect("a postgres key store configures an authenticator")
        .with_postgres(store);
        let mut rig =
            Self::mount(pool, entity_type, adjust, None, Some(Arc::new(authenticator))).await;
        rig.api_key = Some(key);
        rig
    }

    /// [`start_with`](Self::start_with), mounted behind the auth layer as the server
    /// mounts it, with a bearer for [`SUBJECT`] issued ten seconds ago.
    async fn start_signed_in(
        pool: &sqlx::PgPool,
        entity_type: &str,
        actor_table: Option<&str>,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
    ) -> (Self, SignIn) {
        Self::signed_in_rig(pool, entity_type, actor_table, false, adjust).await
    }

    /// [`start_signed_in`](Self::start_signed_in), the reader granted the roles the
    /// `role` column of `actor_table` holds.
    async fn start_signed_in_with_roles(
        pool: &sqlx::PgPool,
        entity_type: &str,
        actor_table: &str,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
    ) -> (Self, SignIn) {
        Self::signed_in_rig(pool, entity_type, Some(actor_table), true, adjust).await
    }

    async fn signed_in_rig(
        pool: &sqlx::PgPool,
        entity_type: &str,
        actor_table: Option<&str>,
        roles: bool,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
    ) -> (Self, SignIn) {
        let issuer = TestIssuer::start().await;
        let store: Arc<dyn RevocationStore> = Arc::new(InMemoryRevocationStore::new());
        let revocation = Arc::new(TokenRevocationManager::new(store, false, false, 86_400));
        let sign_in = SignIn {
            issuer,
            revocation,
            actor_table: actor_table.map(str::to_string),
            roles,
        };
        let mut rig = Self::mount(pool, entity_type, adjust, Some(&sign_in), None).await;
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let claims = sign_in
            .issuer
            .claims()
            .set("sub", SUBJECT)
            .set("jti", "stream-bearer")
            .set("iat", now - 10)
            .set("exp", now + 3600);
        rig.bearer = Some(sign_in.issuer.mint(&claims));
        (rig, sign_in)
    }

    /// [`start`](Self::start), with `adjust` applied to the schema before anything reads it.
    async fn start_with(
        pool: &sqlx::PgPool,
        entity_type: &str,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
    ) -> Self {
        Self::mount(pool, entity_type, adjust, None, None).await
    }

    /// The rig, behind the auth layer when `sign_in` is given.
    async fn mount(
        pool: &sqlx::PgPool,
        entity_type: &str,
        adjust: impl FnOnce(&mut fraiseql_core::schema::CompiledSchema),
        sign_in: Option<&SignIn>,
        api_key: Option<Arc<ApiKeyAuthenticator>>,
    ) -> Self {
        // A REST-enabled schema whose one type is named for the change-log rows this
        // test writes. The stream filters on the GraphQL TYPE name, so these must be
        // the same string — the pre-#1309 branch filtered on the resource name
        // (`orders`), which nothing ever stamps.
        let mut schema = TestSchemaBuilder::new()
            .with_type(
                TestTypeBuilder::new(entity_type, CHANGE_LOG_IMAGE_VIEW)
                    .with_field(
                        TestFieldBuilder::new("id", fraiseql_core::schema::FieldType::Id).build(),
                    )
                    .with_field(
                        TestFieldBuilder::nullable(
                            "status",
                            fraiseql_core::schema::FieldType::String,
                        )
                        .build(),
                    )
                    .build(),
            )
            .with_query(
                TestQueryBuilder::new("orders", entity_type)
                    .with_sql_source(CHANGE_LOG_IMAGE_VIEW)
                    .build(),
            )
            .build();
        schema.rest_config = Some(RestConfig {
            enabled: true,
            ..RestConfig::default()
        });
        adjust(&mut schema);

        let route_table =
            RestRouteTable::from_compiled_schema(&schema).expect("REST route derivation");
        let resource = route_table
            .resources
            .iter()
            .find(|r| r.type_name == entity_type)
            .unwrap_or_else(|| {
                panic!(
                    "no REST resource derived for type {entity_type}; derived: {:?}",
                    route_table.resources.iter().map(|r| &r.name).collect::<Vec<_>>()
                )
            })
            .name
            .clone();

        // One fan-out, two holders — exactly as `Server` does it.
        let fanout = EntityEventFanout::default();

        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
        let bridge = EventBridge::new(Arc::clone(&manager), EventBridgeConfig::new())
            .with_entity_fanout(fanout.clone());
        let sender = bridge.sender();

        let url = try_database_url().expect("DATABASE_URL");
        // A stream's reader reads each event's row from the type's view.
        ensure_change_log_image_view(pool).await.expect("the row view is created");
        let adapter = Arc::new(PostgresAdapter::new(&url).await.expect("connect"));
        let executor = Arc::new(Executor::new(schema, adapter));

        // The change log's documents are read as `Server` reads them: as the schema types
        // them, so a `Decimal` keeps its digits (#1763).
        let config = ObserverRuntimeConfig::new(pool.clone())
            .with_poll_interval(50)
            .with_documents(decimal_documents(Arc::clone(&executor)));
        let mut runtime = ObserverRuntime::new(config);
        runtime.set_event_bridge_sender(sender);
        runtime.start().await.expect("observer runtime must start");
        let bridge_handle = bridge.spawn();

        // The reader a resumed stream catches up from (#1310), derived from the runtime as
        // `Server` derives it: keyed on the listener id the runtime polls under (a reader
        // keyed on any other id would answer for a delivery order this deployment never
        // had), and reading documents as the runtime does.
        let replay = runtime.stream_replay_reader().expect("a PostgreSQL change-log runtime");
        let mut state = AppState::new(executor)
            .with_entity_event_fanout(fanout)
            .with_stream_replay(replay);
        if let Some(api_key) = api_key {
            state = state.with_api_key_authenticator(api_key);
            // Each re-check looks the key up again.
            state.stream_key_recheck_interval = Duration::ZERO;
        }
        let (state, auth_state) = match sign_in {
            Some(sign_in) => {
                let (state, auth_state) = signed_in(state, sign_in, pool).await;
                (state, Some(auth_state))
            },
            None => (state, None),
        };
        let mut router =
            rest_query_router(&state, &RestMountConfig::default()).expect("REST query router");
        if let Some(auth_state) = auth_state {
            router = router.route_layer(axum::middleware::from_fn_with_state(
                auth_state,
                oidc_auth_middleware,
            ));
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        Self {
            runtime,
            bridge_handle,
            base_url: format!("http://{addr}/rest/v1"),
            resource,
            bearer: None,
            api_key: None,
        }
    }

    /// Open a stream and return a reader over its frames.
    ///
    /// Asserts the status here rather than in each test: a `501` or `404` read as a
    /// silent stream otherwise, and every test below would fail as a timeout naming
    /// the wrong cause.
    async fn open_stream(&self) -> StreamReader {
        let response = self.stream_response(None).await;
        assert_eq!(
            response.status(),
            200,
            "the stream must open; a 501 here means the fan-out never reached RestState"
        );
        StreamReader {
            response,
            buffer: String::new(),
        }
    }

    /// Reconnect the way a browser `EventSource` does: same URL, plus the id of the last
    /// event it received (#1310).
    async fn resume_stream(&self, last_event_id: &str) -> StreamReader {
        let response = self.stream_response(Some(last_event_id)).await;
        assert_eq!(
            response.status(),
            200,
            "a resume must open the stream; a 501/410/413 here is a refusal, not a replay"
        );
        StreamReader {
            response,
            buffer: String::new(),
        }
    }

    /// The raw response, so a test can assert on a refusal status as well as on frames.
    async fn stream_response(&self, last_event_id: Option<&str>) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .get(format!("{}/{}/stream", self.base_url, self.resource))
            .header("accept", "text/event-stream");
        if let Some(id) = last_event_id {
            request = request.header("last-event-id", id);
        }
        if let Some(bearer) = &self.bearer {
            request = request.bearer_auth(bearer);
        }
        if let Some(key) = &self.api_key {
            request = request.header("x-api-key", key);
        }
        request.send().await.expect("stream request")
    }

    async fn stop(mut self) {
        let _ = self.runtime.stop().await;
        self.bridge_handle.abort();
    }
}

/// `state` and the auth layer in front of it, as `server/routing` mounts them for
/// `sign_in`: the revocation manager on the state the handlers read and on the layer, and
/// the identity resolver when the rig enables `[identity.enrichment]`.
async fn signed_in(
    mut state: AppState,
    sign_in: &SignIn,
    pool: &sqlx::PgPool,
) -> (AppState, OidcAuthState) {
    state = state.with_revocation_manager(Arc::clone(&sign_in.revocation));
    if let Some(table) = &sign_in.actor_table {
        let mut profile = serde_json::json!({
            "enabled": true,
            "query": format!("SELECT org_id FROM {table} WHERE sub = $sub"),
            "map": {"org_id": "org_id"},
            "cache_ttl_secs": 0,
        });
        if sign_in.roles {
            profile["query"] = format!("SELECT org_id, role FROM {table} WHERE sub = $sub").into();
            profile["roles"] = "role".into();
        }
        let enrichment: EnrichmentQueryConfig =
            serde_json::from_value(profile).expect("[identity.enrichment] profile");
        state = state.with_identity_resolver(Arc::new(IdentityResolver::postgres(
            enrichment,
            pool.clone(),
            "tenant_id",
        )));
    }
    let config = OidcConfig {
        issuer: Some(sign_in.issuer.issuer().to_string()),
        audience: Some(sign_in.issuer.audience().to_string()),
        required: true,
        allowed_algorithms: vec!["ES256".to_string()],
        ..OidcConfig::default()
    };
    let validator = OidcValidator::new(config).await.expect("the test issuer's validator");
    let auth_state = OidcAuthState::new(Arc::new(validator), TenantClaim(Arc::from("tenant_id")))
        .with_revocation(Some(Arc::clone(&sign_in.revocation)));
    (state, auth_state)
}

/// Reads an open SSE response, accumulating raw bytes until a predicate is satisfied.
struct StreamReader {
    response: reqwest::Response,
    buffer:   String,
}

impl StreamReader {
    /// Read until the accumulated stream contains `needle`, or the deadline passes.
    ///
    /// Returns everything read, so a failure can print what *did* arrive — a
    /// heartbeat-only stream and a stream carrying the wrong entity are different
    /// diagnoses and a bare timeout distinguishes neither.
    async fn read_until(&mut self, needle: &str, timeout: Duration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.buffer.contains(needle) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for {needle:?} on the stream.\n--- received ---\n{}\n---",
                self.buffer
            );
            let chunk = tokio::time::timeout(remaining, self.response.chunk())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {needle:?}.\n--- received ---\n{}\n---",
                        self.buffer
                    )
                })
                .expect("stream read")
                .expect("stream ended before the expected frame");
            self.buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
        self.buffer.clone()
    }

    /// Read until the server ends the stream, or the deadline passes; everything read.
    async fn read_to_end(&mut self, timeout: Duration) -> String {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let chunk = tokio::time::timeout(remaining, self.response.chunk())
                .await
                .unwrap_or_else(|_| {
                    panic!("the stream did not end.\n--- received ---\n{}\n---", self.buffer)
                })
                .expect("stream read");
            match chunk {
                Some(chunk) => self.buffer.push_str(&String::from_utf8_lossy(&chunk)),
                None => return self.buffer.clone(),
            }
        }
    }
}

/// The SSE `id:` of the frame carrying `needle` — what a browser stores and re-sends as
/// `Last-Event-ID`.
///
/// Read out of the wire bytes rather than out of the database, because the resume is
/// only honest if the value the client *received* is the one it can come back with.
fn wire_id_of(frames: &str, needle: &str) -> String {
    let (before, _) = frames.split_once(needle).unwrap_or_else(|| {
        panic!("no frame carrying {needle} in:\n{frames}");
    });
    before
        .rsplit("id: ")
        .next()
        .and_then(|tail| tail.split('\n').next())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| panic!("the frame carrying {needle} has no id: field:\n{frames}"))
        .to_string()
}

// ---------------------------------------------------------------------------

/// **The acceptance test for #1309.** An open REST stream must not take the event away
/// from the observer executor.
///
/// Both halves are load-bearing. Asserting only that the stream delivered would have
/// passed on the wiring this issue refused — `event_transport: Some(transport)` with a
/// per-request `subscribe` — because the browser is exactly who *wins* that race. The
/// observer's webhook firing for the same change-log row is what says the two consumers
/// are parallel rather than competing.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_open_stream_does_not_stop_the_observer_from_firing() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");

    let mock_server = MockWebhookServer::start().await;
    mock_server.mock_success().await;
    create_test_observer(
        &pool,
        &format!("stream-fanout-{test_id}"),
        Some(&entity_type),
        Some("INSERT"),
        None,
        &mock_server.webhook_url(),
    )
    .await
    .expect("create observer");

    let rig = Rig::start(&pool, &entity_type).await;
    let mut stream = rig.open_stream().await;

    let order_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &order_id,
        serde_json::json!({"id": order_id, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");

    // Half one: the stream delivered it, as an `insert` frame carrying the row.
    let received = stream.read_until(&order_id, FRAME_TIMEOUT).await;
    assert!(
        received.contains("event: insert"),
        "the frame must be typed `insert`, got:\n{received}"
    );

    // Half two: and the observer fired for the SAME event anyway. This is the
    // assertion the competing-consumer wiring would have failed.
    wait_for_webhook(&mock_server, 1, Duration::from_secs(15)).await;
    let requests = mock_server.received_requests().await;
    assert_eq!(requests.len(), 1, "the observer must have fired exactly once");

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// #1763: a `Decimal` in a change-log document keeps its stored digits on every reader of
/// the log. The observer's webhook (the listener), the live stream (the subscription tail)
/// and a resumed stream (the replay reader) each carry `1.50` with its scale and a 22-digit
/// value whole, where a JSON number would give `1.5` and an `f64` rounding.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_decimal_keeps_its_digits_on_every_reader_of_the_change_log() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let mock_server = MockWebhookServer::start().await;
    mock_server.mock_success().await;
    create_test_observer(
        &pool,
        &format!("stream-decimal-{test_id}"),
        Some(&entity_type),
        Some("INSERT"),
        None,
        &mock_server.webhook_url(),
    )
    .await
    .expect("create observer");

    let rig = Rig::start_with(&pool, &entity_type, |schema| {
        schema.types[0].fields.push(
            TestFieldBuilder::nullable("amount", fraiseql_core::schema::FieldType::Decimal).build(),
        );
    })
    .await;
    let document = |id: &str, amount: &str| {
        format!(r#"{{"id": "{id}", "status": "placed", "amount": {amount}}}"#)
    };

    // Live: the stream and the observer's webhook.
    let mut stream = rig.open_stream().await;
    let live_id = Uuid::new_v4().to_string();
    insert_change_log_text(&pool, "INSERT", &entity_type, &live_id, &document(&live_id, "1.50"))
        .await
        .expect("insert the live row");
    let frames = stream.read_until(&live_id, FRAME_TIMEOUT).await;
    assert!(
        frames.contains(r#""amount":"1.50""#),
        "the live frame must carry the Decimal's digits, got:\n{frames}"
    );
    wait_for_webhook(&mock_server, 1, Duration::from_secs(15)).await;
    let bodies = mock_server.received_requests().await;
    assert!(
        bodies.iter().any(|body| body.to_string().contains(r#""amount":"1.50""#)),
        "the observer's webhook must carry the Decimal's digits, got: {bodies:?}"
    );
    let last_event_id = wire_id_of(&frames, &live_id);
    drop(stream);

    // Replayed: a row written while the client was away.
    let missed_id = Uuid::new_v4().to_string();
    insert_change_log_text(
        &pool,
        "INSERT",
        &entity_type,
        &missed_id,
        &document(&missed_id, "12345678901234567890.12"),
    )
    .await
    .expect("insert the missed row");
    let mut resumed = rig.resume_stream(&last_event_id).await;
    let replayed = resumed.read_until(&missed_id, FRAME_TIMEOUT).await;
    assert!(
        replayed.contains(r#""amount":"12345678901234567890.12""#),
        "the replayed frame must carry every digit, got:\n{replayed}"
    );

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// Two concurrent streams both receive the same event.
///
/// The direct expression of "fan-out, not competing consumer": on every
/// `EventTransport`, a second subscriber either takes events from the first
/// (`InMemoryTransport`, `NatsTransport` on a shared durable consumer) or consumes rows
/// the first has already marked dispatched (`PostgresNotifyTransport`). A broadcast
/// cannot express that, and this is what says so.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn two_open_streams_each_receive_every_event() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let rig = Rig::start(&pool, &entity_type).await;

    let mut first = rig.open_stream().await;
    let mut second = rig.open_stream().await;

    let order_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &order_id,
        serde_json::json!({"id": order_id, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");

    first.read_until(&order_id, FRAME_TIMEOUT).await;
    second.read_until(&order_id, FRAME_TIMEOUT).await;

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// A stream carries its own resource's events and no others.
///
/// The entity gate, end to end. Pins that the filter is on the GraphQL type name that
/// the change log stamps: a stream filtering on the *resource* name would deliver
/// nothing at all here, and this test would fail as a timeout rather than passing
/// vacuously.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_does_not_carry_another_entitys_events() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let other_type = format!("Invoice_{test_id}");
    let rig = Rig::start(&pool, &entity_type).await;
    let mut stream = rig.open_stream().await;

    // Written FIRST, so ordering makes the assertion deterministic: the change log is
    // processed in id order, so receiving the Order row first proves the Invoice row
    // was filtered rather than merely late.
    let invoice_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &other_type,
        &invoice_id,
        serde_json::json!({"id": invoice_id, "status": "unpaid"}),
        None,
    )
    .await
    .expect("insert other-entity row");

    let order_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &order_id,
        serde_json::json!({"id": order_id, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");

    let received = stream.read_until(&order_id, FRAME_TIMEOUT).await;
    assert!(
        !received.contains(&invoice_id),
        "a stream for {entity_type} must not carry {other_type} events; received:\n{received}"
    );

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

// ---------------------------------------------------------------------------
// AC 7 — a stream is a read of its type
// ---------------------------------------------------------------------------

/// A REST stream delivers its type's change events: it is a read of that type, and a field
/// the caller may not read is masked in each frame as a `GET` of the resource masks it —
/// here `secret`, which requires a scope no role grants.
#[tokio::test]
async fn a_stream_masks_a_field_the_caller_may_not_read() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let rig = Rig::start_with(&pool, &entity_type, |schema| {
        let order = schema.types.iter_mut().find(|t| t.name == entity_type.as_str()).unwrap();
        order.fields.push(
            fraiseql_core::schema::FieldDefinition::nullable(
                "secret",
                fraiseql_core::schema::FieldType::String,
            )
            .with_requires_scope("read:secret")
            .with_on_deny(fraiseql_core::schema::FieldDenyPolicy::Mask),
        );
        schema.security = Some(fraiseql_core::schema::SecurityConfig::default());
        schema.build_indexes();
    })
    .await;
    let mut stream = rig.open_stream().await;

    let order_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &order_id,
        serde_json::json!({"id": order_id, "status": "pending", "secret": "s3cr3t"}),
        None,
    )
    .await
    .expect("insert change log row");

    let received = stream.read_until(&order_id, FRAME_TIMEOUT).await;
    assert!(
        !received.contains("s3cr3t"),
        "a field the caller may not read was streamed; received:\n{received}"
    );

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// A stream's `id:` is an opaque resumption token (ruling AA 5), not the Change-Spine
/// `seq`: a server-wide position counts every change, those the stream withholds included.
#[tokio::test]
async fn a_stream_id_is_an_opaque_token_not_a_server_position() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let rig = Rig::start(&pool, &entity_type).await;
    let mut stream = rig.open_stream().await;
    let order_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &order_id,
        serde_json::json!({"id": order_id, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");

    let received = stream.read_until(&order_id, FRAME_TIMEOUT).await;
    let id = wire_id_of(&received, &order_id);
    assert!(id.parse::<i64>().is_err(), "the id is a server-wide position: {id}");

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

// ---------------------------------------------------------------------------
// #1310 — resumption
// ---------------------------------------------------------------------------

/// **The acceptance test for #1310.** A client that reconnects with the id of the last
/// event it received is given what it missed, and nothing it already had.
///
/// Before this issue the same request was answered `501 RESUMPTION_UNSUPPORTED`. Before
/// #1113 it was answered `200` with the gap silently skipped, which is what made the
/// refusal the better of the two.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_reconnecting_client_receives_exactly_what_it_missed() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let rig = Rig::start(&pool, &entity_type).await;

    // One event on the first connection; the client stores its id.
    let mut first = rig.open_stream().await;
    let seen_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &seen_id,
        serde_json::json!({"id": seen_id, "status": "seen"}),
        None,
    )
    .await
    .expect("insert the event the client receives");
    let frames = first.read_until(&seen_id, FRAME_TIMEOUT).await;
    let last_event_id = wire_id_of(&frames, &seen_id);
    drop(first);

    // Two more while it is away.
    let mut missed = Vec::new();
    for n in 0..2 {
        let id = Uuid::new_v4().to_string();
        insert_change_log_entry(
            &pool,
            "INSERT",
            &entity_type,
            &id,
            serde_json::json!({"id": id, "status": format!("missed-{n}")}),
            None,
        )
        .await
        .expect("insert a missed event");
        missed.push(id);
    }

    // It comes back with the id it holds.
    let mut resumed = rig.resume_stream(&last_event_id).await;
    let replayed = resumed.read_until(&missed[1], FRAME_TIMEOUT).await;

    for id in &missed {
        assert!(
            replayed.contains(id.as_str()),
            "the resume must carry {id}, which was written while the client was away; \
             received:\n{replayed}"
        );
    }
    assert!(
        !replayed.contains(&seen_id),
        "the resume must not re-send the event the client named as its last; \
         received:\n{replayed}"
    );

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// **The acceptance bar #1309's comment set for this issue**: a replaying client must not
/// consume rows the observer runtime has not dispatched yet.
///
/// The runtime is stopped before the missed rows are written, so the replay serves them
/// from the in-flight tail — the path where a reader that marked rows dispatched, or
/// took them from a queue, would silently deprive the observers. Restarting the runtime
/// then has to dispatch every one of them.
///
/// Asserting only that the replay delivered would pass on a reader that consumed.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_replaying_client_does_not_consume_rows_the_observer_has_not_dispatched() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");

    let mock_server = MockWebhookServer::start().await;
    mock_server.mock_success().await;
    create_test_observer(
        &pool,
        &format!("stream-replay-{test_id}"),
        Some(&entity_type),
        Some("INSERT"),
        None,
        &mock_server.webhook_url(),
    )
    .await
    .expect("create observer");

    let mut rig = Rig::start(&pool, &entity_type).await;

    let seen_id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &seen_id,
        serde_json::json!({"id": seen_id, "status": "seen"}),
        None,
    )
    .await
    .expect("insert the anchor event");
    let mut first = rig.open_stream().await;
    let frames = first.read_until(&seen_id, FRAME_TIMEOUT).await;
    let last_event_id = wire_id_of(&frames, &seen_id);
    drop(first);
    wait_for_webhook(&mock_server, 1, Duration::from_secs(15)).await;

    // Nothing dispatches from here on: the rows below stay in flight.
    rig.runtime.stop().await.expect("stop the runtime");

    let undispatched = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &undispatched,
        serde_json::json!({"id": undispatched, "status": "not-yet-dispatched"}),
        None,
    )
    .await
    .expect("insert an undispatched event");

    // The replay serves it from the in-flight tail.
    let mut resumed = rig.resume_stream(&last_event_id).await;
    resumed.read_until(&undispatched, FRAME_TIMEOUT).await;

    // And the observer still fires for it once the runtime resumes — which it cannot do
    // if the replay consumed the row.
    rig.runtime.start().await.expect("restart the runtime");
    wait_for_webhook(&mock_server, 2, Duration::from_secs(15)).await;
    let requests = mock_server.received_requests().await;
    assert_eq!(
        requests.len(),
        2,
        "the observer must fire for the row a replaying client read; a reader that \
         consumed it would leave this at 1"
    );

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// An id from no event on this stream is refused, not answered from the top of the log.
///
/// This is the retention answer: once the anchor has aged out, what followed it cannot be
/// established, and a `200` carrying a partial replay would be the same silent gap in a
/// new place.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn an_unresumable_id_is_refused_rather_than_answered() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");

    let entity_type = format!("Order_{test_id}");
    let rig = Rig::start(&pool, &entity_type).await;

    let gone = rig.stream_response(Some("1")).await;
    assert_eq!(
        gone.status(),
        410,
        "an id no event on this stream carries must be refused as unresumable"
    );
    let body = gone.text().await.unwrap_or_default();
    assert!(
        body.contains("RESUME_POINT_UNKNOWN"),
        "the refusal must name the code a client branches on: {body}"
    );

    let invalid = rig.stream_response(Some("not-an-id")).await;
    // Ruling AA 5: an id is a token this stream seals; one that does not open, whatever it
    // looks like, names no event here and takes the same 410.
    assert_eq!(invalid.status(), 410, "an id this stream never issued names nothing to resume");

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

// ---------------------------------------------------------------------------
// A selected field the event's image lacks (#2123).

/// [`Rig::start`] for a type that embeds a `customer`, with `table` captured as its row:
/// a write to it made outside a mutation stores the row, which holds no `customer`.
async fn start_embedding(pool: &sqlx::PgPool, entity_type: &str, table: &str) -> Rig {
    let entity = entity_type.to_string();
    let table = table.to_string();
    Rig::start_with(pool, entity_type, move |schema| {
        let customer_type = format!("{entity}Customer");
        schema.types.push(
            TestTypeBuilder::new(&customer_type, "v_rest_stream_customer")
                .with_field(
                    TestFieldBuilder::nullable("name", fraiseql_core::schema::FieldType::String)
                        .build(),
                )
                .build(),
        );
        let order = schema.types.iter_mut().find(|t| t.name == entity).expect("the type");
        order.fields.push(
            TestFieldBuilder::nullable(
                "customer",
                fraiseql_core::schema::FieldType::Object(customer_type),
            )
            .build(),
        );
        schema.subscribable.push(fraiseql_core::schema::SubscribableEntity {
            entity_type: entity,
            tables:      vec![table],
            pre_image:   false,
        });
        schema.build_indexes();
    })
    .await
}

/// A change-log row as the capture trigger writes it: marked as a captured write.
async fn insert_captured_row(pool: &sqlx::PgPool, entity_type: &str, id: &str) {
    sqlx::query(
        "INSERT INTO core.tb_entity_change_log
             (object_type, object_id, modification_type, object_data, extra_metadata)
         VALUES ($1, $2::uuid, 'UPDATE', $3, '{\"cdc_source\": \"fallback_trigger\"}')",
    )
    .bind(entity_type)
    .bind(id)
    .bind(serde_json::json!({"id": id, "status": "captured", "fk_customer": 7}))
    .execute(pool)
    .await
    .expect("insert the captured row");
}

/// The frame that carries `needle`, from its `event:` line on.
fn frame_carrying<'a>(frames: &'a str, needle: &str) -> &'a str {
    let (before, after) = frames.split_once(needle).expect("a frame carries it");
    let start = before.rfind("event:").expect("the frame names its event");
    let end = after.find("\n\n").map_or(frames.len(), |n| before.len() + needle.len() + n);
    &frames[start..end]
}

/// A mutation's document lacking the nullable `customer` is served as before, `null`. A
/// captured row lacking it is an `error` frame, which names the table and what outside
/// writes to it carry.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_captured_row_lacking_an_embedded_field_is_an_error_frame_naming_its_table() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let table = format!("tb_order_{test_id}");
    let rig = start_embedding(&pool, &entity_type, &table).await;
    let mut stream = rig.open_stream().await;

    let mutated = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "UPDATE",
        &entity_type,
        &mutated,
        serde_json::json!({"id": mutated, "status": "mutated"}),
        None,
    )
    .await
    .expect("insert the mutation's row");
    let captured = Uuid::new_v4().to_string();
    insert_captured_row(&pool, &entity_type, &captured).await;
    let frames = stream.read_until(&table, FRAME_TIMEOUT).await;

    let mutation_frame = frame_carrying(&frames, &mutated);
    assert!(
        mutation_frame.starts_with("event: update") && mutation_frame.contains("\"customer\":null"),
        "a mutation's event is served as before: {mutation_frame}"
    );
    let error_frame = frame_carrying(&frames, &table);
    assert!(error_frame.starts_with("event: error"), "{error_frame}");
    assert!(error_frame.contains("carry no `customer`"), "{error_frame}");

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

/// A resume replays the captured row as the live stream sends it: the replayed event is
/// projected by the same function, so it is a captured write too.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_replayed_captured_row_is_the_same_error_frame() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let table = format!("tb_order_{test_id}");
    let rig = start_embedding(&pool, &entity_type, &table).await;

    let mut first = rig.open_stream().await;
    let seen = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "UPDATE",
        &entity_type,
        &seen,
        serde_json::json!({"id": seen, "status": "seen"}),
        None,
    )
    .await
    .expect("insert the event the client receives");
    let last_event_id = wire_id_of(&first.read_until(&seen, FRAME_TIMEOUT).await, &seen);
    drop(first);

    let captured = Uuid::new_v4().to_string();
    insert_captured_row(&pool, &entity_type, &captured).await;
    let mut resumed = rig.resume_stream(&last_event_id).await;
    let frames = resumed.read_until(&table, FRAME_TIMEOUT).await;

    let error_frame = frame_carrying(&frames, &table);
    assert!(error_frame.starts_with("event: error"), "{error_frame}");
    assert!(error_frame.contains("carry no `customer`"), "{error_frame}");

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
}

// ---------------------------------------------------------------------------
// Stopping the runtime while the change-log fan-out is reading a batch.

/// A runtime whose change-log fan-out feeds `sender`, polling every 20 ms.
async fn fanout_runtime(
    pool: &sqlx::PgPool,
    sender: tokio::sync::mpsc::Sender<fraiseql_server::subscriptions::EntityEvent>,
) -> ObserverRuntime {
    let mut runtime =
        ObserverRuntime::new(ObserverRuntimeConfig::new(pool.clone()).with_poll_interval(20));
    runtime.set_event_bridge_sender(sender);
    runtime.start().await.expect("the runtime starts");
    runtime
}

/// Take the change log in a lock no read can share, and wait until the fan-out's read
/// is queued behind it: its batch is then under way and cannot finish.
async fn hold_the_change_log(pool: &sqlx::PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut lock = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE core.tb_entity_change_log IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    for _ in 0..500 {
        if !fanout_reads_in_flight(pool).await.is_empty() {
            return lock;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the fan-out's read never queued behind the lock");
}

/// The backends still running the fan-out's horizon read, or inside its transaction.
async fn fanout_reads_in_flight(pool: &sqlx::PgPool) -> Vec<(i32, String)> {
    sqlx::query_as(
        "SELECT pid, state FROM pg_stat_activity \
         WHERE datname = current_database() AND pid <> pg_backend_pid() \
           AND state <> 'idle' AND query LIKE '%pg_snapshot_xmin(pg_current_snapshot())%'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Write a row for a fresh entity type and wait for the fan-out to forward it.
async fn assert_the_fan_out_delivers(
    pool: &sqlx::PgPool,
    received: &mut tokio::sync::mpsc::Receiver<fraiseql_server::subscriptions::EntityEvent>,
) {
    let entity_type = format!("Order_{}", Uuid::new_v4().simple());
    let id = Uuid::new_v4().to_string();
    insert_change_log_entry(pool, "INSERT", &entity_type, &id, serde_json::json!({"id": id}), None)
        .await
        .expect("insert a change-log row");
    tokio::time::timeout(FRAME_TIMEOUT, async {
        while let Some(event) = received.recv().await {
            if format!("{event:?}").contains(&id) {
                return;
            }
        }
        panic!("the bridge channel closed");
    })
    .await
    .expect("the restarted fan-out forwards a new row");
}

/// A stop waits for the fan-out's current batch to end, so no read of the change log
/// is left running on the shared pool, and the runtime starts again.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stop_lets_the_fan_out_finish_its_batch_and_the_runtime_starts_again() {
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let observer = create_test_pool().await;
    let (sender, mut received) = tokio::sync::mpsc::channel(1024);
    let mut runtime = fanout_runtime(&pool, sender).await;

    let lock = hold_the_change_log(&observer).await;
    let release = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        lock.commit().await.unwrap();
    });
    runtime.stop().await.expect("stop");

    assert_eq!(
        fanout_reads_in_flight(&observer).await,
        vec![],
        "the stop returned with the fan-out's read still running"
    );
    release.await.unwrap();

    runtime.start().await.expect("the runtime starts again");
    assert_the_fan_out_delivers(&pool, &mut received).await;
    runtime.stop().await.expect("stop");
}

/// A batch that cannot finish does not hold the stop up: the fan-out is aborted once the
/// wait runs out, and the runtime starts again once the change log is free.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stop_does_not_wait_forever_for_a_batch_that_cannot_finish() {
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let observer = create_test_pool().await;
    let (sender, mut received) = tokio::sync::mpsc::channel(1024);
    let mut runtime = fanout_runtime(&pool, sender).await;

    let lock = hold_the_change_log(&observer).await;
    tokio::time::timeout(Duration::from_secs(15), runtime.stop())
        .await
        .expect("the stop returns while the batch is still blocked")
        .expect("stop");
    lock.commit().await.unwrap();

    runtime.start().await.expect("the runtime starts again");
    assert_the_fan_out_delivers(&pool, &mut received).await;
    runtime.stop().await.expect("stop");
}

/// A stop that cancels the fan-out while it waits for the reply to its `BEGIN` leaves no
/// connection of the shared pool inside a transaction, and the runtime starts again.
///
/// The reply is held by a relay, so the fan-out's batch cannot finish and the stop
/// cancels it once its wait runs out; the relay then lets the reply through. While the
/// runtime is idle, the fan-out's snapshot is the only transaction it starts, so the
/// `BEGIN` held is the fan-out's.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stop_that_cancels_the_fan_outs_transaction_start_leaves_the_pool_clean() {
    use std::str::FromStr;

    use fraiseql_test_support::held_replies::HeldReplies;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};

    let application = "fq-fanout-cancelled-begin";
    let observer = create_test_pool().await;
    setup_observer_schema(&observer).await.expect("schema setup");
    let direct = PgConnectOptions::from_str(&fraiseql_test_support::database_url()).unwrap();
    let relay = HeldReplies::start(format!("{}:{}", direct.get_host(), direct.get_port())).await;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(
            direct
                .host("127.0.0.1")
                .port(relay.port())
                .ssl_mode(PgSslMode::Disable)
                .application_name(application),
        )
        .await
        .unwrap();
    let (sender, mut received) = tokio::sync::mpsc::channel(1024);
    let mut runtime = fanout_runtime(&pool, sender).await;

    relay.arm();
    relay.wait_until_held(Duration::from_secs(10)).await;
    tokio::time::timeout(Duration::from_secs(30), runtime.stop())
        .await
        .expect("the stop returns while the fan-out waits for its reply")
        .expect("stop");
    relay.release();
    for _ in 0..500 {
        if pool.num_idle() == pool.size() as usize {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let inside: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE application_name = $1 AND state LIKE 'idle in transaction%'",
    )
    .bind(application)
    .fetch_one(&observer)
    .await
    .unwrap();
    assert_eq!(inside, 0, "a connection of the shared pool was left inside a transaction");

    runtime.start().await.expect("the runtime starts again");
    assert_the_fan_out_delivers(&pool, &mut received).await;
    runtime.stop().await.expect("stop");
}

/// The frame a stream ends with once its reader is no longer authenticated.
fn assert_ended_unauthenticated(frames: &str) {
    assert_ended_with(frames, "UNAUTHENTICATED");
}

/// The stream ends with one `error` frame carrying `code`, the code `/graphql` answers the
/// same refusal with.
fn assert_ended_with(frames: &str, code: &str) {
    let (_, refusal) = frames
        .split_once("event: error")
        .unwrap_or_else(|| panic!("the stream must end with an `error` frame:\n{frames}"));
    assert!(refusal.contains(code), "the `error` frame must carry {code}:\n{frames}");
}

/// A stream outlives the request that opened it: once its reader's sessions are ended
/// ("log out everywhere"), the next event is not delivered. The stream sends one `error`
/// frame and ends, so the client sees why and does not carry on as if connected.
///
/// The heartbeat is an hour, so only the event can end this stream.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_stops_at_the_next_event_once_its_reader_is_logged_out_everywhere() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");

    let (rig, sign_in) = Rig::start_signed_in(&pool, &entity_type, None, |schema| {
        schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 3600;
    })
    .await;
    let mut stream = rig.open_stream().await;

    let before = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &before,
        serde_json::json!({"id": before, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    stream.read_until(&before, FRAME_TIMEOUT).await;

    sign_in.revocation.revoke_all_for_user(SUBJECT).await.expect("revoke-all");
    let after = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &after,
        serde_json::json!({"id": after, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
    assert!(
        !frames.contains(&after),
        "no event is delivered once the reader is logged out:\n{frames}"
    );
    assert_ended_unauthenticated(&frames);
}

/// A stream with no event to deliver stops at its next heartbeat once its reader is
/// logged out everywhere, rather than staying open until an event comes.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_quiet_stream_stops_at_its_next_heartbeat_once_its_reader_is_logged_out() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");

    let (rig, sign_in) = Rig::start_signed_in(&pool, &entity_type, None, |schema| {
        schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 1;
    })
    .await;
    let mut stream = rig.open_stream().await;
    stream.read_until("event: ping", FRAME_TIMEOUT).await;

    sign_in.revocation.revoke_all_for_user(SUBJECT).await.expect("revoke-all");
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
    let after_refusal = frames.split_once("event: error").map_or("", |(_, rest)| rest);
    assert!(
        !after_refusal.contains("event: ping"),
        "nothing is written after the refusal:\n{frames}"
    );
    assert_ended_unauthenticated(&frames);
}

/// A stream's reader is resolved again before each frame, as a new request would be: once
/// `[identity.enrichment]` no longer resolves the reader (removed from the actor table),
/// the next event is not delivered and the stream ends with `FORBIDDEN`.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_stops_at_the_next_event_once_its_reader_no_longer_resolves() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let actors = format!("tf_stream_actor_{test_id}");
    // Reason: the table name is one the test made from a UUID, and the subject a constant.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {actors} (sub text PRIMARY KEY, org_id text NOT NULL);
         INSERT INTO {actors} VALUES ('{SUBJECT}', 'org-a');"
    )))
    .execute(&pool)
    .await
    .expect("actor table");

    let (rig, _sign_in) = Rig::start_signed_in(&pool, &entity_type, Some(&actors), |schema| {
        schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 3600;
    })
    .await;
    let mut stream = rig.open_stream().await;

    let before = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &before,
        serde_json::json!({"id": before, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    stream.read_until(&before, FRAME_TIMEOUT).await;

    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DELETE FROM {actors}")))
        .execute(&pool)
        .await
        .expect("remove the reader");
    let after = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &after,
        serde_json::json!({"id": after, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {actors}")))
        .execute(&pool)
        .await
        .ok();
    cleanup_test_data(&pool, &test_id).await.ok();
    assert!(
        !frames.contains(&after),
        "no event is delivered to a reader who no longer resolves:\n{frames}"
    );
    assert_ended_with(&frames, "FORBIDDEN");
}

/// The schema adjustment of the role tests: `secret` is read only with `read:secret`,
/// which the role `auditor` grants, and is masked otherwise. The heartbeat is an hour, so
/// only events reach the reader.
fn secret_for_auditors(entity_type: &str, schema: &mut fraiseql_core::schema::CompiledSchema) {
    let order = schema.types.iter_mut().find(|t| t.name == entity_type).unwrap();
    order.fields.push(
        fraiseql_core::schema::FieldDefinition::nullable(
            "secret",
            fraiseql_core::schema::FieldType::String,
        )
        .with_requires_scope("read:secret")
        .with_on_deny(fraiseql_core::schema::FieldDenyPolicy::Mask),
    );
    let mut security = fraiseql_core::schema::SecurityConfig::default();
    security.add_role(fraiseql_core::schema::RoleDefinition::new(
        "auditor",
        vec!["read:secret".to_string()],
    ));
    schema.security = Some(security);
    schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 3600;
    schema.build_indexes();
}

/// An actor table holding [`SUBJECT`] with `role`.
async fn actor_table_with_role(pool: &sqlx::PgPool, test_id: &str, role: &str) -> String {
    let actors = format!("tf_stream_actor_{test_id}");
    // Reason: the table name is one the test made from a UUID, the subject and role constants.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE TABLE {actors} (sub text PRIMARY KEY, org_id text NOT NULL, role text NOT NULL);
         INSERT INTO {actors} VALUES ('{SUBJECT}', 'org-a', '{role}');"
    )))
    .execute(pool)
    .await
    .expect("actor table");
    actors
}

/// Write an event of `entity_type` whose `secret` is `secret`; its id.
async fn event_with_secret(pool: &sqlx::PgPool, entity_type: &str, secret: &str) -> String {
    let id = Uuid::new_v4().to_string();
    insert_change_log_entry(
        pool,
        "INSERT",
        entity_type,
        &id,
        serde_json::json!({"id": id, "status": "pending", "secret": secret}),
        None,
    )
    .await
    .expect("insert change log row");
    id
}

/// An open stream serves as its reader is identified at each check, not as it was when it
/// opened: once the reader loses the role that unmasks a field, the next event arrives
/// with the field masked, on the same stream.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_narrows_once_its_reader_loses_a_role_without_reconnecting() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let actors = actor_table_with_role(&pool, &test_id, "auditor").await;
    let (rig, _sign_in) = Rig::start_signed_in_with_roles(&pool, &entity_type, &actors, |s| {
        secret_for_auditors(&entity_type, s);
    })
    .await;
    let mut stream = rig.open_stream().await;

    // The control: while granted, the role unmasks the field.
    let before = event_with_secret(&pool, &entity_type, "granted-secret").await;
    let granted = stream.read_until(&before, FRAME_TIMEOUT).await;

    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("UPDATE {actors} SET role = 'viewer'")))
        .execute(&pool)
        .await
        .expect("withdraw the role");
    let after = event_with_secret(&pool, &entity_type, "withdrawn-secret").await;
    let frames = stream.read_until(&after, FRAME_TIMEOUT).await;

    rig.stop().await;
    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {actors}")))
        .execute(&pool)
        .await
        .ok();
    cleanup_test_data(&pool, &test_id).await.ok();
    assert!(granted.contains("granted-secret"), "the granted role unmasks it:\n{granted}");
    assert!(
        !frames.contains("withdrawn-secret"),
        "the event after the role is withdrawn has the field masked:\n{frames}"
    );
    assert!(!frames.contains("event: error"), "the stream goes on:\n{frames}");
}

/// A stream whose reader loses the role its type's read requires ends at its next check
/// with one `FORBIDDEN` frame, and its response ends there: no event and no ping follow.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_ends_once_its_reader_may_no_longer_read_its_type() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let actors = actor_table_with_role(&pool, &test_id, "auditor").await;
    let (rig, _sign_in) = Rig::start_signed_in_with_roles(&pool, &entity_type, &actors, |s| {
        secret_for_auditors(&entity_type, s);
        s.types.iter_mut().find(|t| t.name == entity_type).unwrap().requires_role =
            Some("auditor".to_string());
        s.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 1;
        s.build_indexes();
    })
    .await;
    let mut stream = rig.open_stream().await;

    // The control: while granted, the reader is served the type.
    let before = event_with_secret(&pool, &entity_type, "granted-secret").await;
    let granted = stream.read_until(&before, FRAME_TIMEOUT).await;

    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("UPDATE {actors} SET role = 'viewer'")))
        .execute(&pool)
        .await
        .expect("withdraw the role");
    let after = event_with_secret(&pool, &entity_type, "withdrawn-secret").await;
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {actors}")))
        .execute(&pool)
        .await
        .ok();
    cleanup_test_data(&pool, &test_id).await.ok();
    assert!(granted.contains("granted-secret"), "the granted role reads it:\n{granted}");
    let ended = &frames[granted.len()..];
    assert!(!ended.contains(&after), "no event after the role is withdrawn:\n{frames}");
    let (_, after_refusal) = ended
        .split_once("event: error")
        .unwrap_or_else(|| panic!("the stream ends with an error frame:\n{frames}"));
    assert!(after_refusal.contains("FORBIDDEN"), "it is a FORBIDDEN refusal:\n{frames}");
    assert!(
        !after_refusal.contains("event: "),
        "nothing is written after the refusal:\n{frames}"
    );
}

/// Checks that find the reader as it was are invisible: each event arrives once, as the
/// first one did, and nothing else is sent.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn checks_of_an_unchanged_reader_send_nothing_else() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let actors = actor_table_with_role(&pool, &test_id, "auditor").await;
    let (rig, _sign_in) = Rig::start_signed_in_with_roles(&pool, &entity_type, &actors, |s| {
        secret_for_auditors(&entity_type, s);
    })
    .await;
    let mut stream = rig.open_stream().await;

    let mut ids = Vec::new();
    for n in 0..3 {
        let id = event_with_secret(&pool, &entity_type, &format!("secret-{n}")).await;
        stream.read_until(&id, FRAME_TIMEOUT).await;
        ids.push(id);
    }
    let frames = stream.buffer.clone();

    rig.stop().await;
    // Reason: the table name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP TABLE {actors}")))
        .execute(&pool)
        .await
        .ok();
    cleanup_test_data(&pool, &test_id).await.ok();
    let events: Vec<&str> = frames.split("\n\n").filter(|f| f.contains("data:")).collect();
    assert_eq!(events.len(), 3, "the three events and nothing else:\n{frames}");
    for (n, (event, id)) in events.iter().zip(&ids).enumerate() {
        assert!(
            event.contains(id.as_str()) && event.contains(&format!("secret-{n}")),
            "event {n} arrives once, unmasked, in order:\n{frames}"
        );
    }
}

/// A stream that writes a terminal frame ends there: once its reader's read of a changed
/// row fails, the response ends after the one error frame, so the client reconnects
/// rather than holding a connection that only pings.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_ends_after_its_terminal_frame() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let view = format!("v_terminal_{test_id}");
    ensure_change_log_image_view(&pool).await.expect("the row view is created");
    // Reason: the view name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE VIEW {view} AS SELECT * FROM {CHANGE_LOG_IMAGE_VIEW}"
    )))
    .execute(&pool)
    .await
    .expect("the stream's own view");
    let rig = Rig::start_with(&pool, &entity_type, |schema| {
        for t in &mut schema.types {
            t.sql_source = fraiseql_core::schema::domain_types::SqlSource::new(view.as_str());
        }
        for q in &mut schema.queries {
            q.sql_source = Some(view.clone());
        }
        schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 1;
        schema.build_indexes();
    })
    .await;
    let mut stream = rig.open_stream().await;

    let before = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &before,
        serde_json::json!({"id": before, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let read = stream.read_until(&before, FRAME_TIMEOUT).await;

    // The reader's read of the next row fails: its view is gone.
    // Reason: the view name is one the test made from a UUID.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP VIEW {view}")))
        .execute(&pool)
        .await
        .expect("drop the view");
    let after = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &after,
        serde_json::json!({"id": after, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
    let ended = &frames[read.len()..];
    let (_, after_terminal) = ended
        .split_once("READ_FAILED")
        .unwrap_or_else(|| panic!("the read failure is named:\n{frames}"));
    assert!(
        !after_terminal.contains("event: "),
        "nothing is written after the terminal frame:\n{frames}"
    );
}

/// A stream admitted by an API key ends once the key no longer authenticates: the next
/// check looks the key up again, as a new request would present it, and the stream ends
/// with one `UNAUTHENTICATED` frame. Nothing follows it.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn a_stream_admitted_by_a_key_ends_once_the_key_is_revoked() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.expect("schema setup");
    let entity_type = format!("Order_{test_id}");
    let store = PgApiKeyStore::new(pool.clone());
    store.ensure_schema().await.expect("the key table");
    let (key, record) = store
        .create_key(&format!("stream-{test_id}"), &["read:*".to_string()], None)
        .await
        .expect("create key");
    let rig = Rig::start_with_api_key(&pool, &entity_type, store.clone(), key, |schema| {
        schema.rest_config.as_mut().unwrap().sse_heartbeat_seconds = 1;
    })
    .await;
    let mut stream = rig.open_stream().await;

    // The control: while the key authenticates, the stream is served.
    let before = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &before,
        serde_json::json!({"id": before, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let read = stream.read_until(&before, FRAME_TIMEOUT).await;

    store.revoke(&record.selector).await.expect("revoke the key");
    let after = Uuid::new_v4().to_string();
    insert_change_log_entry(
        &pool,
        "INSERT",
        &entity_type,
        &after,
        serde_json::json!({"id": after, "status": "pending"}),
        None,
    )
    .await
    .expect("insert change log row");
    let frames = stream.read_to_end(FRAME_TIMEOUT).await;

    rig.stop().await;
    cleanup_test_data(&pool, &test_id).await.ok();
    let ended = &frames[read.len()..];
    assert!(!ended.contains(&after), "no event once the key is revoked:\n{frames}");
    assert_ended_unauthenticated(ended);
    let (_, after_refusal) = ended.split_once("event: error").unwrap();
    assert!(!after_refusal.contains("event: "), "nothing after the refusal:\n{frames}");
}
