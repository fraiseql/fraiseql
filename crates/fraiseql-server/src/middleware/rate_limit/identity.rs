//! The identity a per-user rate-limit decision may be keyed on (#1171).
//!
//! #1143 deleted the HTTP per-user allowance, and the reason is the whole design of this
//! module. The only identity available at the limiter came from `extract_jwt_subject`,
//! which base64-decoded a JWT payload and never checked the signature. A fresh key is a
//! fresh *full* bucket, so varying `sub` did not merely grow the map: it handed the
//! caller an unlimited budget. Measured then: 50 of 50 requests allowed against
//! `rps_per_ip = 1, burst = 1`, from one IP, unauthenticated. Deleting it removed a
//! bypass rather than a control.
//!
//! What it left behind is a real gap, though: every HTTP request buckets on its IP, so
//! all the authenticated users behind one egress address share one budget — and the
//! per-user allowance exists precisely because an identified caller is a different risk
//! from an anonymous address.
//!
//! Restoring it needs a *verified* subject, which is what this seam carries: the
//! deployment's own configured validator, not a decoder. A token that does not verify
//! yields `None` and the request falls back to the IP bucket, so a forged JWT cannot
//! mint anything — the property #1143 established, kept as a test.
//!
//! The verification is admission's ([`bearer::validate`]), and the only one a request gets:
//! its answer is left in the request, and the auth layer, which runs later, admits it
//! rather than validating the token again, then checks the session and records any
//! refusal. This layer only reads the subject; what counts as authenticated stays the auth
//! layer's to decide. The check is a signature verify against an already-cached JWKS, not
//! a network call on the hot path.

use std::sync::Arc;

use axum::http::HeaderMap;
use fraiseql_core::security::OidcValidator;

use crate::admission::{bearer, credential::Authorization};

/// The validator a per-user rate-limit decision verifies its subject with.
///
/// An enum rather than a trait object, because the set is closed and known: it is the
/// validator `attach_auth` mounts. Adding another auth mode should be a compile error
/// here as well as there — a `dyn` seam would instead let the limiter silently keep
/// bucketing everyone on their address.
pub enum VerifiedSubject {
    /// OIDC: signature, issuer, audience and expiry, against the deployment's JWKS.
    Oidc(Arc<OidcValidator>),
}

impl VerifiedSubject {
    /// The validator's answer for the request's bearer token, or `None` without one.
    ///
    /// Its subject is the verified `sub`. Every request that is not provably from a known
    /// caller has none: no credential, a malformed one, a bad signature, an expired token.
    /// Those bucket on the client address, which is what keeps #1143's fix intact. The auth
    /// layer admits this answer rather than validating the token again.
    pub async fn validated(&self, headers: &HeaderMap) -> Option<bearer::Validated> {
        let token = bearer_token(headers)?;
        match self {
            Self::Oidc(validator) => Some(bearer::Validated::ask(validator, &token).await),
        }
    }

    /// The verified `sub`, or `None`: [`Self::validated`]'s subject.
    pub async fn subject(&self, headers: &HeaderMap) -> Option<String> {
        self.validated(headers).await?.subject().map(str::to_owned)
    }
}

/// The bearer token, from the `Authorization` header or, when none is sent, the
/// `__Host-access_token` cookie — the same two places
/// [`crate::middleware::oidc_auth_middleware`] looks, so a request cannot be authenticated
/// by the transport and anonymous to the limiter. A header that is not a bearer credential
/// names no subject: the transport refuses it.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    match crate::admission::credential::authorization(headers) {
        Authorization::Bearer(token) => Some(token.to_owned()),
        Authorization::Malformed(_) => None,
        Authorization::Absent => crate::admission::credential::access_cookie(headers),
    }
}
