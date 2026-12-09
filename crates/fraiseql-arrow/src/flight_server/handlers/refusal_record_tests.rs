//! Every refusal the session gate makes is recorded once, as from the call's client, and
//! names the credential that was refused; an admitted call records nothing.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::sync::{Arc, Mutex};

use fraiseql_core::security::{
    EnrichmentOutcome, IdentityEnricher, SecurityContext, TokenRevocationCheck,
};
use futures::future::BoxFuture;
use tonic::Request;

use super::{
    SessionGate,
    session_test_support::{SECRET, authorized, service, session_token},
};
use crate::flight_server::{CallRefusal, CallerAddress, Credential, FraiseQLFlightService};

/// What the recorder was given: each refusal, its client, and its principal's subject.
type Recorded = Arc<Mutex<Vec<(CallRefusal, String, Option<String>)>>>;

struct Recorder(Recorded);

impl crate::flight_server::RefusalRecorder for Recorder {
    fn refused(&self, refusal: CallRefusal, address: &str, principal: Option<&SecurityContext>) {
        self.0.lock().unwrap().push((
            refusal,
            address.to_string(),
            principal.map(|ctx| ctx.user_id.0.clone()),
        ));
    }
}

/// A revocation store that no longer admits any token.
struct EveryTokenRevoked;

impl TokenRevocationCheck for EveryTokenRevoked {
    fn check<'a>(
        &'a self,
        _jti: Option<&'a str>,
        _sub: &'a str,
        _iat: Option<i64>,
    ) -> BoxFuture<'a, Result<(), &'static str>> {
        Box::pin(async { Err("Token has been revoked") })
    }
}

/// An identity resolver with a canned answer.
struct Resolves(EnrichmentOutcome);

impl IdentityEnricher for Resolves {
    fn enrich<'a>(&'a self, _ctx: &'a mut SecurityContext) -> BoxFuture<'a, EnrichmentOutcome> {
        let outcome = self.0;
        Box::pin(async move { outcome })
    }
}

/// The test service, recording into the returned list.
fn recording(mut svc: FraiseQLFlightService) -> (FraiseQLFlightService, Recorded) {
    let recorded = Recorded::default();
    svc.set_refusal_recorder(Arc::new(Recorder(Arc::clone(&recorded))));
    (svc, recorded)
}

/// `request`, as the server's layer hands it on: from `address`.
fn from<T>(mut request: Request<T>, address: &str) -> Request<T> {
    request.extensions_mut().insert(CallerAddress(address.to_string()));
    request
}

/// A request whose `authorization` is `value`.
fn with_authorization(value: &str) -> Request<()> {
    let mut request = Request::new(());
    request.metadata_mut().insert("authorization", value.parse().unwrap());
    request
}

/// A session token signed with the test secret, past its validity.
fn expired_session_token() -> String {
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    let now = fraiseql_time::Timestamp::now().as_second();
    encode(
        &Header::new(Algorithm::HS256),
        &serde_json::json!({
            "sub": "flight-test",
            "exp": now - 3600,
            "iat": now - 7200,
            "scopes": ["user"],
            "session_type": "flight",
            "source": { "jti": null, "iat": null },
        }),
        &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// What was recorded, taken.
fn taken(recorded: &Recorded) -> Vec<(CallRefusal, String, Option<String>)> {
    std::mem::take(&mut *recorded.lock().unwrap())
}

#[tokio::test]
async fn a_call_with_no_session_is_recorded_as_from_its_client() {
    let (svc, recorded) = recording(service());
    let request = from(Request::new(()), "192.0.2.61");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Absent(Credential::Session), "192.0.2.61".to_string(), None)]
    );
}

#[tokio::test]
async fn a_header_that_is_not_a_bearer_credential_is_recorded() {
    let (svc, recorded) = recording(service());
    let request = from(with_authorization("Basic p3d-marker"), "192.0.2.62");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Malformed(Credential::Session), "192.0.2.62".to_string(), None)]
    );
}

#[tokio::test]
async fn a_session_that_does_not_validate_is_recorded_as_invalid() {
    let (svc, recorded) = recording(service());
    let request = from(with_authorization("Bearer p3d-marker-not-a-session"), "192.0.2.63");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Invalid(Credential::Session), "192.0.2.63".to_string(), None)]
    );
}

#[tokio::test]
async fn a_session_past_its_validity_is_recorded_as_expired() {
    let (svc, recorded) = recording(service());
    let bearer = format!("Bearer {}", expired_session_token());
    let request = from(with_authorization(&bearer), "192.0.2.64");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Expired(Credential::Session), "192.0.2.64".to_string(), None)]
    );
}

#[tokio::test]
async fn a_session_whose_source_is_revoked_is_recorded() {
    let mut svc = service();
    svc.set_revocation_check(Arc::new(EveryTokenRevoked));
    let (svc, recorded) = recording(svc);
    let request = from(authorized(()), "192.0.2.65");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Revoked(Credential::Session), "192.0.2.65".to_string(), None)]
    );
}

#[tokio::test]
async fn a_denied_identity_is_recorded_as_its_principal() {
    let mut svc = service();
    svc.set_identity_enricher(Arc::new(Resolves(EnrichmentOutcome::Denied)));
    let (svc, recorded) = recording(svc);
    let request = from(authorized(()), "192.0.2.66");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_principal(&session_token()).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(
            CallRefusal::IdentityDenied,
            "192.0.2.66".to_string(),
            Some("flight-test".to_string())
        )]
    );
}

#[tokio::test]
async fn an_identity_that_cannot_be_resolved_is_recorded_as_its_principal() {
    let mut svc = service();
    svc.set_identity_enricher(Arc::new(Resolves(EnrichmentOutcome::Unavailable)));
    let (svc, recorded) = recording(svc);
    let request = from(authorized(()), "192.0.2.67");
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_principal(&session_token()).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(
            CallRefusal::IdentityUnavailable,
            "192.0.2.67".to_string(),
            Some("flight-test".to_string())
        )]
    );
}

/// The control: an admitted call, resolved, records nothing.
#[tokio::test]
async fn an_admitted_call_records_nothing() {
    let mut svc = service();
    svc.set_identity_enricher(Arc::new(Resolves(EnrichmentOutcome::Proceed)));
    let (svc, recorded) = recording(svc);
    let request = from(authorized(()), "192.0.2.68");
    let gate = SessionGate::for_call(&svc, &request);
    gate.admit_principal(&session_token()).await.unwrap();
    assert_eq!(taken(&recorded), []);
}

/// Without the server's address, a call comes from its transport peer, and from `unknown`
/// when it has none.
#[tokio::test]
async fn a_call_the_server_named_no_address_for_is_from_unknown() {
    let (svc, recorded) = recording(service());
    let request = Request::new(());
    let gate = SessionGate::for_call(&svc, &request);
    assert!(gate.admit_call(&request).await.is_err());
    assert_eq!(
        taken(&recorded),
        [(CallRefusal::Absent(Credential::Session), "unknown".to_string(), None)]
    );
}

/// Every handler reads a call's session token through the gate, so no refusal of a token
/// can go unrecorded: the token reader is called once in the handlers, by
/// `SessionGate::call_token`.
#[test]
fn only_the_gate_reads_a_calls_session_token() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/flight_server");
    let mut sources = vec![dir.join("handlers.rs")];
    for entry in std::fs::read_dir(dir.join("handlers")).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.extension().is_some_and(|ext| ext == "rs") && !name.ends_with("_tests.rs") {
            sources.push(path);
        }
    }
    let mut calls = Vec::new();
    for path in &sources {
        let source = std::fs::read_to_string(path).unwrap();
        for (at, _) in source.match_indices("extract_session_token(") {
            let function = source.get(..at).and_then(|before| before.rfind("fn ")).map(|start| {
                let name = source.get(start + 3..).unwrap_or_default();
                name.split(['<', '(']).next().unwrap_or_default().to_string()
            });
            calls.push((path.file_name().unwrap().to_string_lossy().into_owned(), function));
        }
    }
    assert_eq!(calls, [("handlers.rs".to_string(), Some("call_token".to_string()))]);
}
