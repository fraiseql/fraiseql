//! #954 — the Flight GraphQL path is refused **by policy**, not by accident.
//!
//! The companion to `server/routing/persisted_only_transport_tests.rs`, which pins
//! the same mode across POST/GET/QUERY. Flight is the transport that had no such
//! test: it refused every GraphQL request, but only because nothing had ever
//! attached an executor. That refusal is indistinguishable from a policy decision
//! and disappears the moment someone wires one — which is the whole of #954.
//!
//! So these assert on **which** refusal happens. A test that accepted any error
//! would have passed before this seam existed, and would keep passing if the seam
//! were replaced by a bare executor tomorrow.

#![allow(clippy::unwrap_used, clippy::expect_used)] // Reason: test code, panics acceptable

use std::sync::Arc;

use fraiseql_arrow::QueryExecutor;
use fraiseql_core::{schema::CompiledSchema, security::SecurityContext, types::UserId};
use fraiseql_test_utils::failing_adapter::FailingAdapter;

use super::policy_seam::PolicyGatedExecutor;
use crate::{server::Server, server_config::ServerConfig};

/// The one document the manifest allows.
const PERSISTED_DOC: &str = "{ users { id } }";
/// A document the manifest does not contain — what every Flight client must send,
/// since the transport has no persisted-document channel.
const ADHOC_DOC: &str = "{ adhoc { id } }";
/// How `/graphql`, and so Flight, words the refusal of text the store does not allow.
const REFUSED: &str = "Raw queries are not permitted";

/// A server in `persisted_queries_only` mode with a real manifest file, exactly as
/// an operator would ship it (the same fixture as the HTTP transport tests).
async fn persisted_only_server(dir: &tempfile::TempDir) -> Server {
    use sha2::Digest as _;
    let hash = hex::encode(sha2::Sha256::digest(PERSISTED_DOC.as_bytes()));
    let manifest = serde_json::json!({
        "version": 1,
        "documents": { format!("sha256:{hash}"): PERSISTED_DOC }
    });
    let manifest_path = dir.path().join("manifest.json");
    std::fs::write(&manifest_path, serde_json::to_string(&manifest).unwrap()).unwrap();

    let mut schema = CompiledSchema::new();
    schema.security = Some(fraiseql_core::schema::SecurityConfig {
        persisted_queries_only: true,
        trusted_documents: Some(fraiseql_core::schema::TrustedDocumentsConfig {
            enabled: true,
            mode: fraiseql_core::schema::TrustedDocumentMode::Permissive,
            manifest_path: Some(manifest_path.to_str().unwrap().to_string()),
            ..Default::default()
        }),
        ..fraiseql_core::schema::SecurityConfig::default()
    });

    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    Box::pin(Server::new(config, schema, Arc::new(FailingAdapter::new()), None))
        .await
        .expect("Server::new should succeed with a trusted-documents manifest")
}

/// The context a Flight `do_exchange` builds after validating a session token —
/// `SecurityContext::from_user` on the session's subject, which is what the handler
/// does.
fn flight_session_context() -> SecurityContext {
    let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
        user_id:      UserId::new("flight-policy-user"),
        scopes:       vec!["user".to_string()],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    };
    SecurityContext::from_user(&user, "req-flight-1".to_string())
}

/// An ad-hoc document over Flight is refused **because it is not persisted** — not
/// because no executor is configured.
///
/// The message assertion is the point. "No executor configured" was the old
/// behaviour and would satisfy any is-error check, while meaning the transport is
/// simply unimplemented; this pins that a *mode* refused the request.
#[tokio::test]
async fn an_adhoc_document_is_refused_by_the_persisted_only_policy() {
    let dir = tempfile::tempdir().unwrap();
    let server = persisted_only_server(&dir).await;
    let seam = PolicyGatedExecutor::new(server.build_app_state());

    let error = seam
        .execute_with_security(
            ADHOC_DOC,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("persisted-only mode must refuse an ad-hoc document over Flight too");

    // #1201: the refusal is typed now, so this asserts the *kind* as well as the
    // text. `Authorization` is what makes the transport answer gRPC
    // PERMISSION_DENIED instead of a retryable INTERNAL — a forbidden document
    // does not become allowed by asking again.
    assert!(
        matches!(error, fraiseql_core::error::FraiseQLError::Authorization { .. }),
        "a policy refusal is an authorization decision, got: {error:?}"
    );
    let message = error.to_string();
    assert!(
        message.contains(REFUSED),
        "the refusal must name the policy that refused, got: {message}"
    );
    assert!(
        !message.contains("No executor configured"),
        "an unwired transport is not a policy decision, got: {message}"
    );
}

/// Under `persisted_queries_only`, **every** Flight GraphQL request is refused —
/// including one whose text is byte-for-byte an allow-listed document.
///
/// This is a consequence operators need stated rather than discovered: a trusted-
/// document store in strict mode resolves by document **ID**, and Flight has no
/// channel to carry one, so matching text is not enough and cannot be made enough
/// without inventing a Flight-only bypass. The mode therefore turns Flight GraphQL
/// off, which is the fail-closed reading of "persisted queries only" and the one
/// this seam implements.
#[tokio::test]
async fn under_persisted_only_even_the_allow_listed_text_is_refused_over_flight() {
    let dir = tempfile::tempdir().unwrap();
    let server = persisted_only_server(&dir).await;
    let seam = PolicyGatedExecutor::new(server.build_app_state());

    let error = seam
        .execute_with_security(
            PERSISTED_DOC,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("strict mode resolves by document ID; matching text is not a substitute");

    assert!(
        matches!(error, fraiseql_core::error::FraiseQLError::Authorization { .. }),
        "a policy refusal is an authorization decision, got: {error:?}"
    );
    assert!(
        error.to_string().contains(REFUSED),
        "the refusal must name the policy, got: {error}"
    );
}

/// The counterweight: the seam is not simply refusing everything.
///
/// With no trusted-document store configured, the same document reaches execution.
/// It still fails there — `FailingAdapter` is the point of the fixture, and the
/// empty schema cannot resolve `users` — but it must fail **past** the policy.
/// Without this, a seam that refused unconditionally would satisfy every other test
/// in this file.
#[tokio::test]
async fn without_a_trusted_document_store_the_query_reaches_execution() {
    let server = Box::pin(Server::new(
        ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        },
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .expect("Server::new should succeed without trusted documents");
    let seam = PolicyGatedExecutor::new(server.build_app_state());

    let outcome = seam
        .execute_with_security(
            PERSISTED_DOC,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await;

    if let Err(error) = outcome {
        let message = error.to_string();
        assert!(
            !message.contains(REFUSED),
            "with no store configured nothing may be refused as unpersisted, got: {message}"
        );
        // #1201 removed the `Tenant resolution failed:` / `Tenant dispatch
        // refused:` prefixes — they were the `format!` that destroyed the typed
        // error. The property they stood for is asserted positively instead: the
        // request got *past* tenancy and failed in execution, which the empty
        // schema's own message is the evidence for.
        assert!(
            !message.to_lowercase().contains("tenant"),
            "an unconfigured single-tenant deployment must not be refused by tenancy, got: \
             {message}"
        );
        assert!(
            message.contains("users"),
            "the failure must come from executing the document, not from a gate before it, \
             got: {message}"
        );
    }
}

/// The seam is what a service ends up holding — the wiring, not just the type.
///
/// A Flight service is built with no executor; the policy seam is attached when Flight
/// starts, where `AppState` exists. This pins
/// that the attach is possible and observable, so "Flight executes GraphQL" and
/// "Flight enforces policy" cannot come apart silently.
#[tokio::test]
async fn the_policy_seam_attaches_to_a_flight_service() {
    let dir = tempfile::tempdir().unwrap();
    let server = persisted_only_server(&dir).await;

    let mut service = fraiseql_arrow::FraiseQLFlightService::new(Arc::new(
        fraiseql_core::security::ClaimsAdmission,
    ));
    assert!(
        !service.has_executor(),
        "precondition: a freshly built Flight service refuses GraphQL for want of an executor"
    );

    service.set_executor(super::policy_seam::policy_gated_executor(server.build_app_state()));

    assert!(
        service.has_executor(),
        "after the serve-time attach the Flight service executes GraphQL — through the seam"
    );
}

/// A server over one `users` query whose adapter fails with a database error naming an
/// internal relation, with `[security.error_sanitization]` enabled or not.
async fn failing_server(sanitised: bool) -> Server {
    failing_server_naming(sanitised, "internal_audit_shadow").await
}

/// As [`failing_server`], its adapter's error naming `relation`.
async fn failing_server_naming(sanitised: bool, relation: &str) -> Server {
    let mut schema = fraiseql_test_utils::schema_builder::TestSchemaBuilder::new()
        .with_simple_query("users", "User", true)
        .build();
    schema.security = Some(fraiseql_core::schema::SecurityConfig {
        error_sanitization: Some(fraiseql_core::schema::ErrorSanitizationConfig {
            enabled: sanitised,
            ..fraiseql_core::schema::ErrorSanitizationConfig::default()
        }),
        ..fraiseql_core::schema::SecurityConfig::default()
    });
    let adapter = FailingAdapter::new().fail_with_error(
        fraiseql_test_utils::failing_adapter::FailError::Database {
            message:   format!("relation \"{relation}\" does not exist"),
            sql_state: Some("42P01".to_string()),
        },
    );
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    Box::pin(Server::new(config, schema, Arc::new(adapter), None))
        .await
        .expect("Server::new")
}

/// **Reproduction.** Flight answers a failed read with the executor's error text, and the
/// server's error sanitiser — which `/graphql`, REST and MCP apply — never saw it: the
/// database's own message, internal relation names included, reached the Flight client.
/// Sanitised, the error keeps its kind (so its gRPC status) and loses the text.
#[tokio::test]
async fn a_database_error_over_flight_is_sanitised_as_graphql_sanitises_it() {
    let seam = PolicyGatedExecutor::new(failing_server(true).await.build_app_state());
    let error = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("the adapter fails");
    assert!(
        matches!(error, fraiseql_core::error::FraiseQLError::Database { .. }),
        "the kind, and so the gRPC status, is kept: {error:?}"
    );
    assert!(
        !error.to_string().contains("internal_audit_shadow"),
        "the database's text reached the Flight client: {error}"
    );
}

/// Control: without sanitisation the database's text is passed through — the rig reaches
/// the adapter's error.
#[tokio::test]
async fn an_unsanitised_database_error_over_flight_keeps_its_text() {
    let seam = PolicyGatedExecutor::new(failing_server(false).await.build_app_state());
    let error = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("the adapter fails");
    assert!(error.to_string().contains("internal_audit_shadow"), "{error}");
}

/// A Flight session bound to a tenant runs on that tenant's executor, never the default
/// one: under a tenant registry, a session whose tenant is not registered is refused at
/// dispatch, while a session with no tenant reaches the default executor's adapter.
#[tokio::test]
async fn a_session_bound_to_an_unregistered_tenant_is_refused_not_served_by_default() {
    let state = failing_server(false).await.build_app_state();
    let registry =
        Arc::new(crate::tenancy::registry::TenantExecutorRegistry::new(state.executor.clone()));
    let seam = PolicyGatedExecutor::new(state.with_tenant_registry(registry));

    let mut bound = flight_session_context();
    bound.tenant_id = Some(fraiseql_core::prelude::TenantId::from("tenant-never-registered"));
    let refused = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(bound.clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("an unregistered tenant is refused");
    assert!(
        matches!(refused, fraiseql_core::error::FraiseQLError::Authorization { .. }),
        "refused at dispatch, not run on the default executor: {refused:?}"
    );

    let unbound = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("the default executor's adapter fails");
    assert!(unbound.to_string().contains("internal_audit_shadow"), "{unbound}");
}

/// A Flight session bound to a tenant runs on that tenant's executor: under a tenant
/// registry holding that tenant, its session reaches the tenant's adapter and never the
/// default executor's, while a session with no tenant reaches the default's.
#[tokio::test]
async fn a_flight_session_bound_to_a_tenant_runs_on_that_tenants_executor() {
    let state = failing_server(false).await.build_app_state();
    let registry =
        Arc::new(crate::tenancy::registry::TenantExecutorRegistry::new(state.executor.clone()));
    let tenant = failing_server_naming(false, "tenant_registered_shadow").await.build_app_state();
    registry.upsert("tenant-registered", tenant.executor.load_full());
    let seam = PolicyGatedExecutor::new(state.with_tenant_registry(registry));

    let mut bound = flight_session_context();
    bound.tenant_id = Some(fraiseql_core::prelude::TenantId::from("tenant-registered"));
    let served = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(bound.clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("the tenant's adapter fails");
    assert!(
        served.to_string().contains("tenant_registered_shadow"),
        "ran on the tenant's executor: {served}"
    );
    assert!(
        !served.to_string().contains("internal_audit_shadow"),
        "ran on the default executor: {served}"
    );

    let unbound = seam
        .execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("the default executor's adapter fails");
    assert!(unbound.to_string().contains("internal_audit_shadow"), "{unbound}");
}

/// Flight admits a document through the admission `/graphql` uses, so it refuses the same
/// document with the same refusal: an authorization decision, worded as `/graphql` words
/// it, and counted as `/graphql` counts it.
#[tokio::test]
async fn a_flight_refusal_of_adhoc_text_is_the_one_graphql_gives() {
    let dir = tempfile::tempdir().unwrap();
    let server = persisted_only_server(&dir).await;
    let state = server.build_app_state();
    let graphql =
        crate::trusted_documents::admit(state.trusted_docs.as_deref(), None, Some(ADHOC_DOC))
            .expect_err("`/graphql` refuses ad-hoc text under persisted-only");
    let rejected_before = crate::trusted_documents::rejected_total();
    let seam = PolicyGatedExecutor::new(state);

    let error = seam
        .execute_with_security(
            ADHOC_DOC,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(flight_session_context().clone()),
            &fraiseql_arrow::CallerAddress("192.0.2.1".to_string()),
        )
        .await
        .expect_err("Flight refuses it too");

    assert!(
        matches!(error, fraiseql_core::error::FraiseQLError::Authorization { ref message, .. } if *message == graphql.message),
        "Flight's refusal must be `/graphql`'s ({:?}), got: {error:?}",
        graphql.message
    );
    assert!(
        crate::trusted_documents::rejected_total() > rejected_before,
        "the refusal is counted as a rejected document"
    );
}

/// Each tenant refusal over Flight leaves one record, as `/graphql`'s does: at the step
/// that refused, naming the client the call came from, the principal and the tenant the
/// session asked for. A session its tenant admits leaves none.
#[cfg(feature = "auth")]
mod tenant_records {
    use std::sync::Arc;

    use fraiseql_arrow::{CallerAddress, QueryExecutor};

    use super::{
        PolicyGatedExecutor, failing_server, failing_server_naming, flight_session_context,
    };
    use crate::{
        admission::audit::captured,
        tenancy::registry::{TenantExecutorRegistry, TenantQuota},
    };

    /// The seam over a registry holding tenant `t-flight` under `quota`, with `adjust`
    /// applied to the registry.
    async fn seam(
        quota: TenantQuota,
        adjust: impl FnOnce(&TenantExecutorRegistry),
    ) -> PolicyGatedExecutor {
        let state = failing_server(false).await.build_app_state();
        let registry = TenantExecutorRegistry::new(state.executor.clone());
        let tenant = failing_server_naming(false, "tenant_flight_shadow").await.build_app_state();
        registry.upsert_with_quota("t-flight", tenant.executor.load_full(), quota);
        adjust(&registry);
        PolicyGatedExecutor::new(state.with_tenant_registry(Arc::new(registry)))
    }

    /// Run `{ users { id } }` as a session bound to `tenant`, from `address`.
    async fn run(seam: &PolicyGatedExecutor, tenant: &str, address: &str) -> String {
        let mut bound = flight_session_context();
        bound.tenant_id = Some(fraiseql_core::prelude::TenantId::from(tenant));
        captured::take_entries();
        seam.execute_with_security(
            "{ users { id } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(bound.clone()),
            &CallerAddress(address.to_string()),
        )
        .await
        .expect_err("refused, or failed by the tenant's adapter")
        .to_string()
    }

    /// The one record written, as `(event, step, reason, context)`.
    fn the_record() -> (String, String, Option<String>, Option<String>) {
        let entries = captured::take_entries();
        assert_eq!(entries.len(), 1, "one record: {entries:?}");
        let entry = &entries[0];
        (
            entry.event_type.as_str().to_string(),
            entry.operation.clone(),
            entry.error_message.clone(),
            entry.context.clone(),
        )
    }

    fn refused_at(
        step: &str,
        reason: &str,
        address: &str,
        tenant: &str,
    ) -> (String, String, Option<String>, Option<String>) {
        (
            "admission_refused".to_string(),
            step.to_string(),
            Some(reason.to_string()),
            Some(format!(
                r#"peer_ip="{address}"; tenant="{tenant}"; requested_tenant="{tenant}""#
            )),
        )
    }

    #[tokio::test]
    async fn a_session_bound_to_an_unregistered_tenant_is_recorded_at_dispatch() {
        let seam = seam(TenantQuota::default(), |_| {}).await;
        run(&seam, "t-never-registered", "192.0.2.81").await;
        assert_eq!(
            the_record(),
            refused_at("dispatch", "tenant not served", "192.0.2.81", "t-never-registered")
        );
    }

    #[tokio::test]
    async fn a_session_bound_to_a_suspended_tenant_is_recorded_at_dispatch() {
        let seam =
            seam(TenantQuota::default(), |registry| registry.suspend("t-flight").unwrap()).await;
        run(&seam, "t-flight", "192.0.2.82").await;
        assert_eq!(
            the_record(),
            refused_at("dispatch", "tenant suspended", "192.0.2.82", "t-flight")
        );
    }

    #[tokio::test]
    async fn a_query_over_its_tenants_cost_budget_is_recorded_at_charge() {
        let quota = TenantQuota {
            cost_budget: Some(0),
            ..TenantQuota::default()
        };
        let seam = seam(quota, |_| {}).await;
        run(&seam, "t-flight", "192.0.2.83").await;
        assert_eq!(
            the_record(),
            refused_at("charge", "cost budget exceeded", "192.0.2.83", "t-flight")
        );
    }

    /// A tenant served but over its request rate is refused when dispatched, after its
    /// executor was read: the second of two calls inside the second.
    #[tokio::test]
    async fn a_session_over_its_tenants_request_rate_is_recorded_at_dispatch() {
        let quota = TenantQuota {
            max_requests_per_sec: Some(1),
            ..TenantQuota::default()
        };
        let seam = seam(quota, |_| {}).await;
        let served = run(&seam, "t-flight", "192.0.2.85").await;
        assert!(served.contains("tenant_flight_shadow"), "the first is served: {served}");
        run(&seam, "t-flight", "192.0.2.85").await;
        assert_eq!(
            the_record(),
            refused_at("dispatch", "tenant quota exhausted", "192.0.2.85", "t-flight")
        );
    }

    /// The control: a session its tenant admits reaches the tenant's adapter and is
    /// recorded nowhere.
    #[tokio::test]
    async fn a_session_its_tenant_admits_writes_no_record() {
        let seam = seam(TenantQuota::default(), |_| {}).await;
        let failed = run(&seam, "t-flight", "192.0.2.84").await;
        assert!(failed.contains("tenant_flight_shadow"), "{failed}");
        assert_eq!(captured::take_entries().len(), 0);
    }
}
