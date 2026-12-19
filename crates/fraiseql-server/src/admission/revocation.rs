//! The revocation check every transport runs on a bearer token it has validated.
//!
//! [`check_revocation`] is its one definition: the HTTP auth layer, gRPC and
//! [`super::check_revocation`] call it, each naming the step its refusal is recorded at. It
//! asks the store through [`check_claims`], which a stored caller's replay calls too.

use std::sync::Arc;

use fraiseql_core::security::AuthenticatedUser;

use super::{Origin, Refusal, audit};
use crate::{
    middleware::oidc_auth::SessionTokenClaims,
    token_revocation::{TokenRejection, TokenRevocationManager},
};

/// Refuse a validated bearer token whose session has been revoked: by its `jti`, or by a
/// "revoke all sessions" that postdates its `iat`.
///
/// Reads the token's `jti` and `iat` without verifying it again (the caller has already
/// checked its signature, expiry and audience) and, when a revocation manager is present,
/// asks it. With no manager it only reads the two claims. A refusal is recorded once, as
/// [`Refusal::TokenRevoked`] at `step`, from the origin `origin` builds; `origin` runs only
/// for a refused token.
///
/// # Errors
///
/// The manager's [`TokenRejection`]: the token is revoked, lacks the `jti` the manager
/// requires, or the store cannot answer.
pub async fn check_revocation(
    revocation: Option<&Arc<TokenRevocationManager>>,
    user: &AuthenticatedUser,
    token: &str,
    origin: impl FnOnce() -> Origin,
    step: &'static str,
) -> Result<SessionTokenClaims, TokenRejection> {
    // The validator has already checked the token; this only reads the two claims the
    // revocation check needs. Each is read on its own: a claim of an unexpected type
    // counts as absent and leaves the other one readable.
    let claims = jsonwebtoken::dangerous::insecure_decode::<
        serde_json::Map<String, serde_json::Value>,
    >(token)
    .ok()
    .map(|d| d.claims);
    let claim = |name: &str| claims.as_ref().and_then(|c| c.get(name));
    let jti = claim("jti").and_then(serde_json::Value::as_str).map(str::to_owned);
    let iat = claim("iat").and_then(serde_json::Value::as_i64);

    if let Some(revocation) = revocation {
        if let Err(rejection) =
            check_claims(revocation, jti.as_deref(), user.user_id.as_str(), iat).await
        {
            tracing::debug!(
                user_id = %user.user_id,
                ?rejection,
                "Token rejected by revocation check"
            );
            audit::refused(&Refusal::TokenRevoked, &origin(), step, None);
            return Err(rejection);
        }
    }

    Ok(SessionTokenClaims { jti, iat })
}

/// Refuse the session a bearer token's `jti` and `iat` name for subject `sub`: revoked by
/// its `jti`, or by a "revoke all sessions" that postdates its `iat`.
///
/// It is the one revocation check every bearer token passes: a token presented now, through
/// [`check_revocation`], and one stored with deferred work, whose claims were kept when its
/// request was admitted. It records nothing; its caller records a refusal at its own step.
///
/// # Errors
///
/// The manager's [`TokenRejection`]: the session is revoked, the `jti` the manager requires
/// is missing, or the store cannot answer.
pub async fn check_claims(
    revocation: &TokenRevocationManager,
    jti: Option<&str>,
    sub: &str,
    iat: Option<i64>,
) -> Result<(), TokenRejection> {
    revocation.check_token(jti, sub, iat).await
}

#[cfg(test)]
#[path = "revocation_tests.rs"]
mod tests;
