#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test helper functions, panics are expected
#![allow(missing_docs)] // Reason: test code does not require documentation
//! `WebSocket` E2E test for subscription delivery (C18).
//!
//! Exercises the full `WebSocket` subscription flow over a real TCP connection:
//!
//!   upgrade -> `connection_init` -> `connection_ack` -> subscribe
//!           -> event publication -> `next` frame delivery
//!
//! The test spins up a minimal axum server on an ephemeral port, connects via
//! `tokio-tungstenite`, and verifies the `graphql-transport-ws` protocol
//! state machine end-to-end.
//!
//! **Execution engine:** none (in-memory schema + subscription manager only)
//! **Infrastructure:** none
//! **Parallelism:** safe (ephemeral port)

use std::sync::Arc;

use fraiseql_core::{
    runtime::subscription::{SubscriptionEvent, SubscriptionManager, SubscriptionOperation},
    schema::{
        CompiledSchema, FieldDefinition, FieldType, SecurityConfig, SubscriptionDefinition,
        TypeDefinition,
    },
};
use fraiseql_server::routes::subscriptions::{SubscriptionState, subscription_handler};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite};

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

/// The row a subscriber's read of `order_42` returns from `v_order`.
fn stored_order() -> fraiseql_core::db::types::JsonbValue {
    fraiseql_core::db::types::JsonbValue::new(
        json!({"id": "order_42", "status": "open", "secret": "s3cr3t"}),
    )
}

/// A state whose subscriptions are planned (ruling AA 4) by an executor over `schema` — the
/// schema the manager serves — each subscriber reading [`stored_order`].
fn planned_state(manager: Arc<SubscriptionManager>, schema: CompiledSchema) -> SubscriptionState {
    planned_state_over(
        manager,
        schema,
        fraiseql_test_utils::failing_adapter::FailingAdapter::new()
            .with_response("v_order", vec![stored_order()]),
    )
}

/// [`planned_state`], its subscribers reading through `adapter`.
fn planned_state_over(
    manager: Arc<SubscriptionManager>,
    schema: CompiledSchema,
    adapter: fraiseql_test_utils::failing_adapter::FailingAdapter,
) -> SubscriptionState {
    let executor = Arc::new(fraiseql_core::runtime::Executor::new(schema, Arc::new(adapter)));
    SubscriptionState::new(manager, application())
        .with_live_executor(Some(Arc::new(move || Arc::clone(&executor))))
}

/// [`planned_state`] for `orderCreated`, each subscriber reading `order_42` as the events
/// these tests publish write it: `pending`.
fn reading_pending_order(manager: Arc<SubscriptionManager>) -> SubscriptionState {
    planned_state_over(
        manager,
        with_order_type(schema_with_subscription("orderCreated", "Order")),
        fraiseql_test_utils::failing_adapter::FailingAdapter::new().with_response(
            "v_order",
            vec![fraiseql_core::db::types::JsonbValue::new(
                json!({"id": "order_42", "status": "pending"}),
            )],
        ),
    )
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
async fn send_json(
    ws: &mut futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tungstenite::Message,
    >,
    value: serde_json::Value,
) {
    let text = serde_json::to_string(&value).unwrap();
    ws.send(tungstenite::Message::Text(text.into())).await.unwrap();
}

/// Helper: receive the next text frame and parse as JSON, skipping keepalive
/// ping frames sent by the server.
async fn recv_json(
    ws: &mut futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) -> serde_json::Value {
    recv_json_within(ws, std::time::Duration::from_secs(5)).await
}

/// [`recv_json`], waiting up to `wait` for each frame.
async fn recv_json_within(
    ws: &mut futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
    wait: std::time::Duration,
) -> serde_json::Value {
    loop {
        let msg = tokio::time::timeout(wait, ws.next())
            .await
            .expect("timed out waiting for WebSocket message")
            .expect("stream ended unexpectedly")
            .expect("WebSocket error");

        if let tungstenite::Message::Text(text) = msg {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            // Skip server-initiated ping/pong keepalive frames at the
            // graphql-transport-ws level (these are JSON `{"type":"ping"}`
            // frames, distinct from WebSocket-level ping frames).
            if value.get("type").and_then(|t| t.as_str()) == Some("ping") {
                continue;
            }
            return value;
        }
        // Skip WebSocket-level ping/pong/binary frames
    }
}

/// Connect to the given `ws://` URL with the `graphql-transport-ws` sub-protocol.
async fn connect_ws(
    url: &str,
) -> (
    futures::stream::SplitSink<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tungstenite::Message,
    >,
    futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) {
    let (ws_stream, _) = connect_async(url).await.expect("WebSocket connect failed");
    ws_stream.split()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Full end-to-end: upgrade -> `connection_init` -> `connection_ack` -> subscribe
/// -> publish event -> verify `next` frame delivery.
#[tokio::test]
async fn ws_e2e_subscribe_and_receive_next_frame() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = reading_pending_order(manager.clone());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    // 1. connection_init -> connection_ack
    send_json(&mut sink, json!({"type": "connection_init"})).await;

    let ack = recv_json(&mut stream).await;
    assert_eq!(ack["type"], "connection_ack", "expected connection_ack, got {ack}");

    // 2. subscribe
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": {
                "query": "subscription { orderCreated { id status } }"
            }
        }),
    )
    .await;

    // Wait for the server to register the subscription (multi-hop TCP path).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    // 3. Publish an event through the manager.
    let event = SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42", "status": "pending"}),
    );
    let matched = manager.publish_event(event);
    assert_eq!(matched, 1, "event should match exactly one subscription");

    // 4. Receive the `next` frame.
    let next_frame = recv_json(&mut stream).await;
    assert_eq!(next_frame["type"], "next", "expected next frame, got {next_frame}");
    assert_eq!(next_frame["id"], "op_1");

    let payload = &next_frame["payload"];
    assert!(payload.get("data").is_some(), "next frame must contain data");
    let data = &payload["data"];
    // The handler wraps data under the subscription name key.
    assert_eq!(data["orderCreated"]["id"], "order_42");
    assert_eq!(data["orderCreated"]["status"], "pending");
}

/// #906: a spec-valid **aliased** subscription root field resolves the field
/// name and delivers under the alias.
///
/// An alias renames only the response key; the executed field is still
/// `orderCreated` (GraphQL spec § Response). Both halves are asserted here
/// because they fail independently: resolving the alias as the field name gets
/// `SubscriptionNotFound` and never delivers, while resolving the field name but
/// keying the payload by it delivers under a key the client did not ask for, so
/// a client reading `data.order` sees nothing arrive.
#[tokio::test]
async fn ws_e2e_aliased_root_field_delivers_under_the_alias() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = reading_pending_order(manager.clone());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { order: orderCreated { id status } }" }
        }),
    )
    .await;

    // Half one: the field name is resolved, so the subscription is established
    // at all. Looking up the alias yields `SubscriptionNotFound` and the count
    // stays at zero.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "an aliased root field must resolve the FIELD name (`orderCreated`); resolving the \
             alias (`order`) finds no such subscription and delivery never starts"
        );
        tokio::task::yield_now().await;
    }

    let event = SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42", "status": "pending"}),
    );
    assert_eq!(manager.publish_event(event), 1, "event should match exactly one subscription");

    let next_frame = recv_json(&mut stream).await;
    assert_eq!(next_frame["type"], "next", "expected next frame, got {next_frame}");
    assert_eq!(next_frame["id"], "op_1");

    // Half two: the response is keyed by the ALIAS the client wrote.
    let data = &next_frame["payload"]["data"];
    assert_eq!(
        data["order"]["id"], "order_42",
        "the delivered payload must be keyed by the alias the client wrote, not by the \
         underlying field name — a client reading `data.order` sees nothing arrive: {next_frame}"
    );
    assert_eq!(data["order"]["status"], "pending", "{next_frame}");
    assert!(
        data.get("orderCreated").is_none(),
        "the field name must not appear as a response key when an alias was given: {next_frame}"
    );
}

/// #425 acceptance: a delivered `next` frame carries the Change-Spine envelope in
/// the graphql-transport-ws `extensions.changeSpine` slot, with the resolved
/// `data` untouched. Proves the envelope round-trips event → payload → client.
#[tokio::test]
async fn ws_e2e_next_frame_carries_change_spine_envelope() {
    use fraiseql_core::runtime::subscription::ChangeSpineEnvelope;

    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = reading_pending_order(manager.clone());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    // Publish an event stamped with the full Change-Spine envelope.
    let event = SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42", "status": "pending"}),
    )
    .with_change_spine(ChangeSpineEnvelope {
        actor_type: Some("ai_agent".to_string()),
        schema_version: Some("v3".to_string()),
        seq: Some(42),
        ..Default::default()
    });
    assert_eq!(manager.publish_event(event), 1, "event should match exactly one subscription");

    let next_frame = recv_json(&mut stream).await;
    assert_eq!(next_frame["type"], "next", "expected next frame, got {next_frame}");
    let payload = &next_frame["payload"];

    // Resolved data is unchanged (no regression).
    assert_eq!(payload["data"]["orderCreated"]["id"], "order_42");
    assert_eq!(payload["data"]["orderCreated"]["status"], "pending");

    // Envelope rides in extensions.changeSpine, camelCase, unset fields omitted.
    let cs = &payload["extensions"]["changeSpine"];
    // What a subscriber is told of `actingFor` and `durationMs` (ruling AI) is pinned by
    // `ws_e2e_change_spine_names_no_principal_but_the_subscriber`.
    assert_eq!(cs["actorType"], "ai_agent");
    assert_eq!(cs["schemaVersion"], "v3");
    // Ruling AA 5: the durable `seq` is a server-wide position and stays server-side.
    assert!(cs.get("seq").is_none(), "the Change-Spine seq never reaches a subscriber: {cs}");
    assert!(cs.get("tenantId").is_none(), "unset envelope fields are omitted");
}

/// Ruling AI, on the wire: a subscriber is not told whom another principal's agent acted
/// for, nor how long the mutation took. This connection is anonymous, so no delegation is
/// its own; what describes the event (`actorType`, `schemaVersion`) still arrives.
#[tokio::test]
async fn ws_e2e_change_spine_names_no_principal_but_the_subscriber() {
    use fraiseql_core::runtime::subscription::ChangeSpineEnvelope;

    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let url = spawn_ws_server(reading_pending_order(manager.clone())).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { orderCreated { id } }" }
        }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    let event = SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42"}),
    )
    .with_change_spine(ChangeSpineEnvelope {
        actor_type: Some("ai_agent".to_string()),
        acting_for: Some("11111111-1111-1111-1111-111111111111".to_string()),
        schema_version: Some("v3".to_string()),
        duration_ms: Some(12),
        ..Default::default()
    });
    assert_eq!(manager.publish_event(event), 1);

    let next_frame = recv_json(&mut stream).await;
    assert_eq!(next_frame["type"], "next", "expected next frame, got {next_frame}");
    let cs = &next_frame["payload"]["extensions"]["changeSpine"];
    assert!(cs.get("actingFor").is_none(), "another principal is never named: {cs}");
    assert!(
        cs.get("durationMs").is_none(),
        "the mutation's duration stays server-side: {cs}"
    );
    assert_eq!(cs["actorType"], "ai_agent", "{cs}");
    assert_eq!(cs["schemaVersion"], "v3", "{cs}");
}

/// Verify the `connection_init` -> `connection_ack` handshake in isolation.
#[tokio::test]
async fn ws_e2e_connection_init_ack_handshake() {
    let schema = Arc::new(CompiledSchema::new());
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager, application());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    // Send connection_init with optional payload.
    send_json(&mut sink, json!({"type": "connection_init", "payload": {"token": "test-jwt"}}))
        .await;

    let ack = recv_json(&mut stream).await;
    assert_eq!(ack["type"], "connection_ack");
}

/// Verify that subscribing to a non-existent subscription returns an error frame
/// (not a crash).
#[tokio::test]
async fn ws_e2e_subscribe_unknown_returns_error() {
    let schema = Arc::new(CompiledSchema::new()); // empty schema, no subscriptions
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager, application());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    // Handshake.
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json(&mut stream).await;
    assert_eq!(ack["type"], "connection_ack");

    // Subscribe to something that does not exist.
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_bad",
            "payload": {
                "query": "subscription { nonExistent { id } }"
            }
        }),
    )
    .await;

    let error_frame = recv_json(&mut stream).await;
    assert_eq!(error_frame["type"], "error", "expected error frame, got {error_frame}");
    assert_eq!(error_frame["id"], "op_bad");
    assert!(
        error_frame
            .to_string()
            .contains("Subscription 'nonExistent' not found in schema"),
        "refused as undefined: {error_frame}"
    );
}

/// The `error` frame `/ws` answers the subscription `query` with, from a manager whose
/// "Did you mean" hints are `suggestions`.
async fn ws_refusal(query: &str, suggestions: bool) -> String {
    let mut schema = schema_with_subscription("orderCreated", "Order");
    schema.subscriptions[0]
        .arguments
        .push(fraiseql_core::schema::ArgumentDefinition::new("status", FieldType::String));
    // An input-type vocabulary, without which no variable's declared type is judged.
    schema.enums.push(
        fraiseql_core::schema::EnumDefinition::new("OrderStatus")
            .with_value(fraiseql_core::schema::EnumValueDefinition::new("OPEN")),
    );
    // The executor serving: what `/ws` checks a variable's declared type against.
    let serving = Arc::new(fraiseql_core::runtime::Executor::new(
        schema.clone(),
        Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
    ));
    let manager =
        Arc::new(SubscriptionManager::new(Arc::new(schema)).with_suggestions(suggestions));
    let live: fraiseql_server::routes::subscriptions::LiveExecutor =
        Arc::new(move || Arc::clone(&serving));
    let url = spawn_ws_server(
        SubscriptionState::new(manager, application()).with_live_executor(Some(live)),
    )
    .await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json(&mut stream).await;
    assert_eq!(ack["type"], "connection_ack", "expected an ack, got {ack}");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_typo",
            "payload": {"query": query}
        }),
    )
    .await;
    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "expected an error frame, got {frame}");
    frame.to_string()
}

/// #1717: `/ws` validates a subscription's variables itself, and withholds the "Did you
/// mean" hint there when the manager's switch is off: for a variable used undeclared, and
/// for one declared with an unknown type.
#[tokio::test]
async fn ws_e2e_a_refusal_hints_only_when_suggestions_are_on() {
    for (query, misspelt) in [
        (
            "subscription S($status: String) { orderCreated(status: $statu) { id } }",
            "$statu",
        ),
        (
            "subscription S($status: Strng) { orderCreated(status: $status) { id } }",
            "Strng",
        ),
    ] {
        let with = ws_refusal(query, true).await;
        let without = ws_refusal(query, false).await;
        assert!(with.contains("Did you mean"), "the control carries no hint: {with}");
        assert!(with.contains(misspelt), "the control refused something else: {with}");
        assert!(without.contains(misspelt), "refused something else: {without}");
        assert!(!without.contains("Did you mean"), "a hint with suggestions off: {without}");
    }
}

/// Verify that sending `complete` cleanly removes the subscription.
#[tokio::test]
async fn ws_e2e_complete_unsubscribes() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = reading_pending_order(manager.clone());

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    // Handshake.
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    let ack = recv_json(&mut stream).await;
    assert_eq!(ack["type"], "connection_ack");

    // Subscribe.
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": {
                "query": "subscription { orderCreated { id } }"
            }
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    // Complete (unsubscribe).
    send_json(&mut sink, json!({"type": "complete", "id": "op_1"})).await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscription should be removed after complete"
        );
        tokio::task::yield_now().await;
    }
}

// ---------------------------------------------------------------------------
// #422 operation-level authorization at subscribe-time
// ---------------------------------------------------------------------------

use fraiseql_core::{
    error::Result as FqlResult,
    security::{Authorizer, AuthzDecision, AuthzRequest},
};

struct DenyAll;
impl Authorizer for DenyAll {
    fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
        Ok(AuthzDecision::Deny {
            reason: "nope".into(),
        })
    }
}

/// A policy backend that cannot decide (#1374).
struct Raising;
impl Authorizer for Raising {
    fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
        Err(fraiseql_core::error::FraiseQLError::Database {
            message:    "policy store down".into(),
            sql_state:  None,
            constraint: None,
        })
    }
}

struct AllowAll;
impl Authorizer for AllowAll {
    fn authorize(&self, _req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
        Ok(AuthzDecision::Allow)
    }
}

/// A configured authorizer that denies → the subscribe is rejected with an error
/// frame and the subscription is NOT registered.
#[tokio::test]
async fn ws_e2e_authorizer_deny_rejects_subscription() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone(), application())
        .with_authorizer(Some(Arc::new(DenyAll)));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_deny",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let error_frame = recv_json(&mut stream).await;
    assert_eq!(
        error_frame["type"], "error",
        "deny must yield an error frame, got {error_frame}"
    );
    assert_eq!(error_frame["id"], "op_deny");
    assert!(
        error_frame.to_string().contains("FORBIDDEN"),
        "a deny is a refusal: {error_frame}"
    );

    // The subscription must NOT be registered.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(manager.subscription_count(), 0, "denied subscription must not register");
}

/// A policy backend that fails to decide rejects the subscribe — fail closed — but
/// says the service is unavailable, not that the caller was refused (#1374), and does
/// not surface the backend's own error.
#[tokio::test]
async fn ws_e2e_authorizer_outage_rejects_as_unavailable_not_forbidden() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = SubscriptionState::new(manager.clone(), application())
        .with_authorizer(Some(Arc::new(Raising)));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_outage",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "{frame}");
    let text = frame.to_string();
    assert!(text.contains("SERVICE_UNAVAILABLE"), "{frame}");
    assert!(!text.contains("FORBIDDEN"), "an outage is not a refusal: {frame}");
    assert!(!text.contains("policy store down"), "the backend error must not leak: {frame}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(manager.subscription_count(), 0, "a failed authorization must not register");
}

/// A configured authorizer that allows → the subscription registers normally.
#[tokio::test]
async fn ws_e2e_authorizer_allow_permits_subscription() {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    let state = reading_pending_order(manager.clone()).with_authorizer(Some(Arc::new(AllowAll)));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_allow",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "allowed subscription should register");
        tokio::task::yield_now().await;
    }
}

/// The subscription reaches the authorizer with the type it delivers (`target_type`),
/// read from the schema serving now — so a rule written for reading `Order` holds for
/// `orderCreated` as for `orders`.
#[tokio::test]
async fn ws_e2e_authorizer_sees_the_subscriptions_type() {
    struct DenyOrders;
    impl Authorizer for DenyOrders {
        fn authorize(&self, req: &AuthzRequest<'_>) -> FqlResult<AuthzDecision> {
            Ok(if req.target_type == Some("Order") {
                AuthzDecision::Deny {
                    reason: "no orders".into(),
                }
            } else {
                AuthzDecision::Allow
            })
        }
    }
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema.clone()));
    let live: fraiseql_server::routes::subscriptions::LiveSchema = Arc::new(move || schema.clone());
    let state = SubscriptionState::new(manager.clone(), application())
        .with_authorizer(Some(Arc::new(DenyOrders)))
        .with_live_schema(Some(live));

    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_typed",
            "payload": { "query": "subscription { orderCreated { id } }" }
        }),
    )
    .await;

    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "a rule on Order must deny orderCreated: {frame}");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(manager.subscription_count(), 0);
}

// ---------------------------------------------------------------------------
// #786: graphql-transport-ws conformance around connection_init
// ---------------------------------------------------------------------------

/// Helper: wait for a `WebSocket` Close frame and return its close code.
async fn recv_close_code(
    ws: &mut futures::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    >,
) -> u16 {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for Close frame")
            // The server may drop the TCP stream right after (or instead of)
            // the Close frame; tungstenite surfaces that as an error/None.
            .expect("stream ended without a Close frame")
            .expect("stream errored without a Close frame");
        match msg {
            tungstenite::Message::Close(Some(frame)) => return frame.code.into(),
            tungstenite::Message::Close(None) => return 1005,
            _ => {},
        }
    }
}

fn plain_state() -> SubscriptionState {
    let schema = Arc::new(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(schema));
    SubscriptionState::new(manager, application())
}

/// Before `connection_ack`, an undecodable message must close 4400 — not be
/// silently swallowed while the init timeout keeps running.
#[tokio::test]
async fn pre_ack_invalid_json_closes_4400() {
    let url = spawn_ws_server(plain_state()).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    sink.send(tungstenite::Message::Text("this is not json".into())).await.unwrap();

    assert_eq!(recv_close_code(&mut stream).await, 4400, "invalid JSON before init");
}

/// Before `connection_ack`, any valid message other than `connection_init`
/// must close 4401 (spec: Unauthorized) — not be silently discarded.
#[tokio::test]
async fn pre_ack_non_init_message_closes_4401() {
    let url = spawn_ws_server(plain_state()).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "1",
            "payload": { "query": "subscription { orderCreated { id } }" }
        }),
    )
    .await;

    assert_eq!(recv_close_code(&mut stream).await, 4401, "subscribe before init");
}

/// Legacy `connection_terminate` performs a graceful close — the connection
/// and its subscriptions must not stay alive.
#[tokio::test]
async fn connection_terminate_closes_gracefully() {
    let url = spawn_ws_server(plain_state()).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(&mut sink, json!({"type": "connection_terminate"})).await;

    assert_eq!(recv_close_code(&mut stream).await, 1000, "connection_terminate → normal close");
}

/// A malformed subscribe payload closes 4400 (Bad Request), not 1002.
#[tokio::test]
async fn malformed_subscribe_closes_4400() {
    let url = spawn_ws_server(plain_state()).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    // `subscribe` with no payload at all.
    send_json(&mut sink, json!({"type": "subscribe", "id": "1"})).await;

    assert_eq!(recv_close_code(&mut stream).await, 4400, "malformed subscribe payload");
}

/// A subscription is a read of its type, delivered by push: the read gates a query of the
/// same type meets apply to it. Here an anonymous subscriber selects `{ id }` of an `Order`
/// whose `secret` requires a scope (with a `security` section, so the query path enforces
/// it). A query would neither select nor serve `secret`; the `next` frame must not carry it.
#[tokio::test]
async fn ws_e2e_a_subscription_does_not_deliver_a_scoped_field_to_an_anonymous_subscriber() {
    let mut schema = schema_with_subscription("orderCreated", "Order");
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::nullable("secret", FieldType::String).with_requires_scope("read:secret"),
    ];
    schema.types.push(order);
    schema.security = Some(SecurityConfig::default());
    schema.build_indexes();
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let url = spawn_ws_server(planned_state(manager.clone(), schema)).await;
    let (mut sink, mut stream) = connect_ws(&url).await;

    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");
    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_1",
            "payload": { "query": "subscription { orderCreated { id } }" }
        }),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    let event = SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42", "secret": "s3cr3t"}),
    );
    assert_eq!(manager.publish_event(event), 1, "event should match exactly one subscription");

    let next_frame = recv_json(&mut stream).await;
    assert!(
        !next_frame.to_string().contains("s3cr3t"),
        "a field the subscriber neither selected nor may read was delivered: {next_frame}"
    );
}

// ── AA 4: a subscription is planned at subscribe time from the client's selection ──

/// `Order { id, status, secret }`, `secret` requiring `read:secret` (Reject, the default),
/// with a `security` section granting nobody the scope; `orderCreated` may filter by
/// `secret` (a declared argument), so only the read gate can refuse that filter.
fn gated_order_manager() -> (Arc<SubscriptionManager>, CompiledSchema) {
    let mut schema = schema_with_subscription("orderCreated", "Order");
    let sub = schema.subscriptions.iter_mut().find(|s| s.name == "orderCreated").unwrap();
    sub.arguments
        .push(fraiseql_core::schema::ArgumentDefinition::optional("secret", FieldType::String));
    sub.filter_fields = vec!["secret".to_string()];
    let mut order = TypeDefinition::new("Order", "v_order");
    order.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::nullable("status", FieldType::String),
        FieldDefinition::nullable("secret", FieldType::String).with_requires_scope("read:secret"),
    ];
    schema.types.push(order);
    schema.security = Some(SecurityConfig::default());
    schema.build_indexes();
    (Arc::new(SubscriptionManager::new(Arc::new(schema.clone()))), schema)
}

/// Subscribe `query` (with `variables`) as anonymous, publish one `Order` after-image, and
/// return the first frame for the operation after the subscribe.
async fn first_frame_after_publish(
    (manager, schema): (Arc<SubscriptionManager>, CompiledSchema),
    query: &str,
    variables: serde_json::Value,
) -> serde_json::Value {
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_response("v_order", vec![stored_order()]);
    first_frame_over(
        adapter,
        (manager, schema),
        query,
        variables,
        std::time::Duration::from_secs(5),
    )
    .await
}

/// [`first_frame_after_publish`], its subscriber reading through `adapter`, waiting up to
/// `wait` for the frame.
async fn first_frame_over(
    adapter: fraiseql_test_utils::failing_adapter::FailingAdapter,
    (manager, schema): (Arc<SubscriptionManager>, CompiledSchema),
    query: &str,
    variables: serde_json::Value,
    wait: std::time::Duration,
) -> serde_json::Value {
    let url = spawn_ws_server(planned_state_over(manager.clone(), schema, adapter)).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack", "handshake");
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": query, "variables": variables}}),
    )
    .await;
    // Either the subscription registers, or the server answers the subscribe at once.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
    while manager.subscription_count() == 0 && tokio::time::Instant::now() < deadline {
        tokio::task::yield_now().await;
    }
    manager.publish_event(SubscriptionEvent::new(
        "Order",
        "order_42",
        SubscriptionOperation::Create,
        json!({"id": "order_42", "status": "open", "secret": "s3cr3t"}),
    ));
    recv_json_within(&mut stream, wait).await
}

/// A subscription serves its selection, as a query does: `status` is readable, but not
/// selected.
#[tokio::test]
async fn ws_e2e_a_subscription_serves_only_its_selection() {
    let frame = first_frame_after_publish(
        gated_order_manager(),
        "subscription { orderCreated { id } }",
        json!({}),
    )
    .await;
    assert_eq!(frame["type"], "next", "{frame}");
    assert_eq!(frame["payload"]["data"]["orderCreated"], json!({"id": "order_42"}), "{frame}");
}

/// Selecting a `Reject` field the subscriber may not read refuses the subscription, as it
/// refuses a query.
#[tokio::test]
async fn ws_e2e_selecting_a_rejected_field_refuses_the_subscription() {
    let frame = first_frame_after_publish(
        gated_order_manager(),
        "subscription { orderCreated { id secret } }",
        json!({}),
    )
    .await;
    assert_eq!(frame["type"], "error", "the subscription must be refused: {frame}");
    assert!(!frame.to_string().contains("s3cr3t"), "{frame}");
}

/// Filtering by a field the subscriber may not read is refused (ruling AA 3): which events
/// arrive would answer a question about its value.
#[tokio::test]
async fn ws_e2e_filtering_by_a_field_the_subscriber_may_not_read_is_refused() {
    let frame = first_frame_after_publish(
        gated_order_manager(),
        "subscription($secret: String) { orderCreated(secret: $secret) { id } }",
        json!({"secret": "s3cr3t"}),
    )
    .await;
    assert_eq!(frame["type"], "error", "the filter must be refused: {frame}");
}

/// The same filter given inline, or through a variable named unlike the argument, is
/// refused too (#1158): the check reads the arguments the document gives the root field,
/// not the variables by the argument's name.
#[tokio::test]
async fn ws_e2e_filtering_by_a_gated_field_is_refused_however_the_argument_is_spelled() {
    for (query, variables) in [
        ("subscription { orderCreated(secret: \"s3cr3t\") { id } }", json!({})),
        (
            "subscription($guess: String) { orderCreated(secret: $guess) { id } }",
            json!({"guess": "s3cr3t"}),
        ),
    ] {
        let frame = first_frame_after_publish(gated_order_manager(), query, variables).await;
        assert_eq!(frame["type"], "error", "{query}: the filter must be refused: {frame}");
    }
}

/// A policy reload re-plans every live subscription (ruling AC 7): the executor serving
/// after the reload decides what the next event is served as. Here `note` gains a scope no
/// role grants; an event after the reload must carry it masked.
#[tokio::test]
async fn ws_e2e_a_policy_reload_replans_a_live_subscription() {
    let order = |gated: bool| {
        let mut schema = schema_with_subscription("orderCreated", "Order");
        let mut note = FieldDefinition::nullable("note", FieldType::String);
        if gated {
            note = note
                .with_requires_scope("read:note")
                .with_on_deny(fraiseql_core::schema::FieldDenyPolicy::Mask);
            schema.security = Some(SecurityConfig::default());
        }
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![FieldDefinition::new("id", FieldType::Id), note];
        schema.types.push(order);
        schema.build_indexes();
        schema
    };
    let executor_for = |schema: CompiledSchema| {
        Arc::new(fraiseql_core::runtime::Executor::new(
            schema,
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new().with_response(
                "v_order",
                vec![fraiseql_core::db::types::JsonbValue::new(
                    json!({"id": "o1", "note": "n"}),
                )],
            )),
        ))
    };
    let serving = Arc::new(std::sync::Mutex::new(executor_for(order(false))));
    let live = Arc::clone(&serving);
    let manager = Arc::new(SubscriptionManager::new(Arc::new(order(false))));
    let (reload_tx, reload_rx) = tokio::sync::watch::channel(0_u64);
    let state = SubscriptionState::new(manager.clone(), application())
        .with_live_executor(Some(Arc::new(move || Arc::clone(&live.lock().unwrap()))))
        .with_policy_reload(Some(reload_rx));
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack", "handshake");
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": "subscription { orderCreated { id note } }"}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    // The reload: the serving executor now masks `note`.
    *serving.lock().unwrap() = executor_for(order(true));
    reload_tx.send(1).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    manager.publish_event(SubscriptionEvent::new(
        "Order",
        "o1",
        SubscriptionOperation::Create,
        json!({"id": "o1", "note": "n"}),
    ));
    let frame = recv_json(&mut stream).await;
    assert_eq!(
        frame["payload"]["data"]["orderCreated"],
        json!({"id": "o1", "note": null}),
        "the plan in force is the one the reload derived: {frame}"
    );
}

/// A reload whose plan refuses the subscription ends it, fail-closed, with an error frame:
/// here `note` becomes a `Reject` field the subscriber may not read.
#[tokio::test]
async fn ws_e2e_a_reload_that_refuses_the_plan_ends_the_subscription() {
    let order = |gated: bool| {
        let mut schema = schema_with_subscription("orderCreated", "Order");
        let mut note = FieldDefinition::nullable("note", FieldType::String);
        if gated {
            note = note
                .with_requires_scope("read:note")
                .with_on_deny(fraiseql_core::schema::FieldDenyPolicy::Reject);
            schema.security = Some(SecurityConfig::default());
        }
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![FieldDefinition::new("id", FieldType::Id), note];
        schema.types.push(order);
        schema.build_indexes();
        schema
    };
    let executor_for = |schema: CompiledSchema| {
        Arc::new(fraiseql_core::runtime::Executor::new(
            schema,
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new().with_response(
                "v_order",
                vec![fraiseql_core::db::types::JsonbValue::new(
                    json!({"id": "o1", "note": "n"}),
                )],
            )),
        ))
    };
    let serving = Arc::new(std::sync::Mutex::new(executor_for(order(false))));
    let live = Arc::clone(&serving);
    let manager = Arc::new(SubscriptionManager::new(Arc::new(order(false))));
    let (reload_tx, reload_rx) = tokio::sync::watch::channel(0_u64);
    let state = SubscriptionState::new(manager.clone(), application())
        .with_live_executor(Some(Arc::new(move || Arc::clone(&live.lock().unwrap()))))
        .with_policy_reload(Some(reload_rx));
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack", "handshake");
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": "subscription { orderCreated { id note } }"}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    // The reload: `note` is now a Reject field the subscriber may not read.
    *serving.lock().unwrap() = executor_for(order(true));
    reload_tx.send(1).unwrap();
    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "the reload's refusal ends the operation: {frame}");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 0 {
        assert!(tokio::time::Instant::now() < deadline, "the refused subscription is removed");
        tokio::task::yield_now().await;
    }
}

// ── Ruling AE 1: every /ws subscribe answers to this server's gates ──
//
// An embedder could once route a subscription name to a remote subgraph
// (`with_remote_subscription_fields`, removed); /ws then forwarded the subscribe before the
// tenant check, the suspended-tenant check and the #596 row policy, without a plan and
// without the subscriber's principal, and a failed forward answered nothing. The forwarder
// is gone; these pin that each of those gates answers a /ws subscribe itself.

/// Connect (with `headers`), hand-shake, send one subscribe, and return this server's
/// answer to it: the first frame within two seconds, or `None`.
async fn answer_to_subscribe(
    state: SubscriptionState,
    headers: &[(&'static str, &'static str)],
    query: &str,
    variables: serde_json::Value,
) -> Option<serde_json::Value> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let url = spawn_ws_server(state).await;
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request
            .headers_mut()
            .insert(*name, tungstenite::http::HeaderValue::from_static(value));
    }
    let (ws, _) = connect_async(request).await.expect("WebSocket connect failed");
    let (mut sink, mut stream) = ws.split();
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack", "handshake");
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": query, "variables": variables}}),
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(2), recv_json(&mut stream))
        .await
        .ok()
}

/// A name this server does not define is refused: nothing is forwarded.
#[tokio::test]
async fn ws_ae1_a_subscription_this_server_does_not_define_is_refused() {
    let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::new())));
    let state = SubscriptionState::new(manager, application());
    let answer =
        answer_to_subscribe(state, &[], "subscription { postCreated { id body } }", json!({}))
            .await;
    let frame = answer.expect("the subscribe must be answered, not forwarded");
    assert_eq!(frame["type"], "error", "{frame}");
    assert!(
        frame.to_string().contains("Subscription 'postCreated' not found in schema"),
        "refused as undefined: {frame}"
    );
}

/// A subscription that gives its field or a directive one argument name twice is refused at the
/// parse every transport shares (GraphQL § 5.4.2), before its name is looked up.
#[tokio::test]
async fn ws_a_subscription_giving_an_argument_twice_is_refused() {
    for (query, name) in [
        (
            "subscription { postCreated(where: { id: { eq: 1 } }, where: {}) { id } }",
            "where",
        ),
        ("subscription { postCreated { id @include(if: false, if: true) } }", "if"),
    ] {
        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::new())));
        let state = SubscriptionState::new(manager, application());
        let frame = answer_to_subscribe(state, &[], query, json!({}))
            .await
            .expect("the subscribe must be answered, not forwarded");
        assert_eq!(frame["type"], "error", "{frame}");
        assert!(
            frame.to_string().contains(&format!("names the argument `{name}` twice")),
            "{query} answered: {frame}"
        );
    }
}

/// A subscription is planned as a read of its type: selecting a `Reject` field the subscriber may
/// not read is refused.
#[tokio::test]
async fn ws_ae1_a_routed_subscription_is_still_planned() {
    let (manager, schema) = gated_order_manager();
    let state = planned_state(manager, schema);
    let answer =
        answer_to_subscribe(state, &[], "subscription { orderCreated { id secret } }", json!({}))
            .await;
    let frame = answer.expect("the plan must refuse the subscribe");
    assert_eq!(frame["type"], "error", "{frame}");
    let code = &frame["payload"][0]["extensions"]["code"];
    assert!(
        code == "FORBIDDEN" || code == "SUBSCRIPTION_REFUSED",
        "the plan's refusal: {frame}"
    );
}

/// A state over `manager` admitting through an application over `schema` where `tenant_a`
/// is registered, so an upgrade naming it runs as that tenant.
fn admitting_tenant_a(
    manager: Arc<SubscriptionManager>,
    schema: &CompiledSchema,
) -> SubscriptionState {
    let schema = with_order_type(schema.clone());
    let executor = || {
        Arc::new(fraiseql_core::runtime::Executor::new(
            schema.clone(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
        ))
    };
    let app = fraiseql_server::routes::graphql::AppState::new(executor());
    let registry = fraiseql_server::tenancy::TenantExecutorRegistry::new(Arc::clone(&app.executor));
    registry.upsert("tenant_a", executor());
    SubscriptionState::new(manager, app.with_tenant_registry(Arc::new(registry)))
}

/// A client-supplied tenant that contradicts the server-resolved one is refused.
#[tokio::test]
async fn ws_ae1_a_routed_subscription_still_answers_the_tenant_check() {
    let schema = schema_with_subscription("orderCreated", "Order");
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let state = admitting_tenant_a(manager, &schema);
    let answer = answer_to_subscribe(
        state,
        &[("x-tenant-id", "tenant_a")],
        "subscription { orderCreated { id } }",
        json!({"tenant_id": "tenant_b"}),
    )
    .await;
    let frame = answer.expect("the tenant check must refuse the subscribe");
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "TENANT_MISMATCH", "{frame}");
}

/// A tenant that arrives as a variable's declared default is checked like a supplied one
/// (§ 6.4.1, #1504): the default is the variable's value, so it cannot name another tenant
/// past the check.
#[tokio::test]
async fn ws_a_defaulted_tenant_variable_still_answers_the_tenant_check() {
    // The document passes `tenant_id`, so the subscription declares it: an undeclared
    // argument is refused before the tenant check (#1158).
    let mut schema = schema_with_subscription("orderCreated", "Order");
    schema.subscriptions[0]
        .arguments
        .push(fraiseql_core::schema::ArgumentDefinition::optional(
            "tenant_id",
            FieldType::String,
        ));
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let state = admitting_tenant_a(manager, &schema);
    let answer = answer_to_subscribe(
        state,
        &[("x-tenant-id", "tenant_a")],
        r#"subscription S($tenant_id: String = "tenant_b") { orderCreated(tenant_id: $tenant_id) { id } }"#,
        json!({}),
    )
    .await;
    let frame = answer.expect("the tenant check must refuse the subscribe");
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "TENANT_MISMATCH", "{frame}");
}

/// A tenant given inline is an argument, not a variable, and is checked too (#1158).
#[tokio::test]
async fn ws_an_inline_tenant_argument_still_answers_the_tenant_check() {
    let mut schema = schema_with_subscription("orderCreated", "Order");
    schema.subscriptions[0]
        .arguments
        .push(fraiseql_core::schema::ArgumentDefinition::optional(
            "tenant_id",
            FieldType::String,
        ));
    let state =
        admitting_tenant_a(Arc::new(SubscriptionManager::new(Arc::new(schema.clone()))), &schema);
    let answer = answer_to_subscribe(
        state,
        &[("x-tenant-id", "tenant_a")],
        r#"subscription { orderCreated(tenant_id: "tenant_b") { id } }"#,
        json!({}),
    )
    .await;
    let frame = answer.expect("the tenant check must refuse the subscribe");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "TENANT_MISMATCH", "{frame}");
}

/// A subscription whose type declares a row policy (#596) is refused to a subscriber whose
/// identity the policy cannot resolve.
#[tokio::test]
async fn ws_ae1_a_routed_subscription_still_answers_the_row_policy() {
    let mut schema = CompiledSchema::new();
    let mut order = TypeDefinition::new("Order", "v_order").with_subscription_policy(
        fraiseql_core::schema::SubscriptionPolicy {
            owner_path:     "$.owner_id".to_string(),
            identity_field: "user_id".to_string(),
            bypass_roles:   vec![],
        },
    );
    order.fields = vec![
        fraiseql_core::schema::FieldDefinition::new("id", fraiseql_core::schema::FieldType::Id),
        fraiseql_core::schema::FieldDefinition::nullable(
            "owner_id",
            fraiseql_core::schema::FieldType::String,
        ),
    ];
    schema.types.push(order);
    schema.subscriptions.push(SubscriptionDefinition::new("orderCreated", "Order"));
    schema.build_indexes();
    let policies =
        Arc::new(fraiseql_server::routes::subscriptions::build_subscription_policies(&schema));
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let state = planned_state(manager, schema).with_subscription_policies(policies);
    let answer =
        answer_to_subscribe(state, &[], "subscription { orderCreated { id } }", json!({})).await;
    let frame = answer.expect("the row policy must refuse the subscribe");
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "SUBSCRIPTION_REFUSED", "{frame}");
    assert!(
        frame["payload"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("enriched identity field `user_id` is unresolvable"),
        "refused by the row policy, not for another cause: {frame}"
    );
}

/// A subscriber's read of the changed row that fails ends the operation with an error frame:
/// the event is never served from the writer's document in its place.
#[tokio::test]
async fn ws_e2e_a_failed_read_of_the_changed_row_ends_the_operation_with_an_error() {
    let (manager, schema) = gated_order_manager();
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_response("v_order", vec![stored_order()])
        .fail_on_query(0);
    let frame = first_frame_over(
        adapter,
        (Arc::clone(&manager), schema),
        "subscription { orderCreated { id status } }",
        json!({}),
        std::time::Duration::from_secs(5),
    )
    .await;
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "DATABASE_ERROR", "{frame}");
    assert!(!frame.to_string().contains("open"), "no document is served: {frame}");
    assert_eq!(manager.subscription_count(), 0, "the operation ended");
}

/// A read that does not finish within the bound ends the operation the same way.
#[tokio::test]
async fn ws_e2e_a_read_of_the_changed_row_that_does_not_finish_ends_the_operation() {
    let (manager, schema) = gated_order_manager();
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_response("v_order", vec![stored_order()])
        .stalling_reads();
    let frame = first_frame_over(
        adapter,
        (Arc::clone(&manager), schema),
        "subscription { orderCreated { id status } }",
        json!({}),
        std::time::Duration::from_secs(10),
    )
    .await;
    assert_eq!(frame["type"], "error", "{frame}");
    assert_eq!(frame["payload"][0]["extensions"]["code"], "TIMEOUT", "{frame}");
    assert!(!frame.to_string().contains("open"), "no document is served: {frame}");
    assert_eq!(manager.subscription_count(), 0, "the operation ended");
}

/// `order_42` as `v_order` holds it, its `status` as given.
fn order_with_status(status: &str) -> fraiseql_core::db::types::JsonbValue {
    fraiseql_core::db::types::JsonbValue::new(json!({"id": "order_42", "status": status}))
}

/// Two writes to a row land before either change is served, so both reads return the
/// second write's state: the subscriber is sent it once, then the next state the row takes.
#[tokio::test]
async fn ws_e2e_a_rows_state_is_not_sent_twice_in_a_row() {
    let reads = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_response("v_order", vec![order_with_status("paid")]);
    let schema = with_order_type(schema_with_subscription("orderCreated", "Order"));
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let url = spawn_ws_server(planned_state_over(manager.clone(), schema, reads.clone())).await;
    let (mut sink, mut stream) = connect_ws(&url).await;
    send_json(&mut sink, json!({"type": "connection_init"})).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");
    send_json(
        &mut sink,
        json!({"type": "subscribe", "id": "op_1",
               "payload": {"query": "subscription { orderCreated { id status } }"}}),
    )
    .await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "subscription should be registered");
        tokio::task::yield_now().await;
    }

    let update = || {
        SubscriptionEvent::new(
            "Order",
            "order_42",
            SubscriptionOperation::Update,
            json!({"id": "order_42"}),
        )
    };
    let before = reads.query_count();
    assert_eq!(manager.publish_event(update()), 1);
    assert_eq!(manager.publish_event(update()), 1);
    // Both changes are read before the row changes again.
    while reads.query_count() < before + 2 {
        assert!(tokio::time::Instant::now() < deadline + std::time::Duration::from_secs(5));
        tokio::task::yield_now().await;
    }
    reads.set_response("v_order", vec![order_with_status("shipped")]);
    assert_eq!(manager.publish_event(update()), 1);

    let statuses = [recv_json(&mut stream).await, recv_json(&mut stream).await]
        .map(|frame| frame["payload"]["data"]["orderCreated"]["status"].clone());
    assert_eq!(statuses, [json!("paid"), json!("shipped")]);
}

/// An application serving no data: what the upgrade and each subscription are admitted
/// through, as `/graphql` admits a request, where a test exercises the subscription path.
fn application() -> fraiseql_server::routes::graphql::AppState {
    fraiseql_server::routes::graphql::AppState::new(Arc::new(
        fraiseql_core::runtime::Executor::new(
            fraiseql_core::schema::CompiledSchema::default(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
        ),
    ))
}
