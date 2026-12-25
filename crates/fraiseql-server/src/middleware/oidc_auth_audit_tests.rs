//! Each credential refusal the OIDC layer makes writes one `auth_failure` record, naming
//! the client address: on the data plane ([`oidc_auth_middleware`]) and on the required
//! plane ([`required_auth_middleware`]), one cell per place it refuses. A refusal before a
//! token validates names no principal; a valid token whose session ended names the
//! principal it names.
#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    middleware::from_fn_with_state,
    routing::get,
};
use tower::ServiceExt as _;

use super::{OidcAuthState, TenantClaim, oidc_auth_middleware, required_auth_middleware};
use crate::{
    admission::audit::captured,
    middleware::ClientAddress,
    service_account::one_account_authenticator,
    testing::idp::TestIdp,
    token_revocation::{InMemoryRevocationStore, RevocationStore as _, TokenRevocationManager},
};

/// The client most requests here come from: a peer that is not a trusted proxy.
const PEER: &str = "203.0.113.7";

/// A trusted proxy: `X-Forwarded-For` from it is believed.
const PROXY: &str = "10.0.0.1";

/// Which layer a request is sent through.
#[derive(Clone, Copy, Debug)]
enum Plane {
    /// [`oidc_auth_middleware`], authentication required.
    Data,
    /// [`required_auth_middleware`].
    Required,
}

const PLANES: [Plane; 2] = [Plane::Data, Plane::Required];

/// The OIDC state under `idp`: its revocation store holds the ended session `j-ended`, it
/// reads the access cookie and refuses there the tokens `idp` signs, and it knows the
/// service account whose secret is `s3cret`.
async fn auth_state(idp: &TestIdp) -> OidcAuthState {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke("j-ended", 3600).await.unwrap();
    OidcAuthState::new(idp.validator(true), TenantClaim(Arc::from("tenant_id")))
        .with_revocation(Some(Arc::new(TokenRevocationManager::new(store, false, false, 3600))))
        .with_access_cookie(true)
        .with_cookie_refusing(Some(idp.validator(true)))
        .with_service_accounts(Some(one_account_authenticator("s3cret")))
        .with_client_address(ClientAddress::new(true, &["10.0.0.0/8".parse().unwrap()]))
}

/// What a request was answered and recorded.
struct Answer {
    status:   StatusCode,
    /// Each record as `event@step/secret`.
    records:  Vec<String>,
    /// Each record's context.
    contexts: Vec<String>,
    /// Each record's subject.
    subjects: Vec<Option<String>>,
    /// Each record, whole, as its `Debug` form prints it.
    printed:  Vec<String>,
}

/// Send a request carrying `headers` through `plane` from [`PEER`], refused before a token
/// validates. Every record it writes names the client address and no principal.
async fn send(idp: &TestIdp, plane: Plane, headers: &[(&str, String)]) -> Answer {
    let answer = send_from(idp, plane, PEER, headers).await;
    for context in &answer.contexts {
        assert_eq!(context, &format!("peer_ip=\"{PEER}\""), "{plane:?}");
    }
    for subject in &answer.subjects {
        assert_eq!(subject, &None, "{plane:?}: no principal authenticated");
    }
    answer
}

/// Send a request carrying `headers` through `plane` from `peer`.
async fn send_from(idp: &TestIdp, plane: Plane, peer: &str, headers: &[(&str, String)]) -> Answer {
    let route = Router::new().route("/", get(|| async { "served" }));
    let state = auth_state(idp).await;
    let app = match plane {
        Plane::Data => route.layer(from_fn_with_state(state, oidc_auth_middleware)),
        Plane::Required => route.layer(from_fn_with_state(state, required_auth_middleware)),
    };
    let mut request = Request::builder().uri("/");
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    let peer: SocketAddr = format!("{peer}:443").parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    captured::take_entries();
    let status = app.oneshot(request).await.unwrap().status();
    let entries = captured::take_entries();
    Answer {
        status,
        records: entries
            .iter()
            .map(|e| {
                format!("{}@{}/{}", e.event_type.as_str(), e.operation, e.secret_type.as_str())
            })
            .collect(),
        contexts: entries.iter().filter_map(|e| e.context.clone()).collect(),
        subjects: entries.iter().map(|e| e.subject.clone()).collect(),
        printed: entries.iter().map(|e| format!("{e:?}")).collect(),
    }
}

/// `headers`, sent through each plane in `planes`, are refused `401` with `record` alone.
async fn refused_with(planes: &[Plane], headers: &[(&str, String)], record: &str) {
    let idp = TestIdp::start().await;
    for &plane in planes {
        let answer = send(&idp, plane, headers).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?}");
        assert_eq!(answer.records, [record], "{plane:?}");
    }
}

#[tokio::test]
async fn a_request_with_no_credential_is_recorded() {
    refused_with(&PLANES, &[], "auth_failure@authenticate/jwt_token").await;
}

#[tokio::test]
async fn an_authorization_header_that_is_not_a_bearer_credential_is_recorded() {
    let basic = [("authorization", "Basic dXNlcjpwYXNz".to_string())];
    refused_with(&PLANES, &basic, "auth_failure@authenticate/jwt_token").await;
}

#[tokio::test]
async fn a_token_that_does_not_validate_is_recorded() {
    let invalid = [("authorization", "Bearer not-a-token".to_string())];
    refused_with(&PLANES, &invalid, "auth_failure@authenticate/jwt_token").await;
}

/// The ended session is recorded, naming the principal its valid token names and that
/// principal's tenant; the same subject's live one is served, with no record.
#[tokio::test]
async fn a_token_whose_session_was_ended_is_recorded() {
    let idp = TestIdp::start().await;
    let token = idp.mint(&idp.claims("alice").set("jti", "j-ended").set("tenant_id", "t-ended"));
    for plane in PLANES {
        let ended = [("authorization", format!("Bearer {token}"))];
        let answer = send_from(&idp, plane, PEER, &ended).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?}");
        assert_eq!(answer.records, ["auth_failure@authenticate/jwt_token"], "{plane:?}");
        assert_eq!(answer.subjects, [Some("alice".to_string())], "{plane:?}");
        assert_eq!(
            answer.contexts,
            [format!("peer_ip=\"{PEER}\"; tenant=\"t-ended\"")],
            "{plane:?}"
        );

        let live = [("authorization", format!("Bearer {}", idp.token("alice", "j-live")))];
        let answer = send(&idp, plane, &live).await;
        assert_eq!(answer.status, StatusCode::OK, "{plane:?}");
        assert!(answer.records.is_empty(), "{plane:?}: {:?}", answer.records);
    }
}

/// An empty access cookie is no credential: refused, and recorded, as a request that sends
/// none. A cookie in a second `Cookie` header is read: the token it carries is refused there
/// as one the cookie may not carry, not as no credential.
#[tokio::test]
async fn an_empty_access_cookie_is_none_and_one_in_a_second_header_is_read() {
    let idp = TestIdp::start().await;
    let token = idp.token("alice", "j-live");
    for plane in PLANES {
        for (form, headers, reason) in [
            (
                "an empty cookie",
                vec![("cookie", "__Host-access_token=".to_owned())],
                super::ABSENT,
            ),
            (
                "the cookie in a second header",
                vec![
                    ("cookie", "a=1".to_owned()),
                    ("cookie", format!("__Host-access_token={token}")),
                ],
                super::REFUSED_IN_COOKIE,
            ),
        ] {
            let answer = send(&idp, plane, &headers).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?} {form}");
            assert_eq!(answer.printed.len(), 1, "{plane:?} {form}: {:?}", answer.printed);
            assert!(
                answer.printed[0].contains(&format!("{reason:?}")),
                "{plane:?} {form}: {:?}",
                answer.printed
            );
        }
    }
}

#[tokio::test]
async fn a_token_the_access_cookie_may_not_carry_is_recorded() {
    let idp = TestIdp::start().await;
    for plane in PLANES {
        let cookie = [("cookie", format!("__Host-access_token={}", idp.token("alice", "j-live")))];
        let answer = send(&idp, plane, &cookie).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?}");
        assert_eq!(answer.records, ["auth_failure@authenticate/jwt_token"], "{plane:?}");
    }
}

/// A service-account secret beside a bearer token is refused as ambiguous. Only the data
/// plane admits service accounts.
#[tokio::test]
async fn a_service_account_secret_beside_a_bearer_token_is_recorded() {
    let both = [
        ("x-api-key", "s3cret".to_string()),
        ("authorization", "Bearer not-a-token".to_string()),
    ];
    refused_with(&[Plane::Data], &both, "auth_failure@authenticate/service_account").await;
}

/// The record names the client as the rate limiter keys it. A peer that is not a trusted
/// proxy is named itself, whatever `X-Forwarded-For` it sends; a trusted proxy's forwarded
/// client is named instead of the proxy.
#[tokio::test]
async fn the_record_names_the_client_as_the_rate_limiter_resolves_it() {
    let idp = TestIdp::start().await;
    for plane in PLANES {
        for forwarded in ["198.51.100.1", "198.51.100.2", "198.51.100.3"] {
            let xff = [("x-forwarded-for", forwarded.to_string())];
            let answer = send_from(&idp, plane, PEER, &xff).await;
            assert_eq!(answer.contexts, [format!("peer_ip=\"{PEER}\"")], "{plane:?}");

            let answer = send_from(&idp, plane, PROXY, &xff).await;
            assert_eq!(answer.contexts, [format!("peer_ip=\"{forwarded}\"")], "{plane:?}");
        }
    }
}

/// No record carries a byte of the credential presented: an unsigned bearer, a signed one
/// whose session was ended, the same token in the access cookie, and a service-account
/// secret beside a bearer, each holding a unique marker. The ended session's record names
/// the principal its token names, so its marker is in a claim no record reads.
#[tokio::test]
async fn no_record_carries_the_credential_presented() {
    const MARKER: &str = "qz7Marker4vX";
    let idp = TestIdp::start().await;
    let signed = idp.token("alice", "j-ended");
    let signature = signed.rsplit('.').next().unwrap().to_string();
    let ended = idp.mint(&idp.claims("alice").set("jti", "j-ended").set("note", MARKER));
    let cases: [(&[Plane], Vec<(&str, String)>, &str); 5] = [
        (&PLANES, vec![("authorization", format!("Bearer {MARKER}"))], MARKER),
        (&PLANES, vec![("authorization", format!("Bearer {signed}"))], &signature),
        (&PLANES, vec![("authorization", format!("Bearer {ended}"))], MARKER),
        (&PLANES, vec![("cookie", format!("__Host-access_token={signed}"))], &signature),
        (
            &[Plane::Data],
            vec![
                ("x-api-key", format!("s3cret{MARKER}")),
                ("authorization", format!("Bearer {MARKER}")),
            ],
            MARKER,
        ),
    ];
    for (planes, headers, secret) in &cases {
        for &plane in *planes {
            let answer = send_from(&idp, plane, PEER, headers).await;
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?} {headers:?}");
            assert!(!answer.printed.is_empty(), "{plane:?}: the refusal is recorded");
            for printed in &answer.printed {
                assert!(!printed.contains(secret), "{plane:?}: {printed}");
            }
        }
    }
}

/// An `Authorization` value that is not visible ASCII, as a well-formed bearer credential.
fn not_visible_ascii() -> (&'static str, String) {
    ("authorization", "Bearer t\u{f6}ken".to_string())
}

/// An `Authorization` header whose value is not visible ASCII is refused as one that is not
/// a bearer credential, on both planes, with that refusal's words in its one record.
#[tokio::test]
async fn an_authorization_header_that_is_not_visible_ascii_is_refused_as_malformed() {
    let idp = TestIdp::start().await;
    for plane in PLANES {
        let answer = send(&idp, plane, &[not_visible_ascii()]).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?}");
        assert_eq!(answer.records, ["auth_failure@authenticate/jwt_token"], "{plane:?}");
        assert!(answer.printed[0].contains(super::MALFORMED), "{plane:?}: {:?}", answer.printed);
    }
}

/// The access cookie is read only when no `Authorization` header is sent: a header whose
/// value is not visible ASCII is refused, and a token the cookie may not carry beside it is
/// never read from the cookie.
#[tokio::test]
async fn a_header_that_is_not_visible_ascii_does_not_open_the_access_cookie() {
    let idp = TestIdp::start().await;
    for plane in PLANES {
        let headers = [
            not_visible_ascii(),
            ("cookie", format!("__Host-access_token={}", idp.token("alice", "j-live"))),
        ];
        let answer = send(&idp, plane, &headers).await;
        assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{plane:?}");
        assert_eq!(answer.records, ["auth_failure@authenticate/jwt_token"], "{plane:?}");
        assert!(answer.printed[0].contains(super::MALFORMED), "{plane:?}: {:?}", answer.printed);
    }
}

/// Where authentication is optional, a request with no credential is served anonymously,
/// and one whose `Authorization` value is not visible ASCII is refused, recorded once.
#[tokio::test]
async fn an_optional_plane_refuses_a_header_that_is_not_visible_ascii() {
    let idp = TestIdp::start().await;
    let state = OidcAuthState::new(idp.validator(false), TenantClaim(Arc::from("tenant_id")));
    let app = Router::new()
        .route("/", get(|| async { "served" }))
        .layer(from_fn_with_state(state, oidc_auth_middleware));
    let send = |headers: Vec<(&'static str, String)>| {
        let app = app.clone();
        async move {
            let mut request = Request::builder().uri("/");
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let mut request = request.body(Body::empty()).unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo::<SocketAddr>(format!("{PEER}:443").parse().unwrap()));
            captured::take_entries();
            let status = app.oneshot(request).await.unwrap().status();
            (status, captured::take_entries())
        }
    };
    let (status, records) = send(Vec::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(records.is_empty(), "{records:?}");
    let (status, records) = send(vec![not_visible_ascii()]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0].error_message.as_deref(), Some(super::MALFORMED), "{records:?}");
}

/// What the rate limiter validated is admitted, not validated again: an answer left in the
/// request for this token by this layer's validator is the one the request is admitted by.
/// Here it says the token does not validate, so the live token is refused and recorded;
/// left for another token, or by another validator, it is not read and the token is served.
#[tokio::test]
async fn the_auth_layer_admits_the_answer_the_limiter_left() {
    use fraiseql_core::security::SecurityError;

    use crate::admission::bearer::Validated;

    let idp = TestIdp::start().await;
    let token = idp.token("alice", "j-live");
    let state = auth_state(&idp).await;
    let other_validator = idp.validator(true);
    let refused = Err(SecurityError::InvalidToken);
    for (left, status, records) in [
        (
            Validated::answered(&state.validator, &token, refused.clone()),
            StatusCode::UNAUTHORIZED,
            1,
        ),
        (
            Validated::answered(&state.validator, "another", refused.clone()),
            StatusCode::OK,
            0,
        ),
        (
            Validated::answered(&other_validator, &token, refused.clone()),
            StatusCode::OK,
            0,
        ),
    ] {
        let app = Router::new()
            .route("/", get(|| async { "served" }))
            .layer(from_fn_with_state(state.clone(), oidc_auth_middleware));
        let mut request = Request::builder()
            .uri("/")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(format!("{PEER}:443").parse::<SocketAddr>().unwrap()));
        request.extensions_mut().insert(left);
        captured::take_entries();
        assert_eq!(app.oneshot(request).await.unwrap().status(), status);
        assert_eq!(captured::take_entries().len(), records);
    }
}

/// Behind the rate limiter, a token that does not validate is refused and recorded once;
/// the same token over the address's limit is refused `429` by the limiter and recorded by
/// nothing, so a stream of such requests over the limit writes no record each.
#[tokio::test]
async fn a_token_refused_by_the_rate_limit_writes_no_auth_record() {
    use axum::Extension;

    use crate::middleware::rate_limit::{
        RateLimitConfig, RateLimiter, VerifiedSubject, rate_limit_middleware,
    };

    let idp = TestIdp::start().await;
    let state = auth_state(&idp).await;
    let limiter = Arc::new(RateLimiter::new(RateLimitConfig {
        enabled: true,
        rps_per_ip: 1,
        rps_per_user: 1,
        burst_size: 1,
        ..RateLimitConfig::default()
    }));
    let subject = Arc::new(VerifiedSubject::Oidc(Arc::clone(&state.validator)));
    let app = Router::new()
        .route("/", get(|| async { "served" }))
        .layer(from_fn_with_state(state, oidc_auth_middleware))
        .layer(axum::middleware::from_fn(rate_limit_middleware))
        .layer(Extension(limiter))
        .layer(Extension(subject));
    let send = || {
        let app = app.clone();
        async move {
            let mut request = Request::builder()
                .uri("/")
                .header("authorization", "Bearer not-a-token")
                .body(Body::empty())
                .unwrap();
            request
                .extensions_mut()
                .insert(ConnectInfo(format!("{PEER}:443").parse::<SocketAddr>().unwrap()));
            captured::take_entries();
            let status = app.oneshot(request).await.unwrap().status();
            (status, captured::take_entries().len())
        }
    };
    assert_eq!(send().await, (StatusCode::UNAUTHORIZED, 1), "under the limit");
    assert_eq!(send().await, (StatusCode::TOO_MANY_REQUESTS, 0), "over the limit");
}
