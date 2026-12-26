//! A test rig that stands in for the server's admission.
//!
//! Compiled only with `test-utils` (or in this crate's own tests), which no shipped build
//! turns on: `tools/check-default-build-minimums.sh` proves it, and
//! `tools/check-principal-producers.sh` lists this file as test-only.

use super::{
    AdmittedCaller, AuthenticatedUser, BoxFuture, CallerAdmission, SecurityContext, Unresolved,
};

/// A test rig, not an admission: it admits every user from the claims of its token
/// alone, as [`SecurityContext::from_token_claims`] builds them with the schema's tenant
/// claim.
///
/// It resolves no identity, checks no session and denies no one. A test that needs a
/// denial, an unavailable resolver or a resolved identity writes its own
/// [`CallerAdmission`]. The server's admission is the only one that runs in production.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaimsAdmission;

impl CallerAdmission for ClaimsAdmission {
    fn admit<'a>(
        &'a self,
        user: &'a AuthenticatedUser,
        tenant_claim: Option<&'a str>,
    ) -> BoxFuture<'a, Result<AdmittedCaller, Unresolved>> {
        let caller = AdmittedCaller::for_test(SecurityContext::from_token_claims(
            user,
            "claims-admission".to_string(),
            tenant_claim,
        ));
        Box::pin(async move { Ok(caller) })
    }
}
