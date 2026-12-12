#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code, panics are acceptable

use async_trait::async_trait;
use fraiseql_time::{Timestamp, jiff::SignedDuration};

use super::{Bounds, REFUSAL, check_document, precheck};
use crate::saml::{SamlError, SamlReplayCache, replay::SamlReplayStore};

const NOW: &str = "2026-01-01T12:00:00Z";

fn now() -> Timestamp {
    Timestamp::parse_rfc3339_strict(NOW).unwrap()
}

/// samael's defaults.
const BOUNDS: Bounds = Bounds {
    max_issue_delay: SignedDuration::from_secs(90),
    max_clock_skew:  SignedDuration::from_secs(180),
};

/// An instant `seconds` from [`NOW`].
fn at(seconds: i64) -> String {
    (now() + SignedDuration::from_secs(seconds)).to_rfc3339()
}

const SIG: &str = r#"<ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#"><ds:SignedInfo/></ds:Signature>"#;

/// A bearer confirmation whose data expires `seconds` from now (`None`: no NotOnOrAfter).
fn bearer(seconds: Option<i64>) -> String {
    let not_on_or_after =
        seconds.map_or_else(String::new, |s| format!(r#" NotOnOrAfter="{}""#, at(s)));
    format!(
        r#"<saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer"><saml:SubjectConfirmationData{not_on_or_after} Recipient="https://sp/acs"/></saml:SubjectConfirmation>"#
    )
}

fn assertion(id: &str, issued: i64, inner: &str) -> String {
    format!(
        r#"<saml:Assertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="{id}" Version="2.0" IssueInstant="{}">{inner}</saml:Assertion>"#,
        at(issued)
    )
}

fn subject(confirmations: &str) -> String {
    format!("<saml:Subject><saml:NameID>user</saml:NameID>{confirmations}</saml:Subject>")
}

fn response(issued: i64, inner: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" ID="r1" Version="2.0" IssueInstant="{}">{inner}</samlp:Response>"#,
        at(issued)
    )
}

/// A response every rule accepts: one fresh, signed assertion with one live bearer.
fn valid() -> String {
    let inner = format!(
        r#"{SIG}<saml:Conditions NotOnOrAfter="{}"/>{}"#,
        at(300),
        subject(&bearer(Some(300)))
    );
    response(0, &format!("{SIG}{}", assertion("a-1", 0, &inner)))
}

fn check(xml: &str) -> Result<Option<String>, SamlError> {
    check_document(xml, BOUNDS, now())
}

fn refused(xml: &str) -> bool {
    matches!(check(xml), Err(SamlError::Verification(message)) if message.starts_with(REFUSAL))
}

// ─── Shape ───────────────────────────────────────────────────────────────────

#[test]
fn a_well_formed_fresh_response_passes_and_yields_its_assertion_id() {
    assert_eq!(check(&valid()).unwrap().as_deref(), Some("a-1"));
    assert!(NOW.starts_with("2026"), "the fixture clock");
}

#[test]
fn a_default_namespace_response_is_read_as_one() {
    let xml = valid().replace("samlp:Response", "Response").replace("xmlns:samlp=", "xmlns=");
    assert_eq!(check(&xml).unwrap().as_deref(), Some("a-1"));
}

#[test]
fn a_root_that_is_not_a_protocol_response_is_refused() {
    assert!(refused(&valid().replace("samlp:Response", "samlp:LogoutResponse")));
    // The right local name in the wrong namespace.
    assert!(refused(
        &valid().replace("urn:oasis:names:tc:SAML:2.0:protocol", "urn:example:not-saml")
    ));
}

#[test]
fn a_response_with_no_assertion_is_refused() {
    assert!(refused(&response(0, SIG)));
}

#[test]
fn a_response_with_two_assertions_is_refused() {
    let one = assertion("a-1", 0, &subject(&bearer(Some(300))));
    let two = assertion("a-2", 0, &subject(&bearer(Some(300))));
    assert!(refused(&response(0, &format!("{one}{two}"))));
}

#[test]
fn an_assertion_beside_an_encrypted_one_is_refused() {
    let one = assertion("a-1", 0, &subject(&bearer(Some(300))));
    let encrypted = r#"<saml:EncryptedAssertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion"><x/></saml:EncryptedAssertion>"#;
    assert!(refused(&response(0, &format!("{encrypted}{one}"))));
}

#[test]
fn an_assertion_nested_below_another_element_is_refused() {
    // The wrapping shape with the signed assertion hidden inside an extension element.
    let hidden = format!(
        "<samlp:Extensions>{}</samlp:Extensions>",
        assertion("a-1", 0, &subject(&bearer(Some(300))))
    );
    assert!(refused(&response(0, &hidden)));
}

#[test]
fn an_element_carrying_two_signatures_is_refused() {
    let on_response = valid().replacen(SIG, &format!("{SIG}{SIG}"), 1);
    assert!(refused(&on_response));
    let on_assertion = valid().replace(
        &format!(r#"">{SIG}<saml:Conditions"#),
        &format!(r#"">{SIG}{SIG}<saml:Conditions"#),
    );
    assert_ne!(on_assertion, valid(), "the fixture edit applied");
    assert!(refused(&on_assertion));
}

#[test]
fn a_document_that_is_not_well_formed_is_refused() {
    assert!(refused(&valid().replace("</samlp:Response>", "")));
    assert!(refused("<samlp:Response"));
    assert!(refused(&valid().replace(r#"ID="a-1""#, r#"ID="a-1" ID="a-2""#)));
    // Unreadable only after its one assertion has been read whole.
    assert!(refused(&valid().replace("</samlp:Response>", "</samlp:Other>")));
}

// ─── Times ───────────────────────────────────────────────────────────────────

#[test]
fn a_response_issued_longer_ago_than_the_issue_delay_is_refused() {
    let issued = |seconds: i64| valid().replacen(&at(0), &at(seconds), 1);
    assert!(refused(&issued(-91)));
    // samael's bound is strict: issued exactly max_issue_delay ago still holds.
    assert!(check(&issued(-90)).is_ok());
}

#[test]
fn an_assertion_issued_longer_ago_than_the_issue_delay_is_refused() {
    let issued = |seconds: i64| {
        valid().replace(
            &format!(r#"ID="a-1" Version="2.0" IssueInstant="{}""#, at(0)),
            &format!(r#"ID="a-1" Version="2.0" IssueInstant="{}""#, at(seconds)),
        )
    };
    assert_ne!(issued(-91), valid(), "the fixture edit applied");
    assert!(refused(&issued(-91)));
    assert!(check(&issued(-90)).is_ok());
}

#[test]
fn conditions_past_their_not_on_or_after_beyond_the_skew_are_refused() {
    let conditions = |seconds: i64| {
        valid().replace(
            &format!(r#"<saml:Conditions NotOnOrAfter="{}"/>"#, at(300)),
            &format!(r#"<saml:Conditions NotOnOrAfter="{}"/>"#, at(seconds)),
        )
    };
    assert!(refused(&conditions(-181)));
    assert!(check(&conditions(-180)).is_ok(), "inside the clock skew");
}

#[test]
fn every_bearer_confirmation_expired_is_refused() {
    let xml = |confirmations: &str| {
        response(0, &format!("{SIG}{}", assertion("a-1", 0, &subject(confirmations))))
    };
    assert!(refused(&xml(&bearer(Some(-181)))));
    assert!(refused(&xml(&format!("{}{}", bearer(Some(-181)), bearer(Some(-500))))));
    assert!(check(&xml(&bearer(Some(-180)))).is_ok(), "inside the clock skew");
}

#[test]
fn one_live_bearer_confirmation_is_enough() {
    let confirmations = format!("{}{}", bearer(Some(-500)), bearer(Some(300)));
    let xml = response(0, &format!("{SIG}{}", assertion("a-1", 0, &subject(&confirmations))));
    assert!(check(&xml).is_ok());
}

#[test]
fn a_bearer_with_no_not_on_or_after_is_not_counted_as_expired() {
    // samael refuses such a confirmation itself; here it must not tip "every bearer has
    // passed" into a refusal of a response another bearer still carries.
    let confirmations = format!("{}{}", bearer(Some(-500)), bearer(None));
    let xml = response(0, &format!("{SIG}{}", assertion("a-1", 0, &subject(&confirmations))));
    assert!(check(&xml).is_ok());
}

#[test]
fn an_expired_confirmation_that_is_not_bearer_is_ignored() {
    let other = bearer(Some(-500)).replace("cm:bearer", "cm:holder-of-key");
    let confirmations = format!("{other}{}", bearer(Some(300)));
    let xml = response(0, &format!("{SIG}{}", assertion("a-1", 0, &subject(&confirmations))));
    assert!(check(&xml).is_ok());
    let only_other = response(0, &format!("{SIG}{}", assertion("a-1", 0, &subject(&other))));
    assert!(check(&only_other).is_ok(), "no bearer at all is samael's refusal to make");
}

#[test]
fn a_time_that_does_not_parse_is_left_to_samael() {
    let xml = valid().replacen(&at(0), "not-a-time", 1);
    assert!(check(&xml).is_ok());
}

#[test]
fn an_encrypted_assertion_is_checked_for_shape_and_the_response_issue_instant() {
    let encrypted = r#"<saml:EncryptedAssertion xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion"><xenc:EncryptedData xmlns:xenc="http://www.w3.org/2001/04/xmlenc#"/></saml:EncryptedAssertion>"#;
    assert_eq!(check(&response(0, &format!("{SIG}{encrypted}"))).unwrap(), None);
    assert!(refused(&response(-91, &format!("{SIG}{encrypted}"))));
}

// ─── Replay ──────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_recorded_assertion_id_is_refused_as_a_replay() {
    let cache = SamlReplayCache::new();
    assert!(precheck(&valid(), BOUNDS, &cache, now()).await.is_ok());
    assert!(cache.is_empty(), "the pre-check records nothing");

    cache
        .check_and_record("a-1", now() + SignedDuration::from_mins(5), now())
        .await
        .unwrap();
    let result = precheck(&valid(), BOUNDS, &cache, now()).await;
    assert!(matches!(result, Err(SamlError::Replay)), "got {result:?}");
}

/// A store whose backend is down.
#[derive(Debug)]
struct Unreachable;

#[async_trait]
impl SamlReplayStore for Unreachable {
    async fn check_and_record(
        &self,
        _: &str,
        _: Timestamp,
        _: Timestamp,
    ) -> Result<bool, SamlError> {
        Err(SamlError::Verification("store down".to_string()))
    }

    async fn contains(&self, _: &str, _: Timestamp) -> Result<bool, SamlError> {
        Err(SamlError::Verification("store down".to_string()))
    }

    fn is_distributed(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn a_replay_store_that_cannot_answer_refuses() {
    let result = precheck(&valid(), BOUNDS, &Unreachable, now()).await;
    assert!(
        matches!(&result, Err(SamlError::Verification(message)) if message == "store down"),
        "got {result:?}"
    );
}
