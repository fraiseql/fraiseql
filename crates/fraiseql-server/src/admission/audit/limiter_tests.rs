//! How many records of refused requests one client writes.
#![allow(clippy::unwrap_used)] // Reason: test code

use std::{
    collections::HashMap,
    num::NonZeroU32,
    time::{Duration, Instant, SystemTime},
};

use fraiseql_core::{
    fraiseql_time::{Timestamp, jiff::SignedDuration},
    security::{AuthenticatedUser, Provenance, SecurityContext},
    types::{TenantId, UserId},
};

use super::{
    super::{Kind, Origin, Work, captured, denied, record},
    Key, Limiter, RefusalRecords, SUMMARY, Summary, audit_records_suppressed_total, configure,
    flush, settings,
};

const PER_WINDOW: u32 = 3;
const WINDOW: Duration = Duration::from_mins(1);

fn limit(enabled: bool) -> RefusalRecords {
    RefusalRecords {
        enabled,
        per_window: NonZeroU32::new(PER_WINDOW).unwrap(),
        window: WINDOW,
    }
}

/// This thread's limiter, counting `PER_WINDOW` per window and nothing recorded yet.
fn fresh(enabled: bool) {
    configure(limit(enabled));
    flush();
    let _ = captured::take_entries();
}

fn principal_of(tenant: &str) -> SecurityContext {
    let user = AuthenticatedUser {
        user_id:      UserId::new("user-1"),
        scopes:       Vec::new(),
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   Provenance::BearerToken,
    };
    let mut principal = SecurityContext::from_user(&user, "req-1".to_owned());
    principal.tenant_id = Some(TenantId(tenant.to_owned()));
    principal
}

fn client(address: &str) -> Origin {
    Origin::new(address.to_owned(), None)
}

fn auth_failures(origin: &Origin, n: u32) {
    for _ in 0..n {
        record(Kind::AuthFailure, "Invalid token", origin, "authenticate", None);
    }
}

/// The records written since the last call, as `(event, step, error, context)`.
fn written() -> Vec<(String, String, Option<String>, Option<String>)> {
    captured::take_entries()
        .into_iter()
        .map(|entry| {
            (
                entry.event_type.as_str().to_owned(),
                entry.operation,
                entry.error_message,
                entry.context,
            )
        })
        .collect()
}

fn summaries() -> Vec<(String, Option<String>, Option<String>)> {
    written()
        .into_iter()
        .filter(|(_, step, ..)| step == SUMMARY)
        .map(|(event, _, error, context)| (event, error, context))
        .collect()
}

fn suppressed(event_type: &str) -> u64 {
    audit_records_suppressed_total()
        .into_iter()
        .find(|(name, _)| *name == event_type)
        .unwrap()
        .1
}

/// L1: one address's refusals past the count are not written; one summary says how many,
/// and the metric counts them.
#[test]
fn refusals_past_the_count_are_summarised_once() {
    fresh(true);
    let before = suppressed("auth_failure");
    auth_failures(&client("198.51.100.7"), PER_WINDOW + 4);
    assert_eq!(written().len(), PER_WINDOW as usize, "the first {PER_WINDOW} are written");
    // The metric is the process's; other tests' threads only add to it.
    assert!(suppressed("auth_failure") - before >= 4);
    flush();
    let summaries = summaries();
    assert_eq!(summaries.len(), 1, "{summaries:?}");
    let (event, error, context) = &summaries[0];
    assert_eq!(event, "auth_failure");
    assert_eq!(error.as_deref(), Some("4 refusals suppressed"));
    let context = context.as_deref().unwrap();
    assert!(context.starts_with(r#"peer_ip="198.51.100.7"; window_start=""#), "{context}");
    assert!(context.ends_with(r#"; window_seconds="60""#), "{context}");
}

/// L2: another address has its own count.
#[test]
fn another_address_has_its_own_count() {
    fresh(true);
    auth_failures(&client("198.51.100.7"), PER_WINDOW + 2);
    let _ = written();
    auth_failures(&client("198.51.100.8"), PER_WINDOW);
    assert_eq!(written().len(), PER_WINDOW as usize);
}

/// An `IPv6` client counts by its /64, as the request rate limiter groups it: the address
/// a record names is already grouped, and a bare one (the admin plane's peer) is grouped
/// here.
#[test]
fn an_ipv6_client_counts_by_its_slash_64() {
    fresh(true);
    for host in 1..=PER_WINDOW + 1 {
        auth_failures(&client(&format!("2001:db8:1:2::{host}")), 1);
    }
    assert_eq!(written().len(), PER_WINDOW as usize);
    auth_failures(&client("2001:db8:1:3::1"), 1);
    assert_eq!(written().len(), 1, "another /64");
}

/// L3: a denial of what a principal selected is always recorded.
#[test]
fn a_denial_is_never_counted() {
    fresh(true);
    let origin = client("198.51.100.7").as_principal(Some(&principal_of("acme")));
    for _ in 0..2 * PER_WINDOW {
        denied(&origin, "User.email", "users", Some("acme"));
    }
    assert_eq!(written().len(), 2 * PER_WINDOW as usize);
}

/// L4: naming a new tenant does not earn a new count; a tenant refusal counts by the
/// authenticated principal's tenant only.
#[test]
fn a_claimed_tenant_does_not_earn_a_count() {
    fresh(true);
    let anonymous = client("198.51.100.7");
    for n in 0..=PER_WINDOW {
        let claimed = format!("tenant{n}");
        record(Kind::AdmissionRefused, "Unknown tenant", &anonymous, "tenant", Some(&claimed));
    }
    assert_eq!(written().len(), PER_WINDOW as usize);
    flush();
    assert_eq!(summaries().len(), 1);

    // Two authenticated principals of different tenants at one address count apart.
    for tenant in ["acme", "globex"] {
        let origin = client("198.51.100.9").as_principal(Some(&principal_of(tenant)));
        for _ in 0..PER_WINDOW {
            record(Kind::AdmissionRefused, "Tenant suspended", &origin, "tenant", None);
        }
    }
    assert_eq!(written().len(), 2 * PER_WINDOW as usize);
}

/// L5: stored work has no client; each tenant it runs as has its own count, so one
/// tenant's refused jobs are never summarised into another's.
#[test]
fn stored_work_counts_per_tenant() {
    fresh(true);
    for tenant in ["acme", "globex"] {
        let origin = Origin::of_work(Work::AsyncWorker, Some(&principal_of(tenant)));
        auth_failures(&origin, PER_WINDOW);
    }
    assert_eq!(written().len(), 2 * PER_WINDOW as usize);
    // A stored caller whose principal could not be read counts by the tenant the work was
    // stored for.
    for tenant in ["acme", "globex"] {
        let origin = Origin::of_work(Work::Function, None);
        for _ in 0..PER_WINDOW {
            record(Kind::AuthFailure, "Invalid token", &origin, "check_revocation", Some(tenant));
        }
    }
    assert_eq!(written().len(), 2 * PER_WINDOW as usize);
}

/// The key of stored work comes from the origin's kind, not its address: a client whose
/// address reads like the worker's is a client.
#[test]
fn stored_work_is_known_by_its_kind_not_its_address() {
    let impostor = client(Work::AsyncWorker.address()).as_principal(Some(&principal_of("acme")));
    let worker = Origin::of_work(Work::AsyncWorker, Some(&principal_of("acme")));
    assert_ne!(
        Key::of(Kind::AuthFailure, &impostor, None),
        Key::of(Kind::AuthFailure, &worker, None)
    );
}

/// L6: past the key cap, the key refused least recently is dropped, and its summary is
/// written.
#[test]
fn the_least_recent_key_past_the_cap_is_summarised() {
    let mut limiter = Limiter::new(limit(true), 2);
    let (now, at) = (Instant::now(), SystemTime::now());
    let key = |address: &str| Key::of(Kind::AuthFailure, &client(address), None);
    for _ in 0..=PER_WINDOW {
        assert_eq!(limiter.admit(key("198.51.100.1"), now, at).summaries, Vec::<Summary>::new());
    }
    let _ = limiter.admit(key("198.51.100.2"), now, at);
    let verdict = limiter.admit(key("198.51.100.3"), now, at);
    assert!(verdict.write);
    assert_eq!(verdict.summaries.len(), 1, "{:?}", verdict.summaries);
    assert_eq!(verdict.summaries[0].key, key("198.51.100.1").unwrap());
    assert_eq!(verdict.summaries[0].suppressed, 1);
}

/// A key's next refusal after its window closes writes the closed window's summary and
/// opens a new count; a sweep drops closed windows and writes theirs.
#[test]
fn a_closed_window_is_summarised_and_counts_again() {
    let mut limiter = Limiter::new(limit(true), 10);
    let (start, at) = (Instant::now(), SystemTime::now());
    let key = || Key::of(Kind::AuthFailure, &client("198.51.100.1"), None);
    for _ in 0..PER_WINDOW + 2 {
        let _ = limiter.admit(key(), start, at);
    }
    let later = start + WINDOW;
    let verdict = limiter.admit(key(), later, at);
    assert!(verdict.write, "a new window counts again");
    assert_eq!(verdict.summaries.len(), 1);
    assert_eq!(verdict.summaries[0].suppressed, 2);

    for _ in 0..PER_WINDOW {
        let _ = limiter.admit(key(), later, at);
    }
    assert!(limiter.sweep(later).is_empty(), "the window is still open");
    let swept = limiter.sweep(later + WINDOW);
    assert_eq!(swept.len(), 1);
    assert_eq!(swept[0].suppressed, 1);
    assert!(limiter.drain().is_empty(), "the swept key is gone");
}

/// L7: `audit_logging_enabled = false` records no refusal of any kind.
#[test]
fn switched_off_nothing_is_recorded() {
    fresh(false);
    let origin = client("198.51.100.7").as_principal(Some(&principal_of("acme")));
    record(Kind::AuthFailure, "Invalid token", &origin, "authenticate", None);
    record(Kind::AdmissionRefused, "Tenant suspended", &origin, "tenant", None);
    denied(&origin, "User.email", "users", Some("acme"));
    assert_eq!(written(), Vec::new());
}

/// L8: a client behind a trusted proxy counts as the client it forwards, as every
/// transport reads the address by the rate limiter's rule.
#[test]
fn a_forwarded_client_counts_as_itself() {
    let proxies = ["10.0.0.0/8".parse().unwrap()];
    let rule = crate::middleware::rate_limit::ClientAddress::new(true, &proxies);
    let peer = Some("10.0.0.2".parse().unwrap());
    let of = |forwarded: &'static str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", axum::http::HeaderValue::from_static(forwarded));
        Key::of(Kind::AuthFailure, &client(&rule.of(&headers, peer)), None).unwrap()
    };
    assert_ne!(of("203.0.113.1"), of("203.0.113.2"));
    assert_eq!(
        of("203.0.113.1"),
        Key::of(Kind::AuthFailure, &client("203.0.113.1"), None).unwrap()
    );
}

/// L9: a graceful shutdown writes every pending summary.
#[test]
fn a_flush_writes_every_pending_summary() {
    fresh(true);
    auth_failures(&client("198.51.100.7"), PER_WINDOW + 1);
    auth_failures(&client("198.51.100.8"), PER_WINDOW + 2);
    let _ = written();
    flush();
    let mut errors: Vec<_> = summaries().into_iter().filter_map(|(_, error, _)| error).collect();
    errors.sort();
    assert_eq!(errors, ["1 refusals suppressed", "2 refusals suppressed"]);
}

/// A schema without `[security.enterprise]`, one built in code, records refused requests;
/// its section's values are what the process counts by.
#[test]
fn a_schema_without_the_section_records_refusals() {
    let schema = fraiseql_core::schema::CompiledSchema::default();
    assert_eq!(RefusalRecords::from_schema(&schema), RefusalRecords::default());
    assert!(RefusalRecords::default().enabled);
    assert_eq!(RefusalRecords::default().per_window.get(), 20);
    assert_eq!(RefusalRecords::default().window, Duration::from_mins(1));
    configure(limit(true));
    assert_eq!(settings(), limit(true));
}
