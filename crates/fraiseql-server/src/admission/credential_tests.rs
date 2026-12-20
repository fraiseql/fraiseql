//! [`authorization`] against each form an `Authorization` header takes.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

use super::{Authorization, Malformed, authorization};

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
        assert_eq!(
            authorization(&with(value)),
            Authorization::Malformed(Malformed::NotBearer),
            "{value:?}"
        );
    }
}

/// A value that is not visible ASCII is a header sent, not an absent one: it is malformed,
/// whatever its bytes would read as.
#[test]
fn a_value_that_is_not_visible_ascii_is_malformed() {
    for value in [&b"Bearer t\xf6ken"[..], b"Bearer \xff", b"\x80"] {
        assert_eq!(
            authorization(&with(value)),
            Authorization::Malformed(Malformed::NotVisibleAscii),
            "{value:?}"
        );
    }
}

/// Of two `Authorization` headers, the first is read, whatever the second holds.
#[test]
fn of_two_headers_the_first_is_read() {
    let two = |first: &[u8], second: &[u8]| {
        let mut headers = HeaderMap::new();
        headers.append(header::AUTHORIZATION, HeaderValue::from_bytes(first).unwrap());
        headers.append(header::AUTHORIZATION, HeaderValue::from_bytes(second).unwrap());
        headers
    };
    assert_eq!(authorization(&two(b"Bearer abc", b"Basic x")), Authorization::Bearer("abc"));
    assert_eq!(
        authorization(&two(b"Basic x", b"Bearer abc")),
        Authorization::Malformed(Malformed::NotBearer)
    );
    assert_eq!(
        authorization(&two(b"Bearer t\xf6ken", b"Bearer abc")),
        Authorization::Malformed(Malformed::NotVisibleAscii)
    );
}

/// What a header value reads as by `HeaderValue::to_str`, the rule the bytes classifier
/// applies to the bytes a header value holds.
fn as_its_text(value: Option<&HeaderValue>) -> Authorization<'_> {
    match value.map(HeaderValue::to_str) {
        None => Authorization::Absent,
        Some(Err(_)) => Authorization::Malformed(Malformed::NotVisibleAscii),
        Some(Ok(text)) => fraiseql_core::security::bearer_credential(text)
            .map_or(Authorization::Malformed(Malformed::NotBearer), Authorization::Bearer),
    }
}

/// A header as the server's HTTP stack reads it off the wire classifies as its text does:
/// for each byte in a credential, sent to a listening server whose handler classifies it.
#[tokio::test]
async fn a_header_read_off_the_wire_classifies_as_its_text() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn classify(headers: HeaderMap) -> String {
        let got = authorization(&headers);
        let text = as_its_text(headers.get(header::AUTHORIZATION));
        if got == text {
            format!("same {got:?}")
        } else {
            format!("differ {got:?} {text:?}")
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().route("/", axum::routing::get(classify));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut answers = Vec::new();
    for byte in 0..=u8::MAX {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let request = [
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer a".as_slice(),
            &[byte],
            b"z\r\n\r\n",
        ]
        .concat();
        stream.write_all(&request).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response).into_owned();
        let body = response.split("\r\n\r\n").nth(1).unwrap_or_default().to_string();
        answers.push((byte, response.starts_with("HTTP/1.1 200"), body));
    }
    let differ: Vec<_> = answers.iter().filter(|(_, _, body)| body.starts_with("differ")).collect();
    assert!(differ.is_empty(), "classified unlike its text: {differ:?}");
    let read = |kind: &str| {
        answers
            .iter()
            .filter(|(_, served, body)| *served && body.contains(kind))
            .count()
    };
    // Every byte a request can carry in a header reached the handler: the visible ones and
    // the tab as a bearer credential, the 128 above ASCII as not visible ASCII.
    assert_eq!(read("same Bearer"), 96, "{answers:?}");
    assert_eq!(read("same Malformed(NotVisibleAscii)"), 128, "{answers:?}");
}

/// The secret headers are the service-account header, always, and the API-key header the
/// deployment configures, once.
#[test]
fn the_secret_headers_are_the_service_account_and_the_configured_api_key_header() {
    use std::sync::Arc;

    use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{
        api_key::static_key_authenticator_on, routes::graphql::AppState,
        service_account::SERVICE_ACCOUNT_HEADER,
    };

    let state = || {
        AppState::new(Arc::new(Executor::read_only(
            CompiledSchema::default(),
            Arc::new(FailingAdapter::new()),
        )))
    };
    assert_eq!(super::secret_headers(&state()), [SERVICE_ACCOUNT_HEADER]);
    let custom = state()
        .with_api_key_authenticator(Arc::new(static_key_authenticator_on("x-client-key", "k")));
    assert_eq!(
        super::secret_headers(&custom),
        [
            SERVICE_ACCOUNT_HEADER,
            HeaderName::from_static("x-client-key")
        ]
    );
    let shared =
        state().with_api_key_authenticator(Arc::new(static_key_authenticator_on("x-api-key", "k")));
    assert_eq!(super::secret_headers(&shared), [SERVICE_ACCOUNT_HEADER]);
}
