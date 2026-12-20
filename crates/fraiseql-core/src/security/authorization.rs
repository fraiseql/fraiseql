//! The one reading of an `Authorization` value.
//!
//! Every door that takes a bearer token classifies the value it was sent here, as bytes:
//! absent, a bearer credential, or malformed, and if malformed, why. The rule is the one a
//! header value is read by, [`http::HeaderValue::to_str`]: visible ASCII and horizontal tab
//! only; then [`bearer_credential`]. Each door answers and records what it finds in its own
//! words.

use http::HeaderValue;

use super::bearer_credential;

/// What an `Authorization` value holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorization<'a> {
    /// No value.
    Absent,
    /// A value that is not a bearer credential, and why.
    Malformed(Malformed),
    /// A bearer credential: the token, its surrounding whitespace not part of it.
    Bearer(&'a str),
}

/// Why a value sent is not a bearer credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Malformed {
    /// A byte outside visible ASCII and horizontal tab.
    NotVisibleAscii,
    /// Visible ASCII, but not of the form `Bearer <token>`: another scheme, or an empty
    /// credential.
    NotBearer,
}

/// Classify an `Authorization` value given as bytes.
///
/// The bytes are a header value's, a Flight handshake payload or a gRPC metadata value, and
/// are read by the rule a header value is read by: the bytes a header value holds and reads
/// as text.
#[must_use]
pub fn authorization_bytes(value: Option<&[u8]>) -> Authorization<'_> {
    let Some(bytes) = value else {
        return Authorization::Absent;
    };
    let readable = HeaderValue::from_bytes(bytes).is_ok_and(|value| value.to_str().is_ok());
    match std::str::from_utf8(bytes).ok().filter(|_| readable) {
        None => Authorization::Malformed(Malformed::NotVisibleAscii),
        Some(text) => bearer(text),
    }
}

/// The bearer credential of a value already read as text.
fn bearer(text: &str) -> Authorization<'_> {
    bearer_credential(text)
        .map_or(Authorization::Malformed(Malformed::NotBearer), Authorization::Bearer)
}

#[cfg(test)]
mod tests;
