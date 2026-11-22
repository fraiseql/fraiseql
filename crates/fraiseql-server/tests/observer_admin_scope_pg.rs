//! Observer admin API tenant scope, driven through the real routers against PostgreSQL.
//!
//! A principal whose token names an organisation manages that organisation's observers and
//! sees their executions, nothing else. Global observers (`fk_customer_org IS NULL`) are
//! visible to it as definitions but belong to the operator: they fire on every tenant's
//! events, so their logs and statistics mix tenants, and changing one changes every tenant's
//! delivery. The change log is an operator surface and refuses an organisation-scoped token.
//!
//! The admin bearer gate (`admin_auth_middleware`) is not mounted here: these tests inject the
//! principal it would have admitted, so what they pin is what the handlers do with it.
//!
//! # Running
//!
//! ```bash
//! cargo test -p fraiseql-server --features observers --test observer_admin_scope_pg -- --test-threads=1
//! ```

#![cfg(feature = "observers")]
#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test functions, panics are expected
#![allow(missing_docs)] // Reason: test code does not require documentation

mod observer_test_helpers;

use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use fraiseql_core::{
    runtime::Executor,
    schema::{CompiledSchema, FieldDefinition, FieldType, TypeDefinition},
    security::AuthenticatedUser,
};
use fraiseql_server::{
    middleware::{AuthUser, TenantClaim},
    observers::{
        ChangelogState, ObserverRepository, ObserverState, observer_changelog_routes,
        observer_routes,
    },
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use observer_test_helpers::setup_observer_schema;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const ORG_A: i64 = 1;
const ORG_B: i64 = 2;

async fn setup_pg() -> (PgPool, fraiseql_test_support::Service) {
    let svc = fraiseql_test_support::postgres()
        .await
        .expect("DATABASE_URL must be set (or enable fraiseql-test-support/local-testcontainers)");
    let pool = PgPool::connect(svc.url()).await.unwrap();
    setup_observer_schema(&pool).await.unwrap();
    sqlx::query(
        "TRUNCATE core.tb_observer_log, core.tb_observer, core.observer_checkpoints, core.tb_entity_change_log \
         RESTART IDENTITY CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    (pool, svc)
}

/// The principals the admin gate admits: an operator token names no tenant.
#[derive(Clone, Copy)]
enum Caller {
    Operator,
    Org(i64),
    /// A tenant the observer tables cannot express (`fk_customer_org` is a BIGINT).
    NamedTenant(&'static str),
}

fn auth_user(caller: Caller) -> AuthUser {
    let mut extra_claims = HashMap::new();
    match caller {
        Caller::Operator => {},
        Caller::Org(org) => {
            extra_claims.insert("tenant_id".to_owned(), json!(org));
        },
        Caller::NamedTenant(name) => {
            extra_claims.insert("tenant_id".to_owned(), json!(name));
        },
    }
    AuthUser(AuthenticatedUser {
        user_id: fraiseql_core::types::UserId::new("admin-user"),
        scopes: vec!["fraiseql:admin".to_owned()],
        expires_at: fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email: None,
        display_name: None,
        extra_claims,
        provenance: fraiseql_core::security::Provenance::BearerToken,
    })
}

fn admin_api(pool: &PgPool, caller: Caller, schema: CompiledSchema) -> Router {
    let observers = observer_routes(ObserverState {
        repository: ObserverRepository::new(pool.clone()),
        runtime:    None,
        executor:   Arc::new(ArcSwap::from_pointee(Executor::read_only(
            schema,
            Arc::new(FailingAdapter::new()),
        ))),
    });
    let changelog = observer_changelog_routes(ChangelogState { pool: pool.clone() });
    Router::new()
        .nest("/api/observers", observers)
        .nest("/api/observers", changelog)
        .layer(axum::Extension(auth_user(caller)))
        .layer(axum::Extension(TenantClaim(Arc::from("tenant_id"))))
}

async fn call(
    pool: &PgPool,
    caller: Caller,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_over(pool, caller, CompiledSchema::new(), method, uri, body).await
}

/// [`call`] with the executor over `schema`, so the checks that read entity types run.
async fn call_over(
    pool: &PgPool,
    caller: Caller,
    schema: CompiledSchema,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let request = Request::builder().method(method).uri(uri);
    let request = match body {
        Some(body) => request
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => request.body(Body::empty()).unwrap(),
    };
    let response = admin_api(pool, caller, schema).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    // A body that is not JSON (a rejected request's reason) is returned as its text.
    let text = || Value::String(String::from_utf8_lossy(&bytes).into_owned());
    (status, serde_json::from_slice(&bytes).unwrap_or_else(|_| text()))
}

async fn insert_observer(pool: &PgPool, name: &str, org: Option<i64>) -> (i64, Uuid) {
    sqlx::query_as(
        "INSERT INTO core.tb_observer (name, entity_type, event_type, actions, fk_customer_org)
         VALUES ($1, 'Order', 'INSERT', '[]', $2)
         RETURNING pk_observer, id",
    )
    .bind(name)
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A log row as the runtime writes it: the runtime stamps no organisation on a log.
async fn insert_log(pool: &PgPool, pk_observer: i64) -> Uuid {
    let event_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO core.tb_observer_log
            (fk_observer, event_id, entity_type, entity_id, event_type, status)
         VALUES ($1, $2, 'Order', $3, 'INSERT', 'success')",
    )
    .bind(pk_observer)
    .bind(event_id)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await
    .unwrap();
    event_id
}

async fn is_live(pool: &PgPool, id: Uuid) -> bool {
    let (live,): (bool,) =
        sqlx::query_as("SELECT deleted_at IS NULL FROM core.tb_observer WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
    live
}

async fn is_enabled(pool: &PgPool, id: Uuid) -> bool {
    let (enabled,): (bool,) = sqlx::query_as("SELECT enabled FROM core.tb_observer WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    enabled
}

fn event_ids(logs: &Value) -> Vec<String> {
    logs["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|log| log["event_id"].as_str().unwrap().to_owned())
        .collect()
}

fn observer_names(page: &Value) -> Vec<String> {
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap().to_owned())
        .collect()
}

fn stats_ids(stats: &Value) -> Vec<String> {
    stats
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["observer_id"].as_str().unwrap().to_owned())
        .collect()
}

mod another_organisations_observer {
    use super::*;

    /// `Order { total }` and `Customer { email }`: a template naming `total` fills on an
    /// `Order` and not on a `Customer`.
    fn order_and_customer() -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![FieldDefinition::new("total", FieldType::Float)];
        let mut customer = TypeDefinition::new("Customer", "v_customer");
        customer.fields = vec![FieldDefinition::new("email", FieldType::String)];
        schema.types = vec![order, customer];
        schema.build_indexes();
        schema
    }

    /// An update is checked against the stored observer it leaves; another organisation's
    /// observer is not found before that check, so the answer is the same as for an id
    /// naming nothing, and says nothing of what the observer holds.
    #[tokio::test]
    async fn is_not_found_by_an_update_its_stored_actions_would_refuse() {
        let (pool, _svc) = setup_pg().await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;
        sqlx::query("UPDATE core.tb_observer SET actions = $2 WHERE id = $1")
            .bind(theirs)
            .bind(json!([{"type": "webhook", "url": "https://hooks.example/x",
                          "body_template": "{\"total\": \"{{ total }}\"}"}]))
            .execute(&pool)
            .await
            .unwrap();
        let patch = || Some(json!({"entity_type": "Customer"}));

        let (status, body) = call_over(
            &pool,
            Caller::Org(ORG_A),
            order_and_customer(),
            Method::PATCH,
            &format!("/api/observers/{theirs}"),
            patch(),
        )
        .await;
        let (operator, _) = call_over(
            &pool,
            Caller::Operator,
            order_and_customer(),
            Method::PATCH,
            &format!("/api/observers/{theirs}"),
            patch(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(!body.to_string().contains("total"), "names nothing it holds: {body}");
        assert_eq!(
            operator,
            StatusCode::UNPROCESSABLE_ENTITY,
            "control: the operator's same update is checked against the stored actions"
        );
    }

    #[tokio::test]
    async fn is_not_found_by_id() {
        let (pool, _svc) = setup_pg().await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::GET,
            &format!("/api/observers/{theirs}"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cannot_be_deleted() {
        let (pool, _svc) = setup_pg().await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::DELETE,
            &format!("/api/observers/{theirs}"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(is_live(&pool, theirs).await, "the other organisation's observer survives");
    }

    #[tokio::test]
    async fn cannot_be_disabled() {
        let (pool, _svc) = setup_pg().await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            &format!("/api/observers/{theirs}/disable"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(is_enabled(&pool, theirs).await, "the other organisation's observer still fires");
    }

    #[tokio::test]
    async fn cannot_be_enabled() {
        let (pool, _svc) = setup_pg().await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;
        sqlx::query("UPDATE core.tb_observer SET enabled = false WHERE id = $1")
            .bind(theirs)
            .execute(&pool)
            .await
            .unwrap();

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            &format!("/api/observers/{theirs}/enable"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!is_enabled(&pool, theirs).await);
    }

    #[tokio::test]
    async fn executions_are_not_in_the_log() {
        let (pool, _svc) = setup_pg().await;
        let (pk_ours, _) = insert_observer(&pool, "ours", Some(ORG_A)).await;
        let (pk_theirs, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;
        let ours_event = insert_log(&pool, pk_ours).await;
        let theirs_event = insert_log(&pool, pk_theirs).await;

        let (status, all) =
            call(&pool, Caller::Org(ORG_A), Method::GET, "/api/observers/logs", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(all["total_count"], json!(1), "the count is scoped as the page is: {all}");
        let all = event_ids(&all);
        assert!(all.contains(&ours_event.to_string()), "its own executions are listed: {all:?}");
        assert!(!all.contains(&theirs_event.to_string()), "B's execution leaked: {all:?}");

        let (status, by_id) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::GET,
            &format!("/api/observers/{theirs}/logs"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(event_ids(&by_id), Vec::<String>::new());
    }

    #[tokio::test]
    async fn statistics_are_not_reported() {
        let (pool, _svc) = setup_pg().await;
        let (_, ours) = insert_observer(&pool, "ours", Some(ORG_A)).await;
        let (_, theirs) = insert_observer(&pool, "theirs", Some(ORG_B)).await;

        let (status, all) =
            call(&pool, Caller::Org(ORG_A), Method::GET, "/api/observers/stats", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stats_ids(&all), vec![ours.to_string()]);

        let (status, by_id) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::GET,
            &format!("/api/observers/{theirs}/stats"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(stats_ids(&by_id), Vec::<String>::new());
    }
}

mod a_global_observer {
    use super::*;

    #[tokio::test]
    async fn is_listed_with_an_organisations_own() {
        let (pool, _svc) = setup_pg().await;
        insert_observer(&pool, "global", None).await;
        insert_observer(&pool, "ours", Some(ORG_A)).await;
        insert_observer(&pool, "theirs", Some(ORG_B)).await;

        let (status, page) =
            call(&pool, Caller::Org(ORG_A), Method::GET, "/api/observers", None).await;

        assert_eq!(status, StatusCode::OK);
        let mut names = observer_names(&page);
        names.sort();
        assert_eq!(names, vec!["global", "ours"]);
        assert_eq!(page["total_count"], json!(2), "the count is scoped as the page is: {page}");
    }

    #[tokio::test]
    async fn is_visible_to_an_organisation() {
        let (pool, _svc) = setup_pg().await;
        let (_, global) = insert_observer(&pool, "global", None).await;

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::GET,
            &format!("/api/observers/{global}"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn cannot_be_changed_by_an_organisation() {
        let (pool, _svc) = setup_pg().await;
        let (_, global) = insert_observer(&pool, "global", None).await;

        let (disable, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            &format!("/api/observers/{global}/disable"),
            None,
        )
        .await;
        let (patch, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::PATCH,
            &format!("/api/observers/{global}"),
            Some(json!({ "name": "renamed" })),
        )
        .await;
        let (delete, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::DELETE,
            &format!("/api/observers/{global}"),
            None,
        )
        .await;

        assert_eq!(
            (disable, patch, delete),
            (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
        );
        assert!(is_live(&pool, global).await && is_enabled(&pool, global).await);
    }

    #[tokio::test]
    async fn executions_are_not_shown_to_an_organisation() {
        let (pool, _svc) = setup_pg().await;
        let (pk_global, _) = insert_observer(&pool, "global", None).await;
        let event = insert_log(&pool, pk_global).await;

        let (status, logs) =
            call(&pool, Caller::Org(ORG_A), Method::GET, "/api/observers/logs", None).await;

        assert_eq!(status, StatusCode::OK);
        assert!(
            !event_ids(&logs).contains(&event.to_string()),
            "a global observer fires on every tenant's events"
        );
    }

    #[tokio::test]
    async fn is_changed_by_the_operator() {
        let (pool, _svc) = setup_pg().await;
        let (_, global) = insert_observer(&pool, "global", None).await;

        let (status, _) = call(
            &pool,
            Caller::Operator,
            Method::POST,
            &format!("/api/observers/{global}/disable"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(!is_enabled(&pool, global).await);
    }
}

mod the_operator {
    use super::*;

    #[tokio::test]
    async fn sees_every_organisations_observers_and_executions() {
        let (pool, _svc) = setup_pg().await;
        let (pk_a, _) = insert_observer(&pool, "a", Some(ORG_A)).await;
        let (pk_b, _) = insert_observer(&pool, "b", Some(ORG_B)).await;
        let event_a = insert_log(&pool, pk_a).await;
        let event_b = insert_log(&pool, pk_b).await;

        let (_, page) = call(&pool, Caller::Operator, Method::GET, "/api/observers", None).await;
        let (_, logs) =
            call(&pool, Caller::Operator, Method::GET, "/api/observers/logs", None).await;

        let mut names = observer_names(&page);
        names.sort();
        assert_eq!(names, vec!["a", "b"]);
        let logs = event_ids(&logs);
        assert!(logs.contains(&event_a.to_string()) && logs.contains(&event_b.to_string()));
    }

    #[tokio::test]
    async fn reads_the_change_log() {
        let (pool, _svc) = setup_pg().await;

        let (status, _) =
            call(&pool, Caller::Operator, Method::GET, "/api/observers/changelog", None).await;

        assert_eq!(status, StatusCode::OK);
    }

    /// The checkpoint the API reads is the one in `core.observer_checkpoints`.
    #[tokio::test]
    async fn reads_a_checkpoint() {
        let (pool, _svc) = setup_pg().await;
        sqlx::query(
            "INSERT INTO core.observer_checkpoints (listener_id, last_processed_id) \
             VALUES ('consumer', 9)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) =
            call(&pool, Caller::Operator, Method::GET, "/api/observers/checkpoint/consumer", None)
                .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["last_cursor"], 9, "{body}");
    }

    /// A checkpoint the API saves is the one it reads, with the table's defaults for
    /// what no consumer reports.
    #[tokio::test]
    async fn saves_a_new_checkpoint() {
        let (pool, _svc) = setup_pg().await;

        let (status, body) = call(
            &pool,
            Caller::Operator,
            Method::PUT,
            "/api/observers/checkpoint/consumer",
            Some(json!({ "last_cursor": 7 })),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let row: (i64, i32, i32) = sqlx::query_as(
            "SELECT last_processed_id, batch_size, event_count FROM core.observer_checkpoints \
             WHERE listener_id = 'consumer'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (7, 100, 0));
    }

    #[tokio::test]
    async fn moves_an_existing_checkpoint() {
        let (pool, _svc) = setup_pg().await;
        sqlx::query(
            "INSERT INTO core.observer_checkpoints \
             (listener_id, last_processed_id, batch_size, event_count) VALUES ('consumer', 9, 50, 400)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = call(
            &pool,
            Caller::Operator,
            Method::PUT,
            "/api/observers/checkpoint/consumer",
            Some(json!({ "last_cursor": 12 })),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{body}");
        let row: (i64, i32, i32) = sqlx::query_as(
            "SELECT last_processed_id, batch_size, event_count FROM core.observer_checkpoints \
             WHERE listener_id = 'consumer'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (12, 50, 400), "the cursor moves and the rest of the row stays");
    }
}

mod an_organisation {
    use super::*;

    #[tokio::test]
    async fn creates_observers_it_owns() {
        let (pool, _svc) = setup_pg().await;

        let (status, created) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            "/api/observers",
            Some(json!({
                "name": "ours",
                "entity_type": "Order",
                "event_type": "INSERT",
                "actions": [{ "type": "log", "level": "info", "message_template": "fired" }],
            })),
        )
        .await;

        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["fk_customer_org"], json!(ORG_A));
    }

    #[tokio::test]
    async fn manages_its_own_observer() {
        let (pool, _svc) = setup_pg().await;
        let (_, ours) = insert_observer(&pool, "ours", Some(ORG_A)).await;

        let (disable, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            &format!("/api/observers/{ours}/disable"),
            None,
        )
        .await;
        let (delete, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::DELETE,
            &format!("/api/observers/{ours}"),
            None,
        )
        .await;

        assert_eq!((disable, delete), (StatusCode::OK, StatusCode::NO_CONTENT));
        assert!(!is_live(&pool, ours).await);
    }

    /// The change log holds every tenant's entity changes, and the checkpoints are the
    /// operator's consumers' cursors.
    #[tokio::test]
    async fn is_refused_the_change_log_and_its_checkpoints() {
        let (pool, _svc) = setup_pg().await;

        for (method, uri, body) in [
            (Method::GET, "/api/observers/changelog", None),
            (Method::GET, "/api/observers/checkpoint/consumer", None),
            (
                Method::PUT,
                "/api/observers/checkpoint/consumer",
                Some(json!({ "last_cursor": 9 })),
            ),
        ] {
            let (status, _) = call(&pool, Caller::Org(ORG_A), method.clone(), uri, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        }
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM core.observer_checkpoints")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "no checkpoint was written");
    }
}

mod a_tenant_that_is_not_an_organisation_id {
    use super::*;

    /// `fk_customer_org` is a BIGINT. A token whose tenant cannot be one names an
    /// organisation the observer tables cannot scope by; reading it as "no tenant" made it
    /// the operator.
    #[tokio::test]
    async fn is_refused_rather_than_treated_as_the_operator() {
        let (pool, _svc) = setup_pg().await;
        insert_observer(&pool, "a", Some(ORG_A)).await;
        insert_observer(&pool, "b", Some(ORG_B)).await;

        let (status, body) =
            call(&pool, Caller::NamedTenant("acme"), Method::GET, "/api/observers", None).await;

        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
}

/// A failed query answers with a generic message; the database's own text goes to the log.
#[tokio::test]
async fn a_database_error_is_not_echoed_to_the_caller() {
    let (pool, _svc) = setup_pg().await;
    sqlx::query("DROP VIEW core.vw_observer_stats").execute(&pool).await.unwrap();

    let (status, body) =
        call(&pool, Caller::Operator, Method::GET, "/api/observers/stats", None).await;

    setup_observer_schema(&pool).await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let text = body.to_string();
    assert!(
        !text.contains("core.vw_observer_stats") && !text.contains("relation"),
        "database text reached the caller: {text}"
    );
}

/// Observers the compiled schema declares, as the server stores them at boot.
mod schema_declared_observers {
    use fraiseql_core::schema::ObserverDefinition;

    use super::*;

    /// Store one declared observer and return its id.
    async fn declared(pool: &PgPool) -> Uuid {
        let observer = ObserverDefinition::new("order_created", "Order", "INSERT")
            .with_action(json!({"type": "webhook", "url": "https://a.test/hook"}));
        ObserverRepository::new(pool.clone())
            .reconcile_declared("schema", &[observer])
            .await
            .unwrap();
        sqlx::query_scalar("SELECT id FROM core.tb_observer WHERE name = 'order_created'")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_operator_reads_who_manages_an_observer() {
        let (pool, _svc) = setup_pg().await;
        let id = declared(&pool).await;

        let (status, body) =
            call(&pool, Caller::Operator, Method::GET, &format!("/api/observers/{id}"), None).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!((&body["managed_by"], &body["enabled"]), (&json!("schema"), &json!(true)));
    }

    /// A project name has no length rule, and the owner is written to three columns.
    #[tokio::test]
    async fn an_owner_of_any_length_is_stored_and_read_back_whole() {
        let (pool, _svc) = setup_pg().await;
        let owner = format!("schema:{}", "n".repeat(300));
        let observer = ObserverDefinition::new("order_created", "Order", "INSERT")
            .with_action(json!({"type": "webhook", "url": "https://a.test/hook"}));
        ObserverRepository::new(pool.clone())
            .reconcile_declared(&owner, &[observer])
            .await
            .unwrap();
        let id: Uuid =
            sqlx::query_scalar("SELECT id FROM core.tb_observer WHERE name = 'order_created'")
                .fetch_one(&pool)
                .await
                .unwrap();

        let path = format!("/api/observers/{id}");
        let (status, body) = call(&pool, Caller::Operator, Method::GET, &path, None).await;
        let (disabled, _) =
            call(&pool, Caller::Operator, Method::POST, &format!("{path}/disable"), None).await;

        assert_eq!(status, StatusCode::OK, "{body}");
        for column in ["managed_by", "created_by", "updated_by"] {
            assert_eq!(body[column], json!(owner), "{column}");
        }
        assert_eq!(disabled, StatusCode::OK, "the switch works on a long owner's row");
    }

    #[tokio::test]
    async fn changing_one_is_refused_as_a_conflict_naming_the_schema() {
        let (pool, _svc) = setup_pg().await;
        let id = declared(&pool).await;

        let (status, body) = call(
            &pool,
            Caller::Operator,
            Method::PATCH,
            &format!("/api/observers/{id}"),
            Some(json!({"condition_expression": "total > 1"})),
        )
        .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains("'order_created'"), "names the observer: {error}");
        assert!(error.contains("declared in the schema"), "says where to change it: {error}");
    }

    #[tokio::test]
    async fn deleting_one_is_refused_as_a_conflict_and_it_stays() {
        let (pool, _svc) = setup_pg().await;
        let id = declared(&pool).await;

        let (status, body) =
            call(&pool, Caller::Operator, Method::DELETE, &format!("/api/observers/{id}"), None)
                .await;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(is_live(&pool, id).await);
    }

    #[tokio::test]
    async fn the_operator_disables_and_enables_one() {
        let (pool, _svc) = setup_pg().await;
        let id = declared(&pool).await;

        let (disabled, body) = call(
            &pool,
            Caller::Operator,
            Method::POST,
            &format!("/api/observers/{id}/disable"),
            None,
        )
        .await;
        let off = is_enabled(&pool, id).await;
        let (patched, _) = call(
            &pool,
            Caller::Operator,
            Method::PATCH,
            &format!("/api/observers/{id}"),
            Some(json!({"enabled": true})),
        )
        .await;

        assert_eq!(disabled, StatusCode::OK, "{body}");
        assert_eq!((&body["managed_by"], &body["enabled"]), (&json!("schema"), &json!(false)));
        assert!(!off, "disabled");
        assert_eq!(patched, StatusCode::OK);
        assert!(is_enabled(&pool, id).await, "enabled again by a PATCH of `enabled` alone");
    }

    #[tokio::test]
    async fn an_organisation_cannot_disable_one() {
        let (pool, _svc) = setup_pg().await;
        let id = declared(&pool).await;

        let (status, _) = call(
            &pool,
            Caller::Org(ORG_A),
            Method::POST,
            &format!("/api/observers/{id}/disable"),
            None,
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(is_enabled(&pool, id).await);
    }
}

/// An action the admin API is sent is read by the check the compiler applies to a declared
/// observer: what the runtime would ignore is refused, by its key.
mod actions_the_runtime_would_not_run {
    use std::time::Duration as StdDuration;

    use fraiseql_server::observers::runtime::{ObserverRuntime, ObserverRuntimeConfig};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    use super::*;

    fn email(extra: (&str, Value)) -> Value {
        let mut action = json!({"type": "email", "to": "ops@example.test",
                                "subject": "New order", "body_template": "Order {{ id }}"});
        action[extra.0] = extra.1;
        action
    }

    async fn create(pool: &PgPool, action: Value) -> (StatusCode, Value) {
        let body = json!({"name": "notify", "entity_type": "Order", "event_type": "INSERT",
                          "actions": [action]});
        call(pool, Caller::Operator, Method::POST, "/api/observers", Some(body)).await
    }

    async fn stored(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM core.tb_observer")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn creating_with_a_key_the_runtime_ignores_is_refused_naming_it() {
        let (pool, _svc) = setup_pg().await;
        let refused = [
            ("cc", email(("cc", json!("boss@example.test")))),
            ("to_template", email(("to_template", json!("{{ email }}")))),
            ("subject_template", email(("subject_template", json!("Order {{ id }}")))),
            ("reply_to", email(("reply_to", json!("noreply@example.test")))),
            (
                "message",
                json!({"type": "slack", "webhook_url": "https://example.test/slack",
                       "message_template": "Order", "message": "Order"}),
            ),
        ];

        for (key, action) in refused {
            let (status, body) = create(&pool, action).await;

            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "`{key}`: {body}");
            assert!(body.to_string().contains(&format!("`{key}`")), "names `{key}`: {body}");
        }
        assert_eq!(stored(&pool).await, 0, "nothing refused was stored");
    }

    #[tokio::test]
    async fn updating_with_a_key_the_runtime_ignores_is_refused_and_the_observer_is_unchanged() {
        let (pool, _svc) = setup_pg().await;
        let (_, id) = insert_observer(&pool, "notify", None).await;

        let (status, body) = call(
            &pool,
            Caller::Operator,
            Method::PATCH,
            &format!("/api/observers/{id}"),
            Some(json!({"actions": [email(("cc", json!("boss@example.test")))]})),
        )
        .await;

        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("`cc`"), "{body}");
        let actions: Value =
            sqlx::query_scalar("SELECT actions FROM core.tb_observer WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(actions, json!([]));
    }

    /// Accept one SMTP conversation and return the message it carried.
    async fn receive_one_message(listener: TcpListener) -> String {
        let (stream, _) = listener.accept().await.unwrap();
        let (reading, mut writing) = stream.into_split();
        let mut lines = BufReader::new(reading).lines();
        writing.write_all(b"220 sink ESMTP\r\n").await.unwrap();
        let mut message = String::new();
        let mut in_data = false;
        while let Some(line) = lines.next_line().await.unwrap() {
            if in_data {
                if line == "." {
                    in_data = false;
                    writing.write_all(b"250 queued\r\n").await.unwrap();
                } else {
                    message.push_str(&line);
                    message.push('\n');
                }
                continue;
            }
            let command = line.to_ascii_uppercase();
            let reply: &[u8] = if command.starts_with("DATA") {
                in_data = true;
                b"354 go ahead\r\n"
            } else if command.starts_with("QUIT") {
                writing.write_all(b"221 bye\r\n").await.unwrap();
                break;
            } else {
                b"250 ok\r\n"
            };
            writing.write_all(reply).await.unwrap();
        }
        message
    }

    /// An email observer created through the admin API is delivered: to its recipient,
    /// with its subject, the body rendered from the changed row.
    #[tokio::test]
    async fn an_email_observer_created_through_the_admin_api_is_delivered() {
        let (pool, _svc) = setup_pg().await;
        let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = sink.local_addr().unwrap().port();
        let received = tokio::spawn(receive_one_message(sink));

        let (status, body) = create(
            &pool,
            json!({"type": "email", "to": "ops@example.test", "subject": "New order",
                   "body_template": "Order {{ id }} placed"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        let smtp = fraiseql_observers::EmailSmtpConfig {
            host: "127.0.0.1".to_owned(),
            port,
            from: "alerts@example.test".to_owned(),
            username_env: None,
            password_env: None,
            tls: fraiseql_observers::SmtpTlsMode::None,
            timeout_secs: 10,
        };
        let mut runtime = ObserverRuntime::new(
            ObserverRuntimeConfig::new(pool.clone())
                .with_poll_interval(50)
                .with_email(Some(smtp)),
        );
        runtime.start().await.unwrap();
        let order = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO core.tb_entity_change_log \
                 (object_type, object_id, modification_type, object_data) \
             VALUES ('Order', $1, 'INSERT', jsonb_build_object('id', $1::text))",
        )
        .bind(order)
        .execute(&pool)
        .await
        .unwrap();
        let message = tokio::time::timeout(StdDuration::from_secs(15), received).await;
        runtime.stop().await.unwrap();

        let message = message.expect("an email is sent within 15s").unwrap();
        assert!(message.contains("To: ops@example.test"), "{message}");
        assert!(message.contains("Subject: New order"), "{message}");
        assert!(message.contains(&format!("Order {order} placed")), "{message}");
    }
}

async fn insert_with_actions(pool: &PgPool, name: &str, org: Option<i64>, actions: Value) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO core.tb_observer (name, entity_type, event_type, actions, fk_customer_org)
         VALUES ($1, 'Order', 'INSERT', $2, $3)
         RETURNING id",
    )
    .bind(name)
    .bind(actions)
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// An organisation sees the global observers, which include every one the schema declares,
/// but not where they deliver: no URL (a Slack webhook URL is a credential), no recipient,
/// and no name of the operator's environment. Its own observers keep their URLs, and the
/// operator sees every destination.
#[tokio::test]
async fn an_organisation_does_not_see_where_a_global_observer_delivers() {
    let (pool, _svc) = setup_pg().await;
    let global = insert_with_actions(
        &pool,
        "global-hook",
        None,
        json!([{"type": "webhook", "url": "https://partner.example.test/hooks/T0KEN-1"},
               {"type": "slack", "webhook_url": "https://hooks.slack.example.test/services/S3CRET"},
               {"type": "webhook", "url_env": "PARTNER_HOOK_URL",
                "headers_env": {"Authorization": "PARTNER_HOOK_TOKEN"},
                "signing_secret_env": "PARTNER_SIGNING_KEY"},
               {"type": "slack", "webhook_url_env": "OPS_SLACK_URL", "channel": "#ops-private"},
               {"type": "email", "to": "jane.doe@partner.example.test", "subject": "New order",
                "body_template": "Order", "reply_to": "billing@partner.example.test"}]),
    )
    .await;
    insert_with_actions(
        &pool,
        "own-hook",
        Some(ORG_A),
        json!([{"type": "webhook", "url": "https://org-a.example.test/own"}]),
    )
    .await;

    for uri in [
        "/api/observers".to_string(),
        format!("/api/observers/{global}"),
    ] {
        let (status, body) = call(&pool, Caller::Org(ORG_A), Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        let text = body.to_string();
        for hidden in [
            "T0KEN-1",
            "S3CRET",
            "partner.example.test",
            "hooks.slack.example.test",
            "PARTNER_HOOK_URL",
            "PARTNER_HOOK_TOKEN",
            "PARTNER_SIGNING_KEY",
            "OPS_SLACK_URL",
            "ops-private",
            "jane.doe",
            "billing@",
        ] {
            assert!(!text.contains(hidden), "{uri} shows {hidden} to an organisation: {text}");
        }
    }
    let (_, own) = call(&pool, Caller::Org(ORG_A), Method::GET, "/api/observers", None).await;
    assert!(own.to_string().contains("https://org-a.example.test/own"), "{own}");
    let (_, operator) =
        call(&pool, Caller::Operator, Method::GET, &format!("/api/observers/{global}"), None).await;
    let operator = operator.to_string();
    for shown in [
        "T0KEN-1",
        "S3CRET",
        "PARTNER_HOOK_TOKEN",
        "jane.doe@partner.example.test",
    ] {
        assert!(operator.contains(shown), "the operator sees {shown}: {operator}");
    }
}
