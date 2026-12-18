//! Request-path token-revocation enforcement (H8 + M-revoke-all).
//!
//! These exercise `check_revocation`, the post-validation step every transport runs, with
//! a real `OidcAuthState` + `TokenRevocationManager` and a crafted token. Driving the full
//! middleware with a *valid* token needs a live JWKS endpoint (out of scope here, see
//! `auth_regression_test.rs`), so the enforcement logic is tested at this seam. The wiring
//! is driven on the real router: the required and admin planes by
//! `server::routing::mount_authz_tests::required_plane_revocation`, the data plane by the
//! transport refusal matrix.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::security::{AuthenticatedUser, OidcConfig, OidcValidator};
use fraiseql_time::Timestamp;

use super::{Origin, check_revocation};
use crate::{
    middleware::oidc_auth::{OidcAuthState, SessionTokenClaims, TenantClaim},
    token_revocation::{
        InMemoryRevocationStore, RevocationStore, TokenRejection, TokenRevocationManager,
    },
};

fn validator() -> Arc<OidcValidator> {
    let config = OidcConfig {
        issuer:               Some("https://test.fraiseql.dev".to_string()),
        audience:             Some("https://api.test.fraiseql.dev".to_string()),
        required:             true,
        additional_audiences: vec![],
        jwks_cache_ttl_secs:  3600,
        allowed_algorithms:   vec!["RS256".to_string()],
        clock_skew_secs:      60,
        jwks_uri:             None,
        scope_claim:          "scope".to_string(),
        require_jti:          false,
        me:                   None,
        additional_issuers:   Vec::new(),
    };
    // check_revocation never calls the validator; with_jwks_uri avoids async discovery.
    Arc::new(
        OidcValidator::with_jwks_uri(config, "https://192.0.2.1/jwks")
            .expect("an https jwks_uri is accepted"),
    )
}

fn user(sub: &str) -> AuthenticatedUser {
    AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new(sub),
        scopes:       vec![],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    }
}

/// [`check_revocation`] as the HTTP auth layer runs it, from an unnamed origin.
async fn checked(
    revocation: Option<&Arc<TokenRevocationManager>>,
    token: &str,
) -> Result<SessionTokenClaims, TokenRejection> {
    check_revocation(revocation, &user("alice"), token, Origin::default, "authenticate").await
}

fn manager(store: Arc<dyn RevocationStore>) -> Arc<TokenRevocationManager> {
    Arc::new(TokenRevocationManager::new(store, true, false, 3600))
}

/// [`manager`] without `require_jti`: a token that loses its `jti` is then refused
/// only if the revocation check itself refuses it, never for lacking a `jti`.
fn jti_optional_manager(store: Arc<dyn RevocationStore>) -> Arc<TokenRevocationManager> {
    Arc::new(TokenRevocationManager::new(store, false, false, 3600))
}

/// Build a structurally-valid JWT. `insecure_decode` does not verify the signature, so
/// any signing key produces a token the revocation decode can read.
fn token(jti: Option<&str>, iat: Option<i64>) -> String {
    let mut claims = serde_json::Map::new();
    if let Some(j) = jti {
        claims.insert("jti".to_owned(), j.into());
    }
    if let Some(i) = iat {
        claims.insert("iat".to_owned(), i.into());
    }
    token_with(&serde_json::Value::Object(claims))
}

/// Build a structurally-valid JWT carrying exactly `claims`, for claim shapes
/// [`token`] cannot express (an `iat` or `jti` of another JSON type).
fn token_with(claims: &serde_json::Value) -> String {
    fraiseql_test_support::issuer::sign_with_unpublished_key("revocation-test", claims)
}

/// An `iat` that is not an integer must not take the `jti` down with it: the
/// revoked `jti` is still refused, whatever type `iat` has.
#[tokio::test]
async fn a_revoked_jti_is_refused_whatever_type_iat_has() {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke("j1", 3600).await.unwrap();
    let revocation = Some(jti_optional_manager(store));

    for iat in [serde_json::json!(1000.5), serde_json::json!("1000")] {
        let token = token_with(&serde_json::json!({ "jti": "j1", "iat": iat }));
        let rejection = checked(revocation.as_ref(), &token)
            .await
            .expect_err("a revoked jti must be refused");
        assert_eq!(rejection, TokenRejection::Revoked, "iat = {iat}");
    }
}

/// A `jti` that is not a string must not take the `iat` down with it: under a
/// `revoke-all`, such a token is judged by its `iat`, refused when issued before
/// the epoch and accepted when issued after it.
#[tokio::test]
async fn a_token_whose_jti_is_not_a_string_is_judged_by_its_iat() {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke_all_for_user("alice", 3600).await.unwrap();
    let revocation = Some(jti_optional_manager(store));
    let now = Timestamp::now().as_second();

    let before = token_with(&serde_json::json!({ "jti": 42, "iat": now - 100 }));
    let rejection = checked(revocation.as_ref(), &before)
        .await
        .expect_err("a token issued before the revoke-all must be refused");
    assert_eq!(rejection, TokenRejection::Revoked);

    let after = token_with(&serde_json::json!({ "jti": 42, "iat": now + 100 }));
    let claims = checked(revocation.as_ref(), &after)
        .await
        .expect("a token issued after the revoke-all must be accepted");
    assert_eq!(claims.iat, Some(now + 100));
}

#[tokio::test]
async fn no_manager_is_a_noop_passthrough() {
    let state = OidcAuthState::new(validator(), TenantClaim(Arc::from("tenant_id")));
    let claims = checked(state.revocation.as_ref(), &token(Some("j1"), Some(1000)))
        .await
        .expect("with no revocation manager the check is a pure claims decode");
    assert_eq!(claims.jti.as_deref(), Some("j1"));
    assert_eq!(claims.iat, Some(1000));
}

#[tokio::test]
async fn revoked_jti_is_rejected_on_the_request_path() {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke("j1", 3600).await.unwrap();
    let state = OidcAuthState::new(validator(), TenantClaim(Arc::from("tenant_id")))
        .with_revocation(Some(manager(store)));

    // H8: before this wiring the middleware decoded the jti but never consulted the
    // revocation store, so a revoked token was accepted.
    let result = checked(state.revocation.as_ref(), &token(Some("j1"), Some(1000))).await;
    assert_eq!(result.expect_err("a revoked jti must be rejected"), TokenRejection::Revoked);
}

#[tokio::test]
async fn revoke_all_epoch_rejects_pre_epoch_token_accepts_post_epoch() {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke_all_for_user("alice", 3600).await.unwrap();
    let now = Timestamp::now().as_second();
    let state = OidcAuthState::new(validator(), TenantClaim(Arc::from("tenant_id")))
        .with_revocation(Some(manager(Arc::clone(&store) as Arc<dyn RevocationStore>)));

    // A token issued before the revoke-all epoch is rejected even though its jti was
    // never individually revoked (M-revoke-all).
    assert!(
        checked(state.revocation.as_ref(), &token(Some("j-old"), Some(now - 100)))
            .await
            .is_err(),
        "a token issued before revoke-all must be rejected"
    );
    // A token issued after the epoch is accepted.
    assert!(
        checked(state.revocation.as_ref(), &token(Some("j-new"), Some(now + 100)))
            .await
            .is_ok(),
        "a token issued after revoke-all must be accepted"
    );
}

/// A refused token is recorded once, at the step its caller names and from the origin it
/// builds; an accepted token, or one checked with no manager, builds no origin and
/// records nothing.
#[cfg(feature = "auth")]
#[tokio::test]
async fn a_refusal_is_recorded_once_at_the_callers_step() {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke("j1", 3600).await.unwrap();
    let revocation = Some(manager(store));
    let take = super::audit::captured::take;
    take();

    for step in ["authenticate", "check_revocation"] {
        let refused = check_revocation(
            revocation.as_ref(),
            &user("alice"),
            &token(Some("j1"), Some(1000)),
            Origin::default,
            step,
        )
        .await;
        assert_eq!(refused.unwrap_err(), TokenRejection::Revoked);
        assert_eq!(take(), [format!("auth_failure@{step}/jwt_token")]);
    }

    let unbuilt = || -> Origin { panic!("an accepted token builds no origin") };
    for (manager, jti) in [(revocation.as_ref(), "j2"), (None, "j1")] {
        let accepted =
            check_revocation(manager, &user("alice"), &token(Some(jti), Some(1000)), unbuilt, "x")
                .await;
        assert!(accepted.is_ok(), "{jti}");
    }
    assert!(take().is_empty(), "an accepted token is not recorded");
}
