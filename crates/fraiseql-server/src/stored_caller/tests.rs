//! A stored caller is admitted again as `/graphql` would admit that principal now: its
//! token checked against revocation, its enrichment resolved again, a service account's
//! configured fields kept.

#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    fraiseql_time::jiff::SignedDuration,
    schema::ServiceAccountConfig,
    security::{EnrichmentMark, Provenance, SecurityContext, auth_middleware::AuthenticatedUser},
};
use fraiseql_time::Timestamp;
use http::{HeaderMap, HeaderValue};
use serde_json::{Value, json};

use super::{CallerChecks, UNCHECKABLE_CALLER, readmit_stored_caller, stored_caller};
use crate::{
    identity::RequestIdentity,
    service_account::ServiceAccountAuthenticator,
    token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager},
};

const SUB: &str = "user-1";
const SECRET: &str = "s3cret-value-for-tests";

/// A bearer principal as the validator produces one, issued a minute ago.
fn bearer(jti: &str) -> SecurityContext {
    let issued = (Timestamp::now() - SignedDuration::from_secs(60)).as_second();
    let user = AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new(SUB),
        scopes:       Vec::new(),
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::from([
            ("jti".to_owned(), json!(jti)),
            ("iat".to_owned(), json!(issued)),
        ]),
        provenance:   Provenance::BearerToken,
    };
    SecurityContext::from_token_claims(&user, "req-1".to_owned(), None)
}

fn manager() -> (Arc<InMemoryRevocationStore>, TokenRevocationManager) {
    let store = Arc::new(InMemoryRevocationStore::new());
    let manager = TokenRevocationManager::new(
        Arc::clone(&store) as Arc<dyn RevocationStore>,
        false,
        false,
        3600,
    );
    (store, manager)
}

/// Request identity resolving every subject to `actor_id`, or denying it when `None`.
fn identity(actor_id: Option<&str>) -> RequestIdentity {
    let pairs: Vec<(&str, Value)> = match actor_id {
        Some(id) => vec![("actor_id", json!(id)), ("actor_role", json!("member"))],
        None => Vec::new(),
    };
    RequestIdentity::default()
        .with_resolver(Arc::new(crate::identity::tests::resolver_returning(&pairs)))
}

async fn readmit(
    caller: &Value,
    checks: CallerChecks<'_>,
    identity: &RequestIdentity,
) -> Result<SecurityContext, String> {
    readmit_stored_caller(caller, checks, identity, Timestamp::now())
        .await
        .map_err(|refusal| refusal.to_string())
}

const fn revocation(manager: &TokenRevocationManager) -> CallerChecks<'_> {
    CallerChecks {
        revocation:       Some(manager),
        service_accounts: None,
    }
}

// ── Bearer tokens ───────────────────────────────────────────────────────────────────────

/// The control: a live, provisioned bearer is admitted, with the enrichment resolved now.
#[tokio::test]
async fn a_live_provisioned_bearer_is_admitted_with_its_identity_resolved_now() {
    let (_, manager) = manager();
    let caller = stored_caller(&bearer("j-live"), None).unwrap();
    let principal = readmit(&caller, revocation(&manager), &identity(Some("actor-now")))
        .await
        .unwrap();
    assert_eq!(principal.attributes["fraiseql.enriched.actor_id"], json!("actor-now"));
    assert_eq!(principal.enrichment_mark(), Some(EnrichmentMark::Resolved));
}

#[tokio::test]
async fn a_token_revoked_after_submission_is_not_admitted() {
    let (store, manager) = manager();
    let caller = stored_caller(&bearer("j-ended"), None).unwrap();
    store.revoke("j-ended", 3600).await.unwrap();
    let reason = readmit(&caller, revocation(&manager), &identity(Some("actor")))
        .await
        .unwrap_err();
    assert!(reason.contains("revocation"), "{reason}");
}

#[tokio::test]
async fn a_subject_wide_revocation_after_submission_is_honoured() {
    let (store, manager) = manager();
    let caller = stored_caller(&bearer("j-before"), None).unwrap();
    store.revoke_all_for_user(SUB, 3600).await.unwrap();
    let reason = readmit(&caller, revocation(&manager), &identity(Some("actor")))
        .await
        .unwrap_err();
    assert!(reason.contains("revocation"), "{reason}");
}

#[tokio::test]
async fn a_subject_deprovisioned_after_submission_is_not_admitted() {
    let (_, manager) = manager();
    let caller = stored_caller(&bearer("j-live"), None).unwrap();
    let reason = readmit(&caller, revocation(&manager), &identity(None)).await.unwrap_err();
    assert_eq!(reason, fraiseql_core::security::EnrichmentOutcome::DENIED_MESSAGE);
}

/// A stored bearer carrying enrichment (the shape a caller recorded after its request
/// was enriched) does not keep it: the stale fields would otherwise stand in lieu of a
/// resolve, and a subject deprovisioned since would still be admitted.
#[tokio::test]
async fn a_stored_bearers_enrichment_is_resolved_again_not_kept() {
    let (_, manager) = manager();
    let mut enriched = bearer("j-live");
    enriched
        .attributes
        .insert("fraiseql.enriched.actor_id".to_owned(), json!("stale"));
    enriched.mark_enrichment(EnrichmentMark::Resolved);
    let caller = stored_caller(&enriched, None).unwrap();
    let reason = readmit(&caller, revocation(&manager), &identity(None)).await.unwrap_err();
    assert_eq!(reason, fraiseql_core::security::EnrichmentOutcome::DENIED_MESSAGE);
}

/// A record from before the caller was stored with its authenticator (the bare
/// principal) cannot be checked against revocation, and is refused as such.
#[tokio::test]
async fn a_bare_principal_record_is_refused_as_uncheckable() {
    let (_, manager) = manager();
    let bare = serde_json::to_value(bearer("j-live")).unwrap();
    let reason = readmit(&bare, revocation(&manager), &identity(Some("actor")))
        .await
        .unwrap_err();
    assert_eq!(reason, UNCHECKABLE_CALLER);
}

// ── Service accounts ────────────────────────────────────────────────────────────────────

fn account() -> ServiceAccountConfig {
    ServiceAccountConfig {
        secret_env:      "SVC_SECRET".into(),
        roles:           vec!["writer".into()],
        scopes:          vec!["write:order".into()],
        tenant:          Some("acme".into()),
        static_enriched: HashMap::from([("team".to_string(), json!("ops"))]),
    }
}

fn accounts(secret: &str) -> Arc<ServiceAccountAuthenticator> {
    let secret = secret.to_string();
    ServiceAccountAuthenticator::from_config(
        &HashMap::from([("svc".to_string(), account())]),
        move |_| Some(secret.clone()),
    )
    .unwrap()
}

/// The service account as the auth layer admits it, recorded with its fingerprint.
fn recorded_service_account(authenticator: &ServiceAccountAuthenticator) -> Value {
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_static(SECRET));
    let principal = authenticator.authenticate(&headers).expect("the secret admits it");
    stored_caller(&principal, Some(authenticator)).unwrap()
}

/// A service account keeps its configured `static_enriched` fields: they are part of the
/// principal its authenticator admits, and stand in lieu of a resolve, as on `/graphql`.
/// The resolver here denies every subject, so a resolve would refuse it.
#[tokio::test]
async fn a_service_accounts_configured_fields_survive_the_readmission() {
    let authenticator = accounts(SECRET);
    let caller = recorded_service_account(&authenticator);
    let checks = CallerChecks {
        revocation:       None,
        service_accounts: Some(&authenticator),
    };
    let principal = readmit(&caller, checks, &identity(None)).await.unwrap();
    assert_eq!(principal.attributes["fraiseql.enriched.team"], json!("ops"));
}

#[tokio::test]
async fn a_service_account_whose_secret_was_rotated_is_not_admitted() {
    let caller = recorded_service_account(&accounts(SECRET));
    let rotated = accounts("a-rotated-secret-value");
    let checks = CallerChecks {
        revocation:       None,
        service_accounts: Some(&rotated),
    };
    let reason = readmit(&caller, checks, &identity(Some("actor"))).await.unwrap_err();
    assert!(reason.contains("changed its credential"), "{reason}");
}
