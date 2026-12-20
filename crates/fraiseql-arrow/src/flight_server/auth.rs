//! Authentication helpers for Flight service session tokens.

use fraiseql_core::{
    fraiseql_time::{Timestamp, jiff::SignedDuration},
    security::{Authorization, Malformed, SecurityError, authorization_bytes, instant_from_claim},
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use tonic::{Request, Status, metadata::MetadataValue};
use tracing::warn;

use super::{CallRefusal, Credential, SessionSource, SessionTokenClaims};

/// Map security error to gRPC status.
pub fn map_security_error_to_status(error: fraiseql_core::security::SecurityError) -> Status {
    use fraiseql_core::security::SecurityError;

    match error {
        SecurityError::TokenExpired { expired_at } => {
            Status::unauthenticated(format!("Token expired at {expired_at}"))
        },
        SecurityError::InvalidToken => Status::unauthenticated("Invalid token"),
        SecurityError::TokenMissingClaim { claim } => {
            Status::unauthenticated(format!("Token missing claim: {claim}"))
        },
        SecurityError::InvalidTokenAlgorithm { algorithm } => {
            Status::unauthenticated(format!("Invalid token algorithm: {algorithm}"))
        },
        SecurityError::AuthRequired => Status::unauthenticated("Authentication required"),
        _ => Status::unauthenticated(format!("Authentication failed: {error}")),
    }
}

/// The refusal of a session token whose validity has passed: the gate records it as an
/// expired session, every other refusal of a session token as an invalid one.
pub(super) const SESSION_EXPIRED: &str = "Session token expired - perform handshake again";

/// Create a short-lived session token: five minutes, and never past the expiry of the token
/// it was opened with, so a session cannot outlive its source.
///
/// `secret` is the HMAC-SHA256 key, read once at service startup from
/// `FLIGHT_SESSION_SECRET` and cached in [`FraiseQLFlightService::session_secret`].
#[allow(clippy::result_large_err)] // Reason: tonic::Status is inherently large; boxing would add indirection in hot path
pub fn create_session_token(
    user: &fraiseql_core::security::auth_middleware::AuthenticatedUser,
    source: SessionSource,
    secret: &str,
) -> std::result::Result<String, Status> {
    let now = Timestamp::now();
    let exp = (now + SignedDuration::from_mins(5)).min(user.expires_at);

    let claims = SessionTokenClaims {
        sub: user.user_id.0.clone(),
        exp: exp.as_second(),
        iat: now.as_second(),
        scopes: user.scopes.clone(),
        session_type: "flight".to_string(),
        claims: user.extra_claims.clone(),
        source,
    };

    // An empty secret is not a key: it is refused, never used to sign.
    let key = EncodingKey::from_secret(secret.as_bytes())
        .map_err(|e| Status::internal(format!("Flight session secret is not usable: {e}")))?;
    let header = Header::new(Algorithm::HS256);

    encode(&header, &claims, &key)
        .map_err(|e| Status::internal(format!("Failed to create session token: {e}")))
}

/// Validate session token from gRPC request.
///
/// Decodes and verifies HMAC-SHA256 session token, checking:
/// - Signature validity
/// - Expiration timestamp, and the not-before timestamp when the token carries one
/// - Session type ("flight")
///
/// # Arguments
/// * `token` - Session token string from Authorization header
/// * `secret` - HMAC-SHA256 key, cached at service startup in `FraiseQLFlightService`
///
/// # Returns
/// * `Ok((AuthenticatedUser, SessionSource))` - Valid token with user identity, and the token the
///   session was opened with
/// * `Err(Status)` - Invalid token, expired, or malformed
#[allow(clippy::result_large_err)] // Reason: tonic::Status is inherently large; boxing would add indirection in hot path
pub fn validate_session(
    token: &str,
    secret: &str,
) -> std::result::Result<
    (fraiseql_core::security::auth_middleware::AuthenticatedUser, SessionSource),
    Status,
> {
    let key = DecodingKey::from_secret(secret.as_bytes())
        .map_err(|e| Status::internal(format!("Flight session secret is not usable: {e}")))?;
    let mut validation = Validation::new(Algorithm::HS256);
    validation.validate_exp = true; // Check expiration
    // A token is not accepted before its `nbf`; jsonwebtoken checks it only when asked.
    validation.validate_nbf = true;

    // Decode and verify token
    let token_data = decode::<SessionTokenClaims>(token, &key, &validation).map_err(|e| {
        warn!(error = %e, "Session token validation failed");
        match e.kind() {
            jsonwebtoken::errors::ErrorKind::ExpiredSignature => {
                Status::unauthenticated(SESSION_EXPIRED)
            },
            jsonwebtoken::errors::ErrorKind::InvalidSignature => {
                Status::unauthenticated("Invalid session token signature")
            },
            _ => Status::unauthenticated(format!("Invalid session token: {e}")),
        }
    })?;

    let claims = token_data.claims;

    // Verify session type
    if claims.session_type != "flight" {
        return Err(Status::unauthenticated("Invalid session type"));
    }

    // Convert claims back to AuthenticatedUser
    // The rule every bearer's `exp` is read by: one past year 9999 is refused.
    let expires_at = instant_from_claim(claims.exp)
        .ok_or_else(|| map_security_error_to_status(SecurityError::InvalidToken))?;

    Ok((
        fraiseql_core::security::auth_middleware::AuthenticatedUser {
            user_id: fraiseql_core::types::UserId::new(claims.sub),
            scopes: claims.scopes,
            expires_at,
            email: None,
            display_name: None,
            extra_claims: claims.claims,
            // A session the Flight handshake minted.
            provenance: fraiseql_core::security::Provenance::FlightSession,
        },
        claims.source,
    ))
}

/// The session token a call presents in its `authorization` metadata, classified as every
/// `authorization` value is
/// ([`fraiseql_core::security::authorization_bytes`]).
///
/// # Errors
///
/// The refusal to record and the status to answer it with: no `authorization` metadata, a
/// value that is not visible ASCII, or one that is not `Bearer <token>`, each in its own
/// words.
#[allow(clippy::result_large_err)] // Reason: tonic::Status is inherently large; boxing would add indirection in hot path
pub fn extract_session_token<T>(
    request: &Request<T>,
) -> std::result::Result<String, (CallRefusal, Status)> {
    let value = request.metadata().get("authorization").map(MetadataValue::as_encoded_bytes);
    let (refusal, words) = match authorization_bytes(value) {
        Authorization::Bearer(token) => return Ok(token.to_owned()),
        Authorization::Absent => (
            CallRefusal::Absent(Credential::Session),
            "Missing authorization header - perform handshake first",
        ),
        Authorization::Malformed(Malformed::NotVisibleAscii) => (
            CallRefusal::Malformed(Credential::Session),
            "Invalid authorization header encoding",
        ),
        Authorization::Malformed(Malformed::NotBearer) => (
            CallRefusal::Malformed(Credential::Session),
            "Invalid authorization format, expected 'Bearer <token>'",
        ),
    };
    Err((refusal, Status::unauthenticated(words)))
}

#[cfg(test)]
mod not_before_tests;

#[cfg(test)]
mod empty_secret_tests;
#[cfg(test)]
mod exp_bound_tests;
