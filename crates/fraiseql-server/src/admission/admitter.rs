//! What a transport that holds no [`AppState`](crate::routes::graphql::app_state::AppState)
//! admits its calls through.
//!
//! gRPC is mounted by an embedder, beside the server rather than inside it, so it is lent
//! what admission reads instead of reaching it through the server's state. It holds those
//! parts as one [`Admitter`], and every step it runs is one of admission's own.

use std::sync::Arc;

use fraiseql_core::security::{CostMeter, OidcValidator, SecurityContext};

use super::{AdmissionPolicy, Identified, Origin, Refusal, bearer};
use crate::{
    middleware::ClientAddress, tenancy::registry::TenantExecutorRegistry,
    token_revocation::TokenRevocationManager,
};

/// What admission reads for a transport mounted beside the server: the identity a principal
/// resolves against, the rule a client's address is read by, the token-revocation store,
/// and the registry whose cost budgets a call is charged to.
#[derive(Clone, Default)]
pub struct Admitter {
    #[cfg(feature = "auth")]
    identity:       crate::identity::RequestIdentity,
    client_address: ClientAddress,
    revocation:     Option<Arc<TokenRevocationManager>>,
    cost_budgets:   Option<Arc<TenantExecutorRegistry>>,
}

impl Admitter {
    /// An admitter resolving principals against `identity` and reading a client's address
    /// by `client_address`, with no revocation store and no cost budgets.
    #[must_use]
    pub const fn new(
        #[cfg(feature = "auth")] identity: crate::identity::RequestIdentity,
        client_address: ClientAddress,
    ) -> Self {
        Self {
            #[cfg(feature = "auth")]
            identity,
            client_address,
            revocation: None,
            cost_budgets: None,
        }
    }

    /// Check each validated token against `revocation`.
    #[must_use]
    pub fn with_revocation(mut self, revocation: Option<Arc<TokenRevocationManager>>) -> Self {
        self.revocation = revocation;
        self
    }

    /// Charge each call to the cost budgets `registry` holds for the principal's tenant.
    #[must_use]
    pub fn with_cost_budgets(mut self, registry: Option<Arc<TenantExecutorRegistry>>) -> Self {
        self.cost_budgets = registry;
        self
    }

    /// Whether a registry was lent for cost budgets.
    #[must_use]
    pub const fn has_cost_budgets(&self) -> bool {
        self.cost_budgets.is_some()
    }

    /// The address a call from `peer` with `headers` comes from, by the server's proxy
    /// rule: the one its rate limiter keys on and a refusal's record names.
    #[must_use]
    pub fn client_address(
        &self,
        headers: &axum::http::HeaderMap,
        peer: Option<std::net::IpAddr>,
    ) -> String {
        self.client_address.of(headers, peer)
    }

    /// Whether the registry lent for cost budgets is one a server's requests dispatch
    /// tenants through: the deployment runs the tenancy runtime.
    #[must_use]
    pub fn lent_to_a_tenancy_runtime(&self) -> bool {
        self.cost_budgets.as_ref().is_some_and(|registry| registry.serves_tenants())
    }

    /// Admit a call's bearer `token` from `origin` through admission's bearer step: `validator`
    /// checks it, the revocation store this admitter holds checks its session, and a
    /// refusal is recorded at `step`, naming the principal the token names once it is valid.
    ///
    /// # Errors
    ///
    /// The [`BearerRefusal`](bearer::BearerRefusal), recorded.
    pub async fn authenticate_bearer(
        &self,
        validator: &OidcValidator,
        tenant_claim: &str,
        token: &str,
        origin: &Origin,
        step: &'static str,
    ) -> Result<bearer::Bearer, bearer::BearerRefusal> {
        let check = bearer::BearerCheck {
            validator,
            revocation: self.revocation.as_ref(),
            tenant_claim,
        };
        bearer::authenticate(check, token, origin, bearer::BearerSteps::at(step)).await
    }

    /// Identify a call whose principal the transport authenticated, from the client at
    /// `address`, by `policy`.
    ///
    /// # Errors
    ///
    /// [`Refusal::IdentityDenied`] or [`Refusal::IdentityUnavailable`], recorded.
    pub async fn identify_call(
        &self,
        address: String,
        headers: &axum::http::HeaderMap,
        security_context: Option<SecurityContext>,
        policy: &AdmissionPolicy,
    ) -> Result<Identified, Refusal> {
        super::identify_from(
            super::Sources {
                #[cfg(feature = "auth")]
                identity: &self.identity,
                api_keys: None,
            },
            Origin::new(address, None),
            headers,
            security_context,
            policy,
            None,
        )
        .await
    }

    /// The meter a call is charged to, beside `per_request_max`: the cost budgets of the
    /// principal's tenant, when a registry was lent and holds one. The tenant is the
    /// authenticated principal's claim and nothing else: a tenant named in request metadata
    /// is not one the caller has proved it belongs to, and charging it would let any caller
    /// spend another tenant's window.
    #[must_use]
    pub fn call_cost_meter(
        &self,
        security_context: Option<&SecurityContext>,
    ) -> Option<Arc<dyn CostMeter>> {
        self.cost_budgets.as_ref().zip(security_context).and_then(|(registry, ctx)| {
            let tenant = ctx.tenant_id.as_ref()?;
            crate::tenancy::dispatch::registry_cost_meter(
                registry,
                tenant.0.as_str(),
                Some(ctx.actor_type()),
            )
        })
    }
}
