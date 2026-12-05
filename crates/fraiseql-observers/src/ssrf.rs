//! SSRF URL validation helpers for outbound HTTP connections.
//!
//! The address ranges and hostname aliases come from [`fraiseql_guard::net`], the
//! workspace's single outbound guard. This module owns only URL parsing, the
//! observer error mapping, and the `FRAISEQL_OBSERVERS_ALLOW_INSECURE` policy.

use fraiseql_guard::net::blocked_host_reason;

use crate::error::ObserverError;

/// What a refusal may show of `url`: each URL it lists (comma-separated, as a NATS URL
/// may) as `scheme://host:port`. Never its user info, path or query, any of which can
/// hold a credential; a URL that does not parse shows nothing of itself.
fn shown(url: &str) -> String {
    url.split(',')
        .map(|one| match reqwest::Url::parse(one.trim()) {
            Ok(parsed) => match (parsed.host_str(), parsed.port()) {
                (Some(host), Some(port)) => format!("{}://{host}:{port}", parsed.scheme()),
                (Some(host), None) => format!("{}://{host}", parsed.scheme()),
                (None, _) => format!("a {}: URL", parsed.scheme()),
            },
            Err(_) => "(not a URL)".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Validate that a URL is safe for outbound HTTP contact.
///
/// Rejects URLs targeting private/loopback/link-local IP addresses to prevent
/// server-side request forgery via misconfigured or attacker-controlled URLs.
///
/// # Errors
///
/// Returns `ObserverError::InvalidConfig` if the URL is unparseable or targets
/// a forbidden host.
pub fn validate_outbound_url(url: &str) -> crate::error::Result<()> {
    // The `FRAISEQL_OBSERVERS_ALLOW_INSECURE` bypass is honored only in
    // development environments; refused when any production marker is set.
    // See `crate::insecure_guard` for the full policy.
    if crate::insecure_guard::is_outbound_insecure_allowed() {
        return Ok(());
    }

    let parsed = reqwest::Url::parse(url).map_err(|e| ObserverError::InvalidConfig {
        message: format!("Invalid URL: {e}"),
    })?;

    let host = parsed.host_str().ok_or_else(|| ObserverError::InvalidConfig {
        message: format!("URL has no host: {}", shown(url)),
    })?;

    // Bracket stripping, loopback/metadata hostname aliases and the literal-IP
    // range check all live in the shared guard.
    if let Some(reason) = blocked_host_reason(host) {
        return Err(ObserverError::InvalidConfig {
            message: format!("URL targets {host} — SSRF protection blocked ({reason})"),
        });
    }

    Ok(())
}

/// Resolve the host via DNS and reject if any address is private/reserved.
///
/// Prevents DNS rebinding attacks where an attacker-controlled domain initially
/// resolves to a public IP (passing URL validation) but later resolves to a
/// private IP during the actual HTTP request.
///
/// # Errors
///
/// Returns `ObserverError::InvalidConfig` if DNS resolution fails, returns no
/// addresses, or any resolved address is in a private/reserved range.
pub async fn dns_resolve_and_check(url: &str) -> crate::error::Result<()> {
    // The `FRAISEQL_OBSERVERS_ALLOW_INSECURE` bypass is honored only in
    // development environments; refused when any production marker is set.
    // See `crate::insecure_guard` for the full policy.
    if crate::insecure_guard::is_outbound_insecure_allowed() {
        return Ok(());
    }

    let parsed = reqwest::Url::parse(url).map_err(|e| ObserverError::InvalidConfig {
        message: format!("Invalid URL: {e}"),
    })?;
    let host = parsed.host_str().ok_or_else(|| ObserverError::InvalidConfig {
        message: format!("URL has no host: {}", shown(url)),
    })?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    // The one resolve-and-check (#1360): the alias list, then every resolved address.
    fraiseql_guard::net::resolve::resolve_and_check(host, port)
        .await
        .map(drop)
        .map_err(|refusal| ObserverError::InvalidConfig {
            message: match refusal {
                fraiseql_guard::net::resolve::Refusal::BlockedAddress(ip) => format!(
                    "DNS rebinding attack blocked: host '{host}' resolved to private/reserved IP {ip}"
                ),
                other => format!("host '{host}' refused: {other}"),
            },
        })
}

/// Validate that a NATS URL is safe to connect to.
///
/// Accepts `tls://` always; accepts plaintext `nats://` only when the operator
/// has opted in via `FRAISEQL_NATS_ALLOW_PLAINTEXT` in a non-production
/// environment (L-nats-plaintext). Rejects every other scheme and any
/// private/loopback host.
///
/// # Errors
///
/// Returns `ObserverError::InvalidConfig` if the URL uses an unsupported scheme,
/// uses plaintext `nats://` without an explicit opt-in, or targets a forbidden host.
#[cfg(feature = "nats")]
pub fn validate_nats_url(url: &str) -> crate::error::Result<()> {
    let is_tls = url.starts_with("tls://");
    let is_plaintext = url.starts_with("nats://");
    if !is_tls && !is_plaintext {
        return Err(ObserverError::InvalidConfig {
            message: format!("NATS URL must use nats:// or tls:// scheme (got: {})", shown(url)),
        });
    }
    // L-nats-plaintext: plaintext nats:// has no transport encryption — change-log
    // events would cross the wire in the clear. Refuse it by default; the
    // `FRAISEQL_NATS_ALLOW_PLAINTEXT` escape hatch is honoured only outside
    // production (see `crate::insecure_guard`). tls:// is always allowed.
    if is_plaintext && !crate::insecure_guard::is_nats_plaintext_allowed() {
        return Err(ObserverError::InvalidConfig {
            message: format!(
                "NATS URL uses plaintext nats:// without TLS (got: {}). Use tls:// for an \
                 encrypted connection, or set {}=true in a non-production environment to allow \
                 plaintext.",
                shown(url),
                crate::insecure_guard::NATS_ALLOW_PLAINTEXT_ENV
            ),
        });
    }
    validate_outbound_url(url)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // Reason: tests use unwrap for concise assertions
#[path = "ssrf_tests.rs"]
mod ssrf_tests;

#[cfg(test)]
#[path = "ssrf_corpus_tests.rs"]
mod corpus;
