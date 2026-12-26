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
    readmit_stored_caller(
        caller,
        checks,
        identity,
        Timestamp::now(),
        crate::admission::audit::ASYNC_WORKER,
        None,
    )
    .await
    .map(fraiseql_core::security::AdmittedCaller::into_context)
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

// ── What a refusal is recorded as ───────────────────────────────────────────────────────

/// A record as the audit log receives it, without its timestamp.
type Recorded = (String, String, Option<String>, String, bool, Option<String>, Option<String>);

/// Admit `caller` again for work that runs from `address` in tenant `requested`, and the
/// records the refusal writes.
async fn records_of(
    caller: &Value,
    checks: CallerChecks<'_>,
    identity: &RequestIdentity,
    now: Timestamp,
    address: &str,
    requested: Option<&str>,
) -> Vec<Recorded> {
    let _ = crate::admission::audit::captured::take_entries();
    let _ = readmit_stored_caller(caller, checks, identity, now, address, requested).await;
    crate::admission::audit::captured::take_entries()
        .into_iter()
        .map(|entry| {
            (
                entry.event_type.as_str().to_owned(),
                entry.secret_type.as_str().to_owned(),
                entry.subject,
                entry.operation,
                entry.success,
                entry.error_message,
                entry.context,
            )
        })
        .collect()
}

/// Each class of refusal a stored caller meets, and the admitted control.
#[derive(Debug, Clone, Copy)]
enum Class {
    Admitted,
    Expired,
    Revoked,
    Uncheckable,
    AccountChanged,
    Denied,
    Unavailable,
}

/// The doors a stored caller is admitted again at: the async worker, in tenant `acme`,
/// and the function ledger's replay, in the default tenant.
const DOORS: [(&str, Option<&str>); 2] = [
    (crate::admission::audit::ASYNC_WORKER, Some("acme")),
    (crate::admission::audit::FUNCTION, None),
];

/// The one record of each refusal class, at each door, as `(door, records)`.
async fn each_refusal_recorded() -> Vec<(String, Class, Vec<Recorded>)> {
    let (store, manager) = manager();
    let live = stored_caller(&bearer("j-live"), None).unwrap();
    let revoked = stored_caller(&bearer("j-ended"), None).unwrap();
    store.revoke("j-ended", 3600).await.unwrap();
    let bare = serde_json::to_value(bearer("j-live")).unwrap();
    let account = recorded_service_account(&accounts(SECRET));
    let rotated = accounts("a-rotated-secret-value");
    let rotated = CallerChecks {
        revocation:       None,
        service_accounts: Some(&rotated),
    };
    let unavailable = RequestIdentity::default()
        .with_resolver(Arc::new(crate::identity::tests::resolver_unavailable()));
    let now = Timestamp::now();
    let later = now + SignedDuration::from_hours(2);
    let mut out = Vec::new();
    for (address, requested) in DOORS {
        let cases: [(Class, &Value, CallerChecks<'_>, &RequestIdentity, Timestamp); 7] = [
            (Class::Admitted, &live, revocation(&manager), &identity(Some("actor")), now),
            (Class::Expired, &live, revocation(&manager), &identity(Some("actor")), later),
            (Class::Revoked, &revoked, revocation(&manager), &identity(Some("actor")), now),
            (Class::Uncheckable, &bare, revocation(&manager), &identity(Some("actor")), now),
            (Class::AccountChanged, &account, rotated, &identity(Some("actor")), now),
            (Class::Denied, &live, revocation(&manager), &identity(None), now),
            (Class::Unavailable, &live, revocation(&manager), &unavailable, now),
        ];
        for (class, caller, checks, identity, at) in cases {
            let records = records_of(caller, checks, identity, at, address, requested).await;
            out.push((address.to_owned(), class, records));
        }
    }
    out
}

/// Each refusal of a stored caller writes one record, the same at each door but for the
/// address and the requested tenant it names; an admitted caller writes none.
#[tokio::test]
async fn each_refusal_of_a_stored_caller_writes_its_one_record() {
    let by = |secret: &str, event: &str, reason: &str, sub: &str, step: &str, ctx: &str| {
        (
            event.to_owned(),
            secret.to_owned(),
            Some(sub.to_owned()),
            step.to_owned(),
            false,
            Some(reason.to_owned()),
            Some(ctx.to_owned()),
        )
    };
    let rec = |event: &str, reason: &str, sub: &str, step: &str, ctx: &str| -> Recorded {
        by("jwt_token", event, reason, sub, step, ctx)
    };
    let mut mismatches = Vec::new();
    for (door, class, records) in each_refusal_recorded().await {
        let requested = if door == crate::admission::audit::FUNCTION {
            "(default)"
        } else {
            "acme"
        };
        let ctx = |tenant: &str| {
            format!(r#"peer_ip="{door}"; tenant="{tenant}"; requested_tenant="{requested}""#)
        };
        let expected: Vec<Recorded> = match class {
            Class::Admitted => Vec::new(),
            Class::Expired => vec![rec(
                "auth_failure",
                crate::admission::TOKEN_EXPIRED,
                SUB,
                "check_revocation",
                &ctx("(default)"),
            )],
            Class::Revoked => vec![rec(
                "auth_failure",
                crate::admission::TOKEN_REVOKED,
                SUB,
                "check_revocation",
                &ctx("(default)"),
            )],
            Class::Uncheckable => vec![rec(
                "auth_failure",
                "caller not re-verifiable",
                SUB,
                "check_revocation",
                &ctx("(default)"),
            )],
            Class::AccountChanged => vec![by(
                "service_account",
                "auth_failure",
                "service account changed",
                "service_account:svc",
                "check_revocation",
                &ctx("acme"),
            )],
            Class::Denied => vec![rec(
                "auth_failure",
                fraiseql_core::security::EnrichmentOutcome::DENIED_MESSAGE,
                SUB,
                "identify",
                &ctx("(default)"),
            )],
            Class::Unavailable => vec![rec(
                "admission_refused",
                "identity unavailable",
                SUB,
                "identify",
                &ctx("(default)"),
            )],
        };
        if records != expected {
            mismatches.push(format!("{door} {class:?}:\n  got  {records:?}\n  want {expected:?}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
