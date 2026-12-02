//! HTTP surface for local email + password authentication (#367).
//!
//! [`LocalPasswordAuthenticator`] shipped signup, login and the full password-reset
//! flow as **library methods with no route**: nothing in the server mounted them, so
//! an operator who configured local passwords got a schema and no way to use it.
//! These handlers close that gap.
//!
//! Mounted routes:
//!
//! - `POST /auth/v1/password/signup` — create an account, return session tokens.
//! - `POST /auth/v1/password/login` — verify credentials, return session tokens.
//! - `POST /auth/v1/password/reset` — start a reset. Always 202, never enumerable.
//! - `POST /auth/v1/password/reset/confirm` — redeem the token and set a new password.
//! - `POST /auth/v1/email/verify/start` — mail a verification link to the caller's own address.
//! - `POST /auth/v1/email/verify/confirm` — redeem it, promoting the account to verified (#945).
//!
//! The two verification routes form their own group
//! ([`email_verification_routes`]) mounted by `[auth.local] email_verification`, and
//! are the only routes here that require an authenticated caller: both act on the
//! account the session was minted for, the [`SessionSubject`] the server's authentication
//! layer resolves, revocation included, rather than one read from the request body.
//!
//! # Security
//!
//! - The reset-start response is a constant `202 Accepted` whether or not the address has an
//!   account (the underlying call is already non-enumerable and constant-cost).
//! - Every route here must be per-client rate-limited: password verification is deliberately
//!   expensive (Argon2id), so an unthrottled endpoint is both a credential-stuffing surface and a
//!   `CPU` `DoS`. The server does it with one configured rule per route (`[security.rate_limiting]
//!   auth_password_*`) and passes `rate_limiter: None`; a caller mounting these routes itself
//!   passes `Some` limiter it has sized, and every route spends from that one bucket.
//! - Failed logins return one generic message; the specific reason is audit-logged only.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    extract::{ConnectInfo, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;

use super::{LocalPasswordAuthenticator, VerifiedPassword};
use crate::{
    audit::logger::{AuditEventType, SecretType, get_audit_logger},
    error::AuthError,
    rate_limiting::KeyedRateLimiter,
    session::{SessionStore, unix_now},
    session_subject::SessionSubject,
};

/// Session lifetime granted by a successful password signup/login (1 hour), matching
/// the OTP and MFA flows.
const SESSION_TTL_SECS: u64 = 3_600;

/// Axum state for the local-password routes.
#[derive(Clone)]
pub struct LocalPasswordRouteState {
    /// The authenticator (owns the credential store and the reset flow).
    pub authenticator:   Arc<LocalPasswordAuthenticator>,
    /// Session store issuing tokens after a successful signup/login.
    pub session_store:   Arc<dyn SessionStore>,
    /// In-handler per-IP limiter, shared by every route and sized by the caller, or
    /// `None` when something in front of the routes limits each one — the server's
    /// configured rules do. Two limiters on one route meant the stricter one silently
    /// overrode the operator's setting.
    pub rate_limiter:    Option<Arc<KeyedRateLimiter>>,
    /// Cookie transport (`[auth.session] transport = "cookie"`): the session goes in
    /// `HttpOnly` cookies and no body carries a token. `None` answers with the tokens as
    /// `JSON`.
    pub session_cookies: Option<crate::SessionCookies>,
}

/// Body of `POST /auth/v1/password/signup` and `/login`.
#[derive(Debug, Deserialize)]
pub struct CredentialsRequest {
    /// Email address (the account identity).
    pub email:    String,
    /// Plaintext password. Never logged, never persisted — only its Argon2id hash is.
    pub password: String,
}

/// Body of `POST /auth/v1/password/reset`.
#[derive(Debug, Deserialize)]
pub struct ResetStartRequest {
    /// Address to send the reset link to.
    pub email: String,
}

/// Body of `POST /auth/v1/password/reset/confirm`.
#[derive(Debug, Deserialize)]
pub struct ResetConfirmRequest {
    /// The opaque token from the reset link.
    pub token:        String,
    /// The new password.
    pub new_password: String,
}

/// Build the local-password route group.
#[allow(clippy::missing_panics_doc)] // Reason: infallible — no path capture syntax to reject
pub fn local_password_routes(state: Arc<LocalPasswordRouteState>) -> Router {
    Router::new()
        .route("/auth/v1/password/signup", post(password_signup))
        .route("/auth/v1/password/login", post(password_login))
        .route("/auth/v1/password/reset", post(password_reset_start))
        .route("/auth/v1/password/reset/confirm", post(password_reset_confirm))
        .with_state(state)
}

fn json_error(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(serde_json::json!({ "error": error, "message": message }))).into_response()
}

/// Enforce the per-IP budget, keyed on the transport peer only — never an
/// attacker-spoofable forwarded header.
fn rate_limit(state: &LocalPasswordRouteState, addr: SocketAddr, op: &str) -> Option<Response> {
    let limiter = state.rate_limiter.as_ref()?;
    let client_ip = addr.ip().to_string();
    if limiter.check(&client_ip).is_ok() {
        return None;
    }
    let retry_after = limiter.clone_config().window_secs;
    get_audit_logger().log_failure(
        AuditEventType::AuthFailure,
        SecretType::SessionToken,
        None,
        op,
        "rate limited",
    );
    Some(
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, retry_after.to_string())],
            Json(serde_json::json!({
                "error":   "rate_limited",
                "message": "Too many attempts; please retry later"
            })),
        )
            .into_response(),
    )
}

/// What a session is issued on.
enum SignIn<'a> {
    /// An account just created.
    SignedUp(&'a str),
    /// A password just checked.
    Password(&'a VerifiedPassword),
}

/// Issue a session for `sign_in`, or render the failure.
async fn issue_session(state: &LocalPasswordRouteState, sign_in: SignIn<'_>) -> Response {
    let Ok(now) = unix_now() else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "internal error");
    };
    let expires_at = now + SESSION_TTL_SECS;
    let (user_id, minted) = match sign_in {
        SignIn::SignedUp(user_id) => {
            (user_id, state.session_store.create_session(user_id, expires_at).await)
        },
        SignIn::Password(verified) => (
            verified.user_id(),
            state.session_store.create_session_for_password(verified, expires_at).await,
        ),
    };
    match minted {
        Ok(tokens) => {
            get_audit_logger().log_success(
                AuditEventType::AuthSuccess,
                SecretType::SessionToken,
                Some(user_id.to_string()),
                "local_password",
            );
            crate::session_cookies::session_response(state.session_cookies.as_ref(), tokens)
        },
        Err(AuthError::InvalidCredentials) => {
            get_audit_logger().log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                Some(user_id.to_string()),
                "password_login",
                "credential changed after the password check",
            );
            json_error(StatusCode::UNAUTHORIZED, "invalid_credentials", "invalid email or password")
        },
        Err(e) => {
            if let Some(resp) = crate::totp_mfa::second_factor_response(&e) {
                return resp;
            }
            tracing::error!(error = %e, "session creation failed after local-password auth");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "session_failed",
                "session could not be created",
            )
        },
    }
}

/// `POST /auth/v1/password/signup`
///
/// Creates a local credential for `email` and returns session tokens.
///
/// # Errors
///
/// `409` when the email already has a local credential, `422` when the password
/// fails the policy, `429` when rate-limited.
pub async fn password_signup(
    State(state): State<Arc<LocalPasswordRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<CredentialsRequest>,
) -> Response {
    if let Some(limited) = rate_limit(&state, addr, "password_signup") {
        return limited;
    }
    match state.authenticator.signup(&req.email, &req.password).await {
        Ok(user_id) => issue_session(&state, SignIn::SignedUp(&user_id)).await,
        Err(e @ AuthError::InvalidRegistration { .. }) => {
            json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_registration", &e.to_string())
        },
        // A duplicate signup is the one case where the specific reason is safe
        // to return: the caller supplied the address, so it discloses nothing
        // they did not already know.
        Err(AuthError::EmailAlreadyRegistered) => json_error(
            StatusCode::CONFLICT,
            "already_registered",
            "that email already has a password credential",
        ),
        Err(e) => {
            tracing::error!(error = %e, "local-password signup failed");
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "signup_failed", "signup failed")
        },
    }
}

/// `POST /auth/v1/password/login`
///
/// Verifies the credentials and returns session tokens.
///
/// # Errors
///
/// `401` for any authentication failure (one generic message — an unknown account
/// and a wrong password are indistinguishable), `429` when rate-limited.
pub async fn password_login(
    State(state): State<Arc<LocalPasswordRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<CredentialsRequest>,
) -> Response {
    if let Some(limited) = rate_limit(&state, addr, "password_login") {
        return limited;
    }
    match state.authenticator.login(&req.email, &req.password).await {
        Ok(verified) => issue_session(&state, SignIn::Password(&verified)).await,
        Err(e) => {
            get_audit_logger().log_failure(
                AuditEventType::AuthFailure,
                SecretType::SessionToken,
                None,
                "password_login",
                &e.to_string(),
            );
            json_error(StatusCode::UNAUTHORIZED, "invalid_credentials", "invalid email or password")
        },
    }
}

/// `POST /auth/v1/password/reset`
///
/// Starts a password reset. **Always** `202 Accepted`: the response neither
/// confirms nor denies that an account exists.
///
/// # Errors
///
/// `429` when rate-limited. Infrastructure failures are logged and still return
/// `202` — surfacing them would make the endpoint enumerable by error shape.
pub async fn password_reset_start(
    State(state): State<Arc<LocalPasswordRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<ResetStartRequest>,
) -> Response {
    if let Some(limited) = rate_limit(&state, addr, "password_reset_start") {
        return limited;
    }
    if let Err(e) = state.authenticator.start_password_reset(&req.email).await {
        tracing::error!(error = %e, "password reset start failed");
    }
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "message": "If that address has an account, a reset link has been sent."
        })),
    )
        .into_response()
}

/// `POST /auth/v1/password/reset/confirm`
///
/// Redeems a reset token and sets the new password, revoking outstanding sessions.
///
/// # Errors
///
/// `422` for an invalid, expired or already-used token, or a password that fails
/// the policy; `429` when rate-limited.
pub async fn password_reset_confirm(
    State(state): State<Arc<LocalPasswordRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(req): Json<ResetConfirmRequest>,
) -> Response {
    if let Some(limited) = rate_limit(&state, addr, "password_reset_confirm") {
        return limited;
    }
    match state.authenticator.confirm_password_reset(&req.token, &req.new_password).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({ "message": "Password updated." })))
            .into_response(),
        Err(e @ AuthError::InvalidRegistration { .. }) => {
            json_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_password", &e.to_string())
        },
        Err(e @ AuthError::InvalidToken { .. }) => {
            get_audit_logger().log_failure(
                AuditEventType::AuthFailure,
                SecretType::CsrfToken,
                None,
                "password_reset_confirm",
                &e.to_string(),
            );
            json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_token",
                "invalid, expired, or already-used reset token",
            )
        },
        // Nothing was changed and the link is unspent: a server error, not a bad link.
        Err(e) => {
            tracing::error!(error = %e, "password reset could not be carried out");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "reset_failed",
                "the password could not be reset; the link can be used again",
            )
        },
    }
}

// ─── Email verification (#945) ────────────────────────────────────────────────

/// Axum state for the email-verification routes.
///
/// Separate from [`LocalPasswordRouteState`] because the group mounts on its own
/// `[auth.local] email_verification` switch, behind the server's authentication layer:
/// it acts on *who* is calling, the [`SessionSubject`] that layer resolves.
#[derive(Clone)]
pub struct EmailVerificationRouteState {
    /// The authenticator (owns the verification token store and the promotion gate).
    pub authenticator: Arc<LocalPasswordAuthenticator>,
    /// In-handler per-IP limiter sized by the caller, or `None` when something in front
    /// of the routes limits them; see [`LocalPasswordRouteState::rate_limiter`].
    pub rate_limiter:  Option<Arc<KeyedRateLimiter>>,
}

/// Body of `POST /auth/v1/email/verify/confirm`.
#[derive(Debug, Deserialize)]
pub struct EmailVerifyConfirmRequest {
    /// The opaque token from the verification link.
    pub token: String,
}

/// Build the email-verification route group.
#[allow(clippy::missing_panics_doc)] // Reason: infallible — no path capture syntax to reject
pub fn email_verification_routes(state: Arc<EmailVerificationRouteState>) -> Router {
    Router::new()
        .route("/auth/v1/email/verify/start", post(email_verify_start))
        .route("/auth/v1/email/verify/confirm", post(email_verify_confirm))
        .with_state(state)
}

/// Enforce the per-IP budget for the verification group.
fn verify_rate_limit(
    state: &EmailVerificationRouteState,
    addr: SocketAddr,
    op: &str,
) -> Option<Response> {
    let limiter = state.rate_limiter.as_ref()?;
    let client_ip = addr.ip().to_string();
    if limiter.check(&client_ip).is_ok() {
        return None;
    }
    let retry_after = limiter.clone_config().window_secs;
    get_audit_logger().log_failure(
        AuditEventType::AuthFailure,
        SecretType::SessionToken,
        None,
        op,
        "rate limited",
    );
    Some(
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(axum::http::header::RETRY_AFTER, retry_after.to_string())],
            Json(serde_json::json!({
                "error":   "rate_limited",
                "message": "Too many attempts; please retry later"
            })),
        )
            .into_response(),
    )
}

/// The caller's account, or the `401` for a request the authentication layer resolved to
/// no one. A group mounted without that layer refuses every request this way.
// Reason: the boxed `Response` keeps the Err variant small (clippy::result_large_err).
fn caller(
    subject: Option<axum::Extension<SessionSubject>>,
    op: &str,
) -> Result<String, Box<Response>> {
    subject.map(|axum::Extension(SessionSubject(user_id))| user_id).ok_or_else(|| {
        get_audit_logger().log_failure(
            AuditEventType::AuthFailure,
            SecretType::SessionToken,
            None,
            op,
            "no authenticated session",
        );
        Box::new(
            (
                StatusCode::UNAUTHORIZED,
                [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
                Json(serde_json::json!({
                    "error":   "unauthenticated",
                    "message": "a valid session is required"
                })),
            )
                .into_response(),
        )
    })
}

/// `POST /auth/v1/email/verify/start`
///
/// Mails a verification link to the address the caller's own local identity claims.
/// The address is never taken from the request, so this cannot aim a mail at an
/// address the account does not already claim.
///
/// **Always** `202 Accepted` for an authenticated caller: an account with no local
/// identity, one already verified, and one that was just sent a link are
/// indistinguishable.
///
/// # Errors
///
/// `401` without a valid session, `429` when rate-limited. Infrastructure failures
/// are logged and still return `202`.
pub async fn email_verify_start(
    State(state): State<Arc<EmailVerificationRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    subject: Option<axum::Extension<SessionSubject>>,
) -> Response {
    if let Some(limited) = verify_rate_limit(&state, addr, "email_verify_start") {
        return limited;
    }
    let user_id = match caller(subject, "email_verify_start") {
        Ok(user_id) => user_id,
        Err(unauthorized) => return *unauthorized,
    };
    if let Err(e) = state.authenticator.start_email_verification(&user_id).await {
        tracing::error!(error = %e, "email verification start failed");
    }
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "message": "If this account has an unverified address, a verification link has been \
                        sent to it."
        })),
    )
        .into_response()
}

/// `POST /auth/v1/email/verify/confirm`
///
/// Redeems a verification token **for the calling account**. Both halves are
/// required: the token proves control of the mailbox, the session proves ownership
/// of the account. A token issued to a different account is rejected exactly like a
/// forged one.
///
/// # Errors
///
/// `401` without a valid session; `409` when the address is already verified on
/// another account (the merge refusal, #945); `422` for an invalid, expired or
/// already-used token; `429` when rate-limited.
pub async fn email_verify_confirm(
    State(state): State<Arc<EmailVerificationRouteState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    subject: Option<axum::Extension<SessionSubject>>,
    Json(req): Json<EmailVerifyConfirmRequest>,
) -> Response {
    if let Some(limited) = verify_rate_limit(&state, addr, "email_verify_confirm") {
        return limited;
    }
    let user_id = match caller(subject, "email_verify_confirm") {
        Ok(user_id) => user_id,
        Err(unauthorized) => return *unauthorized,
    };
    match state.authenticator.confirm_email_verification(&user_id, &req.token).await {
        Ok(verified) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "verified": true,
                "email":    verified.email,
                "user_id":  verified.user_id,
            })),
        )
            .into_response(),
        // Reporting this plainly is safe: reaching it required proving control of the
        // address, so it discloses nothing the caller had not already established.
        Err(e @ AuthError::EmailClaimedByAnotherAccount) => {
            json_error(StatusCode::CONFLICT, "email_claimed_by_another_account", &e.to_string())
        },
        Err(e) => {
            get_audit_logger().log_failure(
                AuditEventType::AuthFailure,
                SecretType::CsrfToken,
                Some(user_id),
                "email_verify_confirm",
                &e.to_string(),
            );
            json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_token",
                "invalid, expired, or already-used verification token",
            )
        },
    }
}

#[cfg(test)]
mod routes_tests;

#[cfg(test)]
#[path = "limiter_tests.rs"]
mod limiter_tests;
