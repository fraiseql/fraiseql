//! What a submission to `/operations/v1/{operation}` is refused for, before anything is
//! stored.
//!
//! The store's pool is lazy and points at a port nothing listens on, so a submission that
//! passes every check fails when it is stored, with a 500. A refusal is answered before
//! that, with its own status.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, a failed setup must fail loudly

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{AsyncOperationsState, router};
use crate::{
    async_operations::{AsyncOperationStore, AsyncOperationsRuntime},
    routes::graphql::AppState,
    server_config::AsyncOperationsConfig,
    trusted_documents::{TrustedDocumentMode, TrustedDocumentStore},
};

/// The operation the allowlist names.
const OPERATION: &str = "users";

fn state(app: AppState) -> AsyncOperationsState {
    AsyncOperationsState {
        runtime: AsyncOperationsRuntime {
            store:  Arc::new(AsyncOperationStore::new(
                sqlx::postgres::PgPoolOptions::new()
                    .acquire_timeout(std::time::Duration::from_secs(1))
                    .connect_lazy("postgres://unused@127.0.0.1:1/unused")
                    .unwrap(),
            )),
            config: Arc::new(AsyncOperationsConfig {
                operations: vec![OPERATION.to_string()],
                ..AsyncOperationsConfig::default()
            }),
        },
        app,
    }
}

fn app() -> AppState {
    AppState::new(Arc::new(Executor::new(CompiledSchema::new(), Arc::new(FailingAdapter::new()))))
}

/// An authenticated principal, as the auth layer leaves one on the request.
fn principal() -> crate::middleware::AuthUser {
    crate::middleware::AuthUser(fraiseql_core::security::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("submitter"),
        scopes:       Vec::new(),
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    })
}

/// Submit `query` to the allowlisted operation; the status and the JSON body.
async fn submit(app: AppState, query: &str) -> (StatusCode, Value) {
    let mut request = Request::post(format!("/operations/v1/{OPERATION}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "query": query }).to_string()))
        .unwrap();
    request.extensions_mut().insert(principal());
    let response = router(state(app)).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

fn with_store(mode: TrustedDocumentMode) -> AppState {
    let documents = HashMap::from([("sha256:users".to_string(), "{ users { id } }".to_string())]);
    app().with_trusted_docs(Arc::new(TrustedDocumentStore::from_documents(documents, mode)))
}

/// Strict trusted documents refuse the text of a submission as `/graphql` refuses it, before
/// it is stored. Boot refuses this configuration; the store is set here directly, so this
/// is the refusal the handler owes on its own.
#[tokio::test]
async fn submitted_text_is_admitted_by_the_trusted_document_store() {
    let (status, body) = submit(with_store(TrustedDocumentMode::Strict), "{ users { id } }").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        json!(crate::error::GraphQLError::forbidden_query().message),
        "{body}"
    );
}

/// A permissive store, or none, admits the text, and the submission reaches the store.
#[tokio::test]
async fn admitted_text_reaches_the_store() {
    for app in [with_store(TrustedDocumentMode::Permissive), app()] {
        let (status, body) = submit(app, "{ users { id } }").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "stored, and the pool fails: {body}");
    }
}

/// A document runs exactly one root field, the operation its route names. Introspection
/// fields count as root fields: beside the operation they are a second root, and alone
/// they are not the operation. A root fragment counts for the fields it selects.
#[tokio::test]
async fn a_document_selects_exactly_the_operation_its_route_names() {
    let mut accepted = Vec::new();
    for query in [
        "{ users { id } posts { id } }",
        "{ users { id } __typename }",
        "{ users { id } __schema { types { name } } }",
        "{ __schema { types { name } } }",
        "{ __typename }",
        "{ users: posts { id } }",
        "query { ...Both } fragment Both on Query { users { id } posts { id } }",
        "{ users { id } } mutation Other { posts { id } }",
    ] {
        let (status, body) = submit(app(), query).await;
        if status != StatusCode::BAD_REQUEST {
            accepted.push(format!("{query}: {status} {body}"));
        }
    }
    assert!(accepted.is_empty(), "not refused: {accepted:#?}");
}

/// The operation alone, written directly or through a root fragment, is accepted and
/// reaches the store.
#[tokio::test]
async fn the_operation_alone_is_accepted() {
    for query in [
        "{ users { id } }",
        "query Named { users { id } }",
        "query { ...Only } fragment Only on Query { users { id } }",
    ] {
        let (status, body) = submit(app(), query).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{query}: stored, the pool fails: {body}"
        );
    }
}
