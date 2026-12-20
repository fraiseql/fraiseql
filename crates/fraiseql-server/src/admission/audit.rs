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

use axum::http::HeaderMap;
use fraiseql_core::{
    security::{Provenance, SecurityContext},
    utils::text::truncate_at_char_boundary,
};

use super::Refusal;

/// The longest a context value is kept, in bytes: a client-named tenant is cut here, so a
/// record stays within the logger's bounds whatever the header held.
const MAX_VALUE_LEN: usize = 256;

/// Who sent a request, as its refusal's record names them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub struct Origin {
    /// The client address, as the rate limiter resolves it.
    address:    String,
    /// The principal's subject, `None` before authentication.
    subject:    Option<String>,
    /// The tenant the principal is bound to, [`DEFAULT_TENANT_NAME`] for a principal
    /// bound to none, `None` before authentication.
    tenant:     Option<String>,
    /// How the principal authenticated, `None` before authentication.
    provenance: Option<Provenance>,
}

impl Origin {
    /// A request from `address`, by `principal`.
    #[must_use]
    pub fn new(address: String, principal: Option<&SecurityContext>) -> Self {
        Self {
            address,
            subject: principal.map(|ctx| ctx.user_id.0.clone()),
            // A principal bound to no tenant runs as the default tenant.
            tenant: principal.map(|ctx| {
                ctx.tenant_id.as_ref().map_or(DEFAULT_TENANT_NAME, |t| t.0.as_str()).to_string()
            }),
            provenance: principal.and_then(SecurityContext::provenance),
        }
    }

    /// The same client, now known as `principal`.
    #[must_use]
    pub fn as_principal(&self, principal: Option<&SecurityContext>) -> Self {
        Self::new(self.address.clone(), principal)
    }

    /// The same client, its principal bound to `tenant`: a principal that carries no
    /// [`SecurityContext`], such as a tenant administrator.
    #[must_use]
    pub fn bound_to(mut self, tenant: String) -> Self {
        self.tenant = Some(tenant);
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
        &self.address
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        use fraiseql_auth::audit::logger::{AuditEntry, AuditEventType, get_audit_logger};
        let entry = AuditEntry {
            event_type:    match kind {
                Kind::AuthFailure => AuditEventType::AuthFailure,
                Kind::AdmissionRefused => AuditEventType::AdmissionRefused,
                Kind::AuthorizationDenied => AuditEventType::AuthorizationDenied,
            },
            secret_type:   secret_type(presented),
            subject:       origin.subject.clone(),
            operation:     step.to_string(),
            success:       false,
            error_message: Some(reason.to_string()),
            context:       Some(context(&[
                ("peer_ip", Some(origin.address.as_str())),
                ("tenant", origin.tenant.as_deref()),
                ("requested_tenant", requested),
            ])),
            chain_hash:    None,
        };
        #[cfg(test)]
        captured::push(&entry);
        get_audit_logger().log_entry(entry);
    }
    #[cfg(not(feature = "auth"))]
    let _ = (kind, reason, presented, origin, step, requested);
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

/// The records this thread wrote, for a unit test.
#[cfg(all(test, feature = "auth"))]
pub(crate) mod captured;

#[cfg(test)]
#[path = "audit_tests.rs"]
mod tests;
