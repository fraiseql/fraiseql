//! Tests for service-account authentication (ADR-0018): match/refuse, fail-closed
//! indistinguishability, ceiling, and the `static_enriched` injection.
#![allow(clippy::unwrap_used)] // Reason: test code

use std::collections::BTreeMap;

use axum::http::{HeaderMap, HeaderValue};
use fraiseql_core::security::{ActorType, ENRICHED_NAMESPACE_PREFIX};

use super::{SaAuth, ServiceAccountAuthenticator, ServiceAccountConfig};

fn config(secret_env: &str) -> BTreeMap<String, ServiceAccountConfig> {
    BTreeMap::from([(
        "reconciler".to_string(),
        ServiceAccountConfig {
            secret_env:      secret_env.to_string(),
            roles:           vec!["ledger:read".to_string()],
            scopes:          vec![],
            tenant:          Some("acme".to_string()),
            static_enriched: BTreeMap::from([(
                "user_id".to_string(),
                serde_json::json!("svc-reconciler"),
            )]),
        },
    )])
}

/// An authenticator whose one account's secret is the literal `s3cret`.
fn authenticator() -> std::sync::Arc<ServiceAccountAuthenticator> {
    ServiceAccountAuthenticator::from_config(&config("SA_SECRET"), |env| {
        (env == "SA_SECRET").then(|| "s3cret".to_string())
    })
    .expect("one account resolves")
}

fn headers_with(api_key: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-api-key", HeaderValue::from_str(api_key).unwrap());
    h
}

#[test]
fn matching_secret_yields_a_service_account_context_with_its_ceiling() {
    let ctx = authenticator().authenticate(&headers_with("s3cret")).expect("match");
    assert_eq!(ctx.user_id.as_str(), "service_account:reconciler");
    assert_eq!(ctx.actor_type(), ActorType::ServiceAccount);
    assert!(ctx.has_role("ledger:read"));
    assert_eq!(ctx.tenant_id.as_ref().map(|t| t.as_str()), Some("acme"));
}

#[test]
fn static_enriched_is_injected_under_the_forge_proof_namespace() {
    let ctx = authenticator().authenticate(&headers_with("s3cret")).unwrap();
    let key = format!("{ENRICHED_NAMESPACE_PREFIX}user_id");
    assert_eq!(ctx.attributes.get(&key), Some(&serde_json::json!("svc-reconciler")));
}

#[test]
fn an_apikey_scheme_prefix_on_the_value_is_accepted() {
    assert!(authenticator().authenticate(&headers_with("ApiKey s3cret")).is_some());
    assert!(authenticator().authenticate(&headers_with("Bearer s3cret")).is_some());
}

#[test]
fn wrong_secret_and_absent_header_are_indistinguishable_none() {
    // Fail-closed, no oracle: a bad secret and a missing header both yield None.
    assert!(authenticator().authenticate(&headers_with("wrong")).is_none());
    assert!(authenticator().authenticate(&HeaderMap::new()).is_none());
}

#[test]
fn header_present_detects_a_non_empty_secret_header() {
    assert!(authenticator().header_present(&headers_with("anything")));
    assert!(!authenticator().header_present(&HeaderMap::new()));
}

#[test]
fn an_account_whose_secret_env_is_unset_is_skipped() {
    // No account resolves → no authenticator (the account is unusable, not anonymous).
    let auth = ServiceAccountAuthenticator::from_config(&config("MISSING_ENV"), |_| None);
    assert!(auth.is_none());
}

#[test]
fn an_empty_secret_is_rejected_at_build_time() {
    let auth = ServiceAccountAuthenticator::from_config(&config("EMPTY"), |_| Some(String::new()));
    assert!(auth.is_none(), "an empty secret must not produce a usable account");
}

#[test]
fn resolve_rejects_a_jwt_plus_secret_as_ambiguous() {
    // Rider 2 / ADR-0018 amendment: two candidate principals on one request → reject.
    assert!(matches!(
        authenticator().resolve(&headers_with("s3cret"), true),
        SaAuth::Ambiguous
    ));
}

#[test]
fn resolve_authenticates_a_matching_secret_without_a_jwt() {
    assert!(matches!(
        authenticator().resolve(&headers_with("s3cret"), false),
        SaAuth::Authenticated(_)
    ));
}

#[test]
fn resolve_reports_unmatched_for_a_present_but_bad_secret() {
    assert!(matches!(
        authenticator().resolve(&headers_with("wrong"), false),
        SaAuth::Unmatched
    ));
}

#[test]
fn resolve_passes_through_when_no_secret_header_regardless_of_jwt() {
    assert!(matches!(authenticator().resolve(&HeaderMap::new(), false), SaAuth::NoSecret));
    assert!(matches!(authenticator().resolve(&HeaderMap::new(), true), SaAuth::NoSecret));
}

#[test]
fn a_ceilingless_account_authenticates_with_no_authority() {
    let cfg = BTreeMap::from([(
        "bare".to_string(),
        ServiceAccountConfig {
            secret_env:      "BARE_SECRET".to_string(),
            roles:           vec![],
            scopes:          vec![],
            tenant:          None,
            static_enriched: BTreeMap::new(),
        },
    )]);
    let auth =
        ServiceAccountAuthenticator::from_config(&cfg, |_| Some("open".to_string())).unwrap();
    let ctx = auth.authenticate(&headers_with("open")).unwrap();
    assert_eq!(ctx.user_id.as_str(), "service_account:bare");
    assert!(ctx.roles.is_empty(), "no roles → RLS/field-authz deny writes");
    assert!(ctx.scopes.is_empty(), "{:?}", ctx.scopes);
    assert!(ctx.tenant_id.is_none());
}

/// Each form the secret header's value takes, as the service-account reader reads it: the
/// first value only, as sent but for an `ApiKey ` or `Bearer ` prefix in any case, a value
/// that is not visible ASCII or is empty is no secret.
#[test]
fn each_form_of_the_secret_header_is_read_as_sent() {
    let cases: [(&str, Vec<&[u8]>, bool, bool); 12] = [
        ("absent", vec![], false, false),
        ("empty", vec![b""], false, false),
        ("the secret", vec![b"s3cret"], true, true),
        ("a trailing space", vec![b"s3cret "], true, false),
        ("a leading space", vec![b" s3cret"], true, false),
        ("an ApiKey prefix", vec![b"ApiKey s3cret"], true, true),
        ("a Bearer prefix in lower case", vec![b"bearer s3cret"], true, true),
        ("a prefix and nothing after it", vec![b"Bearer "], true, false),
        ("not visible ASCII", vec![b"s3cret\xf6"], false, false),
        ("a tab inside", vec![b"s3\tcret"], true, false),
        ("the secret, then another value", vec![b"s3cret", b"wrong"], true, true),
        ("another value, then the secret", vec![b"wrong", b"s3cret"], true, false),
    ];
    let accounts = authenticator();
    for (form, values, present, matches) in cases {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-api-key", HeaderValue::from_bytes(value).unwrap());
        }
        assert_eq!(accounts.header_present(&headers), present, "{form}: present");
        assert_eq!(accounts.authenticate(&headers).is_some(), matches, "{form}: matches");
    }
}
