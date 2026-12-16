//! Tenant key resolution from HTTP request context.
//!
//! An authenticated request is served the tenant its token is bound to
//! (`SecurityContext::tenant_id`); client headers may only agree with it. An anonymous
//! request is addressed by `X-Tenant-ID`, then `Host` (via `DomainRegistry`). Under the
//! tenancy runtime, an anonymous request that names no tenant reaches the default tenant
//! only on one of its hosts; any other host is refused as misdirected.
//!
//! The resolver only **extracts and validates** the key format. It does NOT check
//! whether the key is registered — that validation happens in
//! [`TenantExecutorRegistry::executor_for`](super::registry::TenantExecutorRegistry::executor_for).

use std::collections::HashSet;

use axum::http::HeaderMap;
use dashmap::DashMap;
use fraiseql_core::security::SecurityContext;
use fraiseql_error::{FraiseQLError, Result};
use tracing::{debug, info, warn};

use crate::server_config::UnmappedHost;

/// Maximum length of a tenant key accepted from the `X-Tenant-ID` header.
///
/// Derived from the schema-isolation limit so the header validator and the
/// schema-mode DDL helpers agree on a single cap (#333): a schema-mode tenant
/// produces the PostgreSQL identifier `tenant_{key}`, which must fit in
/// [`MAX_PG_IDENTIFIER_LEN`](crate::tenancy::schema_isolation::MAX_PG_IDENTIFIER_LEN)
/// (63), leaving `63 - "tenant_".len()` = 56 usable characters.
pub(crate) const MAX_TENANT_KEY_LEN: usize = crate::tenancy::schema_isolation::MAX_PG_IDENTIFIER_LEN
    - crate::tenancy::schema_isolation::TENANT_SCHEMA_PREFIX.len();

/// Resolves the tenant key from an incoming HTTP request.
pub struct TenantKeyResolver;

impl TenantKeyResolver {
    /// Resolve and validate a tenant key from request context.
    ///
    /// **An authenticated request is served its token's tenant**
    /// (`SecurityContext::tenant_id`, derived from the configured tenant claim). The
    /// `X-Tenant-ID` and `Host` headers are client-controlled: for an authenticated caller
    /// they may only agree with the token. One that names a different tenant is refused,
    /// and so is one sent with a token that binds no tenant at all — otherwise a header
    /// would choose which tenant's executor a principal runs against. With no header, a
    /// token binding no tenant is served by the default executor.
    ///
    /// **An anonymous request** is addressed by its client hints alone: `X-Tenant-ID`,
    /// then `Host` through the domain registry (public per-tenant surfaces). When
    /// `strict` is true, two hints that disagree are refused.
    ///
    /// **Under the tenancy runtime** (`runtime`), an anonymous request with no hint is
    /// the default tenant's only on a host the registry gives it
    /// ([`DomainRegistry::route`]). Any other host, or none, is answered as the registry's
    /// [`UnmappedHost`] policy says: by default refused as misdirected, so the default
    /// tenant is never what a removed or mistyped domain reaches. An `X-Tenant-ID` is a
    /// hint, and is resolved as before whatever the host.
    ///
    /// # Errors
    ///
    /// - `FraiseQLError::Authorization` when an authenticated request's header or `Host` names a
    ///   tenant its token is not bound to.
    /// - `FraiseQLError::Validation` if the `X-Tenant-ID` header contains invalid characters or
    ///   exceeds `MAX_TENANT_KEY_LEN`, or if `strict` is true and an anonymous request's hints
    ///   conflict.
    /// - `FraiseQLError::Misdirected` under the runtime, for an anonymous request with no hint
    ///   whose host the registry does not serve, when its policy refuses one.
    #[doc(hidden)] // Internal-pub: dispatched by GraphQL handler/subscription routes; downstream tenancy goes through TenancyConfig, not this fn.
    pub fn resolve(
        security_context: Option<&SecurityContext>,
        headers: &HeaderMap,
        domain_registry: Option<&DomainRegistry>,
        strict: bool,
        runtime: bool,
    ) -> Result<Option<String>> {
        let hints = Self::client_hints(headers, domain_registry)?;

        if let Some(ctx) = security_context {
            let bound = ctx.tenant_id.as_ref().map(|t| t.0.as_str());
            if let Some((source, named)) =
                hints.iter().find(|(_, named)| Some(named.as_str()) != bound)
            {
                warn!(
                    source,
                    named, "authenticated request names a tenant its token does not bind"
                );
                return Err(FraiseQLError::unauthorized(format!(
                    "the request names tenant '{named}' ({source}), which the caller's token \
                     is not bound to"
                )));
            }
            return Ok(bound.map(str::to_string));
        }

        if let [(first, a), rest @ ..] = hints.as_slice() {
            if let Some((second, b)) = rest.iter().find(|(_, b)| b != a) {
                warn!("Tenant source conflict detected: {first}: {a}, {second}: {b}");
                if strict {
                    return Err(FraiseQLError::Validation {
                        message: format!(
                            "Conflicting tenant values from sources: {first}: {a}, {second}: {b}"
                        ),
                        path:    None,
                    });
                }
            }
        }
        if let Some((_, key)) = hints.into_iter().next() {
            return Ok(Some(key));
        }
        match domain_registry {
            Some(registry) if runtime => registry.default_tenant_for(host(headers)).map(|()| None),
            _ => Ok(None),
        }
    }

    /// The tenants a request's client-controlled headers name, in priority order:
    /// `X-Tenant-ID` (format-validated), then `Host` through the domain registry.
    fn client_hints(
        headers: &HeaderMap,
        domain_registry: Option<&DomainRegistry>,
    ) -> Result<Vec<(&'static str, String)>> {
        let mut hints = Vec::new();
        if let Some(value) = headers.get("X-Tenant-ID").and_then(|v| v.to_str().ok()) {
            validate_tenant_key(value)?;
            hints.push(("X-Tenant-ID", value.to_string()));
        }
        if let (Some(registry), Some(host)) = (domain_registry, host(headers)) {
            if let Some(key) = registry.lookup(host) {
                hints.push(("Host", key));
            }
        }
        Ok(hints)
    }
}

/// The request's `Host` header, if it has one that is text. An HTTP/2 request's
/// `:authority` reaches here as `Host` too: the router presents it as one
/// (`server::routing::authority`).
fn host(headers: &HeaderMap) -> Option<&str> {
    headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok())
}

/// The host name `host` names, as routing compares it.
///
/// It is ASCII-lowercased, without its port and without one trailing dot, so
/// `API.Example.com.:443` is `api.example.com`. An `IPv6` literal keeps its brackets
/// (`[::1]:8080` is `[::1]`).
///
/// `None` when there is no host to compare: an empty name, a port that is not one to five
/// digits, or an unbracketed name with more than one `:`.
#[must_use]
pub fn normalise_host(host: &str) -> Option<String> {
    let (name, port) = match host.strip_prefix('[') {
        Some(literal) => {
            let end = literal.find(']')? + 2;
            (host.get(..end)?, host.get(end..)?.strip_prefix(':'))
        },
        None => match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        },
    };
    let rest_is_port = host.len() == name.len() || port.is_some_and(is_port);
    let name = name.strip_suffix('.').unwrap_or(name);
    (rest_is_port && !name.is_empty() && name != "[]").then(|| name.to_ascii_lowercase())
}

/// [`normalise_host`] for a host name an operator writes in configuration: no port, and
/// none of the characters a scheme, path, query or user part would bring.
#[must_use]
pub fn normalise_bare_host(entry: &str) -> Option<String> {
    let bare = !entry.contains(['/', '?', '#', '@']) && !entry.chars().any(char::is_whitespace);
    normalise_host(entry).filter(|name| bare && name.len() + 1 >= entry.len())
}

fn is_port(port: &str) -> bool {
    (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit())
}

/// Validate that a tenant key from the `X-Tenant-ID` header is safe.
///
/// The accepted alphabet (`[a-zA-Z0-9_]`) and length cap ([`MAX_TENANT_KEY_LEN`])
/// match the schema-mode DDL helpers in
/// [`crate::tenancy::schema_isolation`] so a key accepted here is also usable
/// for schema-mode provisioning (#333). Hyphens, previously accepted, are now
/// rejected because PostgreSQL schema identifiers cannot contain them.
///
/// # Errors
///
/// Returns `FraiseQLError::Validation` if the key is too long or contains
/// characters outside `[a-zA-Z0-9_]`.
pub(crate) fn validate_tenant_key(key: &str) -> Result<()> {
    if key.len() > MAX_TENANT_KEY_LEN {
        return Err(FraiseQLError::validation(format!(
            "X-Tenant-ID exceeds maximum length of {MAX_TENANT_KEY_LEN} characters"
        )));
    }
    if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(FraiseQLError::validation(
            "X-Tenant-ID contains invalid characters (allowed: a-zA-Z0-9_)",
        ));
    }
    Ok(())
}

/// Maps custom domains to tenant keys, and says which hosts the default tenant answers.
///
/// Every domain and host is compared as [`normalise_host`] gives it, so a mapping matches
/// whatever the case, trailing dot or port of the request's `Host`.
///
/// Thread-safe via `DashMap` — concurrent reads and writes without external locking.
pub struct DomainRegistry {
    domains:       DashMap<String, String>,
    unmapped:      UnmappedHost,
    default_hosts: HashSet<String>,
}

impl DomainRegistry {
    /// Create an empty domain registry that refuses every host it does not map.
    #[must_use]
    pub fn new() -> Self {
        Self::with_default_hosts(UnmappedHost::Refuse, HashSet::new())
    }

    /// Create an empty domain registry that answers a host it does not map as `unmapped`
    /// says, unless it is one of `default_hosts` (already normalised, as
    /// [`TenancyRuntimeConfig::normalised_default_hosts`](crate::server_config::TenancyRuntimeConfig::normalised_default_hosts)
    /// gives them).
    #[must_use]
    pub fn with_default_hosts(unmapped: UnmappedHost, default_hosts: HashSet<String>) -> Self {
        Self {
            domains: DashMap::new(),
            unmapped,
            default_hosts,
        }
    }

    /// Register a domain → tenant key mapping, replacing the domain's mapping if it has
    /// one. Returns the domain as it is stored and compared, `None` (and nothing stored)
    /// when it is not a host name ([`normalise_host`]).
    pub fn register(&self, domain: &str, tenant_key: impl Into<String>) -> Option<String> {
        let domain = normalise_host(domain)?;
        self.domains.insert(domain.clone(), tenant_key.into());
        Some(domain)
    }

    /// Remove a domain mapping. Returns `true` if the domain was registered.
    #[must_use]
    pub fn remove(&self, domain: &str) -> bool {
        normalise_host(domain).is_some_and(|domain| self.domains.remove(&domain).is_some())
    }

    /// The tenant key `host` (a `Host` header's value, or a domain as the admin API
    /// names it) is mapped to.
    #[must_use]
    pub fn lookup(&self, host: &str) -> Option<String> {
        self.domains.get(&normalise_host(host)?).map(|v| v.clone())
    }

    /// Whether the default tenant answers an anonymous request on `host` (`None`: the
    /// request has no host). It does on one of its hosts, and on any other only when
    /// the policy is [`UnmappedHost::Default`].
    ///
    /// # Errors
    ///
    /// `FraiseQLError::Misdirected` for any other host, or none, under
    /// [`UnmappedHost::Refuse`].
    pub fn default_tenant_for(&self, host: Option<&str>) -> Result<()> {
        let served = host.and_then(normalise_host).is_some_and(|h| self.default_hosts.contains(&h));
        if served || self.unmapped == UnmappedHost::Default {
            return Ok(());
        }
        // Debug, not warn: any client can send these, and each is audited already.
        debug!("anonymous request on a host no tenant is served on");
        Err(FraiseQLError::Misdirected)
    }

    /// Say at boot how a host no tenant is served on is answered, and warn when the
    /// default tenant has no host at all: every anonymous request that names no tenant
    /// is then refused.
    pub fn report_policy(&self) {
        let mut hosts: Vec<&str> = self.default_hosts.iter().map(String::as_str).collect();
        hosts.sort_unstable();
        info!(
            unmapped_host = ?self.unmapped,
            default_hosts = ?hosts,
            "tenancy runtime: an anonymous request on a host no tenant is mapped to is \
             answered by the default tenant only on its default hosts, unless unmapped_host \
             is \"default\""
        );
        if self.unmapped == UnmappedHost::Refuse && hosts.is_empty() {
            warn!(
                "tenancy runtime: [tenancy.runtime] default_hosts is empty, so every \
                 anonymous request that names no tenant is answered 421; list the default \
                 tenant's hosts there"
            );
        }
    }

    /// List all registered domain → tenant key mappings.
    #[must_use]
    pub fn domains(&self) -> Vec<(String, String)> {
        self.domains.iter().map(|e| (e.key().clone(), e.value().clone())).collect()
    }

    /// The domains mapped to `tenant_key`, sorted.
    #[must_use]
    pub fn domains_of(&self, tenant_key: &str) -> Vec<String> {
        let mut domains: Vec<String> = self
            .domains
            .iter()
            .filter(|e| e.value() == tenant_key)
            .map(|e| e.key().clone())
            .collect();
        domains.sort();
        domains
    }

    /// Number of registered domains.
    #[must_use]
    pub fn len(&self) -> usize {
        self.domains.len()
    }

    /// Whether the registry has no domains.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }
}

impl Default for DomainRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
