//! #954 — the policy seam the Flight GraphQL path executes through.
//!
//! The Flight `do_get` GraphQL path and the `do_exchange` `Query` arm both run
//! through a [`QueryExecutor`]. Attaching a **bare** executor would make Flight the
//! one transport that skips tenant resolution, the suspended-tenant gate, per-tenant
//! concurrency/RPS/cost quotas and trusted documents. Those are not executor-level
//! concerns: they live in `AppState`, which the executor does not have.
//!
//! [`PolicyGatedExecutor`] is what the server mounts instead. It runs the same
//! chokepoint sequence the HTTP handler runs, in the same order, from the same
//! functions — trusted documents → tenant resolution → dispatch (suspension +
//! quotas) → cost charge → execute — so a policy that changes for HTTP changes for
//! Flight, rather than being reimplemented here and drifting.
//!
//! The executor-level floors (#379 GATE-1 depth/complexity from `[validation]`, and
//! `[security.cost_budget] per_request_max`) still apply beneath this; they are the
//! floor, not the policy.

use std::sync::Arc;

use async_trait::async_trait;
use fraiseql_arrow::{CallerAddress, QueryExecutor};
use fraiseql_core::security::SecurityContext;
use http::HeaderMap;

use crate::{
    admission::{Origin, Refusal, Tenant},
    routes::graphql::{app_state::AppState, handler::stages, tenant_dispatch},
};

/// A [`QueryExecutor`] that enforces the transport-independent policy before it
/// executes anything.
pub struct PolicyGatedExecutor {
    /// The full request-handling state: tenant registry, trusted-document store,
    /// per-tenant executors and quotas.
    state: AppState,
}

impl PolicyGatedExecutor {
    /// Wrap `state` as the Flight service's executor.
    #[must_use]
    pub const fn new(state: AppState) -> Self {
        Self { state }
    }
}

/// An admission refusal, in the Flight protocol's error channel: the error it carries, which
/// keeps its class. Admission recorded it when it refused.
fn admission_refusal(refusal: Refusal) -> fraiseql_core::error::FraiseQLError {
    match refusal {
        Refusal::Tenant(error) | Refusal::Dispatch(error) | Refusal::Cost(error) => error,
        // Tenant admission refuses with none of the others.
        other => fraiseql_core::error::FraiseQLError::internal(other.audit_reason()),
    }
}

/// A trusted-document refusal, in the Flight protocol's error channel, keeping its class:
/// a forbidden document is an authorization decision (gRPC `PERMISSION_DENIED`), not a
/// fault a client should retry; a store that cannot answer is the server's (`INTERNAL`).
fn trusted_document_refusal(
    refusal: crate::error::GraphQLError,
) -> fraiseql_core::error::FraiseQLError {
    use crate::error::ErrorCode;
    match refusal.code {
        ErrorCode::ForbiddenQuery => fraiseql_core::error::FraiseQLError::Authorization {
            message:  refusal.message,
            resource: None,
            action:   None,
        },
        ErrorCode::InternalServerError => {
            fraiseql_core::error::FraiseQLError::internal(refusal.message)
        },
        // An unknown document id or a request with no text: the request is wrong as sent.
        _ => fraiseql_core::error::FraiseQLError::validation(refusal.message),
    }
}

// Reason: QueryExecutor is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait]
impl QueryExecutor for PolicyGatedExecutor {
    /// # Errors
    ///
    /// Returns the refusal as a `String` — the Flight protocol's error channel — for
    /// a document the trusted-document store forbids, one the introspection policy
    /// or a structural limit refuses (with `/graphql`'s message), a tenant that cannot be
    /// resolved, one that is suspended or unregistered, an exhausted quota, or an
    /// over-budget request. Only a request that passes all of them is executed.
    async fn execute_with_security(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
        security_context: &SecurityContext,
        caller: &CallerAddress,
    ) -> Result<serde_json::Value, fraiseql_core::error::FraiseQLError> {
        // 1. Trusted documents / `persisted_queries_only`. Flight carries no `documentId`, so every
        //    Flight GraphQL request is ad-hoc text by construction — which is exactly what a store
        //    in strict mode must refuse. Passing `None` as the document ID is not a shortcut: it is
        //    the honest statement that this transport has no persisted-document channel. Admitted
        //    through the admission `/graphql` uses, so the refusal is the same one, worded and
        //    counted as `/graphql` words and counts it.
        crate::trusted_documents::admit(self.state.trusted_docs.as_deref(), None, Some(query))
            .map_err(trusted_document_refusal)?;

        // 1b. The introspection policy and (after 2.) the structural limits, asked through the
        //     functions `/graphql` asks, so a document one transport refuses the other refuses
        //     with the same message. Flight has no peer address here, so the per-peer budget for
        //     repeated failures, which is HTTP's, does not apply.
        if let Some(detail) =
            stages::introspection_refusal(&self.state, query, Some(security_context))
        {
            return Err(fraiseql_core::error::FraiseQLError::Authorization {
                message:  detail,
                resource: None,
                action:   None,
            });
        }

        // 2. Tenant resolution, through the seam MCP and HTTP use (#858), before the structural
        //    limits, which score the document against the tenant's schema. Flight has no HTTP
        //    headers at this point, so resolution rests on the session's `SecurityContext` alone;
        //    when the schema declares RLS the resolver is strict and an unresolvable tenant is
        //    refused rather than defaulted. The lookup charges none of the tenant's quotas.
        //    Admitted as `/graphql` admits a tenant, so each refusal here and below is recorded as
        //    `/graphql` records it, as from the client the call came from.
        let origin = Origin::new(caller.0.clone(), Some(security_context));
        let tenant = Tenant::of(&self.state, Some(security_context), &HeaderMap::new(), origin)
            .map_err(admission_refusal)?;
        let tenant_key = tenant.key();
        let scored_by = tenant.executor(&self.state).map_err(admission_refusal)?;
        stages::document_refusal(&self.state, &scored_by, query, variables, None)
            .map_err(|refusal| fraiseql_core::error::FraiseQLError::validation(refusal.message))?;
        drop(scored_by);

        // 3. Dispatch: the suspended-tenant gate and per-tenant concurrency/RPS quotas. `dispatch`
        //    holds the concurrency permit for the rest of this call and releases it on drop. An
        //    unregistered key errors here — never a silent fallback to the default executor, which
        //    would serve another tenant's data.
        let dispatch = tenant.dispatch(&self.state).map_err(admission_refusal)?;
        let executor = &dispatch.executor;

        // 4. Per-tenant cost budget, charged at the same chokepoint as the other quotas and from
        //    the same estimate.
        let estimated_cost = tenant_dispatch::estimate_request_cost(query, variables, executor);
        tenant
            .charge(&self.state, Some(security_context), estimated_cost)
            .map_err(admission_refusal)?;

        // 5. Execute on the *tenant's* executor, not the default one. The error goes out through
        //    the server's sanitiser, as `/graphql`'s does: Flight hands its text to the client, and
        //    the kind (so the gRPC status) is kept. It runs in the request's locale (#1512): with
        //    no headers and no argument channel, that is the identity's (an `enrichment` source) or
        //    the default. For the same reason a `source = "header"` session variable is unset here,
        //    as for a request that sent no such header (#1520).
        let scope = crate::request_scope::RequestScope::resolve(
            executor.public_schema(),
            None,
            None,
            Some(security_context),
        )?;
        let request_reads = tenant_dispatch::admitted_request_read_meter(
            &self.state,
            tenant_key,
            Some(security_context),
            estimated_cost,
        );
        Box::pin(crate::request_scope::scoped(
            scope,
            request_reads,
            executor.execute_with_security(query, variables, security_context),
        ))
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "Flight GraphQL execution failed");
            self.state.error_sanitizer.sanitize_error(e)
        })
    }
}

/// Build the Flight service's policy-gated executor from a server's state.
///
/// This is the wiring #954 exists for: the shipped binary attaches **this**, and
/// never a bare executor.
pub(crate) fn policy_gated_executor(state: AppState) -> Arc<dyn QueryExecutor> {
    Arc::new(PolicyGatedExecutor::new(state))
}
