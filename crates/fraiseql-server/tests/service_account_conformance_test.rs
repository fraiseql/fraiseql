//! Service-account conformance (ADR-0018): a service principal authenticates on the
//! api-key seam and **reads via a policy-scoped subscription** — the ADR's named
//! conformance scenario, on the `/ws` entry point.
//!
//! The account declares `static_enriched = { user_id: "svc-reconciler" }` (the sanctioned
//! enrichment escape hatch for a daemon with no actor row). The entity's
//! `subscription_policy` derives its owner boundary from that server-injected identity, so
//! the service principal receives only rows it owns — never another owner's. A bad secret
//! is refused at the upgrade (401), indistinguishable from an unknown account.
//!
//! The suite mounts `/ws` below the boot layer. A server booting this schema must also
//! enable `[identity.enrichment]`: `static_enriched` answers the policy's read in lieu
//! of the resolver, not instead of one, and boot refuses a reader with no resolver.
//!
//! (Writes-under-ceiling + audit-carries-name are asserted at the `SecurityContext` level
//! in `fraiseql-core` `security::tests::service_account_tests` and the authenticator
//! tests; the change-log write itself is a DB integration concern.)

#![allow(clippy::unwrap_used, clippy::missing_panics_doc)] // Reason: test code

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    runtime::subscription::{SubscriptionEvent, SubscriptionManager, SubscriptionOperation},
    schema::{CompiledSchema, SubscriptionDefinition, SubscriptionPolicy, TypeDefinition},
};
use fraiseql_server::{
    routes::subscriptions::{SubscriptionState, build_subscription_policies, subscription_handler},
    service_account::{
        ServiceAccountAuthenticator, ServiceAccountConfig, service_account_middleware,
    },
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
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

const SECRET: &str = "s3cr3t-reconciler";

/// A schema whose `Order` entity is scoped by `owner_id == fraiseql.enriched.user_id`.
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
    schema.subscriptions.push(SubscriptionDefinition::new("orderCreated", "Order"));
    schema.build_indexes();
    schema
}

/// The `reconciler` service account, secret = [`SECRET`], enriched `user_id` =
/// `svc-reconciler`.
fn sa_authenticator() -> Arc<ServiceAccountAuthenticator> {
    let config = HashMap::from([(
        "reconciler".to_string(),
        ServiceAccountConfig {
            secret_env:      "SA_RECONCILER".to_string(),
            roles:           vec!["ledger:read".to_string()],
            scopes:          vec![],
            tenant:          None,
            static_enriched: HashMap::from([("user_id".to_string(), json!("svc-reconciler"))]),
        },
    )]);
    ServiceAccountAuthenticator::from_config(&config, |_| Some(SECRET.to_string())).unwrap()
}

/// `/ws` as the server mounts it: the application identifies each connection's principal,
/// its executor plans each subscription, and a subscriber's read of an order returns it
/// from [`orders`], by `id`.
fn state() -> (Arc<SubscriptionManager>, SubscriptionState) {
    let schema = policy_schema();
    let policies = Arc::new(build_subscription_policies(&schema));
    let manager = Arc::new(SubscriptionManager::new(Arc::new(schema.clone())));
    let store = FailingAdapter::new().answering_by_id().with_response(
        "v_order",
        orders().into_iter().map(fraiseql_core::db::types::JsonbValue::new).collect(),
    );
    let executor = Arc::new(fraiseql_core::runtime::Executor::new(schema, Arc::new(store)));
    // The upgrade identifies its principal as the server's does: through the application,
    // which resolves it, as every deployment whose schema reads an enriched field must. The
    // service account's `static_enriched` fields stand in for the resolve, so the
    // resolver's pool is never connected.
    let resolver = fraiseql_server::identity::IdentityResolver::postgres(
        serde_json::from_value(json!({
            "enabled": true,
            "query": "SELECT org_id FROM actor WHERE sub = $sub",
            "map": {"org_id": "org_id"},
        }))
        .unwrap(),
        sqlx::PgPool::connect_lazy("postgres://localhost/unused").unwrap(),
        "tenant_id",
    );
    let app = fraiseql_server::routes::graphql::AppState::new(Arc::clone(&executor))
        .with_identity_resolver(Arc::new(resolver));
    let state = SubscriptionState::new(manager.clone())
        .with_identity(app.identity.clone())
        .with_app(app)
        .with_subscription_policies(policies)
        .with_live_executor(Some(Arc::new(move || Arc::clone(&executor))))
        .with_service_account_authenticator(Some(sa_authenticator()));
    (manager, state)
}

/// Serve `/ws` behind the service-account auth layer, as the server mounts it on a
/// deployment with no JWT authentication (#1650).
async fn spawn(state: SubscriptionState) -> String {
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(subscription_handler))
        .route_layer(axum::middleware::from_fn_with_state(
            sa_authenticator(),
            service_account_middleware,
        ))
        .with_state(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("ws://{addr}/ws")
}

/// Connect presenting the service-account secret on the `x-api-key` header.
async fn connect_as_sa(url: &str, secret: &str) -> Result<(WsSink, WsStream), String> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("x-api-key", tungstenite::http::HeaderValue::from_str(secret).unwrap());
    match connect_async(request).await {
        Ok((ws, _)) => Ok(ws.split()),
        Err(e) => Err(e.to_string()),
    }
}

async fn send(ws: &mut WsSink, v: serde_json::Value) {
    ws.send(tungstenite::Message::Text(serde_json::to_string(&v).unwrap().into()))
        .await
        .unwrap();
}

async fn recv(ws: &mut WsStream) -> serde_json::Value {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timed out")
            .expect("stream ended")
            .expect("ws error");
        if let tungstenite::Message::Text(text) = msg {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            if v.get("type").and_then(|t| t.as_str()) != Some("ping") {
                return v;
            }
        }
    }
}

/// The orders the store holds: `ord_theirs`, owned by another principal, and `ord_ours`,
/// owned by the service account.
fn orders() -> Vec<serde_json::Value> {
    vec![
        json!({ "id": "ord_theirs", "owner_id": "someone-else", "status": "new" }),
        json!({ "id": "ord_ours", "owner_id": "svc-reconciler", "status": "new" }),
    ]
}

/// The creation of order `id`.
fn created(id: &str) -> SubscriptionEvent {
    let row = orders().into_iter().find(|row| row["id"] == id).unwrap();
    SubscriptionEvent::new("Order", id, SubscriptionOperation::Create, row)
}

/// The service principal authenticates, subscribes to the policy-scoped entity, and
/// receives **only** rows it owns — its `static_enriched.user_id` drives the owner filter.
#[tokio::test]
async fn service_account_reads_via_a_policy_scoped_subscription() {
    let (manager, state) = state();
    let url = spawn(state).await;
    let (mut sink, mut stream) = connect_as_sa(&url, SECRET).await.expect("SA authenticates");

    send(&mut sink, json!({ "type": "connection_init" })).await;
    assert_eq!(recv(&mut stream).await["type"], "connection_ack");

    send(
        &mut sink,
        json!({
            "type": "subscribe",
            "id": "op1",
            "payload": { "query": "subscription { orderCreated { id status } }" }
        }),
    )
    .await;

    // Wait for the subscription to register.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while manager.subscription_count() != 1 {
        assert!(tokio::time::Instant::now() < deadline, "SA subscription should register");
        tokio::task::yield_now().await;
    }

    // A row owned by ANOTHER principal must NOT be delivered to the service account, and
    // a row it owns IS: the first frame it receives, after both, is its own.
    manager.publish_event(created("ord_theirs"));
    manager.publish_event(created("ord_ours"));
    let frame = recv(&mut stream).await;
    assert_eq!(frame["type"], "next");
    assert_eq!(
        frame["payload"]["data"]["orderCreated"]["id"], "ord_ours",
        "the service account must not receive another owner's row"
    );

    sink.close().await.ok();
}

/// A bad secret is refused at the upgrade (HTTP 401 → handshake fails), indistinguishable
/// from an unknown account.
#[tokio::test]
async fn a_bad_service_account_secret_is_refused_at_the_upgrade() {
    let (_manager, state) = state();
    let url = spawn(state).await;
    let result = connect_as_sa(&url, "wrong-secret").await;
    assert!(result.is_err(), "a bad service-account secret must be refused at the upgrade");
}
