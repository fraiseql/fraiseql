//! Live implementation of `HostContext` with real backends.
//!
//! This module provides `LiveHostContext` which integrates with actual FraiseQL services:
//! - GraphQL query execution via `fraiseql-core::Executor`
//! - Raw SQL statement classification only — `sql_query` has **no execution backend** and fails
//!   loud (#871); use the GraphQL bridge instead
//! - HTTP requests with SSRF protection
//! - Storage access with RLS checks
//! - Auth context and environment variable access

#[cfg(test)]
mod tests;

pub mod http_validator;
pub mod sql_classifier;
pub mod storage;

use std::{collections::HashSet, sync::Arc};

use fraiseql_core::security::SecurityContext;
use fraiseql_error::Result;

use crate::{
    HostContext,
    types::{EventPayload, LogEntry, LogLevel},
};

/// Configuration for host context operations.
#[derive(Debug, Clone)]
pub struct HostContextConfig {
    /// Allowed domains for outbound HTTP requests (glob patterns).
    ///
    /// Deny-by-default: empty (the default) permits no outbound host. A caller
    /// must explicitly allow each domain.
    pub allowed_domains: Vec<String>,

    /// The environment variables the operator grants: the ceiling over every guest.
    pub allowed_env_vars: HashSet<String>,

    /// Where `allowed_env_vars` is granted, named when a read is refused.
    pub env_var_grant: EnvVarGrant,

    /// The environment variables this function declares in its `env`. A function reads a
    /// variable only when it declares it and `allowed_env_vars` grants it; empty, the
    /// default, it reads none. A source declares nothing here: its grant is its own.
    pub declared_env_vars: HashSet<String>,

    /// Maximum response size for HTTP requests (bytes).
    pub max_http_response_bytes: usize,

    /// Connect timeout for HTTP requests (milliseconds).
    pub http_connect_timeout_ms: u64,

    /// Read timeout for HTTP requests (milliseconds).
    pub http_read_timeout_ms: u64,

    /// Maximum size for storage uploads (bytes).
    pub max_storage_upload_bytes: usize,
}

impl Default for HostContextConfig {
    fn default() -> Self {
        Self {
            // Deny-by-default (fail-closed): no outbound host is permitted until
            // the caller explicitly populates the allowlist.
            allowed_domains:          vec![],
            allowed_env_vars:         HashSet::new(),
            env_var_grant:            EnvVarGrant::default(),
            declared_env_vars:        HashSet::new(),
            max_http_response_bytes:  10 * 1024 * 1024, // 10 MB
            http_connect_timeout_ms:  5000,
            http_read_timeout_ms:     30000,
            max_storage_upload_bytes: 100 * 1024 * 1024, // 100 MB
        }
    }
}

/// Where a guest's environment-variable allowlist is granted.
///
/// A refused read names the settings that grant this guest a variable, and only those:
/// a function's allowlist does not grant a source, nor a source's a function.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnvVarGrant {
    /// A function: `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS`, its only setting.
    #[default]
    Functions,
    /// A source connector: `[sources] allowed_env_vars`, which
    /// `FRAISEQL_SOURCES_ALLOWED_ENV_VARS` overrides.
    Sources,
}

impl EnvVarGrant {
    /// The guest whose allowlist this is, and where a variable is granted to it.
    const fn describe(self) -> (&'static str, &'static str) {
        match self {
            Self::Functions => ("function", "FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS"),
            Self::Sources => {
                ("source", "`[sources] allowed_env_vars`, or FRAISEQL_SOURCES_ALLOWED_ENV_VARS")
            },
        }
    }
}

impl HostContextConfig {
    /// Read the environment variable `name` for the guest this configuration serves.
    ///
    /// A function reads a variable it declares in its `env` that the operator grants; a
    /// source, one its grant names. Anything else is an `Authorization` refusal naming what
    /// is missing, never a silent null (#840): `Ok(None)` is reserved for a readable but
    /// unset variable, so "you may not" and "it is not set" stay distinguishable.
    ///
    /// # Errors
    ///
    /// `Authorization` when the function does not declare `name`, or the grant does not
    /// name it.
    pub fn read_env_var(&self, name: &str) -> Result<Option<String>> {
        let (guest, grant) = self.env_var_grant.describe();
        let refusal = |message: String| fraiseql_error::FraiseQLError::Authorization {
            message,
            action: Some("env_var".to_string()),
            resource: Some(name.to_string()),
        };
        if self.env_var_grant == EnvVarGrant::Functions && !self.declared_env_vars.contains(name) {
            return Err(refusal(format!(
                "environment variable `{name}` is not declared in this function's `env` \
                 (declare it there, and grant it in {grant})"
            )));
        }
        if !self.allowed_env_vars.contains(name) {
            return Err(refusal(format!(
                "environment variable `{name}` is not on this {guest}'s allowlist (grant it in \
                 {grant})"
            )));
        }
        Ok(std::env::var(name).ok())
    }
}

/// A trait for executing GraphQL queries.
/// This abstraction allows testing without needing a real database.
pub trait QueryExecutor: Send + Sync {
    /// Execute a GraphQL query and return the result.
    fn execute_query(
        &self,
        query: &str,
        variables: Option<&serde_json::Value>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + '_>>;
}

/// Live host context implementation with real backends.
pub struct LiveHostContext {
    /// Event payload that triggered this function.
    event_payload: EventPayload,

    /// Configuration for host operations.
    config: HostContextConfig,

    /// Captured log entries.
    logs: Arc<std::sync::Mutex<Vec<LogEntry>>>,

    /// Query executor for GraphQL execution.
    query_executor: Option<Arc<dyn QueryExecutor>>,

    /// HTTP client for outbound requests.
    http_client: Option<Arc<reqwest::Client>>,

    /// The object store this invocation reaches, under its identity. `None` →
    /// `storage_get` and `storage_put` are unsupported: the server has no `[storage]`.
    storage: Option<Arc<dyn storage::FunctionStorage>>,

    /// The identity this invocation runs as — the triggering caller's
    /// authenticated context where one exists, else the function's `run_as`
    /// identity. `None` → `auth_context()` and `send_email` fail loud (#803:
    /// the pre-fix hard-coded anonymous placeholder made every dispatched
    /// function see a fabricated identity, silently).
    security_context: Option<SecurityContext>,

    /// Sender-identity resolver for `send_email` — resolves the host-owned `from`
    /// from the authenticated context. `None` → `send_email` is unconfigured and
    /// fails loud (mirrors the `sql_query` fail-loud-until-wired stance).
    sender_resolver: Option<Arc<dyn crate::outbound::SenderIdentityResolver>>,

    /// Email transport for `send_email`. `None` → `send_email` fails loud.
    email_transport: Option<Arc<dyn crate::outbound::EmailTransport>>,

    /// Per-dispatch idempotency token, injected by the durable dispatcher. `None`
    /// on non-dispatched paths (bare `invoke`). Stable across retries of the same
    /// dispatch and distinct per dispatch — see
    /// [`derive_idempotency_token`](fraiseql_observers::derive_idempotency_token).
    idempotency_token: Option<String>,

    /// Durable-cursor binding for a Model B scheduled source (#573). `None` on every
    /// non-source invocation, so `cursor()` / `advance_cursor()` are inert there.
    source_cursor: Option<SourceCursorBinding>,

    /// The operations the function declares it calls. Every document goes through
    /// [`DeclaredOperations::admit`](crate::host::declared_operations::DeclaredOperations::admit)
    /// before the executor sees it; the default admits any operation.
    operations: crate::host::declared_operations::DeclaredOperations,
}

/// Binds a [`LiveHostContext`] to exactly one source's durable cursor (Model B).
///
/// The guest can only read/advance *its own* source's cursor — the source name is
/// fixed by the host at construction, never supplied by the guest, so a source
/// cannot touch another's watermark.
struct SourceCursorBinding {
    /// The source this host is bound to (the cursor row + isolation key).
    source_name: String,
    /// The durable cursor store.
    store:       fraiseql_observers::PostgresSourceCursorStore,
}

impl LiveHostContext {
    /// Create a new live host context.
    #[must_use]
    pub fn new(event_payload: EventPayload, config: HostContextConfig) -> Self {
        Self {
            event_payload,
            config,
            logs: Arc::new(std::sync::Mutex::new(Vec::new())),
            query_executor: None,
            http_client: None,
            storage: None,
            security_context: None,
            sender_resolver: None,
            email_transport: None,
            idempotency_token: None,
            source_cursor: None,
            operations: crate::host::declared_operations::DeclaredOperations::default(),
        }
    }

    /// Attach a query executor, enabling [`query`](HostContext::query) — the
    /// `fraiseql_query` guest bridge.
    ///
    /// A chainable builder (like [`with_source_cursor`](Self::with_source_cursor)
    /// and [`with_email`](Self::with_email)), so a scheduled Model B source can bind
    /// both its executor and its cursor onto one [`new`](Self::new) host.
    #[must_use]
    pub fn with_executor(mut self, executor: Arc<dyn QueryExecutor>) -> Self {
        self.query_executor = Some(executor);
        self
    }

    /// Admit through `query` only the operations the function declares.
    #[must_use]
    pub fn with_declared_operations(
        mut self,
        operations: crate::host::declared_operations::DeclaredOperations,
    ) -> Self {
        self.operations = operations;
        self
    }

    /// Create a new live host context with an HTTP client.
    #[must_use]
    pub fn with_http_client(
        event_payload: EventPayload,
        config: HostContextConfig,
        http_client: Arc<reqwest::Client>,
    ) -> Self {
        Self {
            event_payload,
            config,
            logs: Arc::new(std::sync::Mutex::new(Vec::new())),
            query_executor: None,
            http_client: Some(http_client),
            storage: None,
            security_context: None,
            sender_resolver: None,
            email_transport: None,
            idempotency_token: None,
            source_cursor: None,
            operations: crate::host::declared_operations::DeclaredOperations::default(),
        }
    }

    /// Give the function an object store, enabling
    /// [`storage_get`](HostContext::storage_get) and
    /// [`storage_put`](HostContext::storage_put). The store acts under this invocation's
    /// identity: build it from the same identity as
    /// [`with_security_context`](Self::with_security_context).
    #[must_use]
    pub fn with_storage(mut self, storage: Arc<dyn storage::FunctionStorage>) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Wire the identity this invocation runs as (#803): the triggering
    /// caller's authenticated context where one exists, else the function's
    /// `run_as` identity. Every production dispatch path (durable dispatcher,
    /// cron poller, source poller) must call this; without it,
    /// [`auth_context`](HostContext::auth_context) and
    /// [`send_email`](HostContext::send_email) fail loud rather than fabricate
    /// an anonymous identity.
    #[must_use]
    pub fn with_security_context(mut self, security_context: SecurityContext) -> Self {
        self.security_context = Some(security_context);
        self
    }

    /// The object store, or why there is none: the server has no `[storage]`.
    fn storage(&self) -> Result<&Arc<dyn storage::FunctionStorage>> {
        self.storage.as_ref().ok_or_else(|| fraiseql_error::FraiseQLError::Unsupported {
            message: "storage backend not configured".to_string(),
        })
    }

    /// Get captured logs (for testing).
    ///
    /// # Panics
    ///
    /// Panics if the Mutex is poisoned (should never happen in normal operation).
    #[must_use]
    pub fn captured_logs(&self) -> Vec<LogEntry> {
        self.logs.lock().expect("log mutex poisoned").clone()
    }

    /// Attach a sender-identity resolver and email transport, enabling
    /// [`send_email`](HostContext::send_email).
    ///
    /// The resolver produces the host-owned `from` from the authenticated context
    /// (the #539 seam — `LoginEmailSender` by default, a DB-backed resolver where
    /// the sending mailbox differs from the login email); the transport relays the
    /// message. Without both, `send_email` fails loud.
    #[must_use]
    pub fn with_email(
        mut self,
        sender_resolver: Arc<dyn crate::outbound::SenderIdentityResolver>,
        email_transport: Arc<dyn crate::outbound::EmailTransport>,
    ) -> Self {
        self.sender_resolver = Some(sender_resolver);
        self.email_transport = Some(email_transport);
        self
    }

    /// Attach the per-dispatch idempotency token surfaced to the guest via
    /// [`idempotency_token`](HostContext::idempotency_token).
    ///
    /// The durable dispatcher derives the token once (from the dispatch's stable
    /// identity) and sets it on the fresh host it builds for every retry attempt,
    /// so the guest observes the same token on each attempt.
    #[must_use]
    pub fn with_idempotency_token(mut self, token: impl Into<String>) -> Self {
        self.idempotency_token = Some(token.into());
        self
    }

    /// Bind this host to a Model B source's durable cursor (#573). `source_name`
    /// fixes which cursor row the guest's `fraiseql_cursor_get` /
    /// `fraiseql_cursor_advance` ops read and write; the guest cannot name another.
    #[must_use]
    pub fn with_source_cursor(
        mut self,
        source_name: impl Into<String>,
        store: fraiseql_observers::PostgresSourceCursorStore,
    ) -> Self {
        self.source_cursor = Some(SourceCursorBinding {
            source_name: source_name.into(),
            store,
        });
        self
    }
}

// Reason: `HostContext` is async because the live implementation performs I/O —
// GraphQL queries, HTTP calls, secret lookups. Impls whose methods refuse or
// answer from memory still have to present the awaited signature the trait
// defines and every guest call site uses.
#[allow(unknown_lints, clippy::unused_async_trait_impl)]
impl HostContext for LiveHostContext {
    async fn query(
        &self,
        graphql: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.operations.admit(graphql)?;
        // Check if query executor is available
        let executor = self.query_executor.as_ref().ok_or_else(|| {
            fraiseql_error::FraiseQLError::Unsupported {
                message: "query executor not configured".to_string(),
            }
        })?;

        // Execute the query through the executor
        executor.execute_query(graphql, Some(&variables)).await
    }

    async fn sql_query(
        &self,
        sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>> {
        // Classify the SQL statement first
        let classification = sql_classifier::classify_sql(sql)?;
        match classification {
            sql_classifier::SqlClassification::ReadOnly => {
                // The query passed read-only classification, but execution is not
                // wired. Returning `Ok(vec![])` (M-sql-query-stub) made a valid
                // SELECT look like it ran and returned zero rows; fail loud instead.
                Err(fraiseql_error::FraiseQLError::Unsupported {
                    message: "sql_query host function is not implemented: the statement \
                              was accepted as read-only but no execution backend is wired"
                        .to_string(),
                })
            },
            sql_classifier::SqlClassification::Rejected(reason) => {
                Err(fraiseql_error::FraiseQLError::Authorization {
                    message:  format!("SQL query not allowed: {}", reason),
                    action:   Some("execute_sql_query".to_string()),
                    resource: None,
                })
            },
        }
    }

    async fn http_request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<crate::host::HttpResponse> {
        // One implementation of the outbound op, shared with the request-serving
        // host (#1329). The SSRF allowlist, the literal-IP and DNS-rebinding checks,
        // the disabled redirect policy and the response-size ceiling are the same
        // code for both, not the same rule written twice — #1329's constraint was
        // "the SSRF allowlist, unchanged", and a second copy is how it changes.
        crate::host::outbound_http::perform(
            &self.config,
            self.http_client.as_ref(),
            method,
            url,
            headers,
            body,
        )
        .await
    }

    async fn storage_get(&self, bucket: &str, key: &str, tenant: Option<&str>) -> Result<Vec<u8>> {
        self.storage()?.get(bucket, key, tenant).await
    }

    async fn storage_put(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        content_type: &str,
        tenant: Option<&str>,
    ) -> Result<()> {
        // The host's own limit, before the store's: a body past it never reaches the
        // bucket's rules.
        if body.len() > self.config.max_storage_upload_bytes {
            return Err(fraiseql_error::FraiseQLError::Validation {
                message: format!(
                    "upload size {} exceeds limit {}",
                    body.len(),
                    self.config.max_storage_upload_bytes
                ),
                path:    None,
            });
        }

        self.storage()?.put(bucket, key, body, content_type, tenant).await
    }

    async fn storage_download_url(
        &self,
        request: &crate::host::DownloadUrlRequest,
    ) -> Result<String> {
        self.storage()?.download_url(request).await
    }

    async fn send_email(
        &self,
        request: &crate::outbound::SendEmailRequest,
    ) -> Result<crate::outbound::SendEmailResponse> {
        // Fail loud, not silent, when the op is unconfigured — mirror `sql_query`.
        let resolver = self.sender_resolver.as_ref().ok_or_else(|| {
            fraiseql_error::FraiseQLError::Unsupported {
                message: "send_email is not configured: no sender-identity resolver is wired \
                          (configure a mailbox with an SMTP send half)"
                    .to_string(),
            }
        })?;
        let transport = self.email_transport.as_ref().ok_or_else(|| {
            fraiseql_error::FraiseQLError::Unsupported {
                message: "send_email is not configured: no email transport is wired (configure a \
                          mailbox with an SMTP send half)"
                    .to_string(),
            }
        })?;

        // The `from` is host-owned: resolve it from the authenticated context, not
        // from the guest request. A refusal is fail-closed and never falls back to
        // a shared mailbox. Map the refusal's permanence onto the error status
        // durable dispatch classifies by: permanent → 403 (dead-letter), transient
        // → 503 (retry).
        let auth = self.auth_context()?;
        let sender = resolver.resolve_sender(&auth).await.map_err(|error| {
            if error.retryable {
                fraiseql_error::FraiseQLError::ServiceUnavailable {
                    message:     error.message,
                    retry_after: None,
                }
            } else {
                fraiseql_error::FraiseQLError::Authorization {
                    message:  error.message,
                    action:   Some("send_email".to_string()),
                    resource: None,
                }
            }
        })?;

        // The per-dispatch context: the send-id is the host idempotency token (the
        // VERP correlation key + exactly-once dedup key); the tenant scopes the
        // send-status / suppression rows. Both are host-owned, never guest input.
        // The identity is present here — `auth_context()` above failed loud
        // otherwise — so the tenant stamp can never silently collapse to NULL
        // for a tenant-scoped caller (#803 consequence 3).
        let context = crate::outbound::SendContext {
            send_id: self.idempotency_token.as_deref(),
            tenant:  self
                .security_context
                .as_ref()
                .and_then(|ctx| ctx.tenant_id.as_ref())
                .map(|tenant| tenant.as_str()),
        };
        transport.send(&sender, request, context).await
    }

    fn auth_context(&self) -> Result<serde_json::Value> {
        // Fail loud when no identity was wired (#803) — a fabricated anonymous
        // context is indistinguishable from a real unauthenticated caller and
        // silently breaks everything downstream of it (role checks, tenant
        // scoping, the per-user send policy).
        let context = self.security_context.as_ref().ok_or_else(|| {
            fraiseql_error::FraiseQLError::Unsupported {
                message: "no security context is wired on this host: the dispatch path must \
                          inject the caller's authenticated context or the function's run_as \
                          identity via with_security_context"
                    .to_string(),
            }
        })?;
        Ok(crate::host::auth_context_json(context))
    }

    fn env_var(&self, name: &str) -> Result<Option<String>> {
        self.config.read_env_var(name)
    }

    fn event_payload(&self) -> &EventPayload {
        &self.event_payload
    }

    fn log(&self, level: LogLevel, message: &str) {
        let entry = LogEntry {
            level,
            message: message.to_string(),
            timestamp: fraiseql_time::Timestamp::now(),
        };
        self.logs.lock().expect("log mutex poisoned").push(entry);
    }

    fn idempotency_token(&self) -> Option<String> {
        self.idempotency_token.clone()
    }

    async fn cursor(&self) -> Result<Option<serde_json::Value>> {
        use fraiseql_observers::SourceCursorStore;
        match &self.source_cursor {
            Some(binding) => {
                let snapshot =
                    binding.store.load(&binding.source_name).await.map_err(|error| {
                        fraiseql_error::FraiseQLError::database(error.to_string())
                    })?;
                Ok(snapshot.value)
            },
            None => Ok(None),
        }
    }

    async fn advance_cursor(&self, value: serde_json::Value) -> Result<()> {
        use fraiseql_observers::SourceCursorStore;
        let Some(binding) = &self.source_cursor else {
            return Err(fraiseql_error::FraiseQLError::validation(
                "advance_cursor: this function is not a scheduled source (no cursor binding)",
            ));
        };
        // Model B advances after its writes commit; load the current snapshot for the
        // compare-and-swap `from` version, then advance. Under single-firing there is
        // no concurrent writer, so a failed CAS means the source overlapped itself.
        let snapshot = binding
            .store
            .load(&binding.source_name)
            .await
            .map_err(|error| fraiseql_error::FraiseQLError::database(error.to_string()))?;
        let applied = binding
            .store
            .advance(&binding.source_name, &snapshot, value)
            .await
            .map_err(|error| fraiseql_error::FraiseQLError::database(error.to_string()))?;
        if applied {
            // Value-free by design: the opaque cursor can carry external-influenced
            // data, so the watermark movement is logged without its contents (#573
            // Phase 08 observability).
            tracing::debug!(source = %binding.source_name, "source cursor advanced");
            Ok(())
        } else {
            Err(fraiseql_error::FraiseQLError::database(
                "advance_cursor: the cursor moved concurrently (lost the compare-and-swap)",
            ))
        }
    }
}
