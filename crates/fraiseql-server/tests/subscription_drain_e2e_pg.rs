#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
#![allow(clippy::needless_continue)] // Reason: explicit skip of keepalive frames in match arms
//! #571 through the whole server: shutting a server down drains its live subscriptions
//! gracefully, each receiving `Complete` before the socket closes with 1001.
//!
//! `subscription_lifecycle_ws_test` pins the drain on the handler loop over an in-memory
//! subscription manager. This suite pins the mount and lifecycle wiring around it, on a
//! server built as the binary builds one, by `build_server`, on a database of its own.
//!
//! **Execution engine:** `PostgreSQL` (a fresh database; nothing is read from it)
//! **Infrastructure:** `DATABASE_URL`
//! **Parallelism:** safe (a database per case, ephemeral ports)

mod common;

use fraiseql_core::schema::{CompiledSchema, SubscriptionDefinition};
use fraiseql_test_support::boot_locks::fresh_database;
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio_tungstenite::{connect_async, tungstenite};

use crate::common::server_harness::TestServer;

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// A `CompiledSchema` holding a single subscription definition.
fn schema_with_subscription(name: &str, return_type: &str) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.subscriptions.push(SubscriptionDefinition::new(name, return_type));
    schema
}

/// Send a JSON text frame.
async fn send_json(ws: &mut WsSink, value: serde_json::Value) {
    let text = serde_json::to_string(&value).unwrap();
    ws.send(tungstenite::Message::Text(text.into())).await.unwrap();
}

/// The next JSON text frame, skipping graphql-level pings; `None` when the socket closes.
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

/// Connect with the `graphql-transport-ws` sub-protocol.
async fn connect_ws(url: &str) -> (WsSink, WsStream) {
    let (ws_stream, _) = connect_async(url).await.expect("WebSocket connect failed");
    ws_stream.split()
}

/// Through the real server: `build_server` mounts `/ws` with the drain signal, and the
/// lifecycle's graceful shutdown flips it. A client
/// subscribed to a full in-process server must see `Complete` + close 1001 when
/// the server shuts down — this pins the mount + lifecycle wiring, not just the
/// handler loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_server_shutdown_drains_live_subscription_gracefully() {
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
    let Some(server) = Box::pin(TestServer::on_database(
        fresh_database("subscription_drain").await,
        config,
        schema,
    ))
    .await
    else {
        return;
    };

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
