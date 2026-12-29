//! The audit record of a refused request.
//!
//! Every admission step that refuses a request writes one record through [`refused`],
//! so a transport cannot refuse without one: the transport only maps the [`Refusal`] to
//! its wire. A credential or identity refusal is an `auth_failure`; a tenant, quota, cost
//! or identity-source refusal an `admission_refused`.
//!
//! No field of a record carries a credential. The words are the refusal's own
//! ([`Refusal::audit_reason`]), never the token's or the key's, and the context names
//! only the client address and the tenants: `peer_ip="…"; tenant="…";
//! requested_tenant="…"`, each value quoted and escaped, so a value cannot add a field.
//!
//! One client's credential and tenant refusals are recorded up to a number per window, the
//! rest summarised ([`limiter`]); `audit_logging_enabled = false` in the server's schema
//! records no refusal at all.

use std::sync::{Arc, OnceLock};

use axum::http::HeaderMap;
use fraiseql_core::{
    security::{AuthenticatedUser, Provenance, SecurityContext},
    utils::text::truncate_at_char_boundary,
};

use super::Refusal;
use crate::middleware::rate_limit::DeferredAddress;

/// The longest a context value is kept, in bytes: a client-named tenant is cut here, so a
/// record stays within the logger's bounds whatever the header held.
const MAX_VALUE_LEN: usize = 256;

/// Who sent a request, as its refusal's record names them.
///
/// A request that is admitted is never recorded, so it reads none of this: the address is
/// kept unresolved until a record or [`Origin::address`] reads it, and the principal's
/// names are copied once and shared by every clone.
#[derive(Debug, Clone)]
#[cfg_attr(test, derive(Default))]
pub struct Origin {
    /// The client address, as the rate limiter resolves it.
    address:    Address,
    /// The principal's names, `None` before authentication.
    names:      Option<Arc<Names>>,
    /// How the principal authenticated, `None` before authentication.
    provenance: Option<Provenance>,
    /// The work the server runs for a stored caller, `None` for a client's request.
    work:       Option<Work>,
}

/// Work the server runs later for a caller it stored, which has no client of its own: its
/// records name the work where a request's name the client address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Work {
    /// An async operation, run by the worker: [`ASYNC_WORKER`].
    AsyncWorker,
    /// A function's own work, or a dispatch the function ledger replays: [`FUNCTION`].
    Function,
}

impl Work {
    /// The address its records name.
    #[must_use]
    pub const fn address(self) -> &'static str {
        match self {
            Self::AsyncWorker => ASYNC_WORKER,
            Self::Function => FUNCTION,
        }
    }
}

/// A client address: given, or read when first asked for.
#[derive(Debug, Clone, Default)]
struct Address {
    /// The address, once given or read.
    read:     OnceLock<String>,
    /// What it is read from, when it was not given.
    deferred: Option<DeferredAddress>,
}

impl Address {
    fn given(address: String) -> Self {
        Self {
            read:     OnceLock::from(address),
            deferred: None,
        }
    }

    fn get(&self) -> &str {
        self.read.get_or_init(|| {
            self.deferred.as_ref().map_or_else(String::new, DeferredAddress::resolve)
        })
    }
}

/// The names a record gives the principal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Names {
    /// The principal's subject, `None` for a principal that carries no
    /// [`SecurityContext`].
    subject: Option<String>,
    /// The tenant the principal is bound to, [`DEFAULT_TENANT_NAME`] for a principal
    /// bound to none.
    tenant:  Option<String>,
}

/// Two origins are equal when a record would name them alike: the same address, principal
/// and credential, however the address was given.
impl PartialEq for Origin {
    fn eq(&self, other: &Self) -> bool {
        self.names == other.names
            && self.provenance == other.provenance
            && self.address() == other.address()
    }
}

impl Eq for Origin {}

impl Origin {
    /// A request from `address`, by `principal`.
    #[must_use]
    pub fn new(address: String, principal: Option<&SecurityContext>) -> Self {
        Self::from_address(Address::given(address), principal)
    }

    /// The server's own `work` for a stored caller, `principal`.
    #[must_use]
    pub fn of_work(work: Work, principal: Option<&SecurityContext>) -> Self {
        Self {
            work: Some(work),
            ..Self::new(work.address().to_owned(), principal)
        }
    }

    /// A request whose address is read from `address` only when a record needs it.
    pub(crate) fn deferred(address: DeferredAddress) -> Self {
        Self::from_address(
            Address {
                read:     OnceLock::new(),
                deferred: Some(address),
            },
            None,
        )
    }

    fn from_address(address: Address, principal: Option<&SecurityContext>) -> Self {
        Self {
            address,
            names: principal.map(|ctx| {
                Arc::new(Names {
                    subject: Some(ctx.user_id.0.clone()),
                    // A principal bound to no tenant runs as the default tenant.
                    tenant:  Some(
                        ctx.tenant_id
                            .as_ref()
                            .map_or(DEFAULT_TENANT_NAME, |t| t.0.as_str())
                            .to_string(),
                    ),
                })
            }),
            provenance: principal.and_then(SecurityContext::provenance),
            work: None,
        }
    }

    /// The same client, now known as `principal`.
    #[must_use]
    pub fn as_principal(&self, principal: Option<&SecurityContext>) -> Self {
        Self {
            work: self.work,
            ..Self::from_address(self.address.clone(), principal)
        }
    }

    /// The same client, named as the principal a validated bearer token names: its subject,
    /// and the tenant `tenant_claim` reads. For the record of a refused session, which
    /// serves nothing.
    #[must_use]
    pub fn naming_bearer(&self, user: &AuthenticatedUser, tenant_claim: &str) -> Self {
        let principal = SecurityContext::from_token_claims(user, String::new(), Some(tenant_claim));
        self.as_principal(Some(&principal))
    }

    /// The same client, its principal bound to `tenant`: a principal that carries no
    /// [`SecurityContext`], such as a tenant administrator.
    #[must_use]
    pub fn bound_to(mut self, tenant: String) -> Self {
        Arc::make_mut(self.names.get_or_insert_with(Arc::default)).tenant = Some(tenant);
        self
    }

    /// The same client, having presented a credential of `provenance` that was refused
    /// before it named a principal: what the record says was presented.
    #[must_use]
    pub const fn presenting(mut self, provenance: Provenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    /// The client address.
    #[must_use]
    pub fn address(&self) -> &str {
        self.address.get()
    }

    #[cfg(feature = "auth")]
    fn subject(&self) -> Option<&str> {
        self.names.as_ref()?.subject.as_deref()
    }

    #[cfg(feature = "auth")]
    fn tenant(&self) -> Option<&str> {
        self.names.as_ref()?.tenant.as_deref()
    }

    #[cfg(feature = "auth")]
    const fn work(&self) -> Option<Work> {
        self.work
    }
}

/// How a record names the default tenant.
///
/// A record names it wherever a request is known to run as it or a resource is known to be
/// its: a principal bound to no tenant, a request resolved to the default executor, an
/// object the default tenant holds.
///
/// The default tenant has no key, so a record would otherwise leave the field out, and
/// read as naming no tenant at all. A field is left out only where no tenant is known: a
/// request with no principal, or a request that names none. The name sits outside the tenant key
/// alphabet (`[a-zA-Z0-9_]`), so no tenant key can equal it.
pub const DEFAULT_TENANT_NAME: &str = "(default)";

/// The address a refusal by the async-operations worker is recorded from: it runs an
/// operation after the request that submitted it, with no client of its own.
pub const ASYNC_WORKER: &str = "(async worker)";

/// The address a refusal of a function's own work is recorded from: a dispatched
/// function's query, or a dispatch the ledger replays, has no client of its own.
pub const FUNCTION: &str = "(function)";

/// The tenant a request's headers name, if any: `X-Tenant-ID`, else `Host`.
#[must_use]
pub fn requested_tenant(headers: &HeaderMap) -> Option<String> {
    ["X-Tenant-ID", "Host"].iter().find_map(|name| {
        headers
            .get(*name)
            .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
    })
}

/// The step a credential refusal is recorded at, on every transport: a credential that is
/// absent, malformed, ambiguous or does not validate.
pub const AUTHENTICATE: &str = "authenticate";

/// The step an identity refusal is recorded at, on every transport.
pub const IDENTIFY: &str = "identify";

/// The step a long-lived response's close is recorded at: its principal's token expired or
/// was revoked, or its subject is identified as no one, after the response opened.
pub const RECHECK: &str = "recheck";

/// What a refusal is recorded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The credential did not authenticate: `auth_failure`.
    AuthFailure,
    /// The request was refused for its tenant: `admission_refused`.
    AdmissionRefused,
    /// The principal may not read what the request selects: `authorization_denied`.
    AuthorizationDenied,
}

/// Record `refusal` of a request from `origin` at admission `step`, which named
/// `requested` as its tenant.
pub fn refused(refusal: &Refusal, origin: &Origin, step: &'static str, requested: Option<&str>) {
    let presented = refusal.presented().or(origin.provenance);
    write(refusal.audit_kind(), refusal.audit_reason(), presented, origin, step, requested);
}

/// Record a refusal of `kind` by a transport's own check, which refuses without a
/// [`Refusal`].
///
/// The request came from `origin`, was refused at `step` and named `requested` as its
/// tenant. `reason` is the refusal's class, never the request's words.
pub fn record(
    kind: Kind,
    reason: &'static str,
    origin: &Origin,
    step: &'static str,
    requested: Option<&str>,
) {
    write(kind, reason, origin.provenance, origin, step, requested);
}

/// Record that `origin`'s principal was denied `resource` by the operation named
/// `operation`, in a request that runs as `requested`, naming the credential the
/// principal authenticated with.
pub(crate) fn denied(origin: &Origin, resource: &str, operation: &str, requested: Option<&str>) {
    write(
        Kind::AuthorizationDenied,
        resource,
        origin.provenance,
        origin,
        operation,
        requested,
    );
}

/// The record's secret type: the credential `presented`, a bearer token when none is
/// known.
#[cfg(feature = "auth")]
const fn secret_type(presented: Option<Provenance>) -> fraiseql_auth::audit::logger::SecretType {
    use fraiseql_auth::audit::logger::SecretType;
    match presented {
        Some(Provenance::ApiKey) => SecretType::ApiKey,
        Some(Provenance::ServiceAccount | Provenance::SystemJob) => SecretType::ServiceAccount,
        Some(Provenance::FlightSession) => SecretType::SessionToken,
        Some(Provenance::Impersonation) => SecretType::AdminToken,
        // A bearer token, nothing known, or a provenance this build does not map yet.
        _ => SecretType::JwtToken,
    }
}

#[cfg_attr(not(feature = "auth"), allow(clippy::missing_const_for_fn))] // Reason: without `auth` the body only discards its arguments
fn write(
    kind: Kind,
    reason: &str,
    presented: Option<Provenance>,
    origin: &Origin,
    step: &str,
    requested: Option<&str>,
) {
    #[cfg(feature = "auth")]
    {
        use fraiseql_auth::audit::logger::{AuditEntry, AuditEventType};
        let verdict = limiter::admit(kind, origin, requested);
        limiter::write_summaries(verdict.summaries);
        if !verdict.write {
            return;
        }
        let entry = AuditEntry {
            event_type:    match kind {
                Kind::AuthFailure => AuditEventType::AuthFailure,
                Kind::AdmissionRefused => AuditEventType::AdmissionRefused,
                Kind::AuthorizationDenied => AuditEventType::AuthorizationDenied,
            },
            secret_type:   secret_type(presented),
            subject:       origin.subject().map(str::to_owned),
            operation:     step.to_string(),
            success:       false,
            error_message: Some(reason.to_string()),
            context:       Some(context(&[
                ("peer_ip", Some(origin.address())),
                ("tenant", origin.tenant()),
                ("requested_tenant", requested),
            ])),
            chain_hash:    None,
        };
        log(entry);
    }
    #[cfg(not(feature = "auth"))]
    let _ = (kind, reason, presented, origin, step, requested);
}

/// Write `entry` to the process's audit logger.
#[cfg(feature = "auth")]
fn log(entry: fraiseql_auth::audit::logger::AuditEntry) {
    #[cfg(test)]
    captured::push(&entry);
    fraiseql_auth::audit::logger::get_audit_logger().log_entry(entry);
}

/// A record's context: each present field as `name="value"`, joined by `; `. The value
/// is quoted and escaped as a JSON string, after being cut to 256 bytes.
#[must_use]
pub fn context(fields: &[(&str, Option<&str>)]) -> String {
    context_bounded(fields, MAX_VALUE_LEN)
}

/// [`context`], each value cut to `max_value_len` bytes: for a record that keeps a longer
/// value, such as a statement's preview.
#[must_use]
pub fn context_bounded(fields: &[(&str, Option<&str>)], max_value_len: usize) -> String {
    fields
        .iter()
        .filter_map(|(name, value)| {
            let value = truncate_at_char_boundary((*value)?, max_value_len);
            let quoted = serde_json::to_string(value).unwrap_or_default();
            Some(format!("{name}={quoted}"))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// How many refusal records one client writes.
#[cfg(feature = "auth")]
pub mod limiter;

/// The records this thread wrote, for a unit test.
#[cfg(all(test, feature = "auth"))]
pub(crate) mod captured;

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
