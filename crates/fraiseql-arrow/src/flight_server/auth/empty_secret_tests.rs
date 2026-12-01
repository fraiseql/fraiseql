//! An empty session secret is not a key. A token signed under one could be computed by
//! anyone, so the service neither signs with it nor verifies against it: both are the
//! server's configuration error, never a session.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use std::collections::HashMap;

use fraiseql_core::{
    fraiseql_time::{Timestamp, jiff::SignedDuration},
    security::{Provenance, auth_middleware::AuthenticatedUser},
    types::UserId,
};

use super::{create_session_token, validate_session};
use crate::flight_server::SessionSource;

const SECRET: &str = "a-flight-session-secret-of-test-length";

fn user() -> AuthenticatedUser {
    AuthenticatedUser {
        user_id:      UserId::new("user-1"),
        scopes:       Vec::new(),
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   Provenance::BearerToken,
    }
}

const fn source() -> SessionSource {
    SessionSource {
        jti: None,
        iat: None,
    }
}

#[test]
fn no_session_token_is_signed_with_an_empty_secret() {
    let status = create_session_token(&user(), source(), "").unwrap_err();
    assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
}

/// A genuine token, and one presented to a service whose secret is empty: the service
/// refuses it as its own error, before anything about the token is believed.
#[test]
fn no_session_token_is_verified_against_an_empty_secret() {
    let genuine = create_session_token(&user(), source(), SECRET).unwrap();
    validate_session(&genuine, SECRET).expect("the control: the same token under the secret");
    let status = validate_session(&genuine, "").unwrap_err();
    assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
}
