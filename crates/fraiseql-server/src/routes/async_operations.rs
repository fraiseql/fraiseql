//! HTTP surface for durable long-running operations (#391):
//! `POST /operations/v1/{operation}` · `GET /operations/v1/{op_id}` ·
//! `DELETE /operations/v1/{op_id}`.
//!
//! Mounted only when `[async_operations]` is configured (a new surface is an
//! operator decision), behind the deployment's configured auth layer — and the
//! handlers additionally hard-require an authenticated principal: a submission
//! snapshots the caller's `SecurityContext` for the worker, so an anonymous
//! submission has nothing to execute as.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use fraiseql_core::security::EnrichmentOutcome;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::graphql::AppState;
use crate::{
    admission::{self, AdmissionPolicy, Refusal},
    async_operations::AsyncOperationsRuntime,
    extractors::{OptionalSecurityContext, PeerIp},
    routes::idempotency::{IdempotencyCheck, IdempotencyScope, StoredResponse, hash_body},
    tenancy::dispatch,
};

/// Router state: the shared runtime plus the app state (tenant resolution,
/// idempotency store, cost budgets).
#[derive(Clone)]
pub struct AsyncOperationsState {
    /// Store + validated configuration.
    pub runtime: AsyncOperationsRuntime,
    /// The application state (same instance the GraphQL transport uses).
    pub app:     AppState,
}

/// Build the `/operations/v1` router.
///
/// One route registration for all three verbs: axum refuses two registrations
/// of the same path shape under different capture names (a `Router::route`
/// panic at boot — the #316 class the route-syntax gate exists for). `POST`
/// reads the capture as the operation name; `GET`/`DELETE` parse it as the
/// operation id.
pub fn router(state: AsyncOperationsState) -> Router {
    Router::new()
        .route("/operations/v1/{id_or_operation}", post(submit).get(status).delete(cancel))
        .with_state(state)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "async_operations_router_construction_tests.rs"]
mod router_construction;

/// Submission body: the GraphQL document to execute asynchronously.
#[derive(Debug, Deserialize)]
struct SubmitBody {
    /// The GraphQL document; its root field must equal the path's `{operation}`
    /// and be on the configured allowlist.
    query:     String,
    /// Document variables.
    #[serde(default)]
    variables: Option<Value>,
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Project a stored operation row into the status envelope.
fn op_json(op: &crate::async_operations::AsyncOperation) -> Value {
    json!({
        "op_id": op.op_id,
        "operation": op.operation,
        "status": op.state,
        "cancellation_requested": op.cancellation_requested,
        "attempts": op.attempts,
        "created_at": op.created_at,
        "started_at": op.started_at,
        "finished_at": op.finished_at,
        "result": op.result,
        "error": op.error,
    })
}

async fn submit(
    State(state): State<AsyncOperationsState>,
    Path(operation): Path<String>,
    OptionalSecurityContext(ctx): OptionalSecurityContext,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
    Json(body): Json<SubmitBody>,
) -> Response {
    // A submission is executed later, as the submitter — no principal, nothing
    // to execute as. Refused outright, never queued unattributed.
    let Some(ctx) = ctx else {
        return error_response(StatusCode::UNAUTHORIZED, UNAUTHENTICATED_SUBMISSION);
    };

    // #1336: identified, and so enriched, before the snapshot. This surface *is* a
    // transport: it executes a GraphQL document as the submitter, and the context it
    // serialises below is the one the background worker runs with. Unenriched, every
    // enriched operation would fail later, in a job, rather than now, at the door; and an
    // unprovisioned subject's work would be queued at all.
    // What is stored for the worker is the principal as authenticated: it is enriched
    // again when the operation runs, as `/graphql` would enrich it then. Enrichment adds
    // roles that clearing its fields would not take back.
    let authenticated = ctx.clone();
    let identified = match admission::identify(
        &state.app,
        &headers,
        peer.parse().ok(),
        Some(ctx),
        &AdmissionPolicy::ASYNC_OPERATIONS,
    )
    .await
    {
        Ok(identified) => identified,
        Err(refusal) => return refusal_response(&refusal),
    };

    // The allowlist is the operator's explicit surface (fail-closed).
    if !state.runtime.config.operations.iter().any(|o| o == &operation) {
        return error_response(
            StatusCode::NOT_FOUND,
            "unknown async operation — the [async_operations] allowlist does not include it",
        );
    }

    // The text is admitted as `/graphql` admits a request's: under trusted documents, a
    // store that admits registered documents only refuses it. The admitted text is the one
    // checked, charged and stored below.
    let query = match crate::trusted_documents::admit(
        state.app.trusted_docs.as_deref(),
        None,
        Some(body.query.as_str()),
    ) {
        Ok(admitted) => admitted.into_text(),
        Err(refusal) => return document_refusal_response(&refusal),
    };

    // The document must parse, be a query or mutation (a subscription cannot
    // fire-and-poll), and its root field must be the operation the path names —
    // one identifier for routing, allowlisting and storage, never two (#857's
    // lesson).
    let parsed = match fraiseql_core::graphql::parse_query(&query) {
        Ok(p) => p,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, &format!("invalid GraphQL: {e}"));
        },
    };
    if parsed.operation_type == "subscription" {
        return error_response(
            StatusCode::BAD_REQUEST,
            "subscriptions cannot run as async operations — they have no final result to poll",
        );
    }
    if !selects_only_the_operation(&parsed, &operation) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "the document must select exactly one root field, the operation named in the path",
        );
    }

    let tenant = match identified.tenant(&state.app, &headers) {
        Ok(tenant) => tenant,
        Err(refusal) => return refusal_response(&refusal),
    };

    // The structural limits `/graphql` applies (depth, complexity, alias count, the
    // variables payload), at the door: a document over a limit is refused now, not queued
    // to fail in a job. Scored against the schema of the tenant's executor, which the
    // lookup reads without charging the tenant's quotas; its cost is estimated by the same
    // schema, as the worker estimates it when the operation runs.
    let scored_by = match tenant.executor(&state.app) {
        Ok(executor) => executor,
        Err(refusal) => return refusal_response(&refusal),
    };
    if let Err(refusal) = crate::routes::graphql::handler::stages::document_refusal(
        &state.app,
        &scored_by,
        &query,
        body.variables.as_ref(),
        None,
    ) {
        return error_response(StatusCode::BAD_REQUEST, &refusal.message);
    }
    let cost = dispatch::estimate_request_cost(&query, body.variables.as_ref(), &scored_by);
    let Some(ctx) = identified
        .into_caller()
        .map(fraiseql_core::security::AdmittedCaller::into_context)
    else {
        return error_response(StatusCode::UNAUTHORIZED, UNAUTHENTICATED_SUBMISSION);
    };
    // What the operation's own gates would refuse this principal before it reads, it is
    // refused now, by the tenant's schema, before a replay is answered or the cost is
    // charged: a caller who may not run the operation stores no work, and is answered and
    // recorded as `/graphql` would answer and record it. The worker asks again when the
    // operation runs.
    if let Err(error) = scored_by.authorize_operation(&query, body.variables.as_ref(), Some(&ctx)) {
        return operation_refusal_response(&state.app, &tenant, &operation, &error);
    }
    drop(scored_by);

    // Idempotent submission (#747): the same Idempotency-Key with the same body
    // replays the original response — the same op_id, not a duplicate
    // operation. A different body under the same key is a conflict.
    let idempotency = headers.get("idempotency-key").and_then(|v| v.to_str().ok()).map(|k| {
        let scope = IdempotencyScope {
            tenant:    tenant.key().map(str::to_owned),
            principal: Some(ctx.user_id.to_string()),
            method:    "POST".to_string(),
            path:      format!("/operations/v1/{operation}"),
        };
        let body_hash = hash_body(&json!({ "query": query, "variables": body.variables }));
        (scope.key(k), body_hash)
    });
    if let Some((ref key, body_hash)) = idempotency {
        match state.app.idempotency_store.check(key, body_hash).await {
            IdempotencyCheck::Replay(stored) => {
                let status = StatusCode::from_u16(stored.status).unwrap_or(StatusCode::ACCEPTED);
                return (status, Json(stored.body.unwrap_or(Value::Null))).into_response();
            },
            IdempotencyCheck::Conflict => {
                return error_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Idempotency-Key was already used with a different request body",
                );
            },
            IdempotencyCheck::New => {},
        }
    }

    // Cost is charged at submission (#379/#391): a queue must not be a budget
    // bypass, and a never-executable submission should be refused before it is
    // stored.
    if let Err(refusal) = tenant.charge(&state.app, Some(&ctx), cost) {
        return refusal_response(&refusal);
    }

    // The caller the worker admits again before it runs the operation: the authenticated
    // principal, and for a service account a fingerprint of its configured secret.
    let Some(ctx_json) = crate::stored_caller::stored_caller(
        &authenticated,
        state.app.service_account_authenticator.as_deref(),
    ) else {
        return error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not record the submitter for the operation",
        );
    };
    // #1512, #1520: the request's scope (locale, session headers) is resolved now, from this
    // request, and stored with the operation: the worker that executes it has no request to
    // resolve one from. The tenant's executor, read without charging its quotas a second time.
    let scope = match tenant.executor(&state.app) {
        Ok(executor) => match crate::request_scope::RequestScope::resolve(
            executor.public_schema(),
            Some(&headers),
            None,
            Some(&ctx),
        ) {
            Ok(scope) => scope,
            Err(e) => return error_response(StatusCode::BAD_REQUEST, &e.to_string()),
        },
        Err(refusal) => return refusal_response(&refusal),
    };
    let op_id = match state
        .runtime
        .store
        .submit(
            tenant.key(),
            ctx.user_id.as_str(),
            &operation,
            &query,
            body.variables.as_ref(),
            &ctx_json,
            &scope,
            state.runtime.config.max_attempts,
        )
        .await
    {
        Ok(id) => id,
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };

    let response_body = json!({ "op_id": op_id, "status": "queued" });
    if let Some((key, body_hash)) = idempotency {
        state
            .app
            .idempotency_store
            .store(
                key,
                body_hash,
                StoredResponse {
                    status:  StatusCode::ACCEPTED.as_u16(),
                    headers: Vec::new(),
                    body:    Some(response_body.clone()),
                },
            )
            .await;
    }
    (StatusCode::ACCEPTED, Json(response_body)).into_response()
}

async fn status(
    State(state): State<AsyncOperationsState>,
    Path(op_id): Path<String>,
    OptionalSecurityContext(ctx): OptionalSecurityContext,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
) -> Response {
    let (ctx, op_id) = match caller_and_id(ctx, &op_id) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let (ctx, tenant) = match lookup_tenant(&state, &headers, &peer, ctx).await {
        Ok(pair) => pair,
        Err(resp) => return *resp,
    };

    // The status is READ from the stored row — never inferred (P19 mode 6) —
    // and scoped to the submitter, so another principal's op_id reads as
    // absent rather than becoming an existence oracle.
    match state.runtime.store.get_scoped(op_id, ctx.user_id.as_str(), tenant.key()).await {
        Ok(Some(op)) => (StatusCode::OK, Json(op_json(&op))).into_response(),
        Ok(None) => absent(&state, op_id, &tenant, "status").await,
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// The answer to a lookup that found no operation of the caller's: `404`, the same bytes
/// whether the operation is absent or another tenant's. Another tenant's is recorded as
/// refused for its tenant, naming the owner; the answer does not tell the two apart.
///
/// The owner is read on every miss, absent and another tenant's alike, so the two take the
/// same work and the same time: an answer for an absent operation never returns before
/// the read.
async fn absent(
    state: &AsyncOperationsState,
    op_id: Uuid,
    tenant: &admission::Tenant,
    step: &'static str,
) -> Response {
    if let Ok(Some(owner)) = state.runtime.store.tenant_of(op_id).await {
        if owner.as_deref() != tenant.key() {
            tenant.record_another_tenants(owner.as_deref(), step);
        }
    }
    error_response(StatusCode::NOT_FOUND, "no such operation")
}

async fn cancel(
    State(state): State<AsyncOperationsState>,
    Path(op_id): Path<String>,
    OptionalSecurityContext(ctx): OptionalSecurityContext,
    PeerIp(peer): PeerIp,
    headers: HeaderMap,
) -> Response {
    let (ctx, op_id) = match caller_and_id(ctx, &op_id) {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let (ctx, admitted) = match lookup_tenant(&state, &headers, &peer, ctx).await {
        Ok(pair) => pair,
        Err(resp) => return *resp,
    };
    let submitter = ctx.user_id.as_str();
    let tenant = admitted.key();

    // Truthful cancellation (#746): a queued operation is cancelled outright
    // and reported as such; a running one gets a REQUEST (honoured at the
    // worker's next safe point) and is reported as exactly that — never as an
    // accomplished cancellation.
    match state.runtime.store.cancel_queued(op_id, submitter, tenant).await {
        Ok(true) => {
            return (StatusCode::OK, Json(json!({ "op_id": op_id, "status": "cancelled" })))
                .into_response();
        },
        Ok(false) => {},
        Err(e) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
    match state.runtime.store.request_cancel(op_id, submitter, tenant).await {
        Ok(true) => (
            StatusCode::ACCEPTED,
            Json(json!({
                "op_id": op_id,
                "status": "cancel_requested",
                "detail": "the operation is running; cancellation is honoured at the next safe \
                           point — poll the status to observe the outcome",
            })),
        )
            .into_response(),
        Ok(false) => match state.runtime.store.get_scoped(op_id, submitter, tenant).await {
            Ok(Some(op)) => error_response(
                StatusCode::CONFLICT,
                &format!("operation is already terminal ({}); nothing to cancel", op.state),
            ),
            Ok(None) => absent(&state, op_id, &admitted, "cancel").await,
            Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        },
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Whether `parsed` selects exactly one root field, by name (not alias) the `operation`
/// the path names. Root fragments are already expanded into the fields they select, and an
/// introspection field (`__typename`, `__schema`, `__type`) is a root field like any other:
/// beside the operation it is a second root, and alone it is not the operation.
fn selects_only_the_operation(
    parsed: &fraiseql_core::graphql::ParsedQuery,
    operation: &str,
) -> bool {
    matches!(parsed.selections.as_slice(), [only] if only.name == operation)
}

/// Why a lookup without a principal is refused: an operation is scoped to its submitter.
const UNAUTHENTICATED_LOOKUP: &str = "async operations require an authenticated caller";

/// Shared guard: an authenticated caller and a UUID-shaped id.
#[allow(clippy::result_large_err)] // Reason: the Err IS the handler's HTTP response; boxing it buys nothing
fn caller_and_id(
    ctx: Option<fraiseql_core::security::SecurityContext>,
    op_id: &str,
) -> std::result::Result<(fraiseql_core::security::SecurityContext, Uuid), Response> {
    let Some(ctx) = ctx else {
        return Err(error_response(StatusCode::UNAUTHORIZED, UNAUTHENTICATED_LOOKUP));
    };
    let Ok(op_id) = Uuid::parse_str(op_id) else {
        return Err(error_response(StatusCode::BAD_REQUEST, "op_id must be a UUID"));
    };
    Ok((ctx, op_id))
}

/// Why a submission without a principal is refused: it executes later, as the submitter.
const UNAUTHENTICATED_SUBMISSION: &str = "async operations require an authenticated caller — \
                                          the submission snapshots your security context for \
                                          the background execution";

/// The caller, from `peer`, and the tenant a lookup of their operation is scoped to.
async fn lookup_tenant(
    state: &AsyncOperationsState,
    headers: &HeaderMap,
    peer: &str,
    ctx: fraiseql_core::security::SecurityContext,
) -> std::result::Result<(fraiseql_core::security::SecurityContext, admission::Tenant), Box<Response>>
{
    let identified = admission::identify(
        &state.app,
        headers,
        peer.parse().ok(),
        Some(ctx),
        &AdmissionPolicy::ASYNC_OPERATION_LOOKUP,
    )
    .await
    .map_err(|refusal| Box::new(refusal_response(&refusal)))?;
    let tenant = identified
        .tenant(&state.app, headers)
        .map_err(|refusal| Box::new(refusal_response(&refusal)))?;
    let Some(ctx) = identified
        .into_caller()
        .map(fraiseql_core::security::AdmittedCaller::into_context)
    else {
        return Err(Box::new(error_response(StatusCode::UNAUTHORIZED, UNAUTHENTICATED_LOOKUP)));
    };
    Ok((ctx, tenant))
}

/// The answer to an admission refusal: enrichment as every transport answers it, a tenant
/// refusal in its own class, and a cost refusal as 429.
fn refusal_response(refusal: &Refusal) -> Response {
    match refusal {
        Refusal::IdentityDenied => {
            error_response(StatusCode::FORBIDDEN, EnrichmentOutcome::DENIED_MESSAGE)
        },
        Refusal::IdentityUnavailable => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, EnrichmentOutcome::UNAVAILABLE_MESSAGE)
        },
        Refusal::Tenant(error) | Refusal::Dispatch(error) => {
            error_response(tenant_refusal_status(error), &error.to_string())
        },
        Refusal::Cost(error) => error_response(StatusCode::TOO_MANY_REQUESTS, &error.to_string()),
        Refusal::TokenExpired
        | Refusal::TokenInvalid
        | Refusal::TokenRevoked
        | Refusal::AmbiguousCredentials
        | Refusal::InvalidApiKey => {
            error_response(StatusCode::UNAUTHORIZED, refusal.message().unwrap_or_default())
        },
    }
}

/// The answer to an operation its gates refuse at submission: the status and the sanitized
/// message `/graphql` serves the error with, and a denial recorded as `/graphql` records it.
fn operation_refusal_response(
    app: &AppState,
    tenant: &admission::Tenant,
    operation: &str,
    error: &fraiseql_error::FraiseQLError,
) -> Response {
    if let fraiseql_error::FraiseQLError::Authorization { resource, .. } = error {
        tenant.record_denied(resource.as_deref().unwrap_or(operation), operation);
    }
    let served = app
        .error_sanitizer
        .sanitize(crate::error::GraphQLError::from_fraiseql_error(error));
    let status =
        StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    error_response(status, &served.message)
}

/// The answer to a document refusal: a refused or unknown document is the client's (403,
/// 404, 400), a manifest that cannot be read is the server's (500).
fn document_refusal_response(refusal: &crate::error::GraphQLError) -> Response {
    use crate::error::ErrorCode;
    let status = match refusal.code {
        ErrorCode::ForbiddenQuery => StatusCode::FORBIDDEN,
        ErrorCode::DocumentNotFound => StatusCode::NOT_FOUND,
        ErrorCode::InternalServerError => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    error_response(status, &refusal.message)
}

/// The status a tenant-resolution refusal is answered with: its own class (403 for a
/// header naming a tenant the caller's token is not bound to, 400 for a malformed one).
fn tenant_refusal_status(error: &fraiseql_error::FraiseQLError) -> StatusCode {
    StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::BAD_REQUEST)
}
