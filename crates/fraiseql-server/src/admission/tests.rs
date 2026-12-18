//! Each admission step, through the transports that run it.
#![allow(clippy::unwrap_used, clippy::expect_used)] // Reason: test code.

use std::{collections::HashMap, sync::Arc};

use axum::{Router, body::Body, routing::post};
use fraiseql_core::{
    db::types::JsonbValue,
    runtime::Executor,
    schema::FieldType,
    security::{AuthenticatedUser, SecurityContext},
    types::UserId,
};
use fraiseql_test_utils::{
    failing_adapter::FailingAdapter,
    schema_builder::{TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder},
};
use http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::{AdmissionPolicy, Refusal, RequestFacts, admit, identify};
use crate::{
    routes::graphql::{AppState, graphql_get_handler, graphql_handler},
    tenancy::{TenantExecutorRegistry, registry::TenantQuota},
};

/// An executor whose `users` query answers one row with this `id`.
fn executor(id: i64) -> Arc<Executor> {
    let schema = TestSchemaBuilder::new()
        .with_type(
            TestTypeBuilder::new("User", "v_users")
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .build(),
        )
        .with_query(
            TestQueryBuilder::new("users", "User")
                .returns_list(true)
                .with_sql_source("v_users")
                .build(),
        )
        .build();
    let adapter =
        FailingAdapter::new().with_response("v_users", vec![JsonbValue::new(json!({ "id": id }))]);
    Arc::new(Executor::new(schema, Arc::new(adapter)))
}

/// `/graphql` on a default executor answering `id: 1`, with tenant `acme` registered on
/// one answering `id: 2`, under `quota`.
fn router(quota: TenantQuota, adjust: impl FnOnce(&TenantExecutorRegistry)) -> Router {
    let mut state = AppState::new(executor(1));
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    registry.upsert_with_quota("acme", executor(2), quota);
    adjust(&registry);
    state = state.with_tenant_registry(Arc::new(registry));
    state.graphql_incremental_enabled = true;
    Router::new()
        .route("/graphql", post(graphql_handler).get(graphql_get_handler))
        .with_state(state)
}

/// POST `query` to `/graphql` as tenant `acme`, with `accept` as the Accept header.
async fn post_as_acme(router: &Router, query: &str, accept: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri("/graphql")
        .header("content-type", "application/json")
        .header("accept", accept)
        .header("x-tenant-id", "acme")
        .body(Body::from(serde_json::to_vec(&json!({ "query": query })).unwrap()))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn a_request_runs_on_its_tenants_executor() {
    let router = router(TenantQuota::default(), |_| {});
    let (status, body) = post_as_acme(&router, "{ users { id } }", "application/json").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["data"]["users"], json!([{ "id": 2 }]), "acme's rows, not the default's");
}

#[tokio::test]
async fn a_suspended_tenant_is_refused() {
    let router = router(TenantQuota::default(), |registry| registry.suspend("acme").unwrap());
    let (status, body) = post_as_acme(&router, "{ users { id } }", "application/json").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
}

#[tokio::test]
async fn an_operation_over_its_tenants_cost_budget_is_refused() {
    let quota = TenantQuota {
        cost_budget: Some(0),
        ..TenantQuota::default()
    };
    let router = router(quota, |_| {});
    let (_, body) = post_as_acme(&router, "{ users { id } }", "application/json").await;
    assert!(body.contains("OPERATION_COST_EXCEEDED"), "a refusal, not an answer: {body}");
    #[cfg(feature = "auth")]
    assert_eq!(super::audit::captured::take(), ["admission_refused@charge/jwt_token"]);
}

/// Every batch of a streamed delivery runs on the tenant's executor, the first included.
#[tokio::test]
async fn a_streamed_delivery_runs_on_its_tenants_executor() {
    let router = router(TenantQuota::default(), |_| {});
    let (status, body) =
        post_as_acme(&router, "{ users @stream(initialCount: 1) { id } }", "text/event-stream")
            .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body.contains(r#""id":2"#) && !body.contains(r#""id":1"#),
        "acme's rows, not the default's: {body}"
    );
}

fn principal() -> SecurityContext {
    principal_by(fraiseql_core::security::Provenance::BearerToken)
}

/// A principal who authenticated by `provenance`.
fn principal_by(provenance: fraiseql_core::security::Provenance) -> SecurityContext {
    let user = AuthenticatedUser {
        user_id: UserId::new("u-1"),
        scopes: Vec::new(),
        expires_at: fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email: None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance,
    };
    SecurityContext::from_user(&user, "req-1".to_string())
}

/// The request's trace is stamped onto its principal where the transport's policy says
/// so, and nowhere else.
#[tokio::test]
async fn a_principal_carries_the_requests_trace_where_its_policy_stamps_it() {
    let state = AppState::new(executor(1));
    let mut headers = HeaderMap::new();
    headers.insert(
        "traceparent",
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".parse().unwrap(),
    );
    for (policy, expected) in [
        (AdmissionPolicy::GRAPHQL, Some("4bf92f3577b34da6a3ce929d0e0e4736")),
        (AdmissionPolicy::ASYNC_OPERATIONS, None),
    ] {
        let identified =
            identify(&state, &headers, None, Some(principal()), &policy).await.unwrap();
        let trace = identified.security_context().and_then(SecurityContext::trace_id);
        assert_eq!(trace, expected, "{policy:?}");
    }
}

/// A static API key is read only when the auth layer resolved no principal. With one
/// resolved, a key on the same request is not read at all, valid or not: the request is
/// the principal's. Without one, the same invalid key refuses the request.
#[tokio::test]
async fn an_api_key_is_read_only_when_no_principal_was_resolved() {
    let state = AppState::new(executor(1)).with_api_key_authenticator(Arc::new(
        crate::api_key::static_key_authenticator("the-configured-key"),
    ));
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", "not-the-configured-key".parse().unwrap());
    for policy in [
        AdmissionPolicy::GRAPHQL,
        AdmissionPolicy::REST,
        AdmissionPolicy::MCP,
    ] {
        let identified =
            identify(&state, &headers, None, Some(principal()), &policy).await.unwrap();
        let subject = identified.security_context().map(|c| c.user_id.as_str());
        assert_eq!(subject, Some("u-1"), "{policy:?}");

        let refused = identify(&state, &headers, None, None, &policy).await.unwrap_err();
        assert!(matches!(refused, super::Refusal::InvalidApiKey), "{policy:?}: {refused:?}");
        #[cfg(feature = "auth")]
        assert_eq!(super::audit::captured::take(), ["auth_failure@identify/api_key"], "{policy:?}");
    }
}

/// A record of another tenant's resource names the tenant holding it: a named tenant by
/// its key, the default tenant by [`super::audit::DEFAULT_TENANT_NAME`], never no tenant.
#[cfg(feature = "auth")]
#[test]
fn a_record_of_another_tenants_resource_names_its_holder() {
    let tenant = super::Tenant {
        key:    Some("p1844b".to_string()),
        origin: super::audit::Origin::default(),
    };
    tenant.record_another_tenants(Some("acme"), "read");
    tenant.record_another_tenants(None, "read");
    let contexts = super::audit::captured::take_contexts();
    assert_eq!(contexts.len(), 2, "{contexts:?}");
    assert!(contexts[0].contains(r#"requested_tenant="acme""#), "{contexts:?}");
    assert!(contexts[1].contains(r#"requested_tenant="(default)""#), "{contexts:?}");
}

/// The default tenant's name in a record is no tenant key: both the key rule admission
/// applies and the one storage scopes objects by refuse it.
#[test]
fn the_default_tenants_name_is_no_tenant_key() {
    let name = super::audit::DEFAULT_TENANT_NAME;
    assert!(crate::tenancy::key::validate_tenant_key(name).is_err());
    assert!(fraiseql_storage::ObjectTenant::new(Some(name)).is_err());
}

/// A record names the tenant the principal is bound to: its key, or
/// [`super::audit::DEFAULT_TENANT_NAME`] for a principal bound to no tenant, which runs as
/// the default tenant. A request with no principal is bound to no tenant, and its record
/// names none.
#[cfg(feature = "auth")]
#[test]
fn a_record_names_the_tenant_its_principal_runs_as() {
    let mut bound = principal();
    bound.tenant_id = Some(fraiseql_core::prelude::TenantId::from("acme"));
    let unbound = principal();
    for principal in [Some(&bound), Some(&unbound), None] {
        let origin = super::audit::Origin::new("198.51.100.7".to_string(), principal);
        super::audit::refused(&super::Refusal::InvalidApiKey, &origin, "identify", None);
    }
    let contexts = super::audit::captured::take_contexts();
    assert_eq!(
        contexts,
        [
            r#"peer_ip="198.51.100.7"; tenant="acme""#,
            r#"peer_ip="198.51.100.7"; tenant="(default)""#,
            r#"peer_ip="198.51.100.7""#,
        ],
        "a principal's tenant, the default tenant's name, and no tenant for no principal"
    );
}

/// A refusal after the tenant is resolved names the tenant the request runs as, the
/// default tenant by its record name.
#[cfg(feature = "auth")]
#[test]
fn a_refusal_after_resolution_names_the_tenant_the_request_runs_as() {
    for (key, named) in [
        (Some("acme"), r#"requested_tenant="acme""#),
        (None, r#"requested_tenant="(default)""#),
    ] {
        let tenant = super::Tenant {
            key:    key.map(str::to_string),
            origin: super::audit::Origin::new("198.51.100.7".to_string(), None),
        };
        let _ = tenant.refused(
            super::Refusal::Dispatch(fraiseql_error::FraiseQLError::unauthorized("refused")),
            "dispatch",
        );
        let contexts = super::audit::captured::take_contexts();
        assert!(
            matches!(contexts.as_slice(), [context] if context.contains(named)),
            "{key:?}: {contexts:?}"
        );
    }
}

/// A denial of what a request selects names the tenant it runs as, as a refusal at
/// admission does: the principal's tenant as its own (none with no principal), and the
/// tenant the request ran as as the one requested, the default tenant by its record name.
#[cfg(feature = "auth")]
#[test]
fn a_denial_names_the_tenant_the_request_runs_as() {
    let mut bound = principal();
    bound.tenant_id = Some(fraiseql_core::prelude::TenantId::from("acme"));
    let unbound = principal();
    let cases = [
        (
            Some(&bound),
            Some("acme"),
            r#"peer_ip="198.51.100.7"; tenant="acme"; requested_tenant="acme""#,
        ),
        (
            Some(&unbound),
            None,
            r#"peer_ip="198.51.100.7"; tenant="(default)"; requested_tenant="(default)""#,
        ),
        (None, Some("acme"), r#"peer_ip="198.51.100.7"; requested_tenant="acme""#),
        (None, None, r#"peer_ip="198.51.100.7"; requested_tenant="(default)""#),
    ];
    for (principal, key, context) in cases {
        let tenant = super::Tenant {
            key:    key.map(str::to_string),
            origin: super::audit::Origin::new("198.51.100.7".to_string(), principal),
        };
        tenant.record_denied("Secret.secret", "readSecrets");
        let entries = super::audit::captured::take_entries();
        let recorded: Vec<_> = entries
            .iter()
            .map(|e| {
                (
                    e.event_type.as_str(),
                    e.subject.as_deref(),
                    e.operation.as_str(),
                    e.error_message.as_deref(),
                    e.context.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            recorded,
            [(
                "authorization_denied",
                principal.map(|_| "u-1"),
                "readSecrets",
                Some("Secret.secret"),
                Some(context),
            )],
            "{key:?}"
        );
    }
}

/// A denial names the credential its principal authenticated with, as a refusal at
/// admission does: an API key, a service-account secret or a bearer token.
#[cfg(feature = "auth")]
#[test]
fn a_denial_names_the_credential_its_principal_presented() {
    use fraiseql_auth::audit::logger::SecretType;
    use fraiseql_core::security::Provenance;
    let cases = [
        (Provenance::ApiKey, SecretType::ApiKey),
        (Provenance::ServiceAccount, SecretType::ServiceAccount),
        (Provenance::BearerToken, SecretType::JwtToken),
    ];
    for (provenance, presented) in cases {
        let caller = principal_by(provenance);
        let tenant = super::Tenant {
            key:    None,
            origin: super::audit::Origin::new("198.51.100.7".to_string(), Some(&caller)),
        };
        tenant.record_denied("Secret.secret", "readSecrets");
        let types: Vec<SecretType> = super::audit::captured::take_entries()
            .iter()
            .map(|entry| entry.secret_type)
            .collect();
        assert_eq!(types, [presented], "{provenance:?}");
    }
}

/// A state whose default executor answers `id: 1`, with tenant `acme` registered on one
/// answering `id: 2`, `adjust`ed.
fn tenancy_state(adjust: impl FnOnce(&TenantExecutorRegistry)) -> (AppState, Arc<Executor>) {
    let state = AppState::new(executor(1));
    let registry = TenantExecutorRegistry::new(Arc::clone(&state.executor));
    let acme = executor(2);
    registry.upsert_with_quota("acme", Arc::clone(&acme), TenantQuota::default());
    adjust(&registry);
    (state.with_tenant_registry(Arc::new(registry)), acme)
}

/// Headers naming tenant `acme`.
fn naming_acme() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-tenant-id", "acme".parse().unwrap());
    headers
}

/// `admit` runs identify, then the tenant, then dispatch: the request it admits runs as its
/// principal, on its tenant's executor.
#[tokio::test]
async fn an_admitted_request_runs_as_its_principal_on_its_tenants_executor() {
    let (state, acme) = tenancy_state(|_| {});
    let headers = naming_acme();
    let facts = RequestFacts {
        headers:   &headers,
        peer:      None,
        principal: Some(principal().with_tenant("acme")),
    };
    let admitted = admit(&state, facts, &AdmissionPolicy::MCP).await.unwrap();
    assert_eq!(admitted.tenant().key(), Some("acme"));
    assert!(Arc::ptr_eq(&admitted.dispatch().executor, &acme), "acme's executor");
    let subject = admitted.security_context().map(|ctx| ctx.user_id.as_str());
    assert_eq!(subject, Some("u-1"));
}

/// What `admit` answers an anonymous request with `headers`, the registry `adjust`ed and a
/// static API key configured, and the records it wrote (none without `auth`).
async fn refusal_of(
    headers: &HeaderMap,
    adjust: impl FnOnce(&TenantExecutorRegistry),
) -> (Refusal, Vec<String>) {
    let (state, _) = tenancy_state(adjust);
    let state = state.with_api_key_authenticator(Arc::new(
        crate::api_key::static_key_authenticator("the-configured-key"),
    ));
    #[cfg(feature = "auth")]
    super::audit::captured::take();
    let facts = RequestFacts {
        headers,
        peer: None,
        principal: None,
    };
    let refused = admit(&state, facts, &AdmissionPolicy::MCP).await.unwrap_err();
    #[cfg(feature = "auth")]
    let records = super::audit::captured::take();
    #[cfg(not(feature = "auth"))]
    let records = Vec::new();
    (refused, records)
}

/// A refusal at any of the three steps is the step's, and recorded once: `admit` records
/// nothing of its own.
#[tokio::test]
async fn admit_answers_each_steps_refusal_recorded_once() {
    let once = |record: &str| {
        if cfg!(feature = "auth") {
            vec![record.to_string()]
        } else {
            Vec::new()
        }
    };

    let mut key = naming_acme();
    key.insert("x-api-key", "not-the-configured-key".parse().unwrap());
    let (refused, records) = refusal_of(&key, |_| {}).await;
    assert!(matches!(refused, Refusal::InvalidApiKey), "identify: {refused:?}");
    assert_eq!(records, once("auth_failure@identify/api_key"), "identify");

    let mut malformed = HeaderMap::new();
    malformed.insert("x-tenant-id", "not a tenant key!".parse().unwrap());
    let (refused, records) = refusal_of(&malformed, |_| {}).await;
    assert!(matches!(refused, Refusal::Tenant(_)), "tenant: {refused:?}");
    assert_eq!(records, once("admission_refused@tenant/jwt_token"), "tenant");

    let (refused, records) =
        refusal_of(&naming_acme(), |registry| registry.suspend("acme").unwrap()).await;
    assert!(matches!(refused, Refusal::Dispatch(_)), "dispatch: {refused:?}");
    assert_eq!(records, once("admission_refused@dispatch/jwt_token"), "dispatch");
}
