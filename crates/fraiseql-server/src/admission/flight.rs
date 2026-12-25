//! What the Arrow Flight service admits a call through.
//!
//! `fraiseql-arrow` cannot depend on this crate, so it holds three seams from
//! `fraiseql-core` and the server hands it these: admission's bearer validation, its
//! revocation check and its identity resolution, the ones every other transport's caller
//! passes. Flight records its own refusals, at the same steps and in the same words, so no
//! adapter records one.

use std::sync::Arc;

use fraiseql_core::security::{
    AuthenticatedUser, BearerAdmission, BoxFuture, OidcValidator, SecurityError,
    TokenRevocationCheck,
};

use crate::token_revocation::TokenRevocationManager;

/// The validation Flight's handshake admits a bearer token by: admission's bearer step,
/// with `validator`.
pub fn bearer_admission(validator: Arc<OidcValidator>) -> Arc<dyn BearerAdmission> {
    Arc::new(Bearer(validator))
}

/// The revocation check Flight consults for a token it has validated.
pub fn revocation_check(manager: Arc<TokenRevocationManager>) -> Arc<dyn TokenRevocationCheck> {
    Arc::new(Revocation(manager))
}

/// The identity resolution Flight runs a session's principal through before dispatch.
#[cfg(feature = "auth")]
pub fn identity_enricher(
    identity: crate::identity::RequestIdentity,
) -> Arc<dyn fraiseql_core::security::IdentityEnricher> {
    Arc::new(Identity(identity))
}

/// A token's validation through [`super::bearer::validate`].
struct Bearer(Arc<OidcValidator>);

impl BearerAdmission for Bearer {
    fn validate<'a>(
        &'a self,
        token: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, SecurityError>> {
        Box::pin(super::bearer::validate(&self.0, token))
    }
}

/// The store's verdict through [`super::revocation::check_claims`], worded as the HTTP
/// transports word it.
struct Revocation(Arc<TokenRevocationManager>);

impl TokenRevocationCheck for Revocation {
    fn check<'a>(
        &'a self,
        jti: Option<&'a str>,
        sub: &'a str,
        iat: Option<i64>,
    ) -> BoxFuture<'a, Result<(), &'static str>> {
        Box::pin(async move {
            super::revocation::check_claims(&self.0, jti, sub, iat)
                .await
                .map_err(|rejection| rejection.reason())
        })
    }
}

/// The resolver's answer for a principal, merged into it on success, as
/// [`super::identify`]'s enrichment step resolves a request's.
#[cfg(feature = "auth")]
struct Identity(crate::identity::RequestIdentity);

#[cfg(feature = "auth")]
impl fraiseql_core::security::IdentityEnricher for Identity {
    fn enrich<'a>(
        &'a self,
        ctx: &'a mut fraiseql_core::security::SecurityContext,
    ) -> BoxFuture<'a, fraiseql_core::security::EnrichmentOutcome> {
        Box::pin(crate::identity::resolve_request_identity(&self.0, Some(ctx)))
    }
}
