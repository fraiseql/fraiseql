//! What the Flight service is handed to admit a call answers as the server's own checks do:
//! the revocation store's verdict, worded as the HTTP transports word it, and the caller
//! admission answers, built from the session's claims and resolved.

#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report
#![allow(clippy::panic)] // Reason: test code, a panic is the failure report

use std::sync::Arc;

use fraiseql_time::{Timestamp, jiff::SignedDuration};

use super::flight;
use crate::token_revocation::{InMemoryRevocationStore, TokenRevocationManager};

const SUB: &str = "flight-user";

fn manager(require_jti: bool) -> Arc<TokenRevocationManager> {
    Arc::new(TokenRevocationManager::new(
        Arc::new(InMemoryRevocationStore::new()),
        require_jti,
        false,
        3600,
    ))
}

/// Each verdict of the check Flight is handed, for a token with the given claims.
#[tokio::test]
async fn the_revocation_check_answers_as_the_store_words_it() {
    let issued = (Timestamp::now() - SignedDuration::from_secs(60)).as_second();

    let required = manager(true);
    required.revoke("jti-revoked", 3600).await.unwrap();
    let check = flight::revocation_check(Arc::clone(&required));
    assert_eq!(check.check(Some("jti-kept"), SUB, Some(issued)).await, Ok(()));
    assert_eq!(
        check.check(Some("jti-revoked"), SUB, Some(issued)).await,
        Err("Token has been revoked")
    );
    assert_eq!(
        check.check(None, SUB, Some(issued)).await,
        Err("Token lacks required jti claim")
    );

    let optional = manager(false);
    let check = flight::revocation_check(Arc::clone(&optional));
    assert_eq!(check.check(None, SUB, Some(issued)).await, Ok(()));
    optional.revoke_all_for_user(SUB).await.unwrap();
    assert_eq!(check.check(None, SUB, Some(issued)).await, Err("Token has been revoked"));
    assert_eq!(check.check(Some("jti-other"), SUB, None).await, Err("Token has been revoked"));
    assert_eq!(check.check(None, "another-user", Some(issued)).await, Ok(()));
}

/// A user as a Flight session restores one, carrying the tenant claim `tenant_id`.
fn user() -> fraiseql_core::security::AuthenticatedUser {
    use std::collections::HashMap;

    use fraiseql_core::security::{AuthenticatedUser, Provenance};
    use serde_json::json;

    AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new(SUB),
        scopes:       vec!["read:orders".to_owned()],
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::from([
            ("jti".to_owned(), json!("jti-1")),
            ("tenant_id".to_owned(), json!("acme")),
            ("roles".to_owned(), json!(["analyst"])),
        ]),
        provenance:   Provenance::FlightSession,
    }
}

/// Admission answers the principal `/graphql` builds from the same claims, under the
/// schema's tenant claim, and resolves nothing when no identity is configured.
#[tokio::test]
async fn the_caller_admission_admits_the_principal_the_claims_build() {
    use fraiseql_core::security::SecurityContext;

    let admission = flight::caller_admission(
        #[cfg(feature = "auth")]
        crate::identity::RequestIdentity::default(),
    );
    let caller = admission.admit(&user(), Some("tenant_id")).await.unwrap();
    let built = SecurityContext::from_token_claims(&user(), "req".to_owned(), Some("tenant_id"));

    assert_eq!(caller.user_id, built.user_id);
    assert_eq!(caller.tenant_id, built.tenant_id);
    assert!(caller.tenant_id.is_some(), "the claim's tenant, not none");
    assert_eq!(caller.roles, built.roles);
    assert_eq!(caller.scopes, built.scopes);
    assert_eq!(caller.attributes, built.attributes);
    assert_eq!(caller.enrichment_mark(), None, "nothing to resolve, nothing marked");
}

/// Each answer of the resolver, as admission gives it Flight: the resolved fields merged
/// and marked on a resolution; a denial and a failure kept apart.
#[cfg(feature = "auth")]
#[tokio::test]
async fn the_caller_admission_answers_as_the_resolver_does() {
    use fraiseql_core::security::{EnrichmentMark, Unresolved};
    use serde_json::{Value, json};

    use crate::identity::{RequestIdentity, tests};

    let pairs: [(&str, Value); 2] = [
        ("actor_id", json!("actor-7")),
        ("actor_role", json!("member")),
    ];
    let cases: [(&str, RequestIdentity, Option<Unresolved>); 3] = [
        (
            "resolves",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_returning(&pairs))),
            None,
        ),
        (
            "denies",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_returning(&[]))),
            Some(Unresolved::Denied),
        ),
        (
            "fails",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_unavailable())),
            Some(Unresolved::Unavailable),
        ),
    ];
    for (case, identity, refusal) in cases {
        let answer = flight::caller_admission(identity).admit(&user(), None).await;
        match (answer, refusal) {
            (Ok(caller), None) => {
                assert_eq!(
                    caller.attributes.get("fraiseql.enriched.actor_id"),
                    Some(&json!("actor-7")),
                    "{case}"
                );
                assert_eq!(caller.enrichment_mark(), Some(EnrichmentMark::Resolved), "{case}");
            },
            (Err(got), Some(want)) => assert_eq!(got, want, "{case}"),
            (Ok(_), Some(want)) => panic!("{case}: admitted, expected {want:?}"),
            (Err(got), None) => panic!("{case}: refused as {got:?}, expected admitted"),
        }
    }
}
