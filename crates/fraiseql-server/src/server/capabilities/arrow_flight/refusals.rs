//! The record of each Flight call the session gate refuses, written as the HTTP transports
//! write theirs: the same kinds, words and steps, naming the client the call came from and
//! the credential it presented.

use fraiseql_arrow::{CallRefusal, Credential};
use fraiseql_core::security::{Provenance, SecurityContext};

use crate::{
    admission::{Origin, Refusal, audit},
    middleware::oidc_auth::{ABSENT, MALFORMED, STEP as AUTHENTICATE},
};

/// The server's audit trail, as the Flight service records its refusals.
pub(super) struct AuditTrail;

impl fraiseql_arrow::RefusalRecorder for AuditTrail {
    fn refused(&self, refusal: CallRefusal, address: &str, principal: Option<&SecurityContext>) {
        let origin = Origin::new(address.to_string(), principal);
        let (kind, reason, presented, step) = match refusal {
            CallRefusal::Absent(credential) => {
                (audit::Kind::AuthFailure, ABSENT, Some(credential), AUTHENTICATE)
            },
            CallRefusal::Malformed(credential) => {
                (audit::Kind::AuthFailure, MALFORMED, Some(credential), AUTHENTICATE)
            },
            CallRefusal::Invalid(credential) => {
                words(&Refusal::TokenInvalid, Some(credential), AUTHENTICATE)
            },
            CallRefusal::Expired(credential) => {
                words(&Refusal::TokenExpired, Some(credential), AUTHENTICATE)
            },
            CallRefusal::Revoked(credential) => {
                words(&Refusal::TokenRevoked, Some(credential), AUTHENTICATE)
            },
            CallRefusal::IdentityDenied => words(&Refusal::IdentityDenied, None, audit::IDENTIFY),
            CallRefusal::IdentityUnavailable => {
                words(&Refusal::IdentityUnavailable, None, audit::IDENTIFY)
            },
        };
        let origin = match presented {
            Some(Credential::Bearer) => origin.presenting(Provenance::BearerToken),
            Some(Credential::Session) => origin.presenting(Provenance::FlightSession),
            None => origin,
        };
        audit::record(kind, reason, &origin, step, None);
    }
}

/// How `refusal` is recorded, of `credential`, at `step`.
const fn words(
    refusal: &Refusal,
    credential: Option<Credential>,
    step: &'static str,
) -> (audit::Kind, &'static str, Option<Credential>, &'static str) {
    (refusal.audit_kind(), refusal.audit_reason(), credential, step)
}
