//! What the tests of a long-lived response's close share, on every transport: a bearer
//! principal, the claims of its token, a revocation store that has revoked that token, and
//! the one record a close writes.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    fraiseql_time::{Timestamp, jiff::SignedDuration},
    security::{AuthenticatedUser, Provenance},
    types::UserId,
};

use crate::{
    admission::audit::{self, captured},
    middleware::oidc_auth::SessionTokenClaims,
    token_revocation::{InMemoryRevocationStore, RevocationStore as _, TokenRevocationManager},
};

/// The subject every close test's principal is.
pub const SUBJECT: &str = "streamer";

/// The `jti` of the principal's token, the one [`revoked`] revokes.
pub const JTI: &str = "jti-closed";

/// A bearer principal of [`SUBJECT`] whose token expires `expires_in` from now: in the
/// past for a negative duration.
pub fn bearer(expires_in: SignedDuration) -> AuthenticatedUser {
    AuthenticatedUser {
        user_id:      UserId::new(SUBJECT),
        scopes:       vec![],
        expires_at:   Timestamp::now() + expires_in,
        email:        None,
        display_name: None,
        extra_claims: HashMap::new(),
        provenance:   Provenance::BearerToken,
    }
}

/// An hour from now, or ago.
pub const HOUR: SignedDuration = SignedDuration::from_hours(1);

/// The claims of the principal's token, issued now.
pub fn claims() -> SessionTokenClaims {
    SessionTokenClaims {
        jti: Some(JTI.to_string()),
        iat: Some(Timestamp::now().as_second()),
    }
}

/// A revocation manager whose store has revoked [`JTI`], and nothing else.
pub async fn revoked() -> Arc<TokenRevocationManager> {
    let store = Arc::new(InMemoryRevocationStore::new());
    store.revoke(JTI, 3600).await.unwrap();
    Arc::new(TokenRevocationManager::new(store, false, false, 3600))
}

/// A revocation manager whose store has revoked nothing.
pub fn unrevoked() -> Arc<TokenRevocationManager> {
    Arc::new(TokenRevocationManager::new(
        Arc::new(InMemoryRevocationStore::new()),
        false,
        false,
        3600,
    ))
}

/// The one record written on this thread since the last take, which must record a close
/// at [`audit::RECHECK`], of `event_type`, for `reason`, by [`SUBJECT`]; its context.
pub fn take_the_close(event_type: &str, reason: &str) -> String {
    let entries = captured::take_entries();
    assert_eq!(entries.len(), 1, "one record for one close: {entries:?}");
    let entry = &entries[0];
    assert_eq!(entry.event_type.as_str(), event_type, "{entry:?}");
    assert_eq!(entry.operation, audit::RECHECK, "{entry:?}");
    assert_eq!(entry.error_message.as_deref(), Some(reason), "{entry:?}");
    assert_eq!(entry.subject.as_deref(), Some(SUBJECT), "{entry:?}");
    entry.context.clone().unwrap_or_default()
}

/// Nothing was recorded on this thread since the last take.
pub fn assert_no_record(what: &str) {
    let entries = captured::take_entries();
    assert!(entries.is_empty(), "{what} writes no record: {entries:?}");
}
