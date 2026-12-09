#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test helper functions, panics are expected
#![allow(missing_docs)] // Reason: test code does not require documentation
#![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
#![allow(clippy::doc_markdown)] // Reason: test comments reference identifiers
#![allow(clippy::items_after_statements)] // Reason: test imports near use site
#![allow(clippy::needless_continue)] // Reason: explicit skip of keepalive frames in match arms
//! Subscription lifecycle conformance over real `WebSocket`s (P18).
//!
//! Drives the production `subscription_handler` over a real TCP `WebSocket`
//! (the same harness as `subscription_ws_e2e_test.rs`) and pins the lifecycle
//! guarantees a long-lived stream must honour:
//!
//! - **#772** — broadcast lag is loud: a subscriber that falls behind the broadcast channel
//!   receives an explicit `EVENTS_LAGGED` error and its operations are terminated, so it knows to
//!   re-subscribe and re-fetch. Silent event loss is forbidden.
//! - **#771** — authorization holds for the life of the stream: an expired or revoked token
//!   terminates the connection with close code 4401; events are not delivered to a dead principal.
//! - **#611** — a hot-reload that tightens a row-visibility policy reaches already-connected
//!   subscriptions: they re-derive their conditions or are terminated.
//! - **#571** — drain is graceful: active operations receive a `Complete` frame and the socket
//!   closes cleanly.
//! - **#758** — the multi-tenant fail-closed gate demonstrably activates on the live path.
//!
//! **Execution engine:** none (in-memory schema + subscription manager only)
//! **Infrastructure:** none
//! **Parallelism:** safe (ephemeral ports)

mod common;

use std::sync::Arc;

use fraiseql_core::{
    runtime::subscription::{SubscriptionEvent, SubscriptionManager, SubscriptionOperation},
    schema::{CompiledSchema, SubscriptionDefinition},
};
use fraiseql_server::routes::subscriptions::{SubscriptionState, subscription_handler};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite};

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// Build a `CompiledSchema` that contains a single subscription definition.
fn schema_with_subscription(name: &str, return_type: &str) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.subscriptions.push(SubscriptionDefinition::new(name, return_type));
    schema
}

/// `schema`, declaring the subscription's `Order` type (`id`, `status`) over `v_order` when
/// it does not, as every compiled schema declares the type a subscription returns: an
/// executor plans a subscriber's read of the changed row from the type's view.
fn with_order_type(mut schema: CompiledSchema) -> CompiledSchema {
    use fraiseql_core::schema::{FieldDefinition, FieldType, TypeDefinition};
    if schema.find_type("Order").is_none() {
        schema.types.push(TypeDefinition {
            fields: vec![
                FieldDefinition::new("id", FieldType::Id),
                FieldDefinition::new("status", FieldType::String),
            ],
            ..TypeDefinition::new("Order", "v_order")
        });
        schema.build_indexes();
    }
    schema
}

/// Spawn an axum server with just the `/ws` subscription endpoint and return
/// its `ws://` URL.
async fn spawn_ws_server(state: SubscriptionState) -> String {
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(subscription_handler))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind to ephemeral port");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("ws://{addr}/ws")
}

/// Helper: send a JSON text frame.
async fn send_json(ws: &mut WsSink, value: serde_json::Value) {
    let text = serde_json::to_string(&value).unwrap();
    ws.send(tungstenite::Message::Text(text.into())).await.unwrap();
}

/// Helper: receive the next JSON text frame, skipping graphql-level pings.
/// Returns `None` when the socket closes (close frame or stream end).
async fn recv_json_or_close(ws: &mut WsStream) -> Option<serde_json::Value> {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for WebSocket message")?;
        match msg {
            Ok(tungstenite::Message::Text(text)) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                if value.get("type").and_then(|t| t.as_str()) == Some("ping") {
                    continue;
                }
                return Some(value);
            },
            Ok(tungstenite::Message::Close(_)) | Err(_) => return None,
            Ok(_) => {},
        }
    }
}

/// Helper: wait for the close frame and return its code and reason (skipping data frames).
async fn recv_close_frame(ws: &mut WsStream) -> Option<(u16, String)> {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for close frame")?;
        match msg {
            Ok(tungstenite::Message::Close(frame)) => {
                return frame.map(|f| (u16::from(f.code), f.reason.to_string()));
            },
            Ok(_) => {},
            Err(_) => return None,
        }
    }
}

/// Connect with the `graphql-transport-ws` sub-protocol.
async fn connect_ws(url: &str) -> (WsSink, WsStream) {
    let (ws_stream, _) = connect_async(url).await.expect("WebSocket connect failed");
    ws_stream.split()
}

/// Handshake + subscribe, and wait until the manager has registered the
/// subscription.
async fn init_and_subscribe(
    sink: &mut WsSink,
    stream: &mut WsStream,
    manager: &SubscriptionManager,
    query: &str,
    op_id: &str,
) {
    send_json(sink, json!({"type": "connection_init"})).await;
    let ack = recv_json_or_close(stream).await.expect("expected connection_ack");
    assert_eq!(ack["type"], "connection_ack", "expected connection_ack, got {ack}");

    let before = manager.subscription_count();
    send_json(
        sink,
        json!({
            "type": "subscribe",
            "id": op_id,
            "payload": { "query": query }
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != before + 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }
}

/// What plans each subscription as the server does: an executor over the `orderChanged`
/// schema, whose read of a changed row returns the order with that `id` among `ids`, as
/// [`order_event`] writes it.
fn planner<S: AsRef<str>>(
    ids: &[S],
) -> Option<fraiseql_server::routes::subscriptions::LiveExecutor> {
    let rows = ids
        .iter()
        .map(|id| {
            fraiseql_core::db::types::JsonbValue::new(
                json!({"id": id.as_ref(), "status": "pending"}),
            )
        })
        .collect();
    let executor = Arc::new(fraiseql_core::runtime::Executor::new(
        with_order_type(schema_with_subscription("orderChanged", "Order")),
        Arc::new(
            fraiseql_test_utils::failing_adapter::FailingAdapter::new()
                .answering_by_id()
                .with_response("v_order", rows),
        ),
    ));
    Some(Arc::new(move || Arc::clone(&executor)))
}

fn order_event(id: &str) -> SubscriptionEvent {
    SubscriptionEvent::new(
        "Order",
        id,
        SubscriptionOperation::Create,
        json!({"id": id, "status": "pending"}),
    )
}

// ---------------------------------------------------------------------------
// #772 — broadcast lag must be loud
// ---------------------------------------------------------------------------

/// A subscriber whose broadcast receiver lags must receive an explicit
/// `EVENTS_LAGGED` error (and have its operations terminated) — never a silent
/// gap in the stream that looks like "nothing happened".
///
/// The runtime is current-thread, so a synchronous burst of publishes cannot be
/// interleaved with the connection task draining its receiver: with a broadcast
/// capacity of 4 and a burst of 50, the receiver is guaranteed to observe
/// `RecvError::Lagged`.
#[tokio::test]
async fn lagged_subscriber_gets_explicit_gap_notification() {
    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::with_capacity(schema, 4));
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(planner(&(0..50).map(|i| format!("order_{i}")).collect::<Vec<_>>()));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // Synchronous burst far beyond the broadcast capacity: the connection task
    // cannot run between publishes, so its receiver must lag.
    for i in 0..50 {
        manager.publish_event(order_event(&format!("order_{i}")));
    }

    // The client must be told about the gap: an `error` frame for the operation
    // with the EVENTS_LAGGED code. Silent continuation (a few `next` frames and
    // then nothing) is the #772 failure mode.
    let mut saw_gap_notification = false;
    while let Some(frame) = recv_json_or_close(&mut stream).await {
        if frame["type"] == "error" {
            let errors = frame["payload"].as_array().cloned().unwrap_or_default();
            let has_lag_code = errors.iter().any(|e| {
                e.pointer("/extensions/code").and_then(|c| c.as_str()) == Some("EVENTS_LAGGED")
            });
            assert!(has_lag_code, "error frame must carry the EVENTS_LAGGED code, got {frame}");
            assert_eq!(frame["id"], "op_1", "gap notification must name the operation");
            saw_gap_notification = true;
            break;
        }
        assert_eq!(frame["type"], "next", "unexpected frame while waiting for gap: {frame}");
    }
    assert!(
        saw_gap_notification,
        "a lagged subscriber must receive an explicit EVENTS_LAGGED error frame (#772); \
         silently skipping dropped events is forbidden"
    );

    // The lagged operation is terminated server-side: the client must
    // re-subscribe (and re-query) to resynchronize.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "lagged operations must be unsubscribed server-side"
        );
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------
// #771 — authorization must hold for the life of the stream
// ---------------------------------------------------------------------------

/// Spawn the `/ws` endpoint with an authenticated principal injected the same
/// way the OIDC middleware does it: an `AuthUser` request extension.
async fn spawn_ws_server_with_principal(
    state: SubscriptionState,
    user: fraiseql_core::security::AuthenticatedUser,
) -> String {
    use fraiseql_server::middleware::oidc_auth::AuthUser;
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(subscription_handler))
        .layer(axum::Extension(AuthUser(user)))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind to ephemeral port");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}/ws")
}

fn user_expiring_in(
    duration: fraiseql_core::fraiseql_time::jiff::SignedDuration,
) -> fraiseql_core::security::AuthenticatedUser {
    fraiseql_core::security::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("user-771"),
        scopes:       vec![],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now() + duration,
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    }
}

/// A JWT that expires while the WebSocket is open must terminate the stream
/// with close code 4401 — events must NOT keep flowing to the dead principal.
/// Today the principal is captured at upgrade and never re-checked, so the
/// event is delivered indefinitely (the in-code A44 TODO).
#[tokio::test]
async fn expired_token_stops_event_delivery_and_closes_4401() {
    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(planner(&["order_after_expiry"]));

    let url = spawn_ws_server_with_principal(
        state,
        user_expiring_in(fraiseql_core::fraiseql_time::jiff::SignedDuration::from_millis(500)),
    )
    .await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // Let the token expire (the server's own pings keep the socket alive).
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;

    // Trigger a matching event AFTER expiry.
    manager.publish_event(order_event("order_after_expiry"));

    // The stream must terminate with 4401 — and the post-expiry event must not
    // be delivered.
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("timed out: expired-token connection was neither closed nor delivered to")
            .expect("stream ended unexpectedly");
        match msg {
            Ok(tungstenite::Message::Text(text)) => {
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                match value.get("type").and_then(|t| t.as_str()) {
                    Some("ping") => continue,
                    Some("next") => {
                        panic!("event delivered on an EXPIRED token (#771 fail-open): {value}")
                    },
                    other => panic!("unexpected frame on expired connection: {other:?} {value}"),
                }
            },
            Ok(tungstenite::Message::Close(frame)) => {
                let close = frame.as_ref().map(|f| (u16::from(f.code), f.reason.to_string()));
                assert_eq!(
                    close,
                    Some((4401, fraiseql_server::admission::TOKEN_EXPIRED.to_string())),
                    "expired token must close with 4401 Unauthorized, got {frame:?}"
                );
                break;
            },
            Ok(_) => {},
            Err(_) => break, /* reset without close frame is not acceptable — but
                              * tungstenite may surface close-then-reset; the close
                              * assertion above is the real gate */
        }
    }
}

/// An **idle** stream (no events flowing) whose token expires must still be
/// closed with 4401 by the periodic re-check — the server's own pings keep the
/// socket alive across proxies, so without the timer the revoked principal
/// would hold the subscription forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_expired_stream_is_closed_by_the_periodic_recheck() {
    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let live = planner::<&str>(&[]);
    // Mounted with application state, as the server mounts it: each re-check identifies
    // the connection's principal again, so only the token's expiry can end it here.
    let app = fraiseql_server::routes::graphql::AppState::new((live.as_ref().unwrap())());
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(live)
        .with_app(app)
        .with_auth_recheck_interval(std::time::Duration::from_millis(100));

    let url = spawn_ws_server_with_principal(
        state,
        user_expiring_in(fraiseql_core::fraiseql_time::jiff::SignedDuration::from_millis(300)),
    )
    .await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // No events are published. Within expiry (300ms) + one recheck interval
    // (100ms) + slack, the server must close the socket with 4401.
    let close =
        tokio::time::timeout(std::time::Duration::from_secs(3), recv_close_frame(&mut stream))
            .await
            .expect("idle expired stream was not closed by the periodic re-check (#771)");
    assert_eq!(
        close,
        Some((4401, fraiseql_server::admission::TOKEN_EXPIRED.to_string())),
        "expired token must close with 4401 Unauthorized, in every transport's words"
    );
}

/// Revoking the session's token (here: a `revoke-all` for the user, the "log
/// out everywhere" / compromised-account path) must terminate the live
/// subscription within one re-check interval, even though the token has not
/// expired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_token_terminates_live_subscription_with_4401() {
    use fraiseql_server::{
        middleware::oidc_auth::SessionTokenClaims,
        token_revocation::{InMemoryRevocationStore, TokenRevocationManager},
    };

    let store = Arc::new(InMemoryRevocationStore::new());
    let revocation = Arc::new(TokenRevocationManager::new(
        Arc::clone(&store) as Arc<dyn fraiseql_server::token_revocation::RevocationStore>,
        true,
        false,
        3600,
    ));

    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(planner::<&str>(&[]))
        .with_revocation_manager(Some(Arc::clone(&revocation)))
        .with_auth_recheck_interval(std::time::Duration::from_millis(100));

    // Token valid for an hour — only revocation can terminate this stream.
    let user = user_expiring_in(fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1));
    let claims = SessionTokenClaims {
        jti: Some("jti-771".to_string()),
        iat: Some(fraiseql_time::Timestamp::now().as_second() - 60),
    };

    use fraiseql_server::middleware::oidc_auth::AuthUser;
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(subscription_handler))
        .layer(axum::Extension(AuthUser(user)))
        .layer(axum::Extension(claims))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind to ephemeral port");
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let (mut sink, mut stream) = connect_ws(&format!("ws://{addr}/ws")).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // The user's access is revoked mid-stream ("log out everywhere").
    revocation
        .revoke_all_for_user("user-771")
        .await
        .expect("revoke-all must succeed");

    // Within one re-check interval the connection must close with 4401. Publish
    // an event after the revocation lands to prove it is NOT delivered.
    let code = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let msg = stream.next().await.expect("stream ended unexpectedly");
            match msg {
                Ok(tungstenite::Message::Text(text)) => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(
                        value["type"], "next",
                        "event delivered on a REVOKED token (#771 fail-open): {value}"
                    );
                },
                Ok(tungstenite::Message::Close(frame)) => {
                    return frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                },
                Ok(_) => {},
                Err(_) => return None,
            }
        }
    })
    .await
    .expect("revoked-token stream was not closed within the re-check interval (#771)");
    assert_eq!(
        code,
        Some((4401, fraiseql_server::admission::TOKEN_REVOKED.to_string())),
        "revoked token must close with 4401 Unauthorized, in every transport's words"
    );

    // And the manager no longer holds the subscription.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "revoked connection's subscriptions must be cleaned up"
        );
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------
// #611 — hot-reload must reach already-connected subscriptions
// ---------------------------------------------------------------------------

/// A hot-reload that introduces (tightens) a row-visibility policy must reach
/// subscriptions that were already connected: an anonymous subscription whose
/// re-derivation now refuses (fail-closed) is terminated, and events matching
/// the entity are no longer delivered to it. Before layer 2, existing
/// connections kept their subscribe-time (deliver-all) boundary until restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_reload_tightened_policy_terminates_existing_anonymous_subscription() {
    use std::collections::HashMap;

    use fraiseql_core::schema::SubscriptionPolicy;
    use fraiseql_server::routes::subscriptions::LiveSubscriptionPolicies;

    // A mutable live-policy source, standing in for the reload-aware executor swap.
    let policies: Arc<std::sync::RwLock<Arc<HashMap<String, SubscriptionPolicy>>>> =
        Arc::new(std::sync::RwLock::new(Arc::new(HashMap::new())));
    let live: LiveSubscriptionPolicies = {
        let policies = Arc::clone(&policies);
        Arc::new(move || Arc::clone(&policies.read().unwrap()))
    };

    let (reload_tx, reload_rx) = tokio::sync::watch::channel(0_u64);

    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(planner(&["order_before"]))
        .with_live_subscription_policies(Some(live))
        .with_policy_reload(Some(reload_rx));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // Pre-reload: no policy, the anonymous subscription receives events.
    manager.publish_event(order_event("order_before"));
    let frame = recv_json_or_close(&mut stream).await.expect("pre-reload event expected");
    assert_eq!(frame["type"], "next", "pre-reload delivery must work, got {frame}");

    // Hot-reload: Order gains a row-visibility policy. The anonymous principal
    // cannot resolve an owner identity, so re-derivation refuses (fail-closed).
    {
        let mut map = HashMap::new();
        map.insert(
            "orderChanged".to_string(),
            SubscriptionPolicy {
                owner_path:     "$.owner_id".to_string(),
                identity_field: "user_id".to_string(),
                bypass_roles:   vec![],
            },
        );
        *policies.write().unwrap() = Arc::new(map);
    }
    reload_tx.send(1).expect("watch receiver alive");

    // The existing subscription must be terminated with an error frame…
    let frame = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        match recv_json_or_close(&mut stream).await {
            Some(f) if f["type"] == "next" => {
                panic!("event delivered past a tightened policy (#611 fail-open): {f}")
            },
            other => other,
        }
    })
    .await
    .expect("hot-reload signal did not reach the existing subscription (#611)");
    let frame = frame.expect("expected an error frame, socket closed instead");
    assert_eq!(frame["type"], "error", "expected policy-refusal error frame, got {frame}");
    assert_eq!(frame["id"], "op_1");

    // …and unsubscribed server-side, so post-reload events are not delivered.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "policy-refused subscription must be unsubscribed server-side"
        );
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------
// #571 — graceful Complete/close on drain
// ---------------------------------------------------------------------------

/// On server drain, every active operation must receive a terminal `Complete`
/// frame and the socket must close with 1001 (Going Away) — a clean
/// end-of-stream, not a transport-level abort a client cannot distinguish from
/// a network fault.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drain_sends_complete_frames_and_closes_1001() {
    let (drain_tx, drain_rx) = tokio::sync::watch::channel(false);

    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(planner::<&str>(&[]))
        .with_drain_signal(Some(drain_rx));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    init_and_subscribe(
        &mut sink,
        &mut stream,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_1",
    )
    .await;

    // The deploy layer starts draining.
    drain_tx.send(true).expect("watch receiver alive");

    // The operation must be completed, then the socket closed with 1001.
    let mut saw_complete = false;
    let code = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let msg = stream.next().await.expect("stream ended unexpectedly");
            match msg {
                Ok(tungstenite::Message::Text(text)) => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    match value.get("type").and_then(|t| t.as_str()) {
                        Some("ping") => continue,
                        Some("complete") => {
                            assert_eq!(value["id"], "op_1", "Complete must name the operation");
                            saw_complete = true;
                        },
                        other => panic!("unexpected frame during drain: {other:?} {value}"),
                    }
                },
                Ok(tungstenite::Message::Close(frame)) => {
                    return frame.map(|f| u16::from(f.code));
                },
                Ok(_) => {},
                Err(_) => return None,
            }
        }
    })
    .await
    .expect("drain did not reach the live subscription connection (#571)");

    assert!(
        saw_complete,
        "each active operation must receive a Complete frame before the close (#571)"
    );
    assert_eq!(code, Some(1001), "drain must close with 1001 Going Away");

    // Server-side cleanup happened.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "drained connection's subscriptions must be cleaned up"
        );
        tokio::task::yield_now().await;
    }
}

/// The same guarantee through the REAL server: `Server::new` mounts `/ws` with the
/// drain signal, and the lifecycle's graceful shutdown flips it. A client
/// subscribed to a full in-process server must see `Complete` + close 1001 when
/// the server shuts down — this pins the mount + lifecycle wiring, not just the
/// handler loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_server_shutdown_drains_live_subscription_gracefully() {
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::common::server_harness::TestServer;

    // No OIDC in this harness: an unauthenticated /ws mount is required.
    let config = fraiseql_server::server_config::ServerConfig {
        // #874: production validate() refuses cors_enabled=true + empty origins
        cors_enabled: false,
        subscription_require_auth: Some(false),
        ..Default::default()
    };

    // The server plans each subscription, so the subscribed type is declared, with a view.
    let mut schema = schema_with_subscription("orderChanged", "Order");
    let mut order = fraiseql_core::schema::TypeDefinition::new("Order", "v_order");
    order.fields = vec![
        fraiseql_core::schema::FieldDefinition::new("id", fraiseql_core::schema::FieldType::Id),
        fraiseql_core::schema::FieldDefinition::nullable(
            "status",
            fraiseql_core::schema::FieldType::String,
        ),
    ];
    schema.types.push(order);
    schema.build_indexes();
    let server =
        Box::pin(TestServer::start_with_config(config, schema, Arc::new(FailingAdapter::new())))
            .await;

    let (mut sink, mut stream) = connect_ws(&format!("ws://127.0.0.1:{}/ws", server.port)).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json_or_close(&mut stream).await.expect("expected connection_ack");
    assert_eq!(ack["type"], "connection_ack", "expected connection_ack, got {ack}");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { orderChanged { id status } }" }
        }),
    )
    .await;
    // No server-side handle to poll here; give the subscribe a moment to register.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    // Dropping the TestServer resolves the shutdown future → graceful drain.
    drop(server);

    let mut saw_complete = false;
    let code = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let msg = (stream.next().await)?;
            match msg {
                Ok(tungstenite::Message::Text(text)) => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    match value.get("type").and_then(|t| t.as_str()) {
                        Some("ping") => continue,
                        Some("complete") => saw_complete = true,
                        other => panic!("unexpected frame during shutdown: {other:?} {value}"),
                    }
                },
                Ok(tungstenite::Message::Close(frame)) => {
                    return frame.map(|f| u16::from(f.code));
                },
                Ok(_) => {},
                Err(_) => return None,
            }
        }
    })
    .await
    .expect("server shutdown did not drain the live subscription (#571)");

    assert!(saw_complete, "full-server shutdown must send Complete before closing (#571)");
    assert_eq!(code, Some(1001), "full-server shutdown must close with 1001 Going Away");
}

// ---------------------------------------------------------------------------
// #758 — the multi-tenant fail-closed gate must demonstrably activate
// ---------------------------------------------------------------------------

/// Connect with the `graphql-transport-ws` sub-protocol and an `X-Tenant-ID`
/// header (the live tenant-resolution path with no JWT and no domain registry).
async fn connect_ws_with_tenant(url: &str, tenant: Option<&str>) -> (WsSink, WsStream) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().expect("client request");
    if let Some(tenant) = tenant {
        request.headers_mut().insert("x-tenant-id", tenant.parse().unwrap());
    }
    let (ws_stream, _) = connect_async(request).await.expect("WebSocket connect failed");
    ws_stream.split()
}

/// P04 fixed #758 (`is_multi_tenant` read a field no compile path produced, so
/// the tenant gate could never activate); this is where the gate takes effect,
/// so prove it does: with `[tenancy] mode = "row"` — the knob operators actually
/// set — a two-tenant subscription setup must deliver a tenant-tagged event to
/// its own tenant ONLY, and an untagged event to NOBODY (fail-closed), while a
/// tenant-less subscriber receives nothing at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tenant_fail_closed_gate_activates_on_the_live_ws_path() {
    use fraiseql_core::schema::{SecurityConfig, TenancyConfig, TenancyMode};

    let mut schema = schema_with_subscription("orderChanged", "Order");
    schema.security = Some(SecurityConfig {
        tenancy: TenancyConfig {
            mode: TenancyMode::Row,
            ..Default::default()
        },
        ..Default::default()
    });
    assert!(schema.is_multi_tenant(), "tenancy.mode=row must flip the #758 gate on");

    // The connection's tenant is admitted as `/graphql` admits one: through the
    // application's registry, where both tenants are registered.
    // Each subscriber reads the row an event names: `order_a`, as the store holds it.
    let planned = with_order_type(schema.clone());
    let executor = || {
        let stored = fraiseql_core::db::types::JsonbValue::new(
            json!({"id": "order_a", "status": "pending"}),
        );
        Arc::new(fraiseql_core::runtime::Executor::new(
            planned.clone(),
            Arc::new(
                fraiseql_test_utils::failing_adapter::FailingAdapter::new()
                    .with_response("v_order", vec![stored]),
            ),
        ))
    };
    let app = fraiseql_server::routes::graphql::AppState::new(executor());
    let registry =
        fraiseql_server::routes::graphql::TenantExecutorRegistry::new(Arc::clone(&app.executor));
    registry.upsert("tenant_a", executor());
    registry.upsert("tenant_b", executor());
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    // A tenant-less connection is planned by the default executor, as the server plans it.
    let default = executor();
    let state = SubscriptionState::new(manager.clone())
        .with_live_executor(Some(Arc::new(move || Arc::clone(&default))))
        .with_app(app.with_tenant_registry(Arc::new(registry)));
    let url = spawn_ws_server(state).await;

    let (mut sink_a, mut stream_a) = connect_ws_with_tenant(&url, Some("tenant_a")).await;
    init_and_subscribe(
        &mut sink_a,
        &mut stream_a,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_a",
    )
    .await;
    let (mut sink_b, mut stream_b) = connect_ws_with_tenant(&url, Some("tenant_b")).await;
    init_and_subscribe(
        &mut sink_b,
        &mut stream_b,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_b",
    )
    .await;
    let (mut sink_c, mut stream_c) = connect_ws_with_tenant(&url, None).await;
    init_and_subscribe(
        &mut sink_c,
        &mut stream_c,
        &manager,
        "subscription { orderChanged { id status } }",
        "op_c",
    )
    .await;

    // A tenant-A event matches ONLY tenant A's subscription.
    let matched = manager.publish_event(order_event("order_a").with_tenant_id("tenant_a"));
    assert_eq!(matched, 1, "a tenant-tagged event must match exactly its own tenant (#758)");
    let frame = recv_json_or_close(&mut stream_a)
        .await
        .expect("tenant A must receive its event");
    assert_eq!(frame["type"], "next");
    assert_eq!(frame["id"], "op_a");

    // An UNTAGGED event matches NOBODY in multi-tenant mode — fail-closed. Before
    // the #758 fix the gate never activated, so all three would have matched.
    let matched = manager.publish_event(order_event("order_untagged"));
    assert_eq!(
        matched, 0,
        "an untagged event must be delivered to NO subscription in multi-tenant mode (#758 \
         fail-closed)"
    );

    // Neither B (wrong tenant) nor C (tenant-less) received anything over the wire.
    for (name, stream) in [("tenant_b", &mut stream_b), ("tenant-less", &mut stream_c)] {
        let got = tokio::time::timeout(std::time::Duration::from_millis(400), async {
            loop {
                match recv_json_or_close(stream).await {
                    Some(f) if f["type"] == "ping" => continue,
                    other => return other,
                }
            }
        })
        .await;
        assert!(
            got.is_err(),
            "{name} subscriber must receive NOTHING, got {got:?} (#758 tenant gate)"
        );
    }
}

// ---------------------------------------------------------------------------
// Admission: a subscription is admitted as a `/graphql` operation is
// ---------------------------------------------------------------------------

/// A client whose token has expired is served nothing more, whether or not an event
/// arrives: the subscribe it sends closes the socket with 4401, in the words every
/// transport answers an expired token with.
#[tokio::test]
async fn a_subscribe_sent_after_the_token_expired_closes_4401() {
    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    // No periodic re-check: only the client's own message can observe the expiry.
    let state = SubscriptionState::new(manager.clone())
        .with_auth_recheck_interval(std::time::Duration::ZERO);

    let url = spawn_ws_server_with_principal(
        state,
        user_expiring_in(fraiseql_core::fraiseql_time::jiff::SignedDuration::from_millis(300)),
    )
    .await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json_or_close(&mut stream).await.expect("expected connection_ack");
    assert_eq!(ack["type"], "connection_ack", "{ack}");

    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": "subscription { orderChanged { id } }"}}),
    )
    .await;

    let close = recv_close_frame(&mut stream).await;
    assert_eq!(
        close,
        Some((4401, fraiseql_server::admission::TOKEN_EXPIRED.to_string())),
        "an expired principal's subscribe must close the socket"
    );
    assert_eq!(manager.subscription_count(), 0, "nothing is registered for it");
}

/// Where subscriptions require authentication, an upgrade that resolved no principal is
/// refused before it becomes a socket.
#[tokio::test]
async fn an_anonymous_upgrade_is_refused_where_auth_is_required() {
    let schema = Arc::new(schema_with_subscription("orderChanged", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let url = spawn_ws_server(SubscriptionState::new(manager).with_require_auth(true)).await;
    match connect_async(&url).await {
        Err(tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
        },
        other => panic!("an anonymous upgrade must be refused, got {other:?}"),
    }
}

mod tenant_admission {
    use fraiseql_core::runtime::Executor;
    use fraiseql_server::routes::graphql::{
        AppState, TenantExecutorRegistry, tenant_registry::TenantQuota,
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    use super::*;

    fn executor() -> Arc<Executor> {
        Arc::new(Executor::new(
            with_order_type(schema_with_subscription("orderChanged", "Order")),
            Arc::new(FailingAdapter::new()),
        ))
    }

    /// `/ws` admitting through an application with tenant `acme` registered under `quota`,
    /// and the registry, to suspend `acme` later.
    async fn serve(
        quota: TenantQuota,
    ) -> (String, Arc<SubscriptionManager>, Arc<TenantExecutorRegistry>) {
        let app = AppState::new(executor());
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::clone(&app.executor)));
        registry.upsert_with_quota("acme", executor(), quota);
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema_with_subscription(
            "orderChanged",
            "Order",
        ))));
        let state = SubscriptionState::new(Arc::clone(&manager))
            .with_app(app.with_tenant_registry(Arc::clone(&registry)));
        (spawn_ws_server(state).await, manager, registry)
    }

    async fn connect_as_acme(url: &str) -> (WsSink, WsStream) {
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("x-tenant-id", http::HeaderValue::from_static("acme"));
        let (ws, _) = connect_async(request).await.expect("WebSocket connect failed");
        let (mut sink, mut stream) = ws.split();
        send_json(&mut sink, json!({"type": "connection_init"})).await;
        let ack = recv_json_or_close(&mut stream).await.expect("expected connection_ack");
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        (sink, stream)
    }

    /// Subscribe and return the error frame's code, or `None` when it was registered.
    async fn subscribe_code(
        sink: &mut WsSink,
        stream: &mut WsStream,
        manager: &SubscriptionManager,
    ) -> Option<String> {
        subscribe_error(sink, stream, manager, "subscription { orderChanged { id } }")
            .await
            .map(|error| error["extensions"]["code"].as_str().unwrap().to_owned())
    }

    /// Subscribe with `query` and return the error frame's first error, or `None` when it
    /// was registered.
    async fn subscribe_error(
        sink: &mut WsSink,
        stream: &mut WsStream,
        manager: &SubscriptionManager,
        query: &str,
    ) -> Option<serde_json::Value> {
        send_json(sink, json!({"type": "subscribe", "id": "op_1", "payload": {"query": query}}))
            .await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while tokio::time::Instant::now() < deadline {
            if manager.subscription_count() == 1 {
                return None;
            }
            if let Ok(Some(Ok(tungstenite::Message::Text(text)))) =
                tokio::time::timeout(std::time::Duration::from_millis(50), stream.next()).await
            {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "error" {
                    return Some(frame["payload"][0].clone());
                }
            }
        }
        panic!("the subscribe was neither registered nor refused");
    }

    /// `orderChanged: Order { id, secret }`, `secret` open, or gated by a scope no
    /// anonymous subscriber holds (refused, not masked).
    fn order_schema(secret_gated: bool) -> CompiledSchema {
        use fraiseql_core::schema::{FieldDefinition, FieldDenyPolicy, FieldType, TypeDefinition};
        let secret = FieldDefinition::nullable("secret", FieldType::String);
        let secret = if secret_gated {
            secret.with_requires_scope("read:secret").with_on_deny(FieldDenyPolicy::Reject)
        } else {
            secret
        };
        let mut schema = schema_with_subscription("orderChanged", "Order");
        schema.types.push(TypeDefinition {
            fields: vec![FieldDefinition::new("id", FieldType::Id), secret],
            ..TypeDefinition::new("Order", "v_order")
        });
        schema.build_indexes();
        schema
    }

    /// `/ws` serving the default schema, where `secret` is open, wired as the server wires
    /// it (the default executor plans and validates), and tenant `acme`, whose own schema
    /// gates `secret`.
    async fn serve_tenant_schema() -> (String, Arc<SubscriptionManager>) {
        serve_tenant(order_schema(false), order_schema(true), None).await
    }

    /// `/ws` serving `default` as the server wires it (its executor plans, validates and
    /// names the authorizer's target, its policies scope rows), behind `authorizer`, and
    /// tenant `acme` serving `acme`.
    async fn serve_tenant(
        default: CompiledSchema,
        acme: CompiledSchema,
        authorizer: Option<Arc<dyn fraiseql_core::security::Authorizer>>,
    ) -> (String, Arc<SubscriptionManager>) {
        let policies =
            fraiseql_server::routes::subscriptions::build_subscription_policies(&default);
        let manager = Arc::new(SubscriptionManager::new(Arc::new(default.clone())));
        let default = Arc::new(Executor::new(default, Arc::new(FailingAdapter::new())));
        let app = AppState::new(Arc::clone(&default));
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::clone(&app.executor)));
        registry.upsert_with_quota(
            "acme",
            Arc::new(Executor::new(acme, Arc::new(FailingAdapter::new()))),
            TenantQuota::default(),
        );
        let planner = Arc::clone(&default);
        let validator = Arc::clone(&default);
        let state = SubscriptionState::new(Arc::clone(&manager))
            .with_subscription_policies(Arc::new(policies))
            .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
            .with_live_schema(Some(Arc::new(move || Arc::new(validator.public_schema().clone()))))
            .with_authorizer(authorizer)
            .with_app(app.with_tenant_registry(registry));
        (spawn_ws_server(state).await, manager)
    }

    /// `orderChanged(status: <enum_name>): Order`, with `enum_name` declared.
    fn order_schema_filtered_by(enum_name: &str) -> CompiledSchema {
        use fraiseql_core::schema::{ArgumentDefinition, EnumDefinition, FieldType};
        let mut schema = order_schema(false);
        schema.subscriptions[0]
            .arguments
            .push(ArgumentDefinition::optional("status", FieldType::Enum(enum_name.to_owned())));
        schema.enums.push(EnumDefinition {
            name:        enum_name.to_owned(),
            values:      Vec::new(),
            description: None,
        });
        schema.build_indexes();
        schema
    }

    /// A tenant's subscription document is validated against the tenant's schema: a
    /// variable typed with an enum only the default schema declares is unknown to `acme`.
    #[tokio::test]
    async fn a_tenants_subscription_document_is_validated_against_the_tenants_schema() {
        let (url, manager) = serve_tenant(
            order_schema_filtered_by("OrderStatus"),
            order_schema_filtered_by("Priority"),
            None,
        )
        .await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        let error = subscribe_error(
            &mut sink,
            &mut stream,
            &manager,
            "subscription($s: OrderStatus) { orderChanged(status: $s) { id } }",
        )
        .await
        .expect("a type acme does not declare was admitted under the default schema");
        assert_eq!(error["extensions"]["code"], "VALIDATION_ERROR", "{error}");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("declares unknown type 'OrderStatus'"),
            "{error}"
        );
    }

    /// `order_schema(false)` with `Order` scoped to its owner.
    fn owner_scoped_order_schema() -> CompiledSchema {
        let mut schema = order_schema(false);
        let order = schema.types.iter_mut().find(|t| t.name.as_str() == "Order").unwrap();
        order.subscription_policy = Some(fraiseql_core::schema::SubscriptionPolicy {
            owner_path:     "$.owner_id".to_owned(),
            identity_field: "user_id".to_owned(),
            bypass_roles:   Vec::new(),
        });
        schema.build_indexes();
        schema
    }

    /// A reload re-scopes a tenant's live subscription by the tenant's row policies serving
    /// after it: `acme` now scopes `Order` to its owner, so its anonymous subscriber's
    /// operation ends, although the default schema still declares no policy.
    #[tokio::test]
    async fn a_reload_rescopes_a_tenants_subscription_by_the_tenants_row_policy() {
        let default = Arc::new(Executor::new(order_schema(false), Arc::new(FailingAdapter::new())));
        let app = AppState::new(Arc::clone(&default));
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::clone(&app.executor)));
        let acme = |schema| Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())));
        registry.upsert_with_quota("acme", acme(order_schema(false)), TenantQuota::default());
        let manager = Arc::new(SubscriptionManager::new(Arc::new(order_schema(false))));
        let (reload_tx, reload_rx) = tokio::sync::watch::channel(0_u64);
        let planner = Arc::clone(&default);
        let state = SubscriptionState::new(Arc::clone(&manager))
            .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
            .with_policy_reload(Some(reload_rx))
            .with_app(app.with_tenant_registry(Arc::clone(&registry)));
        let url = spawn_ws_server(state).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(subscribe_code(&mut sink, &mut stream, &manager).await, None);

        registry.upsert_with_quota(
            "acme",
            acme(owner_scoped_order_schema()),
            TenantQuota::default(),
        );
        reload_tx.send(1).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while manager.subscription_count() != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "acme's subscription outlived a reload that scoped acme's Order to its owner"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// A tenant's subscriber is scoped by the tenant's own row policies: `acme` scopes
    /// `Order` to its owner, so an anonymous `acme` subscriber, who has no owner identity,
    /// is refused, although the default schema declares no policy.
    #[tokio::test]
    async fn a_tenants_subscriber_is_scoped_by_the_tenants_row_policy() {
        let (url, manager) =
            serve_tenant(order_schema(false), owner_scoped_order_schema(), None).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(
            subscribe_code(&mut sink, &mut stream, &manager).await.as_deref(),
            Some("SUBSCRIPTION_REFUSED"),
            "an unscoped subscriber was served a type acme scopes to its owner"
        );
    }

    /// The authorizer is told the type a tenant's subscription delivers under the tenant's
    /// schema: `acme`'s `orderChanged` delivers `Invoice`, which the authorizer refuses,
    /// although the default schema's delivers `Order`.
    #[tokio::test]
    async fn a_tenants_subscription_is_authorized_as_the_type_the_tenant_delivers() {
        use fraiseql_core::{
            error::Result as FqlResult,
            schema::{FieldDefinition, FieldType, TypeDefinition},
            security::{Authorizer, AuthzDecision, AuthzRequest},
        };
        struct DenyInvoices;
        impl Authorizer for DenyInvoices {
            fn authorize(&self, req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
                Ok(if req.target_type == Some("Invoice") {
                    AuthzDecision::Deny {
                        reason: "no invoices".into(),
                    }
                } else {
                    AuthzDecision::Allow
                })
            }
        }
        let mut acme = order_schema(false);
        acme.subscriptions[0].return_type = "Invoice".to_owned();
        acme.types.push(TypeDefinition {
            fields: vec![FieldDefinition::new("id", FieldType::Id)],
            ..TypeDefinition::new("Invoice", "v_invoice")
        });
        acme.build_indexes();
        let (url, manager) =
            serve_tenant(order_schema(false), acme, Some(Arc::new(DenyInvoices))).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(
            subscribe_code(&mut sink, &mut stream, &manager).await.as_deref(),
            Some("FORBIDDEN"),
            "the authorizer was told the type the default schema delivers"
        );
    }

    /// A tenant's subscriber is held to the tenant's own schema: a field `acme` gates is
    /// refused to an anonymous `acme` subscriber, as `/graphql` refuses it, although the
    /// default schema leaves it open.
    #[tokio::test]
    async fn a_tenants_subscription_is_planned_against_the_tenants_schema() {
        let (url, manager) = serve_tenant_schema().await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        send_json(
            &mut sink,
            json!({"type": "subscribe", "id": "op_1",
                   "payload": {"query": "subscription { orderChanged { id secret } }"}}),
        )
        .await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            assert!(
                manager.subscription_count() == 0,
                "a field acme's schema gates was served under the default schema"
            );
            assert!(tokio::time::Instant::now() < deadline, "neither refused nor registered");
            if let Ok(Some(Ok(tungstenite::Message::Text(text)))) =
                tokio::time::timeout(std::time::Duration::from_millis(50), stream.next()).await
            {
                let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == "error" {
                    assert_eq!(frame["payload"][0]["extensions"]["code"], "FORBIDDEN", "{frame}");
                    break;
                }
            }
        }
    }

    /// A reload re-plans a tenant's live subscription against the tenant's executor serving
    /// after it: `acme` now gates `secret`, so its subscriber's operation ends, although the
    /// default schema still leaves `secret` open.
    #[tokio::test]
    async fn a_reload_replans_a_tenants_subscription_against_the_tenants_schema() {
        let default = Arc::new(Executor::new(order_schema(false), Arc::new(FailingAdapter::new())));
        let app = AppState::new(Arc::clone(&default));
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::clone(&app.executor)));
        let acme =
            |gated| Arc::new(Executor::new(order_schema(gated), Arc::new(FailingAdapter::new())));
        registry.upsert_with_quota("acme", acme(false), TenantQuota::default());
        let manager = Arc::new(SubscriptionManager::new(Arc::new(order_schema(false))));
        let (reload_tx, reload_rx) = tokio::sync::watch::channel(0_u64);
        let planner = Arc::clone(&default);
        let state = SubscriptionState::new(Arc::clone(&manager))
            .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
            .with_policy_reload(Some(reload_rx))
            .with_app(app.with_tenant_registry(Arc::clone(&registry)));
        let url = spawn_ws_server(state).await;
        let (mut sink, _stream) = connect_as_acme(&url).await;
        send_json(
            &mut sink,
            json!({"type": "subscribe", "id": "op_1",
                   "payload": {"query": "subscription { orderChanged { id secret } }"}}),
        )
        .await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while manager.subscription_count() != 1 {
            assert!(tokio::time::Instant::now() < deadline, "registered while acme leaves it open");
            tokio::task::yield_now().await;
        }

        registry.upsert_with_quota("acme", acme(true), TenantQuota::default());
        reload_tx.send(1).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while manager.subscription_count() != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "acme's subscription outlived a reload that made acme's schema gate its field"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// The control: the same anonymous `acme` subscriber is served a field the tenant's
    /// schema leaves open.
    #[tokio::test]
    async fn a_tenants_subscription_to_an_open_field_is_admitted() {
        let (url, manager) = serve_tenant_schema().await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(subscribe_code(&mut sink, &mut stream, &manager).await, None);
    }

    #[tokio::test]
    async fn a_registered_tenants_subscription_is_admitted() {
        let (url, manager, _) = serve(TenantQuota::default()).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(subscribe_code(&mut sink, &mut stream, &manager).await, None);
    }

    #[tokio::test]
    async fn a_subscription_over_its_tenants_cost_budget_is_refused() {
        let quota = TenantQuota {
            cost_budget: Some(0),
            ..TenantQuota::default()
        };
        let (url, manager, _) = serve(quota).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        assert_eq!(
            subscribe_code(&mut sink, &mut stream, &manager).await.as_deref(),
            Some("OPERATION_COST_EXCEEDED"),
            "/graphql's code for the same refusal"
        );
        assert_eq!(manager.subscription_count(), 0);
    }

    #[tokio::test]
    async fn a_subscription_for_a_tenant_suspended_since_the_upgrade_is_refused() {
        let (url, manager, registry) = serve(TenantQuota::default()).await;
        let (mut sink, mut stream) = connect_as_acme(&url).await;
        registry.suspend("acme").unwrap();
        assert_eq!(
            subscribe_code(&mut sink, &mut stream, &manager).await.as_deref(),
            Some("SERVICE_UNAVAILABLE"),
            "/graphql's code for the same refusal"
        );
        assert_eq!(manager.subscription_count(), 0);
    }

    #[tokio::test]
    async fn a_suspended_tenants_upgrade_is_refused_with_graphqls_status() {
        let (url, _, registry) = serve(TenantQuota::default()).await;
        registry.suspend("acme").unwrap();
        let mut request = url.as_str().into_client_request().unwrap();
        request
            .headers_mut()
            .insert("x-tenant-id", http::HeaderValue::from_static("acme"));
        match connect_async(request).await {
            Err(tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), http::StatusCode::SERVICE_UNAVAILABLE);
            },
            other => panic!("a suspended tenant's upgrade must be refused, got {other:?}"),
        }
    }
}

/// § 5.8.2 on `/ws` resolves a variable's declared type against the schema the subscriber
/// may see, as `/graphql` does.
mod variable_type_visibility {
    use fraiseql_core::runtime::Executor;
    use fraiseql_server::routes::subscriptions::{LiveExecutor, LiveSchema};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use super::*;

    /// `orders(filter: OrderFilter)` is open; `sales(filter: SaleFilter)` needs `manager`,
    /// and is the only declaration that reaches `SaleFilter`.
    fn schema() -> CompiledSchema {
        let filter = |name: &str| json!({"name": name, "fields": [{"name": "id", "field_type": "ID", "nullable": true}]});
        let doc = json!({
            "types": [
                {"name": "Order", "sql_source": "v_order",
                 "fields": [{"name": "id", "field_type": "ID", "nullable": false}]},
                {"name": "Sale", "sql_source": "v_sale",
                 "fields": [{"name": "id", "field_type": "ID", "nullable": false}]}
            ],
            "queries": [
                {"name": "orders", "return_type": "Order", "returns_list": true,
                 "nullable": false, "sql_source": "v_order",
                 "arguments": [{"name": "filter", "arg_type": {"Input": "OrderFilter"},
                                "nullable": true}]},
                {"name": "sales", "return_type": "Sale", "returns_list": true,
                 "nullable": false, "sql_source": "v_sale", "requires_role": "manager",
                 "arguments": [{"name": "filter", "arg_type": {"Input": "SaleFilter"},
                                "nullable": true}]}
            ],
            "input_types": [filter("OrderFilter"), filter("SaleFilter")]
        });
        let mut schema =
            CompiledSchema::from_json(&doc.to_string(), false).expect("fixture schema loads");
        schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
        schema
    }

    /// `/ws` wired as the server wires it: § 5.8.2 reads the schema that is serving.
    async fn serve_as(roles: &[&str]) -> (String, Arc<SubscriptionManager>) {
        let executor = Arc::new(Executor::new(schema(), Arc::new(FailingAdapter::new())));
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema())));
        let serving = Arc::clone(&executor);
        let live_schema: LiveSchema = Arc::new(move || Arc::new(serving.public_schema().clone()));
        let live_executor: LiveExecutor = Arc::new(move || Arc::clone(&executor));
        let state = SubscriptionState::new(Arc::clone(&manager))
            .with_live_schema(Some(live_schema))
            .with_live_executor(Some(live_executor));
        let mut user =
            user_expiring_in(fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1));
        user.extra_claims.insert("roles".to_string(), json!(roles));
        (spawn_ws_server_with_principal(state, user).await, manager)
    }

    /// The error a subscribe declaring `$f: <type_name>` is refused with.
    async fn refusal(roles: &[&str], type_name: &str) -> String {
        let (url, manager) = serve_as(roles).await;
        let (mut sink, mut stream) = connect_ws(&url).await;
        send_json(&mut sink, json!({"type": "connection_init"})).await;
        let ack = recv_json_or_close(&mut stream).await.expect("expected connection_ack");
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        let query = format!("subscription Q($f: {type_name}) {{ orderChanged {{ id }} }}");
        send_json(
            &mut sink,
            json!({"type": "subscribe", "id": "op_1", "payload": {"query": query}}),
        )
        .await;
        let frame = recv_json_or_close(&mut stream).await.expect("expected an error frame");
        assert_eq!(frame["type"], "error", "the subscribe was not refused: {frame}");
        assert_eq!(manager.subscription_count(), 0, "a refused subscribe was registered");
        frame["payload"].to_string()
    }

    #[tokio::test]
    async fn a_type_the_subscriber_is_not_shown_is_refused_as_an_unknown_type_is() {
        let hidden = refusal(&["viewer"], "SaleFilter").await;
        let unknown = refusal(&["viewer"], "NoSuchFilter").await;

        assert!(unknown.contains("declares unknown type"), "not the § 5.8.2 refusal: {unknown}");
        assert_eq!(hidden.replace("SaleFilter", "<T>"), unknown.replace("NoSuchFilter", "<T>"));
    }

    /// A host that installs the live schema and no executor still has its subscribers'
    /// variable types checked, against every type the schema declares.
    #[tokio::test]
    async fn without_an_executor_the_live_schema_refuses_an_unknown_type() {
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema())));
        let live_schema: LiveSchema = Arc::new(|| Arc::new(schema()));
        let state =
            SubscriptionState::new(Arc::clone(&manager)).with_live_schema(Some(live_schema));
        let url = spawn_ws_server(state).await;
        let (mut sink, mut stream) = connect_ws(&url).await;
        send_json(&mut sink, json!({"type": "connection_init"})).await;
        let ack = recv_json_or_close(&mut stream).await.expect("expected connection_ack");
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        send_json(
            &mut sink,
            json!({"type": "subscribe", "id": "op_1", "payload": {"query":
                "subscription Q($f: NoSuchFilter) { orderChanged { id } }"}}),
        )
        .await;

        let frame = recv_json_or_close(&mut stream).await.expect("expected an error frame");
        assert!(
            frame["payload"].to_string().contains("declares unknown type 'NoSuchFilter'"),
            "{frame}"
        );
    }

    #[tokio::test]
    async fn a_subscriber_shown_the_type_may_declare_it() {
        // Refused only because `$f` is unused: the type itself resolved.
        let shown = refusal(&["manager"], "SaleFilter").await;

        assert!(!shown.contains("unknown type"), "{shown}");
        assert!(shown.contains("never used"), "{shown}");
    }
}

// ---------------------------------------------------------------------------
// Every subscription is planned: a `/ws` with no executor to plan one refuses it
// ---------------------------------------------------------------------------

/// The subscribe hooks a `/ws` ran, by subscription name.
#[derive(Default)]
struct RecordingLifecycle(std::sync::Mutex<Vec<String>>);

#[async_trait::async_trait]
impl fraiseql_server::subscriptions::lifecycle::SubscriptionLifecycle for RecordingLifecycle {
    async fn on_subscribe(
        &self,
        subscription_name: &str,
        _variables: &serde_json::Value,
        _connection_id: &str,
    ) -> Result<(), String> {
        self.0.lock().unwrap().push(subscription_name.to_string());
        Ok(())
    }
}

/// Subscribe to `orderChanged` on a `/ws` that plans through `planner`, and return the
/// first frame answering it, the hooks that ran and the manager.
async fn subscribe_planned_by(
    planner: Option<fraiseql_server::routes::subscriptions::LiveExecutor>,
) -> (serde_json::Value, Vec<String>, Arc<SubscriptionManager>) {
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema_with_subscription(
        "orderChanged",
        "Order",
    ))));
    let lifecycle = Arc::new(RecordingLifecycle::default());
    let state = SubscriptionState::new(Arc::clone(&manager))
        .with_lifecycle(lifecycle.clone())
        .with_live_executor(planner);
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json_or_close(&mut stream).await.unwrap();
    assert_eq!(ack["type"], "connection_ack", "{ack}");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { orderChanged { id status } }" }
        }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let frame = loop {
        if manager.subscription_count() == 1 {
            break json!({"type": "registered"});
        }
        assert!(tokio::time::Instant::now() < deadline, "the subscribe was answered");
        if let Ok(Some(frame)) = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            recv_json_or_close(&mut stream),
        )
        .await
        {
            break frame;
        }
    };
    let hooks = lifecycle.0.lock().unwrap().clone();
    (frame, hooks, manager)
}

/// A harness that mounts no executor cannot plan a subscription, and a subscription is
/// never served unplanned: it is refused before any lifecycle hook runs, and nothing
/// registers.
#[tokio::test]
async fn a_ws_with_no_executor_refuses_a_subscription_before_any_hook() {
    let rejected_before =
        fraiseql_server::routes::subscriptions::subscription_metrics().subscriptions_rejected;
    let (frame, hooks, manager) = subscribe_planned_by(None).await;

    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["id"], "op_1", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "SUBSCRIPTION_REFUSED", "{frame}");
    assert!(
        frame["payload"][0]["message"]
            .as_str()
            .unwrap()
            .contains("No executor is mounted"),
        "{frame}"
    );
    assert_eq!(hooks, Vec::<String>::new(), "no lifecycle hook runs for a refused subscription");
    assert_eq!(manager.subscription_count(), 0, "nothing registers, so nothing is accepted");
    assert!(
        fraiseql_server::routes::subscriptions::subscription_metrics().subscriptions_rejected
            > rejected_before,
        "the refusal counts as a rejected subscription"
    );
}

/// The control: the same `/ws` with an executor plans the subscription, runs its hook and
/// registers it.
#[tokio::test]
async fn control_a_ws_with_an_executor_plans_hooks_and_registers_the_subscription() {
    let (frame, hooks, manager) = subscribe_planned_by(planner::<&str>(&[])).await;

    assert_eq!(frame["type"], "registered", "{frame}");
    assert_eq!(hooks, ["orderChanged"], "the subscribe hook ran");
    assert_eq!(manager.subscription_count(), 1, "the subscription registered");
}
