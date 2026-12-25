//! The bearer step: a presented token validated, its session checked against revocation,
//! and the principal it names.
//!
//! [`validate`] is the one place a request's bearer token is validated. Every transport
//! that admits one goes through it: the HTTP auth layer, the admin and required planes,
//! MCP, gRPC and the storage API through [`authenticate`], the rate limiter's per-user key
//! through [`validate`] alone, and Arrow Flight's handshake through `admission::flight`. A
//! transport maps a [`BearerRefusal`] to its wire.
//!
//! The rate limiter runs before the auth layer and keys a verified caller on its subject. It
//! leaves what it validated in the request ([`Validated`]), and the auth layer admits that
//! instead of validating the token again, so a request is validated once. A refusal is
//! recorded where it is answered, by [`admit_validated`]: a request the limiter refuses is not one
//! the token's refusal is recorded for.

use std::sync::Arc;

use fraiseql_core::security::{AuthenticatedUser, OidcValidator, SecurityError};

use super::{Origin, Refusal, audit, revocation};
use crate::{
    middleware::oidc_auth::SessionTokenClaims,
    token_revocation::{TokenRejection, TokenRevocationManager},
};

/// What a bearer token is checked against: the validator that admits it, the revocation
/// store its session is checked in, and the claim a principal's tenant is read from.
#[derive(Clone, Copy)]
pub struct BearerCheck<'a> {
    /// Signature, issuer, audience and expiry.
    pub validator:    &'a OidcValidator,
    /// The revocation store, when the server checks revocation.
    pub revocation:   Option<&'a Arc<TokenRevocationManager>>,
    /// The claim the principal's tenant is read from, for the record of a refused session.
    pub tenant_claim: &'a str,
}

/// The steps a transport records the bearer step's refusals at: the token's, then its
/// session's.
#[derive(Clone, Copy)]
pub struct BearerSteps {
    /// Where a token that does not validate is recorded.
    pub validate:   &'static str,
    /// Where a valid token whose session has ended is recorded.
    pub revocation: &'static str,
}

impl BearerSteps {
    /// Both refusals recorded at `step`.
    #[must_use]
    pub const fn at(step: &'static str) -> Self {
        Self {
            validate:   step,
            revocation: step,
        }
    }
}

/// A bearer token admitted: the user its validator named, and the session claims the
/// revocation check read.
#[derive(Debug)]
pub struct Bearer {
    /// The validated user.
    pub user:   AuthenticatedUser,
    /// The token's `jti` and `iat`, which a long-lived response checks again.
    pub claims: SessionTokenClaims,
}

/// Why a bearer token is not admitted. Recorded when it is returned.
#[derive(Debug)]
pub enum BearerRefusal {
    /// The token does not validate: expired, or otherwise invalid.
    Token(SecurityError),
    /// The token is valid and its session has ended, or cannot be checked.
    SessionEnded(TokenRejection),
}

impl From<&BearerRefusal> for Refusal {
    fn from(refused: &BearerRefusal) -> Self {
        match refused {
            BearerRefusal::Token(error) => Self::from_token_error(error),
            BearerRefusal::SessionEnded(_) => Self::TokenRevoked,
        }
    }
}

/// What a validator answered for a bearer token, left in the request by the step that
/// asked so a later one does not ask again: the token, the validator that answered, and its
/// answer.
#[derive(Clone)]
pub struct Validated {
    token:     Arc<str>,
    validator: Arc<OidcValidator>,
    answer:    Result<AuthenticatedUser, SecurityError>,
}

impl Validated {
    /// Validate `token` with `validator`, recording nothing.
    pub async fn ask(validator: &Arc<OidcValidator>, token: &str) -> Self {
        Self {
            token:     Arc::from(token),
            validator: Arc::clone(validator),
            answer:    validate(validator, token).await,
        }
    }

    /// `answer`, as `validator` gave it for `token`: a test standing in for the step that
    /// asked.
    #[cfg(all(test, feature = "auth"))]
    pub(crate) fn answered(
        validator: &Arc<OidcValidator>,
        token: &str,
        answer: Result<AuthenticatedUser, SecurityError>,
    ) -> Self {
        Self {
            token: Arc::from(token),
            validator: Arc::clone(validator),
            answer,
        }
    }

    /// The answer, when it is the one `validator` gave for `token`.
    #[must_use]
    pub fn for_token(
        &self,
        validator: &Arc<OidcValidator>,
        token: &str,
    ) -> Option<&Result<AuthenticatedUser, SecurityError>> {
        (Arc::ptr_eq(&self.validator, validator) && &*self.token == token).then_some(&self.answer)
    }

    /// The validated subject, for a token that validated.
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        self.answer.as_ref().ok().map(|user| user.user_id.as_str())
    }
}

/// Validate `token` with `validator`: signature, issuer, audience and expiry. Nothing is
/// recorded: the step that answers the request records its refusal.
///
/// # Errors
///
/// The validator's [`SecurityError`].
pub async fn validate(
    validator: &OidcValidator,
    token: &str,
) -> Result<AuthenticatedUser, SecurityError> {
    validator.validate_token(token).await
}

/// Admit `token` from `origin` by `check`: [`validate`] it, then [`admit_validated`] the
/// answer.
///
/// # Errors
///
/// The [`BearerRefusal`], recorded.
pub async fn authenticate(
    check: BearerCheck<'_>,
    token: &str,
    origin: &Origin,
    steps: BearerSteps,
) -> Result<Bearer, BearerRefusal> {
    let validated = validate(check.validator, token).await;
    admit_validated(check, validated, token, origin, steps).await
}

/// Admit `token`, which the validator in `check` answered `validated` for, from `origin`.
///
/// A token that does not validate is recorded as `origin`'s at `steps.validate`. A valid
/// token whose session has ended, or whose session the store cannot answer for, is
/// recorded at `steps.revocation`, naming the principal the token names.
///
/// # Errors
///
/// The [`BearerRefusal`], recorded.
pub async fn admit_validated(
    check: BearerCheck<'_>,
    validated: Result<AuthenticatedUser, SecurityError>,
    token: &str,
    origin: &Origin,
    steps: BearerSteps,
) -> Result<Bearer, BearerRefusal> {
    let user = validated.map_err(|error| {
        tracing::debug!(error = %error, "Bearer token validation failed");
        audit::refused(&Refusal::from_token_error(&error), origin, steps.validate, None);
        BearerRefusal::Token(error)
    })?;
    let session = || origin.naming_bearer(&user, check.tenant_claim);
    let claims =
        revocation::check_revocation(check.revocation, &user, token, session, steps.revocation)
            .await
            .map_err(BearerRefusal::SessionEnded)?;
    Ok(Bearer { user, claims })
}

/// Whether `validator` admits `token`, recording nothing: a mount that refuses, in its
/// access cookie, the tokens another issuer signs asks this of that issuer's validator.
pub async fn admitted_by(validator: &OidcValidator, token: &str) -> bool {
    validate(validator, token).await.is_ok()
}
