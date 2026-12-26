//! A principal stored to act again later, and the check it passes before it does.
//!
//! Work that runs after the request that asked for it (a function dispatch replayed by the
//! ledger's sweep, an async operation run by its worker) acts for the caller recorded
//! with it, re-verified when the work runs by the rule of the authenticator it came from.

use fraiseql_core::security::{AdmittedCaller, Provenance, SecurityContext};

/// The caller stored with deferred work: the principal, and for a service account a
/// fingerprint of the secret it was configured with.
///
/// Both fields are required, `credential` included (it is `null` for any other principal): a
/// row missing either reads as an unknown caller and is not acted for.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StoredCaller {
    principal:  SecurityContext,
    /// For a service account, a fingerprint of the secret it is configured with, taken from
    /// the authenticator that admitted the request, in the same request, before its write
    /// commits. That authenticator is built once at boot from the secret's environment
    /// variable and a schema reload never replaces it (`security` is boot-frozen), so the
    /// secret it fingerprints is the one the request presented: a rotation only takes effect
    /// on a restart, which is exactly what a replay is compared across.
    #[serde(deserialize_with = "Option::deserialize")]
    credential: Option<String>,
}

/// What a dispatch records about the principal whose write triggered it.
pub(crate) fn stored_caller(
    principal: &SecurityContext,
    service_accounts: Option<&crate::service_account::ServiceAccountAuthenticator>,
) -> Option<serde_json::Value> {
    let credential = match principal.provenance() {
        Some(Provenance::ServiceAccount) => {
            service_accounts.and_then(|accounts| accounts.credential_fingerprint(principal))
        },
        _ => None,
    };
    serde_json::to_value(StoredCaller {
        principal: principal.clone(),
        credential,
    })
    .ok()
}

/// What a replay re-verifies a stored caller against: the request path's revocation check,
/// and the service accounts configured now.
#[derive(Clone, Copy, Default)]
pub(crate) struct CallerChecks<'a> {
    /// The request path's revocation manager, when the server checks revocation.
    pub revocation:       Option<&'a crate::token_revocation::TokenRevocationManager>,
    /// The service accounts configured now.
    pub service_accounts: Option<&'a crate::service_account::ServiceAccountAuthenticator>,
}

/// The principal a recorded dispatch acts for when it runs again: the caller stored with it,
/// only while that caller could still act, by the rule of the authenticator it came from
/// (D1, "caller, bounded").
///
/// - A bearer token: not expired at `now`, and it passes the request path's revocation check
///   (admission's [`check_claims`](crate::admission::revocation::check_claims), single-token and
///   subject-wide) with the `jti` and `iat` it carried.
/// - A service account: still configured, with the same ceiling and the same secret.
/// - Any other authenticator (an API key, a `run_as` job, an impersonation preview, a Flight
///   session), or none recorded: not re-verifiable here, so not acted for.
///
/// No stored caller is `Ok(None)`: the dispatch runs as the function's `run_as` identity.
///
/// # Errors
///
/// Why the caller is not acted for, naming its authenticator: the row is dead-lettered with
/// it.
async fn replay_caller(
    caller: Option<&serde_json::Value>,
    checks: CallerChecks<'_>,
    now: fraiseql_time::Timestamp,
) -> Result<Option<SecurityContext>, CallerRefusal> {
    let Some(caller) = caller else {
        return Ok(None);
    };
    let StoredCaller {
        principal,
        credential,
    } = serde_json::from_value(caller.clone()).map_err(|_| {
        CallerRefusal::credential(
            NOT_REVERIFIABLE,
            "the recorded caller is not in a form this server reads".to_string(),
        )
    })?;
    match principal.provenance() {
        Some(Provenance::BearerToken) => {
            if principal.expires_at <= now {
                return Err(CallerRefusal::credential(
                    crate::admission::TOKEN_EXPIRED,
                    format!("the caller's bearer token expired at {}", principal.expires_at),
                ));
            }
            if let Some(revocation) = checks.revocation {
                let jti = principal.attributes.get("jti").and_then(serde_json::Value::as_str);
                let iat = principal.attributes.get("iat").and_then(serde_json::Value::as_i64);
                crate::admission::revocation::check_claims(
                    revocation,
                    jti,
                    principal.user_id.as_str(),
                    iat,
                )
                .await
                .map_err(|_| {
                    CallerRefusal::credential(
                        crate::admission::TOKEN_REVOKED,
                        "the caller's bearer token no longer passes the revocation check"
                            .to_string(),
                    )
                })?;
            }
        },
        Some(Provenance::ServiceAccount) => {
            checks
                .service_accounts
                .ok_or_else(|| "no service accounts are configured now".to_string())
                .and_then(|accounts| accounts.still_grants(&principal, credential.as_deref()))
                .map_err(|reason| CallerRefusal::credential(ACCOUNT_CHANGED, reason))?;
        },
        Some(other) => {
            return Err(CallerRefusal::credential(
                NOT_REVERIFIABLE,
                format!(
                    "the caller was authenticated by {}, which is not re-verified to act again",
                    other.describe()
                ),
            ));
        },
        None => {
            return Err(CallerRefusal::credential(
                NOT_REVERIFIABLE,
                "the caller's authenticator is not recorded".to_string(),
            ));
        },
    }
    Ok(Some(principal))
}

/// Why a stored caller whose record is not a [`StoredCaller`] is not acted for: its token
/// cannot be checked against revocation (no `jti`, no `iat`, no authenticator recorded), so
/// it is refused as a revoked token is.
pub(crate) const UNCHECKABLE_CALLER: &str = "the recorded caller cannot be checked against token \
                                             revocation; resubmit with a live credential";

/// What a credential refusal of a stored caller is recorded as when it cannot be checked
/// again: an unreadable record, or an authenticator that is not re-verified.
const NOT_REVERIFIABLE: &str = "caller not re-verifiable";

/// What a credential refusal of a stored service account is recorded as: it is no longer
/// configured, or no longer with the ceiling and secret it was stored with.
const ACCOUNT_CHANGED: &str = "service account changed";

/// Why a stored caller is not acted for again. Its words, [`Display`](std::fmt::Display),
/// are what the deferred work fails with. [`readmit_stored_caller`] has recorded it.
#[derive(Debug)]
pub(crate) enum CallerRefusal {
    /// The caller's credential no longer admits it, or cannot be checked again.
    Credential {
        /// What the record says: the refusal's class, never the credential.
        class:  &'static str,
        /// What the deferred work fails with.
        reason: String,
    },
    /// Identity resolution denied the caller.
    #[cfg(feature = "auth")]
    IdentityDenied,
    /// Identity resolution could not reach its source.
    #[cfg(feature = "auth")]
    IdentityUnavailable,
}

impl CallerRefusal {
    const fn credential(class: &'static str, reason: String) -> Self {
        Self::Credential { class, reason }
    }

    /// Record this refusal of the caller's credential, the caller stored as `caller`, by the
    /// work that runs for it from `address`, in tenant `requested`: an authentication
    /// failure at `check_revocation`, as admission records a revoked token for a request.
    /// An identity refusal is recorded by admission, at `identify`.
    fn record(&self, caller: &serde_json::Value, address: &str, requested: &str) {
        use crate::admission::audit;
        let class = match self {
            Self::Credential { class, .. } => class,
            #[cfg(feature = "auth")]
            Self::IdentityDenied | Self::IdentityUnavailable => return,
        };
        let principal = serde_json::from_value::<StoredCaller>(caller.clone())
            .map(|stored| stored.principal)
            .or_else(|_| serde_json::from_value::<SecurityContext>(caller.clone()))
            .ok();
        let origin = audit::Origin::new(address.to_string(), principal.as_ref());
        audit::record(
            audit::Kind::AuthFailure,
            class,
            &origin,
            "check_revocation",
            Some(requested),
        );
    }
}

impl std::fmt::Display for CallerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Credential { reason, .. } => f.write_str(reason),
            #[cfg(feature = "auth")]
            Self::IdentityDenied => f.write_str(crate::identity::EnrichmentOutcome::DENIED_MESSAGE),
            #[cfg(feature = "auth")]
            Self::IdentityUnavailable => {
                f.write_str(crate::identity::EnrichmentOutcome::UNAVAILABLE_MESSAGE)
            },
        }
    }
}

/// Admit a stored caller again, as `/graphql` would admit that principal now, before the
/// work recorded with it runs:
///
/// 1. [`replay_caller`]: the token is not expired and passes the revocation check (single token and
///    subject-wide), or the service account is still configured with the same ceiling and secret.
/// 2. A bearer principal's enrichment is cleared: the `fraiseql.enriched.*` fields, the mark, and
///    the roles enrichment recorded it added. Left in place, they would stand in lieu of a resolve.
///    The roles its token carried are kept. A service account keeps its configured fields: they are
///    part of its authenticated principal, and step 1 has just compared them with the configuration
///    now.
/// 3. The principal is identified through admission
///    ([`identify_stored`](crate::admission::identify_stored)): assigned roles and enrichment,
///    refused as `/graphql` refuses them.
///
/// The work runs from `address` (the async worker or the function ledger's replay) in tenant
/// `requested`, `None` for the default one. A refusal is recorded once, naming both: a
/// credential's at `check_revocation`, identity's at `identify`.
///
/// # Errors
///
/// Why the caller is not acted for, recorded.
pub(crate) async fn readmit_stored_caller(
    caller: &serde_json::Value,
    checks: CallerChecks<'_>,
    #[cfg(feature = "auth")] identity: &crate::identity::RequestIdentity,
    now: fraiseql_time::Timestamp,
    address: &str,
    requested: Option<&str>,
) -> Result<AdmittedCaller, CallerRefusal> {
    let requested = requested.unwrap_or(crate::admission::audit::DEFAULT_TENANT_NAME);
    let uncheckable =
        || CallerRefusal::credential(NOT_REVERIFIABLE, UNCHECKABLE_CALLER.to_string());
    let credential = async {
        if serde_json::from_value::<StoredCaller>(caller.clone()).is_err() {
            return Err(uncheckable());
        }
        replay_caller(Some(caller), checks, now).await?.ok_or_else(uncheckable)
    };
    let mut principal = credential
        .await
        .inspect_err(|refusal| refusal.record(caller, address, requested))?;
    if principal.provenance() == Some(Provenance::BearerToken) {
        clear_enrichment(&mut principal);
    }
    #[cfg(feature = "auth")]
    {
        use crate::admission::Refusal;
        crate::admission::identify_stored(identity, address, requested, principal)
            .await
            .map_err(|refusal| match refusal {
                Refusal::IdentityUnavailable => CallerRefusal::IdentityUnavailable,
                _ => CallerRefusal::IdentityDenied,
            })?
            .into_caller()
            // A principal went in, so one comes out; were none to, it is not acted for.
            .ok_or_else(uncheckable)
            .inspect_err(|refusal| refusal.record(caller, address, requested))
    }
    #[cfg(not(feature = "auth"))]
    {
        let _ = address;
        Ok(crate::admission::not_identified(principal))
    }
}

/// Remove what enrichment added to `principal`: the roles it recorded adding, the reserved
/// fields, and the mark that says it ran.
fn clear_enrichment(principal: &mut SecurityContext) {
    let added = principal.enrichment_roles();
    principal.roles.retain(|role| !added.contains(role));
    principal.attributes.retain(|key, _| {
        !key.starts_with(fraiseql_core::security::ENRICHED_NAMESPACE_PREFIX)
            && key != SecurityContext::ENRICHMENT_ATTRIBUTE
            && key != SecurityContext::ENRICHMENT_ROLES_ATTRIBUTE
    });
}

// The readmission resolves identity, which is built only with `auth`.
#[cfg(test)]
mod replay_tests;
#[cfg(all(test, feature = "auth"))]
mod tests;
