//! What the Arrow Flight service admits a call through.
//!
//! `fraiseql-arrow` cannot depend on this crate, so it holds three seams from
//! `fraiseql-core` and the server hands it these: admission's bearer validation, its
//! revocation check and its admission of a session's user, the ones every other
//! transport's caller passes. Flight records its own refusals, at the same steps and in the
//! same words, so no adapter records one.

use std::sync::Arc;

use fraiseql_core::security::{
    AdmittedCaller, AuthenticatedUser, BearerAdmission, BoxFuture, CallerAdmission, OidcValidator,
    SecurityContext, SecurityError, TokenRevocationCheck, Unresolved,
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

/// The admission Flight runs a session's user through before dispatch: its principal,
/// built from the session token's claims as every transport builds one from a token, and
/// resolved through `identity` when the deployment resolves identities.
pub fn caller_admission(
    #[cfg(feature = "auth")] identity: crate::identity::RequestIdentity,
) -> Arc<dyn CallerAdmission> {
    Arc::new(Caller {
        #[cfg(feature = "auth")]
        identity,
    })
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

/// A session's user admitted as [`super::identify`] admits a request's principal: built
/// from its claims, its identity resolved when `identity` resolves any.
struct Caller {
    #[cfg(feature = "auth")]
    identity: crate::identity::RequestIdentity,
}

impl CallerAdmission for Caller {
    fn admit<'a>(
        &'a self,
        user: &'a AuthenticatedUser,
        tenant_claim: Option<&'a str>,
    ) -> BoxFuture<'a, Result<AdmittedCaller, Unresolved>> {
        Box::pin(async move {
            #[cfg_attr(not(feature = "auth"), allow(unused_mut))]
            // Reason: enrichment needs the `auth` feature
            let mut principal = SecurityContext::from_token_claims(
                user,
                uuid::Uuid::new_v4().to_string(),
                tenant_claim,
            );
            #[cfg(feature = "auth")]
            if !self.identity.is_empty() {
                match crate::identity::resolve_request_identity(
                    &self.identity,
                    Some(&mut principal),
                )
                .await
                {
                    fraiseql_core::security::EnrichmentOutcome::Proceed => {},
                    fraiseql_core::security::EnrichmentOutcome::Denied => {
                        return Err(Unresolved::Denied);
                    },
                    fraiseql_core::security::EnrichmentOutcome::Unavailable => {
                        return Err(Unresolved::Unavailable);
                    },
                }
            }
            Ok(super::admitted(principal))
        })
    }
}
