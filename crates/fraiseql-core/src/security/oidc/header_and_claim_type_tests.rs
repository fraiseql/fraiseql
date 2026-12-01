//! What the validator refuses in a token's header and in the types of its registered
//! claims: a critical header it does not understand, and an `iss`, `aud` or `sub` that is
//! not the JSON type the claim is defined as.
//!
//! Each token is signed by a live [`TestIssuer`] with a published key, so the only thing
//! wrong with it is the header or the claim under test, and checked through
//! [`OidcValidator::validate_token`].

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use fraiseql_test_support::issuer::{AUDIENCE, SUBJECT, TestIssuer};
use serde_json::{Value, json};

use super::temporal_claims_tests::LEEWAY_SECS;
use crate::security::{errors::SecurityError, oidc::token::OidcValidator};

fn validator(issuer: &TestIssuer) -> OidcValidator {
    super::temporal_claims_tests::validator_for(issuer, LEEWAY_SECS)
}

async fn outcome(issuer: &TestIssuer, token: &str) -> Result<String, SecurityError> {
    validator(issuer)
        .validate_token(token)
        .await
        .map(|user| user.user_id.as_str().to_owned())
}

/// The control: the issuer's default token, and the same with `aud` as an array of
/// strings naming the audience, are accepted.
#[tokio::test]
async fn a_well_formed_token_is_accepted() {
    let issuer = TestIssuer::start().await;
    assert_eq!(outcome(&issuer, &issuer.token()).await.unwrap(), SUBJECT);
    let listed = issuer.mint(&issuer.claims().set("aud", json!([AUDIENCE, "another-api"])));
    assert_eq!(outcome(&issuer, &listed).await.unwrap(), SUBJECT);
}

/// RFC 7515 §4.1.11: a recipient that does not understand a header parameter listed in
/// `crit` must refuse the token. An empty `crit` is malformed.
#[tokio::test]
async fn a_token_with_a_critical_header_the_validator_does_not_understand_is_refused() {
    let issuer = TestIssuer::start().await;
    let mut accepted = Vec::new();
    for (what, crit) in [
        ("an unknown parameter", vec!["urn:example:policy".to_string()]),
        ("an empty list", Vec::new()),
    ] {
        let token = issuer.mint_with_header(&issuer.claims(), |header| {
            header.crit = Some(crit);
        });
        if let Ok(sub) = outcome(&issuer, &token).await {
            accepted.push(format!("crit with {what}: accepted as {sub}"));
        }
    }
    assert!(accepted.is_empty(), "{accepted:#?}");
}

/// `iss`, `sub` (strings) and `aud` (a string or an array of strings) of another JSON
/// type are refused, never read as absent, matched loosely, or coerced.
#[tokio::test]
async fn a_registered_claim_of_another_type_is_refused() {
    let issuer = TestIssuer::start().await;
    let expected_issuer = issuer.issuer().to_string();
    let cases: Vec<(&str, &str, Value)> = vec![
        ("iss as an array naming the issuer", "iss", json!([expected_issuer])),
        ("iss as a number", "iss", json!(1)),
        ("aud as a number", "aud", json!(1)),
        ("aud as an object naming the audience", "aud", json!({ "aud": AUDIENCE })),
        ("aud as an array of numbers", "aud", json!([1])),
        ("sub as a number", "sub", json!(1)),
        ("sub as an array naming the subject", "sub", json!([SUBJECT])),
    ];
    let mut accepted = Vec::new();
    for (what, claim, value) in cases {
        let token = issuer.mint(&issuer.claims().set(claim, value));
        if let Ok(sub) = outcome(&issuer, &token).await {
            accepted.push(format!("{what}: accepted as {sub}"));
        }
    }
    assert!(accepted.is_empty(), "{accepted:#?}");
}
