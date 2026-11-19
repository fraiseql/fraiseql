//! Core action implementations (webhook, Slack, email).
//!
//! This module implements the core action executors:
//! - Webhook: POST to HTTP endpoint
//! - Slack: Send messages to Slack webhook
//! - Email: Send emails via SMTP
//!
//! Each action handles template rendering, retry logic, and error handling.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use fraiseql_guard::net::pinned::PinnedResolver;
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::Mailbox,
    transport::smtp::authentication::Credentials,
};
use reqwest::Client;
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::{
    config::{EmailSmtpConfig, SmtpTlsMode},
    error::{ObserverError, Result},
    event::EntityEvent,
};

#[cfg(test)]
mod delivery_tests;
#[cfg(test)]
mod tests;

/// Default HTTP request timeout for outbound webhook calls.
///
/// Prevents a slow or non-responsive endpoint from blocking the executor
/// indefinitely.  Operators can override this by constructing the client
/// manually via [`WebhookAction::with_timeout`].
pub(crate) const DEFAULT_WEBHOOK_TIMEOUT_SECS: u64 = 30;

/// Header carrying the HMAC-SHA256 signature of the webhook body.
///
/// Stripe-compatible shape (`t=<unix_ts>,v1=<hex>`); verifiable with
/// `fraiseql-webhooks`'s `StripeVerifier` (#345).
pub(crate) const WEBHOOK_SIGNATURE_HEADER: &str = "X-FraiseQL-Signature-256";

/// Header carrying the event id: the change-log row UUID, identical on every
/// redelivery of that row, so a receiver can drop a repeat (#1505).
///
/// The body is the entity row or a template over it and carries no event identity.
/// The header is not covered by the signature, which signs `t.body` only.
pub(crate) const WEBHOOK_EVENT_ID_HEADER: &str = "X-FraiseQL-Event-Id";

/// Compute the Stripe-shape signature header value for the exact `body_bytes`.
///
/// Returns `t=<ts>,v1=<hex>` where the HMAC-SHA256 is taken over the byte
/// sequence `"<ts>.<body>"` — byte-identical to the signing base used by
/// `fraiseql_webhooks::signature::stripe::StripeVerifier`
/// (`format!("{t}.{}", String::from_utf8_lossy(body))`), so a receiver can
/// verify the payload with that verifier.
///
/// `body_bytes` MUST be the exact bytes transmitted on the wire (see
/// [`WebhookAction::execute`], which signs the same buffer it sends) — signing a
/// re-serialization can diverge from the transmitted bytes and fail every
/// external verification.
pub(crate) fn webhook_signature(secret: &str, ts: i64, body_bytes: &[u8]) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let ts_str = ts.to_string();
    let mut signed = Vec::with_capacity(ts_str.len() + 1 + body_bytes.len());
    signed.extend_from_slice(ts_str.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body_bytes);

    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts a key of any length");
    mac.update(&signed);
    let hex = hex::encode(mac.finalize().into_bytes());

    format!("t={ts},v1={hex}")
}

/// Validate an outbound URL for SSRF risk before sending a request.
///
/// Rejects:
/// - Non-HTTP(S) schemes (`file://`, `ftp://`, etc.)
/// - Loopback addresses (`localhost`, `127.x.x.x`, `::1`)
/// - RFC 1918 private ranges (10/8, 172.16/12, 192.168/16)
/// - Link-local (169.254/16), CGNAT (100.64/10), ULA (`fc00::/7`)
///
/// Attacker-controlled observer configs could redirect outbound webhook
/// calls to AWS EC2 metadata (`169.254.169.254`), internal Kubernetes
/// services (`svc.cluster.local`), or any other SSRF target.
///
/// # Errors
///
/// Returns `ObserverError::ActionPermanentlyFailed` if the URL uses a
/// non-HTTP(S) scheme or resolves to a blocked address range.
pub(crate) fn validate_outbound_url(url: &str) -> Result<()> {
    // The `FRAISEQL_OBSERVERS_ALLOW_INSECURE` bypass is honored only in
    // development environments; the centralised guard refuses it when any
    // production marker is set (KUBERNETES_SERVICE_HOST, FRAISEQL_ENV=production,
    // FRAISEQL_PROFILE=production).  See `insecure_guard` module docs.
    if crate::insecure_guard::is_outbound_insecure_allowed() {
        return Ok(());
    }

    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(ObserverError::ActionPermanentlyFailed {
            reason: format!(
                "Outbound URL must use http:// or https:// scheme: {}",
                fraiseql_guard::redact::Url(url)
            ),
        });
    }

    // Extract the host portion: strip the scheme, take the authority (up to the first
    // / ? #), and drop any `user:password@` userinfo, so the host after the last `@` is
    // what is judged. IPv6 literals use bracket notation [addr]:port — handle separately
    // so we don't split on the `:` inside the brackets and miss the closing `]`.
    #[allow(clippy::string_slice)] // Reason: `lower` is `url` ASCII-lowercased, so its ASCII scheme
    // prefix has the same byte length in `url`
    let after_scheme = if lower.starts_with("https://") {
        &url[8..]
    } else {
        &url[7..]
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let after_scheme = authority.rsplit_once('@').map_or(authority, |(_userinfo, host)| host);
    let host = if after_scheme.starts_with('[') {
        // IPv6 bracket notation: extract everything up to and including the `]`.
        after_scheme.find(']').map_or_else(
            || after_scheme.split(['/', '?', '#']).next().unwrap_or(""),
            #[allow(clippy::string_slice)] // Reason: `end` is the offset of an ASCII `]`
            |end| &after_scheme[..=end],
        )
    } else {
        after_scheme.split(['/', ':', '?', '#']).next().unwrap_or("")
    };

    if is_ssrf_blocked_host_obs(host) {
        return Err(ObserverError::ActionPermanentlyFailed {
            reason: format!(
                "Outbound URL targets a private/loopback address (SSRF protection): {}",
                fraiseql_guard::redact::Url(url)
            ),
        });
    }

    Ok(())
}

/// Header-name fragments that mark a header as likely to carry a secret.
///
/// Such a header's value is masked before any debug-level logging, and refused as a
/// literal where a webhook is declared in the schema. Case-insensitive substring match:
/// catches `Authorization`, `X-API-Key`, `x-api-key`, `Cookie`, `X-Auth-Secret`, etc.
/// Intentionally broad: false-positives (masking a non-sensitive header) are acceptable;
/// false-negatives (printing a real bearer token) are not (#346).
pub const SECRET_HEADER_NEEDLES: &[&str] = &[
    "authorization",
    "api-key",
    "cookie",
    "password",
    "secret",
    "token",
];

/// Whether a header named `name` is likely to carry a secret: its name contains one of
/// [`SECRET_HEADER_NEEDLES`], whatever its case.
#[must_use]
pub fn is_secret_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_HEADER_NEEDLES.iter().any(|needle| lower.contains(needle))
}

/// Returns a copy of `headers` with the values of any name matching
/// [`SECRET_HEADER_NEEDLES`] (case-insensitive substring) replaced with
/// `"<redacted>"`.  Used by the webhook dispatch debug-logging path so
/// bearer tokens and API keys do not leak to log aggregation.
pub(crate) fn redact_secret_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let safe_value = if is_secret_header_name(name) {
                "<redacted>".to_owned()
            } else {
                value.clone()
            };
            (name.clone(), safe_value)
        })
        .collect()
}

/// Extracts the host portion of a URL for INFO-level logging.  Strips
/// scheme, userinfo, port, path, query, and fragment so the INFO line
/// carries only the destination host — not embedded credentials or
/// per-request query-string secrets (#346).  Falls back to `"<invalid>"`
/// when the URL cannot be parsed by `reqwest::Url`.
pub(crate) fn url_host_only(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "<invalid>".to_owned())
}

/// Returns `true` for hostnames and literal IPs that are blocked as SSRF targets.
///
/// Delegates to [`fraiseql_guard::net`]. The copy this replaced lived in the same
/// crate as `ssrf.rs`'s copy and disagreed with it: it accepted `0.0.0.0/8`,
/// every `IPv4`-mapped address, and the whole `fe80::/10` link-local range.
fn is_ssrf_blocked_host_obs(host: &str) -> bool {
    fraiseql_guard::net::blocked_host_reason(host).is_some()
}

/// Validate that no header name or value contains HTTP header injection characters.
///
/// HTTP/1.1 forbids:
/// - `\r` and `\n` inside field names and values (RFC 7230 §3.2, header injection)
/// - `\0` (NUL byte) which can truncate strings in C-based HTTP stacks
/// - `:` in header *names* (RFC 7230 §3.2 token rule; colons are the name/value separator)
///
/// An attacker who can supply custom observer headers could otherwise inject
/// arbitrary headers or corrupt the HTTP request.
///
/// # Errors
///
/// Returns `ObserverError::ActionPermanentlyFailed` if any name or value
/// contains a disallowed byte.
pub(crate) fn validate_headers(headers: &HashMap<String, String>) -> Result<()> {
    for (name, value) in headers {
        if name.contains('\r') || name.contains('\n') || name.contains('\0') {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: format!(
                    "Invalid webhook header name — contains CR/LF/NUL (header injection): {name:?}"
                ),
            });
        }
        if name.contains(':') {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: format!(
                    "Invalid webhook header name — contains colon (name/value separator): {name:?}"
                ),
            });
        }
        if value.contains('\r') || value.contains('\n') || value.contains('\0') {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: format!(
                    "Invalid webhook header value for '{name}' — contains CR/LF/NUL (header injection)"
                ),
            });
        }
    }
    Ok(())
}

/// Map an HTTP response status to a `WebhookResponse` (success) or the
/// appropriate `ObserverError` variant (failure).
///
/// - 2xx → `Ok(WebhookResponse { success: true, … })`
/// - 4xx except 429 → `Err(ActionPermanentlyFailed)` — retrying will not help
/// - 429, 5xx, other → `Err(ActionExecutionFailed)` — transient, eligible for retry
///
/// 429 Too Many Requests is transient because the server indicated it *can*
/// accept the request after a retry window; routing it to DLQ immediately would
/// discard actionable work.
pub(crate) fn classify_http_status(
    status: reqwest::StatusCode,
    duration_ms: f64,
) -> Result<WebhookResponse> {
    if status.is_success() {
        Ok(WebhookResponse {
            status_code: status.as_u16(),
            success: true,
            duration_ms,
        })
    } else if status.is_redirection() {
        // The receiver answers every retry with the same redirect, and it is not followed.
        Err(ObserverError::ActionPermanentlyFailed {
            reason: not_following(status, ""),
        })
    } else if status.is_client_error() && status != reqwest::StatusCode::TOO_MANY_REQUESTS {
        // 4xx (except 429): permanent failure — retrying will not help; route directly to DLQ.
        Err(ObserverError::ActionPermanentlyFailed {
            reason: format!("HTTP {status} (client error — will not retry)"),
        })
    } else {
        // 5xx / 429 / other: transient failure — eligible for retry backoff.
        Err(ObserverError::ActionExecutionFailed {
            reason: format!("HTTP {status} response"),
        })
    }
}

/// Why a delivery answered with the redirection `status` failed for good.
fn not_following(status: reqwest::StatusCode, action: &str) -> String {
    format!(
        "{action}HTTP {status}: deliveries do not follow redirects; point the observer at the \
         final URL"
    )
}

/// Log, at DEBUG only, where a redirection `response` points: the URL may carry
/// credentials, so it stays out of WARN and the error.
fn debug_redirect_target(response: &reqwest::Response, host: &str) {
    if response.status().is_redirection() {
        debug!(
            host,
            location = ?response.headers().get(reqwest::header::LOCATION),
            "the receiver answered with a redirect, which deliveries do not follow"
        );
    }
}

/// The client an action delivers with.
///
/// The URL checks in `execute` see the URL a delivery names, so the client goes there and
/// nowhere else: it follows no redirect (a 3xx is the receiver's answer, classified like
/// any other status), connects only to addresses [`PinnedResolver`] checked on its own
/// lookup, and uses no proxy, through which that lookup would name the proxy instead.
fn delivery_client(timeout: Duration, action: &str) -> Client {
    delivery_client_with(timeout, PinnedResolver::new(), action)
}

/// [`delivery_client`], resolving with `resolver`.
fn delivery_client_with(timeout: Duration, resolver: PinnedResolver, action: &str) -> Client {
    let resolver = resolver.unchecked_when(crate::insecure_guard::is_outbound_insecure_allowed);
    Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .dns_resolver(std::sync::Arc::new(resolver))
        .no_proxy()
        .build()
        // Building fails only when the TLS backend cannot initialise, where
        // `Client::default()` panics too; a client built any other way would follow
        // redirects or resolve unchecked.
        .unwrap_or_else(|e| unbuildable(action, &e))
}

#[allow(clippy::panic)] // Reason: no client can deliver; `Client::default()` panics here too
fn unbuildable(action: &str, error: &reqwest::Error) -> Client {
    panic!("the {action} HTTP client cannot be built: {error}")
}

/// Webhook action executor
pub struct WebhookAction {
    /// HTTP client for making requests
    client: Client,
}

impl WebhookAction {
    /// Create a new webhook action executor with the default 30-second timeout.
    ///
    /// # Panics
    ///
    /// When the TLS backend cannot be initialised.
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: delivery_client(
                Duration::from_secs(DEFAULT_WEBHOOK_TIMEOUT_SECS),
                "WebhookAction",
            ),
        }
    }

    /// Create a webhook action executor with a custom request timeout.
    ///
    /// # Panics
    ///
    /// When the TLS backend cannot be initialised.
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            client: delivery_client(timeout, "WebhookAction"),
        }
    }

    /// Execute webhook action
    ///
    /// `method` is the HTTP verb to use (`None` means `POST`); an unparseable
    /// method fails loud rather than silently posting (#612 item 12).
    ///
    /// # Errors
    ///
    /// Returns `ObserverError` if the HTTP request fails or the response is not 2xx.
    #[allow(clippy::cognitive_complexity)] // Reason: sequential HTTP request/response handling with logging and error classification
    pub async fn execute(
        &self,
        url: &str,
        method: Option<&str>,
        headers: &HashMap<String, String>,
        body_template: Option<&str>,
        signing_secret: Option<&str>,
        event: &EntityEvent,
    ) -> Result<WebhookResponse> {
        let start = std::time::Instant::now();

        // INFO emits delivery METADATA only — host, event id, dispatch lifecycle.
        // Full URL (may carry credentials in query string), headers (may carry
        // bearer tokens / API keys), and body (may carry PII rows) are demoted
        // to DEBUG and TRACE so the default INFO log level no longer leaks
        // secrets or PII into log aggregation (#346).  Headers are redacted
        // even at DEBUG: bearer-style values are replaced with `<redacted>`.
        let host = url_host_only(url);
        let event_id = event.id;
        debug!(
            "WebhookAction.execute() called: host={host}, event_id={event_id}, body_template_present={}",
            body_template.is_some()
        );
        debug!("  URL (full): {}", fraiseql_guard::redact::Url(url));
        debug!("  Headers (redacted): {:?}", redact_secret_headers(headers));
        debug!("  Body template: {:?}", body_template);

        // SECURITY: Reject URLs that target private/loopback addresses (SSRF protection).
        validate_outbound_url(url)?;
        // SECURITY: DNS rebinding prevention — resolve and reject private IPs.
        crate::ssrf::dns_resolve_and_check(url).await?;
        // SECURITY: Reject headers that contain CR/LF to prevent header injection.
        validate_headers(headers)?;

        // Prepare request body
        let body = if let Some(template) = body_template {
            // Simple template substitution: replace {{ field }} with event.data[field]
            self.render_body_template(template, &event.data)?
        } else {
            // Default: send the event as JSON
            event.data.clone()
        };

        // Rendered body MAY contain PII (entity rows).  Reserved for TRACE so a
        // production INFO log stream never carries customer data even from a
        // valid event.
        tracing::trace!(
            event_id = %event_id,
            host = %host,
            "  Body: {}",
            serde_json::to_string(&body).unwrap_or_else(|_| "<invalid json>".to_string())
        );

        // Serialize the body ONCE so the signature (below) covers the EXACT
        // bytes sent on the wire. `.json()` re-serializes and could diverge
        // (key order / whitespace), making every external signature
        // verification fail (#345).
        let body_bytes =
            serde_json::to_vec(&body).map_err(|e| ObserverError::ActionExecutionFailed {
                reason: format!("Failed to serialize webhook body: {e}"),
            })?;

        // Build request. `method` defaults to POST; an explicit but unparseable
        // verb fails loud rather than silently posting (#612 item 12).
        let http_method =
            match method {
                None => reqwest::Method::POST,
                Some(m) => reqwest::Method::from_bytes(m.to_ascii_uppercase().as_bytes()).map_err(
                    |_| ObserverError::InvalidActionConfig {
                        reason: format!("Webhook action has an invalid HTTP method '{m}'"),
                    },
                )?,
            };
        let mut request = self.client.request(http_method, url);

        // Add headers (already validated above), tracking whether the operator
        // set a Content-Type so we don't duplicate it.
        let mut has_content_type = false;
        for (key, value) in headers {
            if key.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            // The event id is the receiver's dedup key; configuration must not be
            // able to replace it with a constant.
            if key.eq_ignore_ascii_case(WEBHOOK_EVENT_ID_HEADER) {
                continue;
            }
            request = request.header(key, value);
        }
        if !has_content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
        }
        request = request.header(WEBHOOK_EVENT_ID_HEADER, event_id.to_string());

        // Sign the exact transmitted bytes if a signing secret is configured.
        if let Some(secret) = signing_secret {
            let ts = fraiseql_time::Timestamp::now().as_second();
            let signature = webhook_signature(secret, ts, &body_bytes);
            request = request.header(WEBHOOK_SIGNATURE_HEADER, signature);
        }

        info!(
            action_type = "webhook",
            event_id = %event_id,
            host = %host,
            "Webhook dispatch starting"
        );

        // Send request — `.body(body_bytes)` sends the exact bytes we signed.
        let response = request.body(body_bytes).send().await.map_err(|e| {
            ObserverError::ActionExecutionFailed {
                reason: format!("HTTP request failed: {e}"),
            }
        })?;

        let status = response.status();
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        info!(
            action_type = "webhook",
            event_id = %event_id,
            host = %host,
            status_code = status.as_u16(),
            duration_ms = duration_ms,
            "Webhook dispatch complete"
        );
        debug_redirect_target(&response, &host);

        classify_http_status(status, duration_ms)
    }

    /// Render a webhook body template against the event's data.
    ///
    /// A template that parses as JSON is rendered as a tree: a string that is exactly one
    /// `{{ path }}` takes that value with its own JSON type, and a string with embedded
    /// placeholders interpolates their text (an embedded `null` is refused, never the text
    /// `null`). Any other template is substituted as text, string values JSON-escaped so they
    /// cannot leave their string (H11), then parsed as JSON if it can be. Paths are dotted
    /// (`customer.email`); a placeholder the event cannot fill refuses the delivery.
    ///
    /// # Errors
    ///
    /// `ObserverError::TemplateRenderingFailed` naming the unmatched placeholder or the
    /// embedded null.
    #[allow(clippy::unused_self)] // Reason: method is part of a public API / trait consistency
    pub(crate) fn render_body_template(&self, template: &str, data: &Value) -> Result<Value> {
        if let Ok(tree) = serde_json::from_str::<Value>(template) {
            return render_tree(tree, data);
        }
        let rendered = substitute(template, data, |value| match value {
            Value::String(s) => Ok(json_escape_inner(s)),
            other => Ok(other.to_string()),
        })?;
        Ok(serde_json::from_str(&rendered).unwrap_or(Value::String(rendered)))
    }
}

/// The value at the dotted `path` (`customer.email`) inside `data`, if every segment exists.
fn lookup<'a>(data: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(data, |value, segment| value.get(segment))
}

/// The path of a string that is exactly one placeholder (`{{ path }}`), if it is one.
fn whole_placeholder(s: &str) -> Option<&str> {
    let inner = s.trim().strip_prefix("{{")?.strip_suffix("}}")?.trim();
    (!inner.is_empty() && !inner.contains("{{") && !inner.contains("}}")).then_some(inner)
}

fn unmatched(path: &str) -> ObserverError {
    ObserverError::TemplateRenderingFailed {
        reason: format!("the event has no value for the template placeholder `{{{{ {path} }}}}`"),
    }
}

/// The first `{{ path }}` in `text`: the text before it, the text between its braces as
/// written (untrimmed), and the text after it. `None` when `text` holds no complete
/// placeholder.
fn next_placeholder(text: &str) -> Option<(&str, &str, &str)> {
    let (before, rest) = text.split_once("{{")?;
    let (inner, after) = rest.split_once("}}")?;
    Some((before, inner, after))
}

/// Fill each `{{ path }}` of `text` in one pass, left to right: `fill(path)` answers the
/// text that replaces it, or `None` to keep the placeholder as written.
///
/// Only the template is scanned. Text a placeholder is replaced by is copied to the output
/// and never read again, so a value that itself holds `{{ other }}` is delivered as
/// written instead of pulling in another field of the event the template did not name.
pub(crate) fn fill_placeholders<E>(
    text: &str,
    mut fill: impl FnMut(&str) -> std::result::Result<Option<String>, E>,
) -> std::result::Result<String, E> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, inner, after)) = next_placeholder(rest) {
        out.push_str(before);
        if let Some(value) = fill(inner.trim())? {
            out.push_str(&value);
        } else {
            // Kept as written: the braces and the text between them.
            out.push_str("{{");
            out.push_str(inner);
            out.push_str("}}");
        }
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

/// The text a `{{ key }}` text template writes for a top-level field of `data`: a
/// string as is, any other value as its JSON. `None` when `data` has no such field.
pub(crate) fn top_level_text(data: &Value, key: &str) -> Option<String> {
    data.as_object()?.get(key).map(|value| match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    })
}

/// Replace every `{{ path }}` in `text` by `render(value at path)`.
fn substitute(
    text: &str,
    data: &Value,
    render: impl Fn(&Value) -> Result<String>,
) -> Result<String> {
    fill_placeholders(text, |path| {
        lookup(data, path).ok_or_else(|| unmatched(path)).and_then(&render).map(Some)
    })
}

/// The dotted paths a webhook body template reads from the event's data, in order of
/// appearance: the placeholders `WebhookAction` looks up when it renders the template.
///
/// A template that parses as JSON is read as a tree, so only its string values are
/// templates (its keys are left as written); any other template is read as text. A path
/// the event cannot fill refuses the delivery, so a caller that knows the entity's fields
/// can refuse the template before any event fires.
#[must_use]
pub fn body_template_placeholders(template: &str) -> Vec<String> {
    fn scan(text: &str, paths: &mut Vec<String>) {
        let mut rest = text;
        while let Some((_, inner, after)) = next_placeholder(rest) {
            paths.push(inner.trim().to_string());
            rest = after;
        }
    }
    fn walk(node: &Value, paths: &mut Vec<String>) {
        match node {
            Value::String(s) => scan(s, paths),
            Value::Array(items) => items.iter().for_each(|item| walk(item, paths)),
            Value::Object(map) => map.values().for_each(|value| walk(value, paths)),
            _ => {},
        }
    }
    let mut paths = Vec::new();
    match serde_json::from_str::<Value>(template) {
        Ok(tree) => walk(&tree, &mut paths),
        Err(_) => scan(template, &mut paths),
    }
    paths
}

/// Render a JSON template tree: whole-placeholder strings take the typed value, strings with
/// embedded placeholders interpolate their text. Keys are left as written.
fn render_tree(node: Value, data: &Value) -> Result<Value> {
    match node {
        Value::String(s) => {
            if let Some(path) = whole_placeholder(&s) {
                return lookup(data, path).cloned().ok_or_else(|| unmatched(path));
            }
            if !s.contains("{{") {
                return Ok(Value::String(s));
            }
            substitute(&s, data, |value| match value {
                Value::String(text) => Ok(text.clone()),
                Value::Null => Err(ObserverError::TemplateRenderingFailed {
                    reason: format!("a null value cannot be embedded in the string {s:?}"),
                }),
                other => Ok(other.to_string()),
            })
            .map(Value::String)
        },
        Value::Array(items) => items
            .into_iter()
            .map(|item| render_tree(item, data))
            .collect::<Result<_>>()
            .map(Value::Array),
        Value::Object(map) => map
            .into_iter()
            .map(|(key, value)| Ok((key, render_tree(value, data)?)))
            .collect::<Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        other => Ok(other),
    }
}

/// JSON-escape `s` for embedding inside a surrounding JSON string literal,
/// returning the escaped content WITHOUT the wrapping quotes.
///
/// Used to substitute attacker-controlled string field values into a webhook
/// body template so they cannot break out of their JSON string context and
/// inject sibling keys (H11).
fn json_escape_inner(s: &str) -> String {
    let quoted = Value::String(s.to_owned()).to_string();
    quoted
        .strip_prefix('"')
        .and_then(|q| q.strip_suffix('"'))
        .unwrap_or(&quoted)
        .to_owned()
}

impl Default for WebhookAction {
    fn default() -> Self {
        Self::new()
    }
}

/// Response from webhook execution
#[derive(Debug, Clone)]
pub struct WebhookResponse {
    /// HTTP status code
    pub status_code: u16,
    /// Whether execution was successful
    pub success:     bool,
    /// Duration in milliseconds
    pub duration_ms: f64,
}

/// Slack action executor
pub struct SlackAction {
    /// HTTP client for making requests
    client: Client,
}

impl SlackAction {
    /// Create a new Slack action executor
    ///
    /// # Panics
    ///
    /// When the TLS backend cannot be initialised.
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: delivery_client(
                Duration::from_secs(DEFAULT_WEBHOOK_TIMEOUT_SECS),
                "SlackAction",
            ),
        }
    }

    /// Execute Slack action
    ///
    /// # Errors
    ///
    /// Returns `ObserverError` if the webhook URL is invalid, the HTTP request fails,
    /// or the Slack API returns a non-success response.
    pub async fn execute(
        &self,
        webhook_url: &str,
        channel: Option<&str>,
        message_template: Option<&str>,
        event: &EntityEvent,
    ) -> Result<SlackResponse> {
        let start = std::time::Instant::now();

        // Prepare message
        let message = if let Some(template) = message_template {
            self.render_message_template(template, &event.data)
        } else {
            format!(
                "Event: {} on {} (ID: {})",
                event.event_type.as_str(),
                event.entity_type,
                event.entity_id
            )
        };

        // Build Slack payload
        let mut payload = json!({
            "text": message,
            "type": "mrkdwn"
        });

        if let Some(ch) = channel {
            payload["channel"] = Value::String(ch.to_string());
        }

        // SECURITY: Reject URLs that target private/loopback addresses (SSRF protection).
        validate_outbound_url(webhook_url)?;
        // SECURITY: DNS rebinding prevention — resolve and reject private IPs.
        crate::ssrf::dns_resolve_and_check(webhook_url).await?;

        // Send request
        let response = self.client.post(webhook_url).json(&payload).send().await.map_err(|e| {
            ObserverError::ActionExecutionFailed {
                reason: format!("Slack webhook failed: {e}"),
            }
        })?;

        let status = response.status();
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;

        if status.is_success() {
            Ok(SlackResponse {
                status_code: status.as_u16(),
                success: true,
                duration_ms,
            })
        } else if status.is_redirection() {
            debug_redirect_target(&response, &url_host_only(webhook_url));
            Err(ObserverError::ActionPermanentlyFailed {
                reason: not_following(status, "Slack "),
            })
        } else if status.is_client_error() {
            Err(ObserverError::ActionPermanentlyFailed {
                reason: format!("Slack HTTP {status} (client error — will not retry)"),
            })
        } else {
            Err(ObserverError::ActionExecutionFailed {
                reason: format!("Slack HTTP {status} response"),
            })
        }
    }

    #[allow(clippy::unused_self)] // Reason: method is part of a public API / trait consistency
    pub(crate) fn render_message_template(&self, template: &str, data: &Value) -> String {
        render_text_template(template, data)
    }
}

impl Default for SlackAction {
    fn default() -> Self {
        Self::new()
    }
}

/// Response from Slack execution
#[derive(Debug, Clone)]
pub struct SlackResponse {
    /// HTTP status code
    pub status_code: u16,
    /// Whether execution was successful
    pub success:     bool,
    /// Duration in milliseconds
    pub duration_ms: f64,
}

/// Email action executor: sends email over SMTP via `lettre` (#349).
///
/// Constructed with an optional [`EmailSmtpConfig`]. When SMTP is configured,
/// [`execute`](EmailAction::execute) renders the body template, builds a message,
/// and sends it -- classifying SMTP failures as transient (retryable) or permanent
/// (DLQ). When SMTP is **not** configured, `execute` fails loud (permanent) rather
/// than reporting a phantom success, so a non-sending email integration is always
/// surfaced instead of silently dropping messages.
pub struct EmailAction {
    /// Built SMTP transport + sender address, or `None` when SMTP is unconfigured.
    sender: Option<SmtpSender>,
}

/// A built SMTP transport paired with its configured sender address.
struct SmtpSender {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from:      Mailbox,
}

impl EmailAction {
    /// Create an email action with **no** SMTP backend.
    ///
    /// [`execute`](EmailAction::execute) fails permanently until a transport is
    /// configured via [`from_smtp_config`](EmailAction::from_smtp_config).
    #[must_use]
    pub const fn new() -> Self {
        Self { sender: None }
    }

    /// Build an email action from optional SMTP configuration.
    ///
    /// `None` yields a no-SMTP action (execute fails loud). `Some(cfg)` builds a
    /// `lettre` transport: the TLS mode selects STARTTLS / implicit-TLS /
    /// plaintext, and credentials are resolved from the configured env-var names.
    ///
    /// # Errors
    ///
    /// Returns [`ObserverError::InvalidConfig`] if the `from` address is
    /// unparseable, the relay cannot be constructed, `username_env` is set without
    /// `password_env`, or a configured credential env var is missing.
    pub fn from_smtp_config(config: Option<&EmailSmtpConfig>) -> Result<Self> {
        let Some(cfg) = config else {
            return Ok(Self { sender: None });
        };

        let from = cfg.from.parse::<Mailbox>().map_err(|e| ObserverError::InvalidConfig {
            message: format!(
                "[observers.runtime.email] invalid `from` address {:?}: {e}",
                cfg.from
            ),
        })?;

        let mut builder =
            match cfg.tls {
                SmtpTlsMode::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(
                    &cfg.host,
                )
                .map_err(|e| ObserverError::InvalidConfig {
                    message: format!(
                        "[observers.runtime.email] cannot build STARTTLS relay to {}: {e}",
                        cfg.host
                    ),
                })?,
                SmtpTlsMode::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.host)
                    .map_err(|e| ObserverError::InvalidConfig {
                        message: format!(
                            "[observers.runtime.email] cannot build TLS relay to {}: {e}",
                            cfg.host
                        ),
                    })?,
                SmtpTlsMode::None => {
                    AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(cfg.host.as_str())
                },
            };
        builder = builder.port(cfg.port).timeout(Some(Duration::from_secs(cfg.timeout_secs)));

        if let Some(user_env) = cfg.username_env.as_deref() {
            let username = std::env::var(user_env).map_err(|_| ObserverError::InvalidConfig {
                message: format!("[observers.runtime.email] username_env {user_env} is not set"),
            })?;
            let pass_env =
                cfg.password_env.as_deref().ok_or_else(|| ObserverError::InvalidConfig {
                    message: "[observers.runtime.email] username_env is set but password_env is \
                              missing"
                        .to_string(),
                })?;
            let password = std::env::var(pass_env).map_err(|_| ObserverError::InvalidConfig {
                message: format!("[observers.runtime.email] password_env {pass_env} is not set"),
            })?;
            builder = builder.credentials(Credentials::new(username, password));
        }

        Ok(Self {
            sender: Some(SmtpSender {
                transport: builder.build(),
                from,
            }),
        })
    }

    /// Send the email: render the body template, build the message, dispatch it.
    ///
    /// The `to` and `subject` arrive already resolved from the action config; only
    /// the body is rendered against the event data.
    ///
    /// # Errors
    ///
    /// - [`ObserverError::ActionPermanentlyFailed`] when no SMTP is configured, the
    ///   recipient/message is malformed, or the server returns a permanent (5xx) error -- the event
    ///   is DLQ'd, not retried.
    /// - [`ObserverError::ActionExecutionFailed`] for transient failures (connection refused,
    ///   timeout, 4xx greylisting) -- retried per policy.
    pub async fn execute(
        &self,
        to: &str,
        subject: &str,
        body_template: Option<&str>,
        event: &EntityEvent,
    ) -> Result<EmailResponse> {
        let start = Instant::now();

        let Some(sender) = self.sender.as_ref() else {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: "EmailAction has no SMTP backend configured (#349): set \
                         [observers.runtime.email], or use a webhook action against your \
                         transactional-email provider"
                    .to_string(),
            });
        };

        let to_mbox =
            to.parse::<Mailbox>().map_err(|e| ObserverError::ActionPermanentlyFailed {
                reason: format!("invalid email recipient {to:?}: {e}"),
            })?;

        let body = Self::render_body(body_template, &event.data);

        let message = Message::builder()
            .from(sender.from.clone())
            .to(to_mbox)
            .subject(subject)
            .body(body)
            .map_err(|e| ObserverError::ActionPermanentlyFailed {
                reason: format!("failed to build email message: {e}"),
            })?;

        debug!(action_type = "email", event_id = %event.id, to, "Email dispatch starting");
        match sender.transport.send(message).await {
            Ok(response) => {
                let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
                info!(
                    action_type = "email",
                    event_id = %event.id,
                    code = ?response.code(),
                    "Email dispatch complete"
                );
                Ok(EmailResponse {
                    success: true,
                    message_id: response.first_line().map(ToString::to_string),
                    duration_ms,
                })
            },
            // Permanent SMTP failures (5xx: bad recipient, auth rejected) go
            // straight to the DLQ; everything else (connection refused, timeout,
            // 4xx greylisting) is transient and retried per policy.
            Err(e) if e.is_permanent() => Err(ObserverError::ActionPermanentlyFailed {
                reason: format!("SMTP permanent error: {e}"),
            }),
            Err(e) => Err(ObserverError::ActionExecutionFailed {
                reason: format!("SMTP transient error: {e}"),
            }),
        }
    }

    /// The mail body: `body_template` rendered against the event's data, or empty.
    pub(crate) fn render_body(body_template: Option<&str>, data: &Value) -> String {
        body_template.map_or_else(String::new, |t| render_text_template(t, data))
    }
}

impl Default for EmailAction {
    fn default() -> Self {
        Self::new()
    }
}

/// Render a `{{ key }}` text template against a JSON object's top-level fields.
///
/// Shared by the Slack, email and log actions. Unmatched placeholders are left as-is;
/// non-string values are rendered via their JSON representation. One pass over the
/// template (see [`fill_placeholders`]): a value is never read as a template.
pub(crate) fn render_text_template(template: &str, data: &Value) -> String {
    let Ok(rendered) = fill_placeholders::<std::convert::Infallible>(template, |key| {
        Ok(top_level_text(data, key))
    });
    rendered
}

/// Response from email execution
#[derive(Debug, Clone)]
pub struct EmailResponse {
    /// Whether execution was successful
    pub success:     bool,
    /// Message ID from provider (if available)
    pub message_id:  Option<String>,
    /// Duration in milliseconds
    pub duration_ms: f64,
}

/// Generic action execution result
#[derive(Debug, Clone)]
pub struct ActionExecutionResult {
    /// Action type (webhook, slack, email, etc.)
    pub action_type: String,
    /// Success status
    pub success:     bool,
    /// Duration in milliseconds
    pub duration_ms: f64,
    /// Optional message ID or tracking info
    pub tracking_id: Option<String>,
}
