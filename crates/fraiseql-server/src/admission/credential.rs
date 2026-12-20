//! The credential a request presents.
//!
//! [`authorization`] is the one reading of a request's `Authorization` header: every door
//! that takes a bearer token from it classifies the header here, and refuses what it finds
//! as its own wire words it.

use axum::http::{HeaderMap, header};

/// What a request's `Authorization` header holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorization<'a> {
    /// No `Authorization` header.
    Absent,
    /// An `Authorization` header that is not a bearer credential: another scheme, an empty
    /// credential, or a value that is not visible ASCII.
    Malformed,
    /// A bearer credential: the token, its surrounding whitespace not part of it.
    Bearer(&'a str),
}

/// Classify the `Authorization` header of `headers`.
///
/// A header is a bearer credential only when its whole value is visible ASCII and of the
/// form `Bearer <token>` ([`bearer_credential`](fraiseql_core::security::bearer_credential)).
/// Any other header sent is [`Authorization::Malformed`], so a door refuses it rather than
/// reading the request as one with no credential.
#[must_use]
pub fn authorization(headers: &HeaderMap) -> Authorization<'_> {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return Authorization::Absent;
    };
    value
        .to_str()
        .ok()
        .and_then(fraiseql_core::security::bearer_credential)
        .map_or(Authorization::Malformed, Authorization::Bearer)
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
