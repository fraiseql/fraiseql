//! Row-level visibility conformance for the **live** graphql `/ws` path (#596).
//!
//! Drives the production `subscription_handler` over a real TCP `WebSocket` (the same
//! harness as `subscription_ws_e2e_test.rs`). Proves the fix that closed the deliver-all
//! gap on the live path:
//!
//! - a subscription to a **policy-declaring** entity whose owner identity is **unresolvable**
//!   (here: an anonymous connection, no enriched `fraiseql.enriched.*` field) is **refused at
//!   subscribe time** — it never registers and never delivers a row (fail-closed);
//! - the **legacy `graphql-ws`** subprotocol cannot bypass the enforcement (same refusal), because
//!   the derivation lives in the protocol-agnostic message handler;
//! - a subscription to an entity with **no policy** still registers (no back-compat break).
//!
//! Owner-equality filtering for a *resolvable* identity (A sees only A's rows), bypass
//! roles, and forged-attribute refusal are unit-tested against the derivation adapter in
//! `routes/subscriptions/tests.rs` (they need an enriched `SecurityContext`, which the
//! anonymous e2e path deliberately does not carry); the delivery mechanism itself — a
//! server-owned owner condition filtering foreign rows — is asserted here at the manager
//! level in `manager_mechanism`.

#![allow(clippy::unwrap_used, clippy::missing_panics_doc)] // Reason: test code

use std::sync::Arc;

use fraiseql_core::{
    runtime::subscription::SubscriptionManager,
    schema::{CompiledSchema, SubscriptionDefinition, SubscriptionPolicy, TypeDefinition},
};
use fraiseql_server::routes::subscriptions::{
    SubscriptionState, build_subscription_policies, subscription_handler,
};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest},
};

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// A single-tenant schema whose `Order` entity declares an owner row policy, plus a
/// `Ping` entity with none.
fn policy_schema() -> CompiledSchema {
    use fraiseql_core::schema::{FieldDefinition, FieldType};
    let mut schema = CompiledSchema::new();
    let mut order =
        TypeDefinition::new("Order", "v_order").with_subscription_policy(SubscriptionPolicy {
            owner_path:     "$.owner_id".to_string(),
            identity_field: "user_id".to_string(),
            bypass_roles:   vec![],
        });
    order.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::nullable("owner_id", FieldType::String),
        FieldDefinition::nullable("status", FieldType::String),
    ];
    schema.types.push(order);
    let mut ping = TypeDefinition::new("Ping", "v_ping");
    ping.fields = vec![FieldDefinition::new("id", FieldType::Id)];
    schema.types.push(ping);
    schema.subscriptions.push(SubscriptionDefinition::new("orderCreated", "Order"));
    schema.subscriptions.push(SubscriptionDefinition::new("pinged", "Ping"));
    schema.build_indexes();
    schema
}

/// Spawn an axum server exposing only `/ws` → `subscription_handler`; return its URL.
async fn spawn_ws_server(state: SubscriptionState) -> String {
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(subscription_handler))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}/ws")
}

/// Connect with an optional `Sec-WebSocket-Protocol` (None → default transport-ws).
async fn connect(url: &str, subprotocol: Option<&str>) -> (WsSink, WsStream) {
    let mut request = url.into_client_request().unwrap();
    if let Some(proto) = subprotocol {
        request.headers_mut().insert(
            "sec-websocket-protocol",
            tungstenite::http::HeaderValue::from_str(proto).unwrap(),
        );
    }
    let (ws_stream, _) = connect_async(request).await.expect("WebSocket connect failed");
    ws_stream.split()
}

async fn send_json(ws: &mut WsSink, value: serde_json::Value) {
    ws.send(tungstenite::Message::Text(serde_json::to_string(&value).unwrap().into()))
        .await
        .unwrap();
}

/// Receive the next control/data frame, skipping keepalives (`ping` for transport-ws,
/// `ka` for legacy graphql-ws).
async fn recv_json(ws: &mut WsStream) -> serde_json::Value {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out")
            .expect("stream ended")
            .expect("ws error");
        if let tungstenite::Message::Text(text) = msg {
            let value: serde_json::Value = serde_json::from_str(&text).unwrap();
            // Skip keepalives (`ping` for transport-ws, `ka` for legacy graphql-ws).
            let kind = value.get("type").and_then(|t| t.as_str());
            if kind != Some("ping") && kind != Some("ka") {
                return value;
            }
        }
    }
}

/// `/ws` serving [`policy_schema`] as the server does: its executor plans each subscription.
fn policy_state() -> (Arc<SubscriptionManager>, SubscriptionState) {
    let schema = policy_schema();
    let policies = Arc::new(build_subscription_policies(&schema));
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let executor = Arc::new(fraiseql_core::runtime::Executor::new(
        schema,
        Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
    ));
    let state = SubscriptionState::new(manager.clone(), application())
        .with_subscription_policies(policies)
        .with_live_executor(Some(Arc::new(move || Arc::clone(&executor))));
    (manager, state)
}

/// The reason a refusal frame gives, which names what refused it.
fn refusal_reason(frame: &serde_json::Value) -> String {
    frame["payload"][0]["message"].as_str().unwrap_or_default().to_string()
}

/// A policy-declaring subscription with an unresolvable identity (anonymous) is refused
/// at subscribe time — the #596 gap the phase-00 pin characterized, now closed.
#[tokio::test]
async fn ws_596_policy_scoped_subscription_refused_for_unresolvable_identity() {
    let (manager, state) = policy_state();
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect(&url, None).await;

    send_json(&mut sink, json!({ "type": "connection_init" })).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_scoped",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "unresolvable identity must refuse, got {frame}");
    assert_eq!(frame["id"], "op_scoped");
    assert!(
        refusal_reason(&frame).contains("enriched identity field"),
        "the policy refused: {frame}"
    );

    // Fail-closed: the subscription must NOT register — it can never deliver a row.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        manager.subscription_count(),
        0,
        "a refused policy subscription must not register (never deliver-all)"
    );
}

/// The legacy `graphql-ws` subprotocol (`start` instead of `subscribe`) routes through
/// the same protocol-agnostic enforcement — it cannot bypass the policy.
#[tokio::test]
async fn ws_596_legacy_graphql_ws_cannot_bypass_policy() {
    let (manager, state) = policy_state();
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect(&url, Some("graphql-ws")).await;

    send_json(&mut sink, json!({ "type": "connection_init" })).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    // Legacy clients open a subscription with `start`, remapped to `subscribe` server-side.
    send_json(
        &mut sink,
        json!({
            "type": "start",
            "id": "op_legacy",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    let frame = recv_json(&mut stream).await;
    assert_eq!(frame["type"], "error", "legacy graphql-ws must also refuse, got {frame}");
    assert_eq!(frame["id"], "op_legacy");
    assert!(
        refusal_reason(&frame).contains("enriched identity field"),
        "the policy refused: {frame}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        manager.subscription_count(),
        0,
        "legacy graphql-ws must not be able to establish a deliver-all subscription"
    );
}

/// An entity with **no** subscription policy is unaffected — the subscription registers
/// as before (no back-compat break).
#[tokio::test]
async fn ws_596_unpolicied_subscription_still_registers() {
    let (manager, state) = policy_state();
    let url = spawn_ws_server(state).await;
    let (mut sink, mut stream) = connect(&url, None).await;

    send_json(&mut sink, json!({ "type": "connection_init" })).await;
    assert_eq!(recv_json(&mut stream).await["type"], "connection_ack");

    send_json(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op_open",
            "payload": { "query": "subscription { pinged { id } }" }
        }),
    )
    .await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a policy-free subscription must register unchanged"
        );
        tokio::task::yield_now().await;
    }
}

/// The delivery mechanism the fix rides: a server-owned `(owner_id = A)` condition
/// filters principal B's row out of A's stream. (The route derives this condition from
/// the enriched identity; that derivation is unit-tested separately.)
mod manager_mechanism {
    use fraiseql_core::{
        runtime::{
            SubscriberReads,
            subscription::{SubscriptionEvent, SubscriptionOperation},
        },
        schema::{
            CompiledSchema, FieldDefinition, FieldType, SubscriptionDefinition, TypeDefinition,
        },
    };

    use super::{Arc, SubscriptionManager};

    /// Whether A's subscription is delivered an update of `ord_42`, which A's read returns
    /// owned by `owner`. A subscribes; the server derives `owner_id = A`. The client also
    /// sends a variable naming owner B — it cannot widen visibility (server condition
    /// ANDs).
    async fn a_is_delivered_a_row_owned_by(owner: &str) -> bool {
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("owner_id", FieldType::String),
            FieldDefinition::nullable("status", FieldType::String),
        ];
        let mut schema = CompiledSchema {
            types: vec![order],
            subscriptions: vec![SubscriptionDefinition::new("orderUpdated", "Order")],
            ..Default::default()
        };
        schema.build_indexes();
        let row = serde_json::json!({ "id": "ord_42", "owner_id": owner, "status": "approved" });
        let executor = fraiseql_core::runtime::Executor::new(
            schema.clone(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new().with_response(
                "v_order",
                vec![fraiseql_core::db::types::JsonbValue::new(row.clone())],
            )),
        );
        let document =
            fraiseql_core::graphql::parse_query("subscription { orderUpdated { id } }").unwrap();
        let plan = executor.plan_subscription(&document, None, None).unwrap();
        let manager = SubscriptionManager::new(Arc::new(schema));
        let mut rx = manager.receiver();
        manager
            .subscribe_planned(
                Arc::new(plan),
                serde_json::json!({}),
                serde_json::json!({ "owner_id": "B" }), // a client-asserted variable
                "conn-A",
                vec![("owner_id".to_string(), serde_json::json!("A"))],
            )
            .unwrap();

        manager.publish_event(SubscriptionEvent::new(
            "Order",
            "ord_42",
            SubscriptionOperation::Update,
            row,
        ));
        let routed = rx.try_recv().expect("routed to A");
        manager.serve(routed, &mut SubscriberReads::default()).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn owner_condition_filters_a_foreign_owners_row_even_with_forged_variables() {
        assert!(
            !a_is_delivered_a_row_owned_by("B").await,
            "the server-owned owner condition filters B's row from A's stream"
        );
        assert!(a_is_delivered_a_row_owned_by("A").await, "and delivers A's own");
    }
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
