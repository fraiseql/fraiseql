//! The credential a request presents.
//!
//! [`authorization`] is the one reading of a request's `Authorization` header: every door
//! that takes a bearer token from it classifies the header here, and refuses what it finds
//! as its own wire words it.

use axum::http::{HeaderMap, header};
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

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
