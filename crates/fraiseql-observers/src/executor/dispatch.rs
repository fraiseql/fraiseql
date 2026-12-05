//! Action dispatcher trait and production implementation.
//!
//! Provides the `ActionDispatcher` seam that enables unit-testing of retry
//! logic and failure policies without making real network calls.  Production
//! code always uses `DefaultActionDispatcher`; tests inject `MockActionDispatcher`.

use std::sync::Arc;

use tracing::debug;

use crate::{
    actions::{EmailAction, SlackAction, WebhookAction},
    config::ActionConfig,
    error::{ObserverError, Result},
    event::EntityEvent,
    traits::ActionResult,
};

/// Internal trait for dispatching actions to their concrete implementations.
///
/// This seam exists solely to enable unit-testing of retry logic and failure
/// policies without making real network calls. Production code always uses
/// `DefaultActionDispatcher`; tests inject `MockActionDispatcher`.
pub trait ActionDispatcher: Send + Sync {
    /// Dispatch a single action and return its result.
    fn dispatch<'a>(
        &'a self,
        action: &'a ActionConfig,
        event: &'a EntityEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ActionResult>> + Send + 'a>>;
}

/// Production action dispatcher that delegates to the concrete action structs.
///
/// Webhook / Slack / Email / Cache (the last only with the `caching` feature
/// and a wired Redis invalidator) / Database (#632, with a wired pool) / Log
/// (#632) have real transports. SMS / Push / Search remain rejected as
/// unsupported (H24 / #428), so they have no executor — failing loud is
/// correct behaviour until a real provider transport is wired.
#[allow(clippy::struct_field_names)] // Reason: `_action` postfix clarifies executor vs config fields
pub(super) struct DefaultActionDispatcher {
    /// Webhook action executor
    pub(super) webhook_action:    Arc<WebhookAction>,
    /// Slack action executor
    pub(super) slack_action:      Arc<SlackAction>,
    /// Email action executor
    pub(super) email_action:      Arc<EmailAction>,
    /// Redis cache-invalidation transport slot (#428, mounted by #985).
    ///
    /// A shared `OnceLock` set by
    /// [`super::ObserverExecutor::with_cache_invalidation`] after construction —
    /// the same shape as `database_pool` below, and for the same reason: the
    /// server builds its executor with `new_with_email`, so anything mountable
    /// only by an alternative *constructor* is unreachable from the binary. That
    /// is exactly why this transport shipped with no caller outside the crate.
    ///
    /// Unset means no Redis backend was wired: a `cache` action then fails loud
    /// (permanent) rather than silently no-opping, exactly like an email action
    /// with no SMTP backend.
    #[cfg(feature = "caching")]
    pub(super) cache_invalidator:
        Arc<std::sync::OnceLock<Arc<crate::cache::redis::RedisCacheInvalidator>>>,
    /// PostgreSQL pool slot for `database` actions (#632).
    ///
    /// A shared `OnceLock` set by [`super::ObserverExecutor::with_database_pool`]
    /// after construction. Unset means no pool was wired: a `database` action
    /// then fails loud (permanent) rather than silently no-opping, exactly like
    /// an email action with no SMTP backend.
    pub(super) database_pool:     Arc<std::sync::OnceLock<sqlx::PgPool>>,
}

/// Maximum byte length accepted for a webhook URL.
const MAX_WEBHOOK_URL_LEN: usize = 2_048;

/// Resolve a URL from an explicit value or an environment variable, then
/// validate it against SSRF attack vectors.
///
/// Returns `Ok(url)` if `explicit` is set, or falls back to reading `env_var`.
/// Returns `Err(ObserverError::InvalidActionConfig)` if neither is set, the
/// env var is missing, or the URL fails SSRF validation.
pub(super) fn resolve_url(
    explicit: Option<&str>,
    env_var: Option<&str>,
    action_name: &str,
) -> Result<String> {
    let url = if let Some(u) = explicit {
        u.to_owned()
    } else if let Some(var_name) = env_var {
        std::env::var(var_name).map_err(|_| ObserverError::InvalidActionConfig {
            reason: format!("{action_name} URL env var {var_name} not found"),
        })?
    } else {
        return Err(ObserverError::InvalidActionConfig {
            reason: format!("{action_name} URL not provided"),
        });
    };

    // Webhook-specific abuse guard: cap URL length before SSRF validation.
    if url.len() > MAX_WEBHOOK_URL_LEN {
        return Err(ObserverError::InvalidActionConfig {
            reason: format!(
                "Webhook URL too long ({} bytes, max {MAX_WEBHOOK_URL_LEN})",
                url.len()
            ),
        });
    }

    // Webhook transport accepts only http/https. The canonical SSRF guard is
    // scheme-agnostic (it is shared with the NATS validator), so the http/https
    // requirement is enforced here, at the webhook call site.
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(ObserverError::InvalidActionConfig {
            reason: format!(
                "{action_name} URL must use http:// or https:// scheme (got: {})",
                fraiseql_guard::redact::Url(&url)
            ),
        });
    }

    // Static SSRF validation via the canonical guard (host/loopback/literal-IP).
    // DNS-rebinding is handled at dispatch time via `dns_resolve_and_check`.
    // The canonical guard surfaces `InvalidConfig`; remap to `InvalidActionConfig`
    // so the dispatch path keeps its action-config error contract.
    crate::ssrf::validate_outbound_url(&url).map_err(|e| ObserverError::InvalidActionConfig {
        reason: e.to_string(),
    })?;
    Ok(url)
}

/// Resolve the webhook HMAC signing secret from either a per-subscription
/// literal or the name of a process environment variable.
///
/// `literal` is the `signing_secret` field (used by DB-backed / admin-managed
/// observers, #467); `env_var` is the `signing_secret_env` name (static/config
/// model, #345). They are mutually exclusive:
///
/// - both set → `Err` (ambiguous config; fail loud, the house style);
/// - only `literal` set → that literal (empty → `Err`);
/// - only `env_var` set → the named env var's value (absent/empty → `Err`);
/// - neither set → `Ok(None)` (signing not configured).
///
/// An operator who asked for signing must never get an unsigned delivery
/// silently — every misconfiguration is an error, not a silent skip.
pub(super) fn resolve_signing_secret(
    env_var: Option<&str>,
    literal: Option<&str>,
) -> Result<Option<String>> {
    match (literal, env_var) {
        (Some(_), Some(_)) => Err(ObserverError::InvalidActionConfig {
            reason: "Webhook action sets both `signing_secret` and `signing_secret_env`; \
                     set exactly one"
                .to_string(),
        }),
        (Some(literal), None) => {
            if literal.is_empty() {
                return Err(ObserverError::InvalidActionConfig {
                    reason: "Webhook `signing_secret` is set but empty".to_string(),
                });
            }
            Ok(Some(literal.to_string()))
        },
        (None, Some(var_name)) => {
            let secret =
                std::env::var(var_name).map_err(|_| ObserverError::InvalidActionConfig {
                    reason: format!("Webhook signing secret env var {var_name} not found"),
                })?;
            if secret.is_empty() {
                return Err(ObserverError::InvalidActionConfig {
                    reason: format!("Webhook signing secret env var {var_name} is empty"),
                });
            }
            Ok(Some(secret))
        },
        (None, None) => Ok(None),
    }
}

/// The headers a webhook is sent with: `headers` as written, and each `headers_env` header
/// with the value of the environment variable it names, read now.
///
/// A variable that is not set, or is empty, is an error and nothing is sent: a receiver
/// that expects the header must never get the request without it. The error names the
/// header and the variable, never a value. A header named in both maps is refused here
/// too, although `validate` refuses it where an action is written.
pub(super) fn resolve_headers(
    headers: &std::collections::HashMap<String, String>,
    headers_env: &std::collections::HashMap<String, String>,
) -> Result<std::collections::HashMap<String, String>> {
    if let Some(name) = crate::config::runtime::header_in_both(headers, headers_env) {
        return Err(ObserverError::InvalidActionConfig {
            reason: format!(
                "Webhook header `{name}` is set in both `headers` and `headers_env`; set it in one"
            ),
        });
    }
    let mut resolved = headers.clone();
    for (name, variable) in headers_env {
        let value = std::env::var(variable).map_err(|_| ObserverError::InvalidActionConfig {
            reason: format!("Webhook header `{name}`: env var {variable} not found"),
        })?;
        if value.is_empty() {
            return Err(ObserverError::InvalidActionConfig {
                reason: format!("Webhook header `{name}`: env var {variable} is empty"),
            });
        }
        resolved.insert(name.clone(), value);
    }
    Ok(resolved)
}

impl ActionDispatcher for DefaultActionDispatcher {
    fn dispatch<'a>(
        &'a self,
        action: &'a ActionConfig,
        event: &'a EntityEvent,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ActionResult>> + Send + 'a>>
    {
        Box::pin(async move {
            debug!("Executing action: {} for event {}", action.action_type(), event.id);

            match action {
                ActionConfig::Webhook {
                    url,
                    url_env,
                    method,
                    headers,
                    headers_env,
                    body_template,
                    signing_secret,
                    signing_secret_env,
                } => {
                    debug!(
                        "Webhook action: url={:?}, url_env={:?}",
                        fraiseql_guard::redact::url_opt(url.as_deref()),
                        url_env
                    );
                    let webhook_url = resolve_url(url.as_deref(), url_env.as_deref(), "Webhook")?;
                    // DNS-rebinding guard: re-resolve at dispatch time and reject
                    // any host whose addresses fall in a private/reserved range.
                    crate::ssrf::dns_resolve_and_check(&webhook_url).await?;
                    let resolved_secret = resolve_signing_secret(
                        signing_secret_env.as_deref(),
                        signing_secret.as_deref(),
                    )?;
                    let headers = resolve_headers(headers, headers_env)?;

                    match self
                        .webhook_action
                        .execute(
                            &webhook_url,
                            method.as_deref(),
                            &headers,
                            body_template.as_deref(),
                            resolved_secret.as_deref(),
                            event,
                        )
                        .await
                    {
                        Ok(response) => Ok(ActionResult {
                            action_type: "webhook".to_string(),
                            success:     true,
                            message:     format!("HTTP {}", response.status_code),
                            duration_ms: response.duration_ms,
                            status_code: Some(response.status_code),
                        }),
                        Err(e) => Err(e),
                    }
                },
                ActionConfig::Slack {
                    webhook_url,
                    webhook_url_env,
                    channel,
                    message_template,
                } => {
                    let slack_url =
                        resolve_url(webhook_url.as_deref(), webhook_url_env.as_deref(), "Slack")?;
                    // DNS-rebinding guard: re-resolve at dispatch time.
                    crate::ssrf::dns_resolve_and_check(&slack_url).await?;

                    match self
                        .slack_action
                        .execute(&slack_url, channel.as_deref(), message_template.as_deref(), event)
                        .await
                    {
                        Ok(response) => Ok(ActionResult {
                            action_type: "slack".to_string(),
                            success:     true,
                            message:     format!("HTTP {}", response.status_code),
                            duration_ms: response.duration_ms,
                            status_code: Some(response.status_code),
                        }),
                        Err(e) => Err(e),
                    }
                },
                ActionConfig::Email {
                    to,
                    to_template: _,
                    subject,
                    subject_template: _,
                    body_template,
                    reply_to: _,
                } => {
                    let email_to = to.as_ref().ok_or(ObserverError::InvalidActionConfig {
                        reason: "Email 'to' not provided".to_string(),
                    })?;

                    let email_subject =
                        subject.as_ref().ok_or(ObserverError::InvalidActionConfig {
                            reason: "Email 'subject' not provided".to_string(),
                        })?;

                    match self
                        .email_action
                        .execute(email_to, email_subject, body_template.as_deref(), event)
                        .await
                    {
                        Ok(response) => Ok(ActionResult {
                            action_type: "email".to_string(),
                            success:     response.success,
                            message:     response
                                .message_id
                                .unwrap_or_else(|| "queued".to_string()),
                            duration_ms: response.duration_ms,
                            status_code: None,
                        }),
                        Err(e) => Err(e),
                    }
                },
                // Cache invalidation has a real Redis transport (#428) when the
                // `caching` feature is compiled and an invalidator is wired;
                // otherwise it fails loud (never a fabricated success).
                ActionConfig::Cache {
                    key_pattern,
                    action: cache_action,
                } => self.dispatch_cache(key_pattern, cache_action, event).await,
                // #632: real database dispatcher — call a PostgreSQL function
                // with the event envelope; fails loud without a wired pool.
                ActionConfig::Database {
                    function_name,
                    params,
                } => self.dispatch_database(function_name, params.as_ref(), event).await,
                // #632: real log dispatcher — a structured tracing event at the
                // configured level, message rendered from the event data.
                ActionConfig::Log {
                    level,
                    message_template,
                } => Ok(dispatch_log(level, message_template, event)),
            }
        })
    }
}

/// Dispatch a `log` action (#632): emit one structured tracing event at the
/// configured level and report the rendered message.
///
/// The template renders with the same `{{ field }}` substitution as the Slack
/// message template. The level string was validated at config load; an
/// unexpected value (operator-edited `tb_observer.actions`) falls back to
/// `info` rather than dropping the line — the log IS the action's effect.
fn dispatch_log(level: &str, message_template: &str, event: &EntityEvent) -> ActionResult {
    let start = std::time::Instant::now();
    let message = crate::actions::render_text_template(message_template, &event.data);
    match level {
        "trace" => tracing::trace!(
            target: "fraiseql_observers::action::log",
            event_id = %event.id, entity_type = %event.entity_type,
            entity_id = %event.entity_id, event_type = ?event.event_type,
            "{message}"
        ),
        "debug" => tracing::debug!(
            target: "fraiseql_observers::action::log",
            event_id = %event.id, entity_type = %event.entity_type,
            entity_id = %event.entity_id, event_type = ?event.event_type,
            "{message}"
        ),
        "warn" => tracing::warn!(
            target: "fraiseql_observers::action::log",
            event_id = %event.id, entity_type = %event.entity_type,
            entity_id = %event.entity_id, event_type = ?event.event_type,
            "{message}"
        ),
        "error" => tracing::error!(
            target: "fraiseql_observers::action::log",
            event_id = %event.id, entity_type = %event.entity_type,
            entity_id = %event.entity_id, event_type = ?event.event_type,
            "{message}"
        ),
        _ => tracing::info!(
            target: "fraiseql_observers::action::log",
            event_id = %event.id, entity_type = %event.entity_type,
            entity_id = %event.entity_id, event_type = ?event.event_type,
            "{message}"
        ),
    }
    #[allow(clippy::cast_precision_loss)] // Reason: sub-second duration, precision irrelevant
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    ActionResult {
        action_type: "log".to_string(),
        success: true,
        message,
        duration_ms,
        status_code: None,
    }
}

impl DefaultActionDispatcher {
    /// Dispatch a `cache` action.
    ///
    /// Only `action = "invalidate"` is implemented; `"refresh"` (and any other
    /// value) fails loud. With the `caching` feature and a wired Redis
    /// invalidator, the keys described by `key_pattern` are removed for real;
    /// without a wired invalidator (or without the feature) the action fails loud
    /// (permanent) so a non-functional cache integration is never silent.
    #[cfg(feature = "caching")]
    async fn dispatch_cache(
        &self,
        key_pattern: &str,
        cache_action: &str,
        event: &EntityEvent,
    ) -> Result<ActionResult> {
        if cache_action != "invalidate" {
            return Err(ObserverError::InvalidActionConfig {
                reason: format!(
                    "Cache action {cache_action:?} is not supported; only \"invalidate\" is \
                     implemented (#428)"
                ),
            });
        }

        let Some(invalidator) = self.cache_invalidator.get() else {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: "Cache action has no Redis backend configured (#428): set \
                         [observers.runtime.redis] and build the executor with a cache invalidator"
                    .to_string(),
            });
        };

        let start = std::time::Instant::now();
        let removed = invalidator.invalidate(key_pattern, event).await?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(ActionResult {
            action_type: "cache".to_string(),
            success: true,
            message: format!("invalidated {removed} key(s)"),
            duration_ms,
            status_code: None,
        })
    }

    /// Dispatch a `cache` action when the `caching` feature is not compiled:
    /// there is no Redis transport, so the action always fails loud. It returns a
    /// future, as the `caching` version does, so the call site is feature-agnostic.
    #[cfg(not(feature = "caching"))]
    #[allow(clippy::unused_self)] // Reason: mirrors the `caching` signature, which reads `self`
    fn dispatch_cache(
        &self,
        _key_pattern: &str,
        _cache_action: &str,
        _event: &EntityEvent,
    ) -> std::future::Ready<Result<ActionResult>> {
        std::future::ready(Err(ObserverError::UnsupportedActionType {
            action_type: "cache".to_string(),
        }))
    }

    /// Dispatch a `database` action (#632): call the configured PostgreSQL
    /// function with the event envelope `{"event": ..., "params": ...}`.
    ///
    /// The function name is re-validated as a strict SQL identifier at dispatch
    /// (`tb_observer.actions` is operator-editable production data, so
    /// config-load validation alone is not a boundary), then interpolated;
    /// the envelope is bound as a real `$1` parameter. Fails loud without a
    /// wired pool — never a fabricated success.
    async fn dispatch_database(
        &self,
        function_name: &str,
        params: Option<&serde_json::Value>,
        event: &EntityEvent,
    ) -> Result<ActionResult> {
        let identity_check = crate::config::ActionConfig::Database {
            function_name: function_name.to_string(),
            params:        None,
        };
        if identity_check.validate().is_err() {
            return Err(ObserverError::InvalidActionConfig {
                reason: format!(
                    "database action function_name {function_name:?} is not a plain or \
                     schema-qualified SQL identifier"
                ),
            });
        }

        let Some(pool) = self.database_pool.get() else {
            return Err(ObserverError::ActionPermanentlyFailed {
                reason: "Database action has no PostgreSQL pool wired (#632): build the \
                         observer executor with `with_database_pool`"
                    .to_string(),
            });
        };

        let envelope = serde_json::json!({
            "event": event,
            "params": params,
        });

        let start = std::time::Instant::now();
        // Identifier-validated function name; the payload itself is a bound
        // parameter. The function's return value is deliberately discarded.
        // Reason: `function_name` passed `identity_check.validate()` when the action was built.
        sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {function_name}($1::jsonb)")))
            .bind(&envelope)
            .execute(pool)
            .await
            .map_err(|e| ObserverError::ActionExecutionFailed {
                reason: format!("database action {function_name} failed: {e}"),
            })?;
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(ActionResult {
            action_type: "database".to_string(),
            success: true,
            message: format!("called {function_name}"),
            duration_ms,
            status_code: None,
        })
    }
}

#[cfg(test)]
#[path = "dispatch_632_tests.rs"]
mod dispatch_632_tests;
