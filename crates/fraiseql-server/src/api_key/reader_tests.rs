//! The API key reader against each form its header's value takes.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use axum::http::{HeaderMap, HeaderValue};

use super::{ApiKeyResult, static_key_authenticator};

/// Each form the key header's value takes: the first value only, as sent but for an
/// `ApiKey ` prefix in any case (a `Bearer ` prefix is part of the key), a value that is
/// not visible ASCII or is empty is no key.
#[tokio::test]
async fn each_form_of_the_key_header_is_read_as_sent() {
    let cases: [(&str, Vec<&[u8]>, &str); 12] = [
        ("absent", vec![], "not present"),
        ("empty", vec![b""], "not present"),
        ("the key", vec![b"k3y-static"], "authenticated"),
        ("a trailing space", vec![b"k3y-static "], "invalid"),
        ("an ApiKey prefix", vec![b"ApiKey k3y-static"], "authenticated"),
        ("an ApiKey prefix in lower case", vec![b"apikey k3y-static"], "authenticated"),
        ("a Bearer prefix", vec![b"Bearer k3y-static"], "invalid"),
        ("an ApiKey prefix and nothing after it", vec![b"ApiKey "], "invalid"),
        ("not visible ASCII", vec![b"k3y-static\xf6"], "not present"),
        ("a tab inside", vec![b"k3y\t-static"], "invalid"),
        ("the key, then another value", vec![b"k3y-static", b"wrong"], "authenticated"),
        ("another value, then the key", vec![b"wrong", b"k3y-static"], "invalid"),
    ];
    let keys = static_key_authenticator("k3y-static");
    for (form, values, expected) in cases {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-api-key", HeaderValue::from_bytes(value).unwrap());
        }
        let read = match keys.authenticate(&headers).await {
            ApiKeyResult::Authenticated(_) => "authenticated",
            ApiKeyResult::NotPresent => "not present",
            ApiKeyResult::Invalid => "invalid",
        };
        assert_eq!(read, expected, "{form}");
    }
}
