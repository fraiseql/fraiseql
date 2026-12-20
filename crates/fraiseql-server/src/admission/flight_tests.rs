//! What the Flight service is handed to admit a call answers as the server's own checks do:
//! the revocation store's verdict, worded as the HTTP transports word it, and the
//! resolver's, with the principal it leaves behind.

#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report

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

/// A principal as a Flight session builds one.
#[cfg(feature = "auth")]
fn principal() -> fraiseql_core::security::SecurityContext {
    use std::collections::HashMap;

    use fraiseql_core::security::{AuthenticatedUser, Provenance, SecurityContext};
    use serde_json::json;

    let user = AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new(SUB),
        scopes:       Vec::new(),
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::from([("jti".to_owned(), json!("jti-1"))]),
        provenance:   Provenance::FlightSession,
    };
    SecurityContext::from_token_claims(&user, "req-1".to_owned(), None)
}

/// Each outcome of the enricher Flight is handed, and the principal it leaves: resolved
/// fields merged and marked on a resolution, nothing on a denial or a failure.
#[cfg(feature = "auth")]
#[tokio::test]
async fn the_identity_enricher_answers_as_the_resolver_does() {
    use fraiseql_core::security::EnrichmentOutcome;
    use serde_json::{Value, json};

    use crate::identity::{RequestIdentity, tests};

    let pairs: [(&str, Value); 2] = [
        ("actor_id", json!("actor-7")),
        ("actor_role", json!("member")),
    ];
    let cases: [(&str, RequestIdentity, EnrichmentOutcome); 3] = [
        (
            "resolves",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_returning(&pairs))),
            EnrichmentOutcome::Proceed,
        ),
        (
            "denies",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_returning(&[]))),
            EnrichmentOutcome::Denied,
        ),
        (
            "fails",
            RequestIdentity::default().with_resolver(Arc::new(tests::resolver_unavailable())),
            EnrichmentOutcome::Unavailable,
        ),
    ];
    for (case, identity, outcome) in cases {
        let enricher = flight::identity_enricher(identity);
        let mut ctx = principal();
        let untouched = serde_json::to_value(&ctx).unwrap();
        assert_eq!(enricher.enrich(&mut ctx).await, outcome, "{case}");
        let after = serde_json::to_value(&ctx).unwrap();
        if outcome == EnrichmentOutcome::Proceed {
            assert_eq!(
                ctx.attributes.get("fraiseql.enriched.actor_id"),
                Some(&json!("actor-7")),
                "{case}"
            );
            assert_eq!(
                ctx.enrichment_mark(),
                Some(fraiseql_core::security::EnrichmentMark::Resolved),
                "{case}"
            );
        } else {
            assert_eq!(after, untouched, "{case}: nothing is merged");
        }
    }
}
