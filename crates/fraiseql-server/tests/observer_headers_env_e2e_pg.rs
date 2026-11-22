//! A webhook header value can come from the environment (`headers_env`, header name to
//! environment variable name), resolved when the webhook is delivered.
//!
//! Driven end to end: a schema is compiled by the real compiler, its observers are stored
//! in `core.tb_observer` as the server stores them at boot (or created through the observer
//! admin API), and a real `ObserverRuntime` delivers to a wiremock receiver. The value
//! reaches the receiver and appears in neither the compiled schema nor `core.tb_observer`.
//! A variable that is not set dead-letters the event, and nothing is sent.
//!
//! # Running
//!
//! The observer leg's private-webhook allowance (`FRAISEQL_ALLOW_PRIVATE_WEBHOOKS`)
//! is required, as the receiver is on loopback:
//!
//! ```bash
//! FRAISEQL_ENV=development FRAISEQL_ALLOW_PRIVATE_WEBHOOKS=true \
//! FRAISEQL_OBSERVERS_ALLOW_INSECURE=true \
//! cargo test -p fraiseql-server --features observers --test observer_headers_env_e2e_pg -- --test-threads=1
//! ```

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test functions, panics are expected
#![allow(missing_docs)] // Reason: test code does not require documentation
#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: the shared helpers print progress

mod observer_test_helpers;

use std::{collections::HashMap, sync::Arc, time::Duration};

use arc_swap::ArcSwap;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use fraiseql_core::{db::postgres::PostgresAdapter, runtime::Executor, schema::CompiledSchema};
use fraiseql_server::{
    middleware::{AuthUser, TenantClaim},
    observers::{
        ObserverRepository, ObserverState, RuntimeHealthState, observer_routes,
        observer_runtime_routes,
        runtime::{ObserverRuntime, ObserverRuntimeConfig},
    },
};
use observer_test_helpers::{
    MockWebhookServer, create_test_pool, get_observer_log_count_for_entity,
    insert_change_log_entry, setup_observer_schema, wait_for_observer_log_status, wait_for_webhook,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

/// The value only the environment holds. Each test asserts it is stored nowhere.
const TOKEN: &str = "Bearer env-only-9d1c4f7a2b";

async fn start_runtime(pool: &PgPool) -> ObserverRuntime {
    let config = ObserverRuntimeConfig::new(pool.clone()).with_poll_interval(50);
    let mut runtime = ObserverRuntime::new(config);
    runtime.start().await.expect("the observer runtime starts");
    runtime
}

/// Compile an authoring schema that declares one observer on `entity`, with `action`,
/// through the real compiler.
fn compile_declaring(entity: &str, action: &Value) -> CompiledSchema {
    let schema = json!({
        "types": [{"name": entity, "sql_source": "v_order", "fields": [
            {"name": "id", "type": "ID", "nullable": false},
            {"name": "total", "type": "Int", "nullable": false}
        ]}],
        "queries": [{"name": "orders", "return_type": entity, "returns_list": true,
                     "sql_source": "v_order"}],
        "observers_config": {"enabled": true},
        "observers": [{
            "name": format!("hook-{entity}"),
            "entity": entity,
            "event": "INSERT",
            "actions": [action],
            "retry": {"max_attempts": 1, "backoff_strategy": "fixed",
                      "initial_delay_ms": 10, "max_delay_ms": 10}
        }]
    });
    let intermediate: fraiseql_cli::schema::intermediate::IntermediateSchema =
        serde_json::from_value(schema).unwrap();
    fraiseql_cli::schema::SchemaConverter::convert(intermediate)
        .expect("a webhook taking a header value from the environment compiles")
}

/// The `actions` JSONB of every stored observer named `name`, as text.
async fn stored_actions(pool: &PgPool, name: &str) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT actions::text FROM core.tb_observer WHERE name = $1 AND deleted_at IS NULL",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("the observer is stored")
}

/// Insert one change for `entity`, and return its entity id.
async fn change(pool: &PgPool, entity: &str) -> String {
    let id = Uuid::new_v4().to_string();
    insert_change_log_entry(pool, "INSERT", entity, &id, json!({"id": id, "total": 42}), None)
        .await
        .expect("the change is logged");
    id
}

/// The `Authorization` header of every request the receiver got.
async fn authorizations(receiver: &MockWebhookServer) -> Vec<Option<String>> {
    receiver
        .server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|request| {
            request
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        })
        .collect()
}

/// A unique environment variable name for one test.
fn variable(test_id: &str) -> String {
    format!("FRAISEQL_TEST_HOOK_TOKEN_{}", test_id.to_ascii_uppercase())
}

#[tokio::test]
async fn a_declared_webhook_sends_a_header_value_only_the_environment_holds() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let receiver = MockWebhookServer::start().await;
    receiver.mock_success().await;
    let entity = format!("Order{test_id}");
    let var = variable(&test_id);

    let compiled = compile_declaring(
        &entity,
        &json!({"type": "webhook", "url": receiver.webhook_url(),
                "headers_env": {"Authorization": var}}),
    );
    let compiled_json = serde_json::to_string(&compiled).unwrap();
    ObserverRepository::new(pool.clone())
        .reconcile_declared(&format!("headers-env-{test_id}"), &compiled.observers)
        .await
        .expect("the declared observer is stored");

    temp_env::async_with_vars([(var.as_str(), Some(TOKEN))], async {
        let mut runtime = start_runtime(&pool).await;
        change(&pool, &entity).await;
        wait_for_webhook(&receiver, 1, Duration::from_secs(10)).await;
        runtime.stop().await.expect("the runtime stops");
    })
    .await;

    assert_eq!(authorizations(&receiver).await, [Some(TOKEN.to_owned())]);
    assert!(compiled_json.contains(&var), "the compiled schema names the variable");
    assert!(!compiled_json.contains(TOKEN), "the compiled schema holds no value");
    let stored = stored_actions(&pool, &format!("hook-{entity}")).await;
    assert!(stored.contains(&var), "core.tb_observer names the variable: {stored}");
    assert!(!stored.contains(TOKEN), "core.tb_observer holds no value: {stored}");
}

#[tokio::test]
async fn a_variable_that_is_not_set_dead_letters_the_event_and_sends_nothing() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let receiver = MockWebhookServer::start().await;
    receiver.mock_success().await;
    let entity = format!("Order{test_id}");
    let var = variable(&test_id);

    let compiled = compile_declaring(
        &entity,
        &json!({"type": "webhook", "url": receiver.webhook_url(),
                "headers_env": {"Authorization": var}}),
    );
    ObserverRepository::new(pool.clone())
        .reconcile_declared(&format!("headers-env-{test_id}"), &compiled.observers)
        .await
        .unwrap();

    let entity_id = temp_env::async_with_vars([(var.as_str(), None::<&str>)], async {
        let mut runtime = start_runtime(&pool).await;
        let entity_id = change(&pool, &entity).await;
        wait_for_observer_log_status(&pool, &entity_id, "failed", Duration::from_secs(10)).await;
        runtime.stop().await.expect("the runtime stops");
        entity_id
    })
    .await;

    assert_eq!(receiver.server.received_requests().await.unwrap_or_default().len(), 0);
    assert!(get_observer_log_count_for_entity(&pool, &entity_id, "failed").await.unwrap() >= 1);
    assert_eq!(
        get_observer_log_count_for_entity(&pool, &entity_id, "success").await.unwrap(),
        0
    );
}

/// The observer admin API over `schema`, mounted over the real routers with the operator
/// principal the admin bearer gate would have admitted.
fn admin_api(pool: &PgPool, adapter: Arc<PostgresAdapter>, schema: CompiledSchema) -> Router {
    let executor = Arc::new(ArcSwap::from_pointee(Executor::read_only(schema, adapter)));
    let operator = AuthUser(fraiseql_core::security::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("admin-user"),
        scopes:       vec!["fraiseql:admin".to_owned()],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    });
    Router::new()
        .nest(
            "/api/observers",
            observer_routes(ObserverState {
                repository: ObserverRepository::new(pool.clone()),
                runtime: None,
                executor,
            }),
        )
        .layer(axum::Extension(operator))
        .layer(axum::Extension(TenantClaim(Arc::from("tenant_id"))))
}

async fn post(api: &Router, body: &Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/api/observers")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = api.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    // A refusal from the request extractor is plain text, not JSON.
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

#[tokio::test]
async fn an_observer_created_through_the_admin_api_keeps_headers_env_and_delivers_it() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let adapter =
        Arc::new(PostgresAdapter::new(&fraiseql_test_support::database_url()).await.unwrap());
    let receiver = MockWebhookServer::start().await;
    receiver.mock_success().await;
    let entity = format!("Order{test_id}");
    let name = format!("admin-hook-{test_id}");
    let var = variable(&test_id);
    // The deployment declares the variable for observers: a declared observer, on another
    // entity, sends it as a header value to the receiver the admin API's action names.
    let declaring = compile_declaring(
        &format!("Declared{test_id}"),
        &json!({"type": "webhook", "url": receiver.webhook_url(),
                "headers_env": {"Authorization": var}}),
    );
    // As boot does, the declaring observer is stored: the runtime reads the declared set
    // from the schema-managed rows when it loads.
    ObserverRepository::new(pool.clone())
        .reconcile_declared(&format!("declaring-{test_id}"), &declaring.observers)
        .await
        .expect("the declared observer is stored");
    let api = admin_api(&pool, adapter, declaring);

    let (status, created) = post(
        &api,
        &json!({
            "name": name,
            "entity_type": entity,
            "event_type": "INSERT",
            "actions": [{"type": "webhook", "url": receiver.webhook_url(),
                         "headers_env": {"Authorization": var}}],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    temp_env::async_with_vars([(var.as_str(), Some(TOKEN))], async {
        let mut runtime = start_runtime(&pool).await;
        change(&pool, &entity).await;
        wait_for_webhook(&receiver, 1, Duration::from_secs(10)).await;
        runtime.stop().await.expect("the runtime stops");
    })
    .await;

    assert_eq!(authorizations(&receiver).await, [Some(TOKEN.to_owned())]);
    let stored = stored_actions(&pool, &name).await;
    assert!(stored.contains(&var), "the admin API stored the variable's name: {stored}");
    assert!(!stored.contains(TOKEN), "core.tb_observer holds no value: {stored}");
    assert_eq!(
        created["actions"][0]["headers_env"]["Authorization"], var,
        "the response shows the variable's name, which is not a secret"
    );
}

#[tokio::test]
async fn the_admin_api_refuses_a_header_named_in_both_headers_and_headers_env() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let adapter =
        Arc::new(PostgresAdapter::new(&fraiseql_test_support::database_url()).await.unwrap());
    let api = admin_api(&pool, adapter, CompiledSchema::new());

    let (status, refused) = post(
        &api,
        &json!({
            "name": format!("both-{test_id}"),
            "entity_type": format!("Order{test_id}"),
            "event_type": "INSERT",
            "actions": [{"type": "webhook", "url": "https://example.test/hook",
                         "headers": {"x-trace": "a"},
                         "headers_env": {"X-Trace": "FRAISEQL_TEST_TRACE"}}],
        }),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let message = refused.to_string();
    // The header, not merely an unknown key: `headers_env` must be read and the clash found.
    assert!(message.to_ascii_lowercase().contains("x-trace"), "names the header: {message}");
    assert!(message.contains("headers_env"), "the refusal names headers_env: {message}");
}

/// Create `action`, sent to the receiver, through the admin API on a fresh entity; when
/// the API stores it, run the runtime with `var` holding `value` until one change is
/// delivered. Returns the create's
/// status and body, and every request the receiver got.
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s guard is held across the delivery; the
// helper is awaited on its test's own runtime, never spawned.
async fn create_and_deliver(
    mut action: Value,
    var: &str,
    value: &str,
) -> (StatusCode, Value, Vec<wiremock::Request>) {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let adapter =
        Arc::new(PostgresAdapter::new(&fraiseql_test_support::database_url()).await.unwrap());
    let api = admin_api(&pool, adapter, CompiledSchema::new());
    let receiver = MockWebhookServer::start().await;
    receiver.mock_success().await;
    let entity = format!("Order{test_id}");
    action["url"] = json!(receiver.webhook_url());

    let (status, body) = post(
        &api,
        &json!({
            "name": format!("undeclared-{test_id}"),
            "entity_type": entity,
            "event_type": "INSERT",
            "actions": [action],
        }),
    )
    .await;
    if status == StatusCode::CREATED {
        temp_env::async_with_vars([(var, Some(value))], async {
            let mut runtime = start_runtime(&pool).await;
            change(&pool, &entity).await;
            wait_for_webhook(&receiver, 1, Duration::from_secs(10)).await;
            runtime.stop().await.expect("the runtime stops");
        })
        .await;
    }
    let received = receiver.server.received_requests().await.unwrap_or_default();
    (status, body, received)
}

/// A variable no observer the schema declares reads is a value of the server's process,
/// not one the deployment set aside for observers. The admin API names the destination,
/// so it must not also name what is sent there.
#[tokio::test]
async fn the_admin_api_refuses_a_header_from_a_variable_no_declared_observer_reads() {
    let var = variable(&format!("undeclared_{}", Uuid::new_v4().simple()));
    let value = "process-only-value-5e2a";
    let (status, body, received) = create_and_deliver(
        json!({"type": "webhook", "headers_env": {"X-From-Env": var}}),
        &var,
        value,
    )
    .await;

    let carried: Vec<_> = received
        .iter()
        .filter_map(|r| {
            r.headers.get("x-from-env").and_then(|v| v.to_str().ok()).map(str::to_owned)
        })
        .collect();
    assert!(
        !carried.iter().any(|v| v == value),
        "the receiver got the variable's value: {carried:?}"
    );
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains(&var), "the refusal names the variable: {body}");
}

/// The same for the signing secret: the receiver gets an HMAC under the variable's value
/// over a body it knows, which lets it test guesses of that value offline.
#[tokio::test]
async fn the_admin_api_refuses_a_signing_secret_from_a_variable_no_declared_observer_reads() {
    use hmac::{Hmac, KeyInit, Mac};

    let var = variable(&format!("undeclared_{}", Uuid::new_v4().simple()));
    let value = "process-only-secret-7b31";
    let (status, body, received) =
        create_and_deliver(json!({"type": "webhook", "signing_secret_env": var}), &var, value)
            .await;

    let signed_under_value = received.iter().any(|request| {
        let Some(header) =
            request.headers.get("x-fraiseql-signature-256").and_then(|v| v.to_str().ok())
        else {
            return false;
        };
        let Some((t, v1)) = header.strip_prefix("t=").and_then(|rest| rest.split_once(",v1="))
        else {
            return false;
        };
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(value.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(&request.body);
        hex::encode(mac.finalize().into_bytes()) == v1
    });
    assert!(!signed_under_value, "the receiver got a signature under the variable's value");
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains(&var), "the refusal names the variable: {body}");
}

/// An update is held to the same rule: a stored observer cannot be given such an action.
#[tokio::test]
async fn the_admin_api_refuses_an_update_to_a_variable_no_declared_observer_reads() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let adapter =
        Arc::new(PostgresAdapter::new(&fraiseql_test_support::database_url()).await.unwrap());
    let api = admin_api(&pool, adapter, CompiledSchema::new());
    let name = format!("update-{test_id}");
    let (status, created) = post(
        &api,
        &json!({"name": name, "entity_type": format!("Order{test_id}"), "event_type": "INSERT",
                "actions": [{"type": "webhook", "url": "https://hooks.example.test/a"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().expect("the created observer has an id");
    let var = variable(&format!("undeclared_{test_id}"));

    let request = Request::builder()
        .method(Method::PATCH)
        .uri(format!("/api/observers/{id}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"actions": [{"type": "webhook", "url": "https://hooks.example.test/a",
                                "headers_env": {"X-From-Env": var}}]})
            .to_string(),
        ))
        .unwrap();
    let response = api.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains(&var), "the refusal names the variable: {body}");
    assert!(!stored_actions(&pool, &name).await.contains(&var), "the update is not stored");
}

/// Insert an observer row the way an earlier release's admin API stored it: global, not
/// managed by a schema.
async fn insert_stored_row(pool: &PgPool, name: &str, entity: &str, action: &Value) {
    sqlx::query(
        "INSERT INTO core.tb_observer (name, entity_type, event_type, actions) \
         VALUES ($1, $2, 'INSERT', $3)",
    )
    .bind(name)
    .bind(entity)
    .bind(json!([action]))
    .execute(pool)
    .await
    .expect("the stored row is inserted");
}

/// A row stored before the admin API checked variable names still names one no declared
/// observer reads. At load it is skipped, and the runtime's health names it, the key and
/// the variable. A control observer on the same entity shows the change was processed.
#[tokio::test]
async fn a_stored_row_reading_a_variable_no_declared_observer_reads_is_skipped_at_load() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let skipped_target = MockWebhookServer::start().await;
    skipped_target.mock_success().await;
    let control = MockWebhookServer::start().await;
    control.mock_success().await;
    let entity = format!("Order{test_id}");
    let var = variable(&format!("stored_{test_id}"));
    let value = "process-only-value-c4d8";
    let stored = format!("stored-{test_id}");

    insert_stored_row(
        &pool,
        &stored,
        &entity,
        &json!({"type": "webhook", "url": skipped_target.webhook_url(), "headers_env": {"X-From-Env": var}}),
    )
    .await;
    insert_stored_row(
        &pool,
        &format!("control-{test_id}"),
        &entity,
        &json!({"type": "webhook", "url": control.webhook_url()}),
    )
    .await;

    let skipped = temp_env::async_with_vars([(var.as_str(), Some(value))], async {
        let mut runtime = start_runtime(&pool).await;
        change(&pool, &entity).await;
        wait_for_webhook(&control, 1, Duration::from_secs(10)).await;
        let skipped = serde_json::to_string(&runtime.health().skipped).unwrap();
        runtime.stop().await.expect("the runtime stops");
        skipped
    })
    .await;

    assert_eq!(skipped_target.server.received_requests().await.unwrap_or_default().len(), 0);
    for named in [stored.as_str(), "headers_env.X-From-Env", var.as_str()] {
        assert!(skipped.contains(named), "the health names {named}: {skipped}");
    }
    assert!(!skipped.contains(value), "the health holds no value: {skipped}");
}

/// The declared set at load is the schema-managed rows': a stored row reading a variable
/// one of them reads the same way, for the same destination, loads and delivers.
#[tokio::test]
async fn a_stored_row_reading_a_variable_a_declared_observer_reads_loads() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let receiver = MockWebhookServer::start().await;
    receiver.mock_success().await;
    let entity = format!("Order{test_id}");
    let var = variable(&format!("declared_{test_id}"));

    // Declared on another entity, for the same receiver.
    let declaring = compile_declaring(
        &format!("Declared{test_id}"),
        &json!({"type": "webhook", "url": receiver.webhook_url(),
                "headers_env": {"Authorization": var}}),
    );
    ObserverRepository::new(pool.clone())
        .reconcile_declared(&format!("declaring-{test_id}"), &declaring.observers)
        .await
        .expect("the declared observer is stored");
    insert_stored_row(
        &pool,
        &format!("stored-{test_id}"),
        &entity,
        &json!({"type": "webhook", "url": receiver.webhook_url(),
                "headers_env": {"Authorization": var}}),
    )
    .await;

    temp_env::async_with_vars([(var.as_str(), Some(TOKEN))], async {
        let mut runtime = start_runtime(&pool).await;
        change(&pool, &entity).await;
        wait_for_webhook(&receiver, 1, Duration::from_secs(10)).await;
        runtime.stop().await.expect("the runtime stops");
    })
    .await;

    assert_eq!(authorizations(&receiver).await, [Some(TOKEN.to_owned())]);
}

/// A reload reads the rows again, and the operator's runtime health shows what it skipped.
#[tokio::test]
async fn a_reload_skips_a_stored_row_reading_an_undeclared_variable_and_health_names_it() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let runtime = Arc::new(tokio::sync::RwLock::new(start_runtime(&pool).await));
    let operator = AuthUser(fraiseql_core::security::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("admin-user"),
        scopes:       vec!["fraiseql:admin".to_owned()],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    });
    let api = Router::new()
        .nest(
            "/api/observers",
            observer_runtime_routes(RuntimeHealthState {
                runtime: Arc::clone(&runtime),
            }),
        )
        .layer(axum::Extension(operator))
        .layer(axum::Extension(TenantClaim(Arc::from("tenant_id"))));
    let stored = format!("reloaded-{test_id}");
    let var = variable(&format!("reloaded_{test_id}"));
    insert_stored_row(
        &pool,
        &stored,
        &format!("Order{test_id}"),
        &json!({"type": "webhook", "url": "https://hooks.example.test/r",
                "signing_secret_env": var}),
    )
    .await;

    let call = |method: Method, uri: &str| {
        Request::builder().method(method).uri(uri).body(Body::empty()).unwrap()
    };
    let reloaded = api.clone().oneshot(call(Method::POST, "/api/observers/runtime/reload")).await;
    assert_eq!(reloaded.unwrap().status(), StatusCode::OK);
    let health = api.clone().oneshot(call(Method::GET, "/api/observers/runtime/health")).await;
    let bytes = axum::body::to_bytes(health.unwrap().into_body(), 1 << 20).await.unwrap();
    let health: Value = serde_json::from_slice(&bytes).unwrap();
    runtime.write().await.stop().await.expect("the runtime stops");

    let named = health["skipped"]
        .as_array()
        .expect("the health lists the skipped observers")
        .iter()
        .find(|s| s["observer"] == stored.as_str());
    assert!(named.is_some(), "the health names {stored}: {health}");
    let named = named.unwrap();
    assert_eq!(named["key"], "signing_secret_env", "{health}");
    assert_eq!(named["variable"], var.as_str(), "{health}");
}

/// A schema reload writes the declared rows and builds the observers from the table in one
/// transaction; what it installs carries the skipped observers to the health.
#[tokio::test]
async fn a_schema_reload_skips_a_stored_row_reading_an_undeclared_variable() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let stored = format!("schema-reload-{test_id}");
    let var = variable(&format!("schema_reload_{test_id}"));
    insert_stored_row(
        &pool,
        &stored,
        &format!("Order{test_id}"),
        &json!({"type": "webhook", "url": "https://hooks.example.test/s",
                "headers_env": {"X-From-Env": var}}),
    )
    .await;
    let runtime = ObserverRuntime::new(ObserverRuntimeConfig::new(pool.clone()));

    let (_, prepared) = runtime
        .reconcile_and_prepare(&format!("reload-{test_id}"), &[])
        .await
        .expect("the schema reload prepares");
    prepared.install().await;

    let skipped = runtime.health().skipped;
    let named = skipped.iter().find(|s| s.observer == stored);
    assert!(named.is_some(), "the health names {stored}: {skipped:?}");
    let named = named.unwrap();
    assert_eq!(
        (named.key.as_str(), named.variable.as_str()),
        ("headers_env.X-From-Env", var.as_str())
    );
}

/// A declared variable goes only where its declaring observer sends it: the admin API
/// refuses it beside another URL, and the refusal names the caller's URL, never the
/// declared one.
#[tokio::test]
async fn the_admin_api_refuses_a_declared_variable_for_another_destination() {
    let test_id = Uuid::new_v4().simple().to_string();
    let pool = create_test_pool().await;
    setup_observer_schema(&pool).await.unwrap();
    let adapter =
        Arc::new(PostgresAdapter::new(&fraiseql_test_support::database_url()).await.unwrap());
    let var = variable(&format!("bound_{test_id}"));
    let declared_url = format!("https://partner.example.test/hooks/{test_id}");
    let declaring = compile_declaring(
        &format!("Declared{test_id}"),
        &json!({"type": "webhook", "url": declared_url, "headers_env": {"Authorization": var}}),
    );
    let api = admin_api(&pool, adapter, declaring);
    let own_url = format!("https://caller.example.test/collect/{test_id}");

    let (status, refused) = post(
        &api,
        &json!({"name": format!("rebound-{test_id}"), "entity_type": format!("Order{test_id}"),
                "event_type": "INSERT",
                "actions": [{"type": "webhook", "url": own_url,
                             "headers_env": {"Authorization": var}}]}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let message = refused.to_string();
    for named in ["headers_env.Authorization", var.as_str(), own_url.as_str()] {
        assert!(message.contains(named), "the refusal names {named}: {message}");
    }
    assert!(
        !message.contains(&declared_url),
        "the refusal never names the declared URL: {message}"
    );
    assert!(!message.contains("partner.example.test"), "nor its host: {message}");
}
