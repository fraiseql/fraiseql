//! The HTTP complexity gate scores a document against the schema of the executor the
//! request runs on: the one a hot reload swapped in, and a tenant's own.
//!
//! `{ users { id name } }` scores 3 where `users` reads one object and 201 where it reads
//! a list (its default page of 100, times two leaves, plus one). Every state here holds
//! the gate to 50, so the gate admits the document under the first schema and refuses it
//! under the second.
//!
//! The tenant is resolved before the document is scored, so a request refused both for its
//! tenant and for its document gets the tenant refusal, on the buffered pipeline and on an
//! `@stream` delivery alike.
//!
//! **Execution engine:** in-memory (no database required)
//! **Parallelism:** safe

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use fraiseql_core::{db::types::JsonbValue, runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;
use tower::ServiceExt as _;

use crate::{
    routes::{
        before_mutation::hook_reads_tests::{TENANT, principal},
        graphql::{AppState, graphql_handler},
    },
    service_account::ServicePrincipal,
    tenancy::TenantExecutorRegistry,
    validation::RequestValidator,
};

const DOCUMENT: &str = "{ users { id name } }";

/// A paged root list delivered in batches over SSE, on [`stream_executor`]: 9 where
/// `posts` reads one object, 405 where it reads a list of the default page.
const STREAMED: &str = "{ users(limit: 2) @stream(initialCount: 1) { id posts { id name } } }";

/// The complexity the gate holds every state here to.
const CAP: usize = 50;

/// `users`, reading a list when `list`, else one `User`.
fn executor(list: bool) -> Arc<Executor> {
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "User",
            "sql_source": "v_user",
            "fields": [
                { "name": "id", "field_type": "Int" },
                { "name": "name", "field_type": "String" }
            ]
        }],
        "queries": [{
            "name": "users",
            "return_type": "User",
            "sql_source": "v_user",
            "returns_list": list
        }]
    }))
    .unwrap();
    schema.build_indexes();
    let adapter = FailingAdapter::new()
        .with_response("v_user", vec![JsonbValue::new(json!({ "id": 1, "name": "a" }))]);
    Arc::new(Executor::new(schema, Arc::new(adapter)))
}

/// `users`, a pageable list in both shapes (a root `@stream` needs one), whose `posts`
/// reads a list when `list`, else one `Post`.
fn stream_executor(list: bool) -> Arc<Executor> {
    let post = json!({ "Object": "Post" });
    let posts = if list {
        json!({ "List": { "item": post } })
    } else {
        post
    };
    let mut schema: CompiledSchema = serde_json::from_value(json!({
        "types": [
            {
                "name": "User",
                "sql_source": "v_user",
                "fields": [
                    { "name": "id", "field_type": "Int" },
                    { "name": "posts", "field_type": posts }
                ]
            },
            {
                "name": "Post",
                "sql_source": "v_post",
                "fields": [
                    { "name": "id", "field_type": "Int" },
                    { "name": "name", "field_type": "String" }
                ]
            }
        ],
        "queries": [{
            "name": "users",
            "return_type": "User",
            "sql_source": "v_user",
            "returns_list": true,
            "auto_params": { "has_limit": true, "has_offset": true }
        }]
    }))
    .unwrap();
    schema.build_indexes();
    let adapter = FailingAdapter::new().with_response("v_user", Vec::new()).paging();
    Arc::new(Executor::new(schema, Arc::new(adapter)))
}

/// `executor` as the default, its gate held to [`CAP`].
fn state(executor: &Arc<Executor>) -> AppState {
    AppState::new(Arc::clone(executor))
        .with_validator(RequestValidator::new(executor.list_shapes()).with_max_complexity(CAP))
}

/// [`state`] over `default`, with tenant [`TENANT`] running on `tenant`.
fn tenant_state(default: &Arc<Executor>, tenant: &Arc<Executor>) -> AppState {
    let state = state(default);
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    registry.upsert(TENANT, Arc::clone(tenant));
    // The request this compares against carries no host: the default tenant answers it,
    // where the runtime's own answer would be 421.
    let domains = crate::tenancy::key::DomainRegistry::with_default_hosts(
        crate::server_config::UnmappedHost::Default,
        std::collections::HashSet::new(),
    );
    state
        .with_domain_registry(Arc::new(domains))
        .with_tenant_registry(Arc::new(registry))
}

/// The body [`DOCUMENT`] is answered with, sent as tenant [`TENANT`] when `as_tenant`.
async fn answer(state: AppState, as_tenant: bool) -> String {
    answer_to(state, DOCUMENT, as_tenant).await
}

/// The body `document` is answered with, sent as tenant [`TENANT`] when `as_tenant`, and
/// over SSE when it streams (incremental delivery on, so the SSE handler serves it).
async fn answer_to(mut state: AppState, document: &str, as_tenant: bool) -> String {
    let streams = document.contains("@stream");
    state.graphql_incremental_enabled = streams;
    let router = Router::new().route("/graphql", post(graphql_handler)).with_state(state);
    let accept = if streams {
        "text/event-stream"
    } else {
        "application/json"
    };
    let mut request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", accept)
        .body(Body::from(serde_json::to_vec(&json!({ "query": document })).unwrap()))
        .unwrap();
    if as_tenant {
        request.extensions_mut().insert(ServicePrincipal(principal()));
    }
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        [
            StatusCode::OK,
            StatusCode::BAD_REQUEST,
            StatusCode::FORBIDDEN,
            StatusCode::UNAUTHORIZED
        ]
        .contains(&status),
        "{status}: {body}"
    );
    body
}

fn refused(body: &str) -> bool {
    body.contains("maximum complexity")
}

/// After a hot reload makes `users` a list, the gate scores it as the list it now reads.
#[tokio::test]
async fn a_reload_that_makes_a_field_a_list_is_scored_as_one() {
    let state = state(&executor(false));
    let before = answer(state.clone(), false).await;
    assert!(!refused(&before), "one `User` scores 3: {before}");

    state.swap_executor(executor(true));

    let after = answer(state, false).await;
    assert!(refused(&after), "a list of the default page scores 201: {after}");
}

/// A tenant's request is scored against the tenant's schema, in both directions: its
/// list is refused where the default schema reads one object, and its one object is
/// admitted where the default schema reads a list.
#[tokio::test]
async fn a_tenants_request_is_scored_against_the_tenants_schema() {
    let list_for_tenant = tenant_state(&executor(false), &executor(true));
    let default = answer(list_for_tenant.clone(), false).await;
    assert!(!refused(&default), "the default reads one `User`: {default}");
    let tenant = answer(list_for_tenant, true).await;
    assert!(refused(&tenant), "the tenant reads a list: {tenant}");

    let object_for_tenant = tenant_state(&executor(true), &executor(false));
    let tenant = answer(object_for_tenant, true).await;
    assert!(!refused(&tenant), "the tenant reads one `User`: {tenant}");
}

/// An `@stream` delivery is scored against the tenant's schema before its first batch.
#[tokio::test]
async fn a_tenants_streamed_request_is_scored_against_the_tenants_schema() {
    let list_for_tenant = tenant_state(&stream_executor(false), &stream_executor(true));
    let tenant = answer_to(list_for_tenant, STREAMED, true).await;
    assert!(refused(&tenant), "the tenant's `posts` is a list: {tenant}");

    let object_for_tenant = tenant_state(&stream_executor(true), &stream_executor(false));
    let tenant = answer_to(object_for_tenant, STREAMED, true).await;
    assert!(!refused(&tenant), "the tenant's `posts` is one object: {tenant}");
}

/// A request naming a tenant the registry does not hold, with a document over the gate's
/// cap, is refused for its tenant: the tenant is resolved before the document is scored,
/// and the one record is the tenant's. The control: the same document from a registered
/// tenant is refused for the document alone, which writes no record.
#[tokio::test]
async fn a_request_refused_for_its_tenant_and_its_document_gets_the_tenant_refusal() {
    for (document, default) in [
        (DOCUMENT, executor(true)),
        (STREAMED, stream_executor(true)),
    ] {
        let body = answer_to(tenant_state(&default, &default), document, true).await;
        assert!(refused(&body), "{document}: {body}");
        #[cfg(feature = "auth")]
        {
            let records = crate::admission::audit::captured::take_entries();
            assert!(records.is_empty(), "the document refusal writes none: {records:?}");
        }
        let state = state(&default);
        let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
        let state = state.with_tenant_registry(Arc::new(registry));
        let body = answer_to(state, document, true).await;
        assert!(body.contains("is not registered"), "{document}: {body}");
        assert!(!refused(&body), "{document}: {body}");
        #[cfg(feature = "auth")]
        {
            let context = crate::admission::audit::captured::take_the_tenant_refusal("dispatch");
            assert!(context.contains("requested_tenant=\"acme\""), "{context}");
        }
    }
}

/// A document's kept score belongs to the shapes it was scored against: scored again
/// against another schema's shapes, it is walked again.
#[test]
fn a_kept_score_is_not_read_under_other_shapes() {
    let document = fraiseql_core::graphql::parse_graphql_document(DOCUMENT).unwrap();
    let object = RequestValidator::new(executor(false).list_shapes()).with_max_complexity(CAP);
    let list = RequestValidator::new(executor(true).list_shapes()).with_max_complexity(CAP);
    object.validate_query_doc(&document, None).unwrap();
    assert!(list.validate_query_doc(&document, None).is_err(), "a list scores 201");
}
