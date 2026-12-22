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

/// The headers other than `Authorization` and `Cookie` that a credential is read from: the
/// service-account header, always, and the API-key header `state` is configured with.
#[must_use]
pub fn secret_headers(state: &crate::routes::graphql::AppState) -> Vec<HeaderName> {
    SecretHeaders::of(state).as_slice().to_vec()
}

/// [`secret_headers`], held without a heap allocation: a deployment names at most two, so
/// a request that reads them per request pays no allocation for it. Kept only beside a
/// state that no longer changes (the REST router's own copy of it), and otherwise read
/// from the state each time: `api_key_authenticator` is a public field, and a set kept
/// from an earlier value would answer a read carrying the new header `public`.
#[derive(Debug, Clone)]
pub(crate) struct SecretHeaders {
    names: [HeaderName; 2],
    len:   usize,
}

impl SecretHeaders {
    /// The secret headers `state` is configured with.
    pub(crate) fn of(state: &crate::routes::graphql::AppState) -> Self {
        let service_account = crate::service_account::SERVICE_ACCOUNT_HEADER;
        match &state.api_key_authenticator {
            Some(keys) if *keys.header_name() != service_account => Self {
                names: [service_account, keys.header_name().clone()],
                len:   2,
            },
            _ => Self {
                names: [
                    service_account,
                    crate::service_account::SERVICE_ACCOUNT_HEADER,
                ],
                len:   1,
            },
        }
    }

    /// The headers, the service-account header first.
    pub(crate) fn as_slice(&self) -> &[HeaderName] {
        &self.names[..self.len]
    }
}

/// Whether `headers` present a credential, valid or not: an `Authorization` header, a
/// `Cookie` header, or one of `secret_headers` ([`secret_headers`]).
#[must_use]
pub fn presented(headers: &HeaderMap, secret_headers: &[HeaderName]) -> bool {
    [header::AUTHORIZATION, header::COOKIE]
        .iter()
        .chain(secret_headers)
        .any(|name| headers.contains_key(name))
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
/// Read from every `Cookie` header, in order, as one list of pairs (an HTTP/2 client may
/// send each pair in its own header): the first such pair whose value, its RFC 6265 double
/// quotes stripped, is not empty. An empty value counts as no pair, and a `Cookie` header
/// that is not visible ASCII holds none. `None` when no header holds such a pair.
///
/// The OIDC layer reads it when no `Authorization` header is sent and the mount accepts the
/// cookie, for browser flows where the JWT is stored in an `HttpOnly` cookie inaccessible
/// to client-side script; the rate limiter reads it to key a request on its subject.
#[must_use]
pub fn access_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .into_iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|part| part.trim().strip_prefix("__Host-access_token="))
        .map(|value| value.trim_matches('"'))
        .find(|token| !token.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
