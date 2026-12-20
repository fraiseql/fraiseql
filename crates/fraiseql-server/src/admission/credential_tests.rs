//! [`authorization`] against each form an `Authorization` header takes.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use axum::http::{HeaderMap, HeaderValue, header};

use super::{Authorization, authorization};

fn with(value: &[u8]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_bytes(value).unwrap());
    headers
}

#[test]
fn no_header_is_absent() {
    assert_eq!(authorization(&HeaderMap::new()), Authorization::Absent);
}

#[test]
fn a_bearer_credential_is_its_token() {
    assert_eq!(authorization(&with(b"Bearer abc.def ")), Authorization::Bearer("abc.def"));
}

#[test]
fn another_scheme_or_an_empty_credential_is_malformed() {
    for value in [
        &b"Basic dXNlcjpwYXNz"[..],
        b"bearer abc",
        b"Bearer ",
        b"abc",
    ] {
        assert_eq!(authorization(&with(value)), Authorization::Malformed, "{value:?}");
    }
}

/// A value that is not visible ASCII is a header sent, not an absent one: it is malformed,
/// whatever its bytes would read as.
#[test]
fn a_value_that_is_not_visible_ascii_is_malformed() {
    for value in [&b"Bearer t\xf6ken"[..], b"Bearer \xff", b"\x80"] {
        assert_eq!(authorization(&with(value)), Authorization::Malformed, "{value:?}");
    }
}
