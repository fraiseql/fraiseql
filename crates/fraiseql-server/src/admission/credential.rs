//! The credential a request presents.
//!
//! [`authorization`] is the one reading of a request's `Authorization` header: every door
//! that takes a bearer token from it classifies the header here, and refuses what it finds
//! as its own wire words it. [`header_secret`] reads a secret header (a service account's,
//! an API key), and [`access_cookie`] the access cookie.

use axum::http::{HeaderMap, HeaderName, header};
pub use fraiseql_core::security::{Authorization, Malformed};

/// Classify the `Authorization` header of `headers`
/// ([`fraiseql_core::security::authorization_bytes`], over its bytes).
///
/// A header is a bearer credential only when its whole value is visible ASCII and of the
/// form `Bearer <token>`. Any other header sent is [`Authorization::Malformed`], so a door
/// refuses it rather than reading the request as one with no credential. Of two headers,
/// the first is read.
#[must_use]
pub fn authorization(headers: &HeaderMap) -> Authorization<'_> {
    fraiseql_core::security::authorization_bytes(
        headers.get(header::AUTHORIZATION).map(axum::http::HeaderValue::as_bytes),
    )
}

/// The secret a request carries on the header `name`: a service-account secret, an API key.
///
/// The first value, as sent. `None` when the header is absent, not visible ASCII, or empty.
/// Each reader strips its own scheme prefix.
#[must_use]
pub fn header_secret<'h>(headers: &'h HeaderMap, name: &HeaderName) -> Option<&'h str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|secret| !secret.is_empty())
}

/// The token in the `__Host-access_token` cookie.
///
/// Read from the first `Cookie` header: the first such pair in it, its RFC 6265 double
/// quotes stripped. An empty value is an empty token. `None` when the first `Cookie` header
/// holds no such pair, or is not visible ASCII.
///
/// The OIDC layer reads it when no `Authorization` header is sent and the mount accepts the
/// cookie, for browser flows where the JWT is stored in an `HttpOnly` cookie inaccessible
/// to client-side script; the rate limiter reads it to key a request on its subject.
#[must_use]
pub fn access_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get(header::COOKIE).and_then(|v| v.to_str().ok()).and_then(|cookies| {
        cookies.split(';').find_map(|part| {
            let part = part.trim();
            part.strip_prefix("__Host-access_token=")
                .map(|v| v.trim_matches('"').to_owned())
        })
    })
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
