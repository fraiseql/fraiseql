#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use fraiseql_core::{
    security::{AdmittedCaller, SecurityContext},
    types::UserId,
};

use super::{Reidentified, StreamRefusal, settle};

fn principal(user: &str, roles: &[&str]) -> AdmittedCaller {
    let mut ctx = SecurityContext::system_job("t", "r", vec![], vec![], None);
    ctx.user_id = UserId::new(user);
    ctx.roles = roles.iter().map(ToString::to_string).collect();
    AdmittedCaller::for_test(ctx)
}

#[test]
fn a_principal_identified_again_replaces_the_one_held() {
    let mut held = Some(principal("u", &["auditor"]));
    settle(&mut held, Reidentified::As(Some(Box::new(principal("u", &["viewer"]))))).unwrap();
    assert_eq!(held.unwrap().roles, vec!["viewer".to_string()]);
}

#[test]
fn a_principal_identified_as_no_one_ends_the_response() {
    let mut held = Some(principal("u", &["auditor"]));
    let refused = settle(&mut held, Reidentified::As(None));
    assert!(matches!(refused, Err(StreamRefusal::Forbidden(_))), "{refused:?}");
}

#[test]
fn an_anonymous_response_identified_as_no_one_goes_on_anonymous() {
    let mut held = None;
    settle(&mut held, Reidentified::As(None)).unwrap();
    assert!(held.is_none());
}

#[test]
fn a_principal_nothing_identifies_again_ends_the_response() {
    let mut held = Some(principal("u", &["auditor"]));
    let refused = settle(&mut held, Reidentified::NothingToIdentify);
    assert!(matches!(refused, Err(StreamRefusal::Forbidden(_))), "{refused:?}");
}

#[test]
fn an_anonymous_response_nothing_identifies_again_goes_on_anonymous() {
    let mut held = None;
    settle(&mut held, Reidentified::NothingToIdentify).unwrap();
    assert!(held.is_none());
}

#[test]
fn a_principal_whose_key_is_not_due_is_kept() {
    let mut held = Some(principal("u", &["auditor"]));
    settle(&mut held, Reidentified::NotDue).unwrap();
    assert_eq!(held.unwrap().roles, vec!["auditor".to_string()]);
}

// `crate::identity`, which counts the store reads, is built with `auth` only.
#[cfg(feature = "auth")]
mod key_cadence {
    use std::{sync::Arc, time::Duration};

    use axum::http::HeaderMap;
    use fraiseql_core::{runtime::Executor, schema::CompiledSchema, security::AdmittedCaller};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use super::super::{StreamAuthGuard, StreamPrincipal, StreamRefusal};
    use crate::{
        admission::{AdmissionPolicy, INVALID_API_KEY},
        api_key::{ApiKeyResult, static_key_authenticator},
        identity::tests::{
            CountingStore, SubjectAnswer, SwitchableSubject, counting_resolver,
            switchable_subject_resolver,
        },
        routes::graphql::AppState,
    };

    const EVERY: Duration = Duration::from_secs(10);
    /// The last instant before a lookup is due.
    const JUST_BEFORE: Duration = Duration::from_millis(9_999);
    /// Just past three intervals.
    const THREE_INTERVALS: Duration = Duration::from_millis(30_001);
    const KEY: &str = "the-key";
    /// The connection's peer.
    const PEER: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 7));

    fn headers(key: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", key.parse().unwrap());
        headers
    }

    /// A REST stream admitted by [`KEY`], presenting `presented` on its headers, and the
    /// store counting every identification of its subject.
    async fn stream(presented: &str) -> (StreamPrincipal, Arc<CountingStore>) {
        let authenticator = Arc::new(static_key_authenticator(KEY));
        let admitted = match authenticator.authenticate(&headers(KEY)).await {
            ApiKeyResult::Authenticated(admitted) => Some(admitted),
            _ => None,
        }
        .expect("the key authenticates at admission");
        let (resolver, store) = counting_resolver();
        let executor = Executor::new(CompiledSchema::default(), Arc::new(FailingAdapter::new()));
        let mut app = AppState::new(Arc::new(executor))
            .with_api_key_authenticator(authenticator)
            .with_identity_resolver(resolver);
        app.stream_key_recheck_interval = EVERY;
        let guard = StreamAuthGuard::new(Some(&admitted), None, None).with_identity(
            Some(&app),
            &headers(presented),
            Some(PEER),
            None,
            AdmissionPolicy::REST,
        );
        (
            StreamPrincipal::new(
                guard,
                Some(fraiseql_core::security::AdmittedCaller::for_test(*admitted)),
            ),
            store,
        )
    }

    fn lookups(principal: &StreamPrincipal) -> usize {
        principal.guard.identity.as_ref().unwrap().key_lookup.as_ref().unwrap().done
    }

    /// Re-check `principal` every millisecond until `until` from now.
    async fn recheck_until(principal: &mut StreamPrincipal, until: Duration) {
        let end = tokio::time::Instant::now() + until;
        while tokio::time::Instant::now() < end {
            principal.recheck().await.expect("the key still authenticates");
            tokio::time::advance(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_is_not_looked_up_again_before_one_interval() {
        let (mut principal, store) = stream(KEY).await;
        recheck_until(&mut principal, JUST_BEFORE).await;
        assert_eq!(lookups(&principal), 0);
        assert_eq!(
            store.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a re-check that is not due identifies nothing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_steady_flow_of_rechecks_looks_a_key_up_once_per_interval() {
        let (mut principal, store) = stream(KEY).await;
        recheck_until(&mut principal, THREE_INTERVALS).await;
        assert_eq!(lookups(&principal), 3);
        assert_eq!(
            store.0.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "the subject is identified once per lookup, and only then"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_that_no_longer_authenticates_ends_the_response_at_the_next_lookup() {
        let (mut principal, _store) = stream("a-key-since-removed").await;
        recheck_until(&mut principal, JUST_BEFORE).await;
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            principal.recheck().await.err(),
            Some(StreamRefusal::Unauthenticated(INVALID_API_KEY))
        );
    }

    /// A re-check's refusal is recorded from the connection's peer, as the request's was.
    #[cfg(feature = "auth")]
    #[tokio::test(start_paused = true)]
    async fn a_recheck_refusal_is_recorded_from_the_connections_peer() {
        let (mut principal, _store) = stream("a-key-since-removed").await;
        tokio::time::advance(EVERY).await;
        principal.recheck().await.unwrap_err();
        let records = crate::admission::audit::captured::take_contexts();
        assert_eq!(records, [format!("peer_ip=\"{PEER}\"")], "{records:?}");
    }

    /// The control: a re-check admission refused is recorded by admission alone, once,
    /// however often the response is checked again.
    #[cfg(feature = "auth")]
    #[tokio::test(start_paused = true)]
    async fn an_identity_refusal_at_a_recheck_is_not_recorded_again() {
        let (mut principal, _store) = stream("a-key-since-removed").await;
        tokio::time::advance(EVERY).await;
        principal.recheck().await.unwrap_err();
        tokio::time::advance(EVERY).await;
        principal.recheck().await.unwrap_err();
        principal.unexpired().unwrap_err();
        let records = crate::admission::audit::captured::take();
        assert_eq!(records, ["auth_failure@identify/api_key"], "{records:?}");
    }

    /// A new operation is admitted as the subject is identified now: the subject the
    /// response holds, identified again, is what it runs as; one identified now as no one
    /// is refused, recorded once at `identify`, and never run as an anonymous reader.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_new_operation_runs_as_the_subject_is_identified_now() {
        let (mut principal, store) = stream(KEY).await;
        let now = principal.identified_now().await.expect("the key authenticates");
        assert!(now.is_some(), "identified as the key's subject");
        assert_eq!(store.0.load(std::sync::atomic::Ordering::SeqCst), 1, "identified now");
        drop(crate::admission::audit::captured::take());

        let (held, _store) = stream(KEY).await;
        let mut principal = held;
        principal.guard.identity.as_mut().unwrap().headers = HeaderMap::new();
        let refused = principal.identified_now().await;
        assert!(matches!(refused, Err(crate::admission::Refusal::IdentityDenied)), "{refused:?}");
        let records = crate::admission::audit::captured::take();
        assert_eq!(records.len(), 1, "recorded once: {records:?}");
        assert!(records[0].contains("@identify/"), "{records:?}");
    }

    /// A response admitted by [`KEY`] whose subject the resolver answers `answer` for at
    /// the upgrade, served as the upgrade identified it; and the switch on the resolver's
    /// answer.
    async fn identified_at_upgrade(
        answer: SubjectAnswer,
    ) -> (StreamPrincipal, Arc<SwitchableSubject>) {
        let (resolver, subject) = switchable_subject_resolver(answer, true);
        let executor = Executor::new(CompiledSchema::default(), Arc::new(FailingAdapter::new()));
        let mut app = AppState::new(Arc::new(executor))
            .with_api_key_authenticator(Arc::new(static_key_authenticator(KEY)))
            .with_identity_resolver(resolver);
        app.stream_key_recheck_interval = EVERY;
        let upgraded = crate::admission::identify(
            &app,
            &headers(KEY),
            Some(PEER),
            None,
            &AdmissionPolicy::REST,
        )
        .await
        .expect("the upgrade admits the key's subject")
        .into_caller();
        let guard = StreamAuthGuard::new(upgraded.as_deref(), None, None).with_identity(
            Some(&app),
            &headers(KEY),
            Some(PEER),
            None,
            AdmissionPolicy::REST,
        );
        (StreamPrincipal::new(guard, upgraded), subject)
    }

    /// The resolver's answer: the subject's owner is `actor`.
    fn owned_by(actor: &str) -> SubjectAnswer {
        SubjectAnswer::Grants {
            actor_id: serde_json::json!(actor),
            role:     serde_json::json!("viewer"),
        }
    }

    /// The owner `principal` carries, what a row policy scopes an operation on. A key's
    /// subject holds the key's roles: the resolver grants it fields, never roles.
    fn owner(principal: Option<&AdmittedCaller>) -> Option<serde_json::Value> {
        principal
            .expect("a principal")
            .attributes
            .get(&format!("{}actor_id", fraiseql_core::security::ENRICHED_NAMESPACE_PREFIX))
            .cloned()
    }

    /// An identification for a new operation is the response's: the principal it serves
    /// is the one found, and a later re-check that is not due keeps it, so nothing derived
    /// after it goes back to what the upgrade found.
    #[tokio::test(start_paused = true)]
    async fn a_recheck_that_is_not_due_keeps_the_latest_identification() {
        let (mut principal, subject) = identified_at_upgrade(owned_by("a-1")).await;
        assert_eq!(owner(principal.current()), Some(serde_json::json!("a-1")));
        subject.answer(owned_by("a-2"));
        tokio::time::advance(Duration::from_secs(1)).await;
        principal.identified_now().await.expect("still admitted");
        let since = Some(serde_json::json!("a-2"));
        assert_eq!(owner(principal.current()), since, "served as found");
        tokio::time::advance(Duration::from_secs(1)).await;
        principal.recheck().await.expect("still admitted");
        assert_eq!(owner(principal.current()), since, "kept at a re-check not due");
    }

    /// A re-check that is not due answers the latest identification: what every running
    /// operation is derived again from, an older one included.
    #[tokio::test(start_paused = true)]
    async fn a_recheck_that_is_not_due_answers_the_latest_identification() {
        let (mut principal, subject) = identified_at_upgrade(owned_by("a-1")).await;
        subject.answer(owned_by("a-2"));
        principal.identified_now().await.expect("still admitted");
        tokio::time::advance(Duration::from_secs(1)).await;
        let rederived_from = principal.recheck().await.expect("still admitted").cloned();
        assert_eq!(owner(rederived_from.as_ref()), Some(serde_json::json!("a-2")));
    }

    /// An identification for a new operation is a lookup: the next one is due an interval
    /// after it, so the re-check that would have looked the key up looks nothing up.
    #[tokio::test(start_paused = true)]
    async fn an_identification_defers_the_next_lookup() {
        let (mut principal, store) = stream(KEY).await;
        tokio::time::advance(JUST_BEFORE).await;
        principal.identified_now().await.expect("the key authenticates");
        tokio::time::advance(Duration::from_millis(1)).await;
        principal.recheck().await.expect("the key authenticates");
        assert_eq!(lookups(&principal), 1, "the identification was the interval's lookup");
        assert_eq!(
            store.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the subject is identified once in the interval"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_interval_looks_a_key_up_at_every_recheck() {
        let (mut principal, _store) = stream(KEY).await;
        principal.guard.identity.as_mut().unwrap().key_lookup.as_mut().unwrap().every =
            Duration::ZERO;
        principal.guard.identity.as_mut().unwrap().key_lookup.as_mut().unwrap().due =
            tokio::time::Instant::now();
        for _ in 0..5 {
            principal.recheck().await.unwrap();
        }
        assert_eq!(lookups(&principal), 5);
    }
}

/// A close is recorded once, at `recheck`: every later check of the closed response answers
/// the same refusal and records nothing.
#[cfg(feature = "auth")]
mod close_records {
    use fraiseql_core::security::SecurityContext;

    use super::super::{StreamAuthGuard, StreamPrincipal, StreamRefusal};
    use crate::{
        admission::TOKEN_EXPIRED,
        middleware::stream_auth::closes::{HOUR, bearer, take_the_close},
    };

    /// A principal whose token expired an hour ago, its guard built with no application
    /// state.
    fn expired() -> StreamPrincipal {
        let context = SecurityContext::from_token_claims(&bearer(-HOUR), "r".to_string(), None);
        StreamPrincipal::new(
            StreamAuthGuard::new(Some(&context), None, None),
            Some(fraiseql_core::security::AdmittedCaller::for_test(context)),
        )
    }

    #[tokio::test]
    async fn a_close_is_recorded_once_however_often_the_response_is_checked_again() {
        let mut principal = expired();
        let closed = StreamRefusal::Unauthenticated(TOKEN_EXPIRED);
        assert_eq!(principal.recheck().await.unwrap_err(), closed);
        assert_eq!(principal.recheck().await.unwrap_err(), closed);
        assert_eq!(principal.unexpired().unwrap_err(), closed);
        let context = take_the_close("auth_failure", TOKEN_EXPIRED);
        // No application state names the connection's address: a request with no peer's.
        assert!(context.starts_with("peer_ip=\"unknown\""), "{context}");
    }

    #[tokio::test]
    async fn an_expiry_found_at_delivery_is_recorded_once() {
        let mut principal = expired();
        let closed = StreamRefusal::Unauthenticated(TOKEN_EXPIRED);
        assert_eq!(principal.unexpired().unwrap_err(), closed);
        assert_eq!(principal.unexpired().unwrap_err(), closed);
        assert_eq!(principal.recheck().await.unwrap_err(), closed);
        take_the_close("auth_failure", TOKEN_EXPIRED);
    }
}
