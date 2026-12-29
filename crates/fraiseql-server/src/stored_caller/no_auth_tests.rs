//! Without the `auth` feature there is no identity to resolve a stored caller against: it
//! is identified through admission by the stored-caller policy's other steps, which pass
//! the principal on as its credential was re-verified. Nothing is refused that a build
//! with `auth` and no resolver would admit.

#![allow(clippy::unwrap_used)] // Reason: test code, a panic is the failure report

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    fraiseql_time::jiff::SignedDuration,
    security::{Provenance, SecurityContext, auth_middleware::AuthenticatedUser},
};
use fraiseql_time::Timestamp;
use serde_json::json;

use super::{CallerChecks, readmit_stored_caller, stored_caller};
use crate::token_revocation::{InMemoryRevocationStore, RevocationStore, TokenRevocationManager};

/// A bearer principal as the validator produces one, issued a minute ago, in `tenant`.
fn bearer(tenant: &str) -> SecurityContext {
    let issued = (Timestamp::now() - SignedDuration::from_secs(60)).as_second();
    let user = AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("user-1"),
        scopes:       vec!["read:orders".to_owned()],
        expires_at:   Timestamp::now() + SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: HashMap::from([
            ("jti".to_owned(), json!("j-live")),
            ("iat".to_owned(), json!(issued)),
        ]),
        provenance:   Provenance::BearerToken,
    };
    SecurityContext::from_token_claims(&user, "req-1".to_owned(), None)
        .with_tenant(tenant)
        .with_role("member".to_owned())
}

/// What a principal acts as: its subject, roles, scopes, tenant and attributes.
type ActsAs = (String, Vec<String>, Vec<String>, Option<String>, Vec<(String, String)>);

fn acts_as(principal: &SecurityContext) -> ActsAs {
    let mut attributes: Vec<(String, String)> = principal
        .attributes
        .iter()
        .map(|(key, value)| (key.clone(), value.to_string()))
        .collect();
    attributes.sort();
    (
        principal.user_id.as_str().to_owned(),
        principal.roles.clone(),
        principal.scopes.clone(),
        principal.tenant_id.as_ref().map(ToString::to_string),
        attributes,
    )
}

/// A live bearer stored with deferred work runs as the principal it was stored as.
#[tokio::test]
async fn a_live_stored_bearer_is_admitted_as_it_was_stored() {
    let store = Arc::new(InMemoryRevocationStore::new());
    let manager = TokenRevocationManager::new(
        Arc::clone(&store) as Arc<dyn RevocationStore>,
        false,
        false,
        3600,
    );
    let principal = bearer("tenant-a");
    let caller = stored_caller(&principal, None).unwrap();
    let readmitted = readmit_stored_caller(
        &caller,
        CallerChecks {
            revocation:       Some(&manager),
            service_accounts: None,
        },
        Timestamp::now(),
        crate::admission::audit::Work::AsyncWorker,
        Some("tenant-a"),
    )
    .await
    .map_err(|refusal| refusal.to_string())
    .unwrap();
    assert_eq!(acts_as(readmitted.context()), acts_as(&principal));
}
