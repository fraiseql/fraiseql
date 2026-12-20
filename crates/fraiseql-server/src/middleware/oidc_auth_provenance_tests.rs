//! Where the OIDC layer's token came from, against the predicate the cookie-refusal check
//! read before the extraction said: a token is from the cookie exactly when the request
//! sends no `Authorization` header.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use axum::http::{HeaderMap, HeaderValue, header};

use super::{TokenExtraction, TokenSource, extract_bearer_or_cookie};

/// Each form of the `Authorization` and `Cookie` headers, read with the cookie accepted and
/// refused: every token found is from the cookie exactly when no `Authorization` header is
/// sent, so the cookie-refusal check decides as it did on every form.
#[test]
fn a_token_is_from_the_cookie_exactly_when_no_authorization_header_is_sent() {
    let cookie: &[u8] = b"__Host-access_token=c00kie";
    let forms: [(&str, Vec<&[u8]>, Vec<&[u8]>); 18] = [
        ("nothing", vec![], vec![]),
        ("a bearer credential", vec![b"Bearer t0k"], vec![]),
        ("another scheme", vec![b"Basic t0k"], vec![]),
        ("an empty credential", vec![b"Bearer "], vec![]),
        ("the scheme in lower case", vec![b"bearer t0k"], vec![]),
        ("a value that is not visible ASCII", vec![b"Bearer t\xf6k"], vec![]),
        ("the cookie", vec![], vec![cookie]),
        ("an empty cookie", vec![], vec![b"__Host-access_token="]),
        ("a quoted cookie", vec![], vec![b"__Host-access_token=\"c00kie\""]),
        ("the cookie in a second header", vec![], vec![b"a=1", cookie]),
        ("a bearer credential and the cookie", vec![b"Bearer t0k"], vec![cookie]),
        ("another scheme and the cookie", vec![b"Basic t0k"], vec![cookie]),
        ("an empty credential and the cookie", vec![b"Bearer "], vec![cookie]),
        (
            "a value that is not visible ASCII and the cookie",
            vec![b"Bearer t\xf6k"],
            vec![cookie],
        ),
        (
            "two headers, the first a bearer credential",
            vec![b"Bearer t0k", b"Basic x"],
            vec![cookie],
        ),
        (
            "two headers, the first another scheme",
            vec![b"Basic x", b"Bearer t0k"],
            vec![cookie],
        ),
        (
            "an empty cookie and a bearer credential",
            vec![b"Bearer t0k"],
            vec![b"__Host-access_token="],
        ),
        (
            "a bearer credential and the cookie in a second header",
            vec![b"Bearer t0k"],
            vec![b"a=1", cookie],
        ),
    ];
    let mut found = [0_usize; 2];
    for accepted in [false, true] {
        for (form, authorizations, cookies) in &forms {
            let mut headers = HeaderMap::new();
            for value in authorizations {
                headers.append(header::AUTHORIZATION, HeaderValue::from_bytes(value).unwrap());
            }
            for value in cookies {
                headers.append(header::COOKIE, HeaderValue::from_bytes(value).unwrap());
            }
            if let TokenExtraction::Found(_, source) = extract_bearer_or_cookie(&headers, accepted)
            {
                let from_cookie = !headers.contains_key(header::AUTHORIZATION);
                assert_eq!(source == TokenSource::Cookie, from_cookie, "{form}, cookie {accepted}");
                found[usize::from(from_cookie)] += 1;
            }
        }
    }
    // Both sides of the predicate are exercised: five forms carry a bearer credential first,
    // read with the cookie accepted and refused; three carry a readable cookie alone, read
    // only where it is accepted.
    assert_eq!(found, [10, 3], "tokens found from the header and from the cookie");
}
