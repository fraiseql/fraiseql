//! A dispatch the ledger's sweep replays acts for its caller with the roles granted when it
//! runs again, not the ones its request was granted: what enrichment added then is taken
//! back and resolved again, and what the caller's token carried is kept.

#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    fraiseql_time::jiff::SignedDuration,
    security::{Provenance, SecurityContext, auth_middleware::AuthenticatedUser},
};
use fraiseql_functions::{FunctionObserver, TriggerRegistry};
use fraiseql_time::Timestamp;
use serde_json::json;

use super::{Replay, replayed_caller, stored_caller};
use crate::{
    identity::{RequestIdentity, resolve_request_identity, tests::granting_resolver},
    subsystems::BeforeMutationHooks,
};

/// Request identity whose enrichment row grants `granted`, in a schema that reads `admin`.
fn granting(granted: &[&str]) -> RequestIdentity {
    RequestIdentity::default()
        .with_resolver(Arc::new(granting_resolver(json!(granted), &["admin"])))
}

/// A live bearer principal whose token carries `roles`.
fn bearer(roles: &[&str]) -> SecurityContext {
    bearer_claiming(roles, HashMap::new())
}

/// A live bearer principal whose token carries `roles` and the claims `extra`.
fn bearer_claiming(roles: &[&str], extra: HashMap<String, serde_json::Value>) -> SecurityContext {
    let issued = (Timestamp::now() - SignedDuration::from_secs(60)).as_second();
    let user = AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("user-1"),
        scopes:       Vec::new(),
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: extra
            .into_iter()
            .chain([
                ("jti".to_owned(), json!("jti-1")),
                ("iat".to_owned(), json!(issued)),
            ])
            .collect(),
        provenance:   Provenance::BearerToken,
    };
    let mut principal = SecurityContext::from_token_claims(&user, "req-1".to_owned(), None);
    principal.roles = roles.iter().map(|role| (*role).to_owned()).collect();
    principal
}

/// What a dispatch records for `principal` after its request resolved it against `then`.
async fn recorded(mut principal: SecurityContext, then: &RequestIdentity) -> serde_json::Value {
    let outcome = resolve_request_identity(then, Some(&mut principal)).await;
    assert_eq!(
        outcome,
        crate::identity::EnrichmentOutcome::Proceed,
        "the request admitted its caller"
    );
    stored_caller(&principal, None).unwrap()
}

/// The sweep a restarted server runs, resolving identity against `now`.
fn replay(now: RequestIdentity) -> Replay {
    let hooks = BeforeMutationHooks::new(
        TriggerRegistry::load_from_definitions(&[]).unwrap(),
        HashMap::new(),
        Arc::new(FunctionObserver::new()),
    );
    Replay {
        hooks:            Arc::new(hooks),
        revocation:       None,
        service_accounts: None,
        identity:         now,
    }
}

async fn roles_on_replay(recorded: &serde_json::Value, now: RequestIdentity) -> Vec<String> {
    let mut roles = replayed_caller(&replay(now), Some(recorded), None)
        .await
        .unwrap()
        .expect("the caller is acted for")
        .roles;
    roles.sort_unstable();
    roles
}

#[tokio::test]
async fn a_role_enrichment_granted_and_since_withdrawn_is_not_held_on_replay() {
    let caller = recorded(bearer(&["editor"]), &granting(&["admin"])).await;
    assert_eq!(roles_on_replay(&caller, granting(&[])).await, ["editor"]);
}

#[tokio::test]
async fn a_role_enrichment_grants_on_replay_is_held() {
    let caller = recorded(bearer(&["editor"]), &granting(&[])).await;
    assert_eq!(roles_on_replay(&caller, granting(&["admin"])).await, ["admin", "editor"]);
}

#[tokio::test]
async fn a_role_the_token_carried_is_held_on_replay_though_enrichment_no_longer_grants_it() {
    let caller = recorded(bearer(&["admin", "editor"]), &granting(&["admin"])).await;
    assert_eq!(roles_on_replay(&caller, granting(&[])).await, ["admin", "editor"]);
}

/// The record of what enrichment added is the server's own: a token naming it as a claim
/// does not set it, so the token cannot have a role of its own taken back on replay, nor
/// one enrichment added kept.
#[tokio::test]
async fn a_token_claim_naming_the_enrichment_roles_record_does_not_set_it() {
    let claimed = HashMap::from([(
        SecurityContext::ENRICHMENT_ROLES_ATTRIBUTE.to_owned(),
        json!(["editor"]),
    )]);
    let principal = bearer_claiming(&["editor"], claimed);
    assert!(principal.enrichment_roles().is_empty(), "the claim is not forwarded");
    let caller = recorded(principal, &granting(&["admin"])).await;
    let attributes = &caller["principal"]["attributes"];
    assert_eq!(attributes[SecurityContext::ENRICHMENT_ROLES_ATTRIBUTE], json!(["admin"]));
    assert_eq!(roles_on_replay(&caller, granting(&[])).await, ["editor"]);
}

#[tokio::test]
async fn a_dispatch_with_no_caller_runs_as_its_function() {
    assert!(replayed_caller(&replay(granting(&[])), None, None).await.unwrap().is_none());
}

/// A replayed dispatch whose stored caller no longer admits it writes one record of the
/// refusal, as a request's would be: from the function, naming the caller and the tenant
/// the dispatch runs in.
mod refusal_records {
    use fraiseql_core::fraiseql_time::jiff::SignedDuration;
    use fraiseql_time::Timestamp;

    use super::{bearer, granting, recorded, replay};
    use crate::{
        admission::{TOKEN_EXPIRED, audit::captured},
        function_dispatch::replayed_caller,
    };

    #[tokio::test]
    async fn a_replayed_caller_whose_token_expired_is_recorded_from_the_function() {
        let mut principal = bearer(&["editor"]);
        principal.expires_at = Timestamp::now() - SignedDuration::from_secs(1);
        let caller = recorded(principal, &granting(&[])).await;
        captured::take_entries();

        let reason = replayed_caller(&replay(granting(&[])), Some(&caller), Some("t_replay"))
            .await
            .expect_err("an expired caller is not acted for");

        assert!(reason.contains("expired"), "the dead-letter reason is unchanged: {reason}");
        let entries = captured::take_entries();
        assert_eq!(entries.len(), 1, "one record: {entries:?}");
        let entry = &entries[0];
        assert_eq!(
            (
                entry.event_type.as_str(),
                entry.operation.as_str(),
                entry.error_message.as_deref(),
                entry.subject.as_deref(),
            ),
            ("auth_failure", "check_revocation", Some(TOKEN_EXPIRED), Some("user-1")),
        );
        assert_eq!(
            entry.context.as_deref(),
            Some(r#"peer_ip="(function)"; tenant="(default)"; requested_tenant="t_replay""#),
        );
    }

    /// The control: a caller still admitted is acted for, and nothing is recorded.
    #[tokio::test]
    async fn a_replayed_caller_still_admitted_writes_no_record() {
        let caller = recorded(bearer(&["editor"]), &granting(&[])).await;
        captured::take_entries();
        let replayed = replayed_caller(&replay(granting(&[])), Some(&caller), Some("t_replay"))
            .await
            .expect("acted for");
        assert!(replayed.is_some());
        let entries = captured::take_entries();
        assert!(entries.is_empty(), "{entries:?}");
    }
}
