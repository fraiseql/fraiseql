//! The host surface a `request:query` function runs on (#1329).
//!
//! [`RequestQueryHost`] is written out the way [`BeforeMutationHost`] is, and for
//! the same reason: a host whose surface is "whatever the wiring happened to attach"
//! answers "what may a request-serving function do?" with a call-site audit, and
//! widens silently the day someone attaches one more backend. Every op is listed,
//! and the ones this kind does not get refuse **by name**, saying which trigger kind
//! is asking.
//!
//! # The surface, and why it is this one
//!
//! | op | `request:query` | why |
//! |---|---|---|
//! | `fraiseql_query` | **yes**, read-only, as the caller | it is a read: the field exists to compute an answer, and almost every answer depends on data |
//! | `fraiseql_http_request` | **yes**, SSRF-allowlisted | #1329's own examples — an LLM-backed answer, a BFF aggregation — are outbound calls. The guard is `outbound_http::perform`, the same code the live host runs, so "the SSRF allowlist, unchanged" is a fact about the binary rather than a promise |
//! | `fraiseql_auth_context` | yes, the caller's; refused when anonymous | a field keyed on who is asking |
//! | `fraiseql_log` | yes | diagnostics never leave the process |
//! | the event payload | the field's resolved **arguments**, under `data` | what the client asked for |
//! | `fraiseql_sql_query` | no | it has no execution backend anywhere (#871) |
//! | `fraiseql_storage_download_url` | **yes**, as the caller, confined | minting a link reads and writes nothing: the function's own check decides who gets one. The store confines it to buckets that name the function, the bucket's lifetime cap and the caller's tenant, and refuses an anonymous caller |
//! | `fraiseql_storage_get`, `fraiseql_storage_put`, `fraiseql_send_email` | **no** | a read that writes a file or sends mail is a side effect on a path that is cached, retried by clients, and reachable by anyone who can issue the query. Those belong in `after:mutation`, which is durable and dead-lettered |
//! | `fraiseql_env_var` | **yes**, a variable the function declares in `env` that the operator grants | an LLM-backed answer needs its key. Reading a variable causes nothing, and the same rule as every other function's bounds it: the function names each variable, the operator's `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS` caps them all |
//! | the idempotency token, the source cursor | no | a request-serving invocation is not a durable dispatch and is not bound to a source |
//!
//! # Why this is narrower than `after:mutation` and wider than `before:mutation`
//!
//! `before:mutation` runs **inside** a write and its side effects are not rolled
//! back when a later hook aborts, so it gets no outbound anything. This one decides
//! nothing and rolls nothing back; its constraint is different — it answers a read,
//! so it must not *cause* anything. Hence the reads, the outbound call and the
//! download link, and no store, no mail.
//!
//! [`BeforeMutationHost`]: crate::host::before_mutation::BeforeMutationHost

use std::sync::Arc;

use fraiseql_core::security::{GuestQueryBridge, SecurityContext};
use fraiseql_error::{FraiseQLError, Result};

use crate::{
    HostContext,
    host::{HttpResponse, live::HostContextConfig},
    types::{EventPayload, LogLevel},
};

/// The host a `request:query` function runs on: reads, one outbound call, and
/// refusals that say why.
pub struct RequestQueryHost {
    /// The field's resolved arguments, in the shape the runner hands the guest.
    event_payload: EventPayload,
    /// The caller-scoped, read-only GraphQL bridge (#1328) — the same object a
    /// `before:mutation` hook reads through. `None` leaves `query` refusing loudly
    /// rather than answering from nowhere; the engine always supplies one.
    reader:        Option<Arc<dyn GuestQueryBridge>>,
    /// The principal that issued the request, or `None` when it was anonymous.
    principal:     Option<SecurityContext>,
    /// The host configuration: for outbound HTTP the SSRF allowlist, the timeouts and the
    /// response ceiling; for `env_var` the variables the function declares and the
    /// operator's grant. Carried rather than defaulted so what an operator configured is
    /// what this surface enforces.
    config:        HostContextConfig,
    /// The shared outbound client, when the server built one.
    http_client:   Option<Arc<reqwest::Client>>,
    /// The caller's store, used only to mint download links. `None` refuses the mint:
    /// the server has no storage.
    storage:       Option<Arc<dyn crate::host::live::storage::FunctionStorage>>,
    /// The operations the function declares it calls. Every document goes through
    /// [`DeclaredOperations::admit`](crate::host::declared_operations::DeclaredOperations::admit)
    /// before the bridge sees it; the default admits any operation.
    operations:    crate::host::declared_operations::DeclaredOperations,
    /// The kind of function this host serves: a `request:query` one, whose bridge only
    /// reads, or a `request:mutation` one, whose bridge also writes as the caller. The
    /// surface is otherwise the same, and a refusal names the kind.
    kind:          crate::triggers::registry::RequestKind,
}

impl RequestQueryHost {
    /// Build the host for one field invocation.
    #[must_use]
    pub fn new(
        event_payload: EventPayload,
        reader: Option<Arc<dyn GuestQueryBridge>>,
        principal: Option<&SecurityContext>,
        config: HostContextConfig,
    ) -> Self {
        Self {
            event_payload,
            reader,
            principal: principal.cloned(),
            config,
            http_client: None,
            storage: None,
            operations: crate::host::declared_operations::DeclaredOperations::default(),
            kind: crate::triggers::registry::RequestKind::Query,
        }
    }

    /// Serve a function of `kind`: a `request:mutation` function is handed a bridge that
    /// writes, and its refusals name its own kind.
    #[must_use]
    pub const fn with_kind(mut self, kind: crate::triggers::registry::RequestKind) -> Self {
        self.kind = kind;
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

    /// Mint download links through `storage`, the store acting as the caller.
    #[must_use]
    pub fn with_storage(
        mut self,
        storage: Arc<dyn crate::host::live::storage::FunctionStorage>,
    ) -> Self {
        self.storage = Some(storage);
        self
    }

    /// Share an existing outbound HTTP client rather than building one per call.
    #[must_use]
    pub fn with_http_client(mut self, client: Arc<reqwest::Client>) -> Self {
        self.http_client = Some(client);
        self
    }

    /// The refusal every op outside the surface answers with.
    ///
    /// One constructor so the diagnosis is uniform and every refusal names the op
    /// and the trigger kind — a guest author reading a stack trace needs to know
    /// *which* surface said no, not just that something did.
    fn outside_the_surface(&self, op: &str) -> FraiseQLError {
        let why = match self.kind {
            crate::triggers::registry::RequestKind::Query => {
                "it answers a read, on a path that is cached and that any caller who can issue \
                 the query can reach, so it must not cause anything"
            },
            crate::triggers::registry::RequestKind::Mutation => {
                "its effects are its writes, each a mutation of its own with that mutation's \
                 gates and change log; anything else it caused would be neither gated nor \
                 recorded, and would stand when the caller's request fails"
            },
        };
        let kind = self.kind.trigger();
        FraiseQLError::Authorization {
            message:  format!(
                "`{op}` is not available to a {kind} function: {why}. Move the effect to an \
                 after:mutation function, which is durable, retried and dead-lettered."
            ),
            action:   Some(op.to_string()),
            resource: Some(kind.to_string()),
        }
    }
}

// Reason: `HostContext` is async because other implementations perform I/O. The
// ops this host refuses answer from memory but still have to present the awaited
// signature the trait defines and every guest call site uses.
#[allow(unknown_lints, clippy::unused_async_trait_impl)]
impl HostContext for RequestQueryHost {
    async fn query(
        &self,
        graphql: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.operations.admit(graphql)?;
        let reader = self.reader.as_ref().ok_or_else(|| FraiseQLError::Unsupported {
            message: "no read bridge is wired on this request:query host — the engine supplies \
                      one for every invocation"
                .to_string(),
        })?;
        // `Null` is what the guest sends when it passes no variables; forwarding it
        // as `Some(Null)` would make the executor's "were variables supplied?"
        // question answer yes with nothing in it.
        let variables = (!variables.is_null()).then_some(variables);
        reader.query(graphql, variables.as_ref()).await
    }

    async fn sql_query(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>> {
        Err(self.outside_the_surface("sql_query"))
    }

    async fn http_request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Option<&[u8]>,
    ) -> Result<HttpResponse> {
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

    async fn storage_get(
        &self,
        _bucket: &str,
        _key: &str,
        _tenant: Option<&str>,
    ) -> Result<Vec<u8>> {
        Err(self.outside_the_surface("storage_get"))
    }

    async fn storage_put(
        &self,
        _bucket: &str,
        _key: &str,
        _body: &[u8],
        _content_type: &str,
        _tenant: Option<&str>,
    ) -> Result<()> {
        Err(self.outside_the_surface("storage_put"))
    }

    async fn storage_download_url(
        &self,
        request: &crate::host::DownloadUrlRequest,
    ) -> Result<String> {
        let storage = self.storage.as_ref().ok_or_else(|| FraiseQLError::Unsupported {
            message: "storage_download_url: this server has no storage configured".to_string(),
        })?;
        storage.download_url(request).await
    }

    async fn send_email(
        &self,
        _request: &crate::outbound::SendEmailRequest,
    ) -> Result<crate::outbound::SendEmailResponse> {
        Err(self.outside_the_surface("send_email"))
    }

    fn auth_context(&self) -> Result<serde_json::Value> {
        // An anonymous request has no authenticated identity, and saying so is not
        // the same as `LiveHostContext`'s "nothing was wired" (#803) — here the
        // absence is a fact about the request. Refused rather than answered with a
        // null-filled object, so a function cannot read `sub: null` as a user.
        let context = self.principal.as_ref().ok_or_else(|| FraiseQLError::Unsupported {
            message: format!(
                "this {} was issued anonymously: a {} function has no authenticated context \
                 to read",
                self.kind.field(),
                self.kind.trigger()
            ),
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
        match level {
            LogLevel::Debug => tracing::debug!(target: "fraiseql::functions::guest", "{message}"),
            LogLevel::Info => tracing::info!(target: "fraiseql::functions::guest", "{message}"),
            LogLevel::Warn => tracing::warn!(target: "fraiseql::functions::guest", "{message}"),
            LogLevel::Error => tracing::error!(target: "fraiseql::functions::guest", "{message}"),
        }
    }
}

/// Build the event payload a request-serving invocation is handed (#1329).
///
/// Shared so the server and the authoring harness (`fraiseql functions invoke`)
/// hand a guest the same shape. A harness that built its own would be a second copy
/// of the convention, free to drift from the one the server uses — which is the
/// defect `interpret_guest_decision` was extracted to prevent on the write side.
#[must_use]
pub fn request_query_payload(field: &str, arguments: serde_json::Value) -> EventPayload {
    request_payload(crate::triggers::registry::RequestKind::Query, field, arguments)
}

/// Build the event payload a request-serving invocation of `kind` is handed: the root
/// field it answers and that field's arguments.
#[must_use]
pub fn request_payload(
    kind: crate::triggers::registry::RequestKind,
    field: &str,
    arguments: serde_json::Value,
) -> EventPayload {
    EventPayload {
        trigger_type: kind.trigger().to_string(),
        // The root field being answered. One function may back several, and this is how
        // the guest tells which.
        entity:       field.to_string(),
        event_kind:   "request".to_string(),
        data:         arguments,
        timestamp:    fraiseql_time::Timestamp::now(),
    }
}

/// Interpret what a request-serving guest returned as the field's data (#1329).
///
/// The convention is deliberately thin — the return value **is** the data — and
/// extracted anyway, because the one case that needs a decision is the one a second
/// implementation would get wrong: a guest that returns nothing. `None` is `null`,
/// which a nullable field renders as `null` and a non-null field is refused for by
/// the engine, naming the field. The alternative (treating "returned nothing" as an
/// empty object) would render every selected field as null and say nothing.
#[must_use]
pub fn interpret_query_answer(value: Option<serde_json::Value>) -> serde_json::Value {
    value.unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
#[path = "request_query/tests.rs"]
mod tests;
