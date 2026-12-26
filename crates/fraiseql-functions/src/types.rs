//! Core types for function execution.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use sha2::Digest;

/// Marker a function (or a host op) puts in a thrown error's message to signal the
/// failure is **permanent** — do not retry, dead-letter immediately.
///
/// Both runtimes surface a guest failure as a string, so permanence travels as this
/// sentinel substring: when the error message contains it, the runtime classifies
/// the failure as a client error (4xx) — which the durable dispatcher dead-letters
/// on the first attempt — rather than the default transient `Unsupported` (501).
///
/// A guest can also throw `Object.assign(new Error(msg), { fraiseqlPermanent: true })`
/// (Deno); the wrapper folds that into this marker. Host ops that already know a
/// failure is permanent (e.g. `send_email` on a denied identity or a rejected
/// recipient) prepend it automatically.
pub const PERMANENT_ERROR_MARKER: &str = "[fraiseql:permanent]";

/// Supported runtime types for serverless functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[non_exhaustive]
pub enum RuntimeType {
    /// `WebAssembly` Component Model runtime.
    Wasm,
    /// Deno (`JavaScript`/`TypeScript` via V8) runtime.
    Deno,
}

impl RuntimeType {
    /// Get supported file extensions for this runtime.
    #[must_use]
    pub const fn supported_extensions(&self) -> &[&str] {
        match self {
            RuntimeType::Wasm => &[".wasm"],
            RuntimeType::Deno => &[".js", ".ts", ".mjs", ".mts"],
        }
    }

    /// The module file named `name` under `module_dir` for this runtime, if one is
    /// there: `<module_dir>/<name>.<ext>` for each supported extension, first existing
    /// file wins.
    ///
    /// The **one** rule for where code lives. A declared function resolves through it
    /// ([`FunctionDefinition::resolve_module_path`]), and so does a scheduled source's
    /// connector, which is a Deno module bound by name with no function definition
    /// (#1399). The server's loader, `fraiseql functions invoke` and the compiler all
    /// resolve through it, so the compiler cannot approve a layout the server cannot
    /// load.
    #[must_use]
    pub fn resolve_module_path(self, module_dir: &Path, name: &str) -> Option<PathBuf> {
        self.supported_extensions()
            .iter()
            .map(|extension| module_dir.join(format!("{name}{extension}")))
            .find(|path| path.exists())
    }

    /// The module-file candidates for `name`, rendered for a diagnostic:
    /// `<module_dir>/<name>.{ext,ext}`.
    #[must_use]
    pub fn module_path_pattern(self, module_dir: &Path, name: &str) -> String {
        format!(
            "{}/{name}.{{{}}}",
            module_dir.display(),
            self.supported_extensions()
                .iter()
                .map(|ext| ext.trim_start_matches('.'))
                .collect::<Vec<_>>()
                .join(","),
        )
    }
}

/// A compiled function module ready for execution.
#[derive(Debug, Clone)]
pub struct FunctionModule {
    /// Unique name for this function.
    pub name:        String,
    /// Hash of the module source (for caching).
    pub source_hash: String,
    /// Compiled bytecode or source text.
    pub bytecode:    bytes::Bytes,
    /// Which runtime executes this module.
    pub runtime:     RuntimeType,
    /// The shared modules a Deno function may import, transpiled, by key, as its load
    /// read them. `None` when no shared directory is declared: every import is refused.
    pub shared:      Option<std::sync::Arc<crate::modules::SharedModules>>,
}

impl FunctionModule {
    /// Create a new WASM module from compiled bytecode.
    pub fn from_bytecode(name: String, bytecode: bytes::Bytes) -> Self {
        let source_hash = hex::encode(sha2::Sha256::digest(&bytecode));
        Self {
            name,
            source_hash,
            bytecode,
            runtime: RuntimeType::Wasm,
            shared: None,
        }
    }

    /// Create a new source-based module (JavaScript/TypeScript).
    #[must_use]
    pub fn from_source(name: String, source: String, runtime: RuntimeType) -> Self {
        let bytecode = bytes::Bytes::from(source);
        let source_hash = hex::encode(sha2::Sha256::digest(&bytecode));
        Self {
            name,
            source_hash,
            bytecode,
            runtime,
            shared: None,
        }
    }
}

/// Trigger event payload for a function invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventPayload {
    /// Type of trigger: "mutation", "subscription", "cron", "webhook", etc.
    pub trigger_type: String,
    /// Entity name (e.g., "User", "Post").
    pub entity:       String,
    /// Event kind (e.g., "created", "updated", "deleted").
    pub event_kind:   String,
    /// Event data (JSON).
    pub data:         serde_json::Value,
    /// Timestamp when the event occurred.
    pub timestamp:    fraiseql_time::Timestamp,
}

/// The least-privilege authority ceiling a function's `fraiseql_query` bridge
/// writes run under (#594) — the function's `run_as`.
///
/// This is the same authority model scheduled sources use
/// (`fraiseql_core::schema::RunAs`, `docs/architecture/sources.md:88-109`), applied
/// to event-dispatched functions: a *ceiling* the function can never exceed. A
/// [`FunctionDefinition`] with no `run_as` runs **fail-closed** — its host's
/// `fraiseql_query` executes under an anonymous `SecurityContext::system_job` identity with no
/// roles/scopes/tenant, so RLS and field-authorization deny every write until an
/// operator grants a ceiling. Granting authority is a deliberate act, never a
/// default.
///
/// It is a distinct type from the core `RunAs` so the base `fraiseql-functions`
/// crate (used by the CLI, codegen, and authoring) need not depend on
/// `fraiseql-core`; the two share an identical JSON shape and the wiring layer
/// (`host-live`) converts to a `SecurityContext` via `FunctionDefinition::identity`.
///
/// Those three items live behind the `host-live` feature, which is what pulls in
/// `fraiseql-core`; they are named rather than linked so this page resolves in the
/// default build, which is the one a bare `cargo doc` produces (#1199).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunAs {
    /// Roles granted to the function's background write identity (the RBAC ceiling).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,

    /// Scopes granted to the function's background write identity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,

    /// The single tenant this function's bridge writes are scoped to, if any. Unset
    /// ⇒ global/system (NULL tenant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,

    /// The id this identity presents to `jwt:sub` / `jwt:user_id` injects (#1700), so
    /// the function can call a mutation that takes its caller's id. A service
    /// principal's id; the actor stays `system_job:<function>`. Unset ⇒ those
    /// injects receive `system_job:<function>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,

    /// The enriched fields this identity presents (#1989), as a service account's
    /// `static_enriched` does: each one answers a session variable or inject param whose
    /// source is `enrichment`. A background job has no subject the enrichment query
    /// could resolve, so without them such a read is refused. Declared next to the job,
    /// never derived from a token.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub static_enriched: std::collections::BTreeMap<String, serde_json::Value>,
}

/// The same declaration, as the engine's type: the one a declared identity is built from.
#[cfg(feature = "host-live")]
impl From<&RunAs> for fraiseql_core::schema::RunAs {
    fn from(run_as: &RunAs) -> Self {
        Self {
            roles:           run_as.roles.clone(),
            scopes:          run_as.scopes.clone(),
            tenant:          run_as.tenant.clone(),
            user_id:         run_as.user_id.clone(),
            static_enriched: run_as.static_enriched.clone(),
        }
    }
}

#[cfg(feature = "host-live")]
impl RunAs {
    /// Build the background [`SecurityContext`](fraiseql_core::security::SecurityContext)
    /// this ceiling grants, identified as `system_job:<job_id>` and correlated by
    /// `request_id`. Mirrors
    /// [`SourceDefinition::identity`](fraiseql_core::schema::SourceDefinition::identity):
    /// the roles/scopes/tenant are the ceiling, the [`ActorType::SystemJob`] is
    /// recorded for audit, never an authorization input. A set
    /// [`user_id`](Self::user_id) is what the identity answers to `jwt:sub`, and
    /// [`static_enriched`](Self::static_enriched) are its enriched fields.
    ///
    /// [`ActorType::SystemJob`]: fraiseql_core::security::ActorType::SystemJob
    #[must_use]
    pub fn identity(
        &self,
        job_id: impl Into<String>,
        request_id: impl Into<String>,
    ) -> fraiseql_core::security::SecurityContext {
        let identity = fraiseql_core::security::SecurityContext::system_job(
            job_id,
            request_id,
            self.roles.clone(),
            self.scopes.clone(),
            self.tenant.clone().map(fraiseql_core::types::TenantId::from),
        );
        let mut identity = match &self.user_id {
            Some(user_id) => identity.with_subject(user_id.as_str()),
            None => identity,
        };
        for (field, value) in &self.static_enriched {
            identity.attributes.insert(
                format!("{}{field}", fraiseql_core::security::ENRICHED_NAMESPACE_PREFIX),
                value.clone(),
            );
        }
        identity
    }
}

/// Definition of a serverless function for deployment and execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionDefinition {
    /// Unique name for this function.
    pub name:       String,
    /// Trigger type and configuration (e.g., "after:mutation:createUser", "cron:0 * * * *",
    /// "<http:GET:/users/:id>").
    pub trigger:    String,
    /// Which runtime executes this function.
    pub runtime:    RuntimeType,
    /// The function's wall-clock ceiling in milliseconds, honoured on every trigger
    /// kind ([`ResourceLimits::for_function`], #1627). Absent: 5 s.
    /// - A `before:mutation` hook is also capped by the chain budget (500 ms by default), which
    ///   bounds the whole chain.
    /// - A `request:query` function with none falls back to the request budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,

    /// The authority ceiling this function's `fraiseql_query` bridge writes run
    /// under (#594). Absent ⇒ **fail-closed**: the bridge runs under an anonymous
    /// identity and RLS/field-authz deny writes. See [`RunAs`] and
    /// `identity()` (feature `host-live`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as: Option<RunAs>,

    /// Declarative `when` predicates (#597) — a conjunction the dispatcher evaluates
    /// on the row images before firing an `after:mutation`/`after:capture` function.
    /// Empty ⇒ always fire (back-compat). See
    /// [`TriggerPredicate`](crate::triggers::mutation::TriggerPredicate).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub when: Vec<crate::triggers::mutation::TriggerPredicate>,

    /// Fire-and-forget opt-out for durable dispatch.
    ///
    /// After-mutation function dispatch is durable by default: a transient
    /// failure is retried with backoff and, once retries are exhausted, the
    /// invocation is dead-lettered so money- and send-path work is never
    /// silently lost. Set `re_runnable = true` for work that is safe to simply
    /// re-run later (e.g. LLM scoring) — such dispatch stays fire-and-forget with
    /// no retry or dead-letter overhead. See ADR 0015 for the rationale.
    #[serde(default)]
    pub re_runnable: bool,

    /// Per-function retry policy for durable dispatch.
    ///
    /// `None` uses the server default (overridable via `FRAISEQL_FUNCTIONS_RETRY_*`
    /// environment variables). Ignored when [`re_runnable`](Self::re_runnable) is
    /// `true`. Reuses the observer subsystem's [`RetryConfig`] so retry semantics
    /// are identical across both subsystems.
    ///
    /// [`RetryConfig`]: fraiseql_observers::RetryConfig
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<fraiseql_observers::RetryConfig>,

    /// The IANA timezone a `cron:` trigger's schedule is read in, such as
    /// `"Europe/Paris"`. Absent: UTC. Refused on every other trigger kind, where it
    /// would mean nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,

    /// The root queries and mutations this function sends through `fraiseql_query`,
    /// by name.
    ///
    /// - Absent: any operation.
    /// - Empty: none, so every document is refused.
    /// - A list: only the operations it names. A document with any other root field gets the
    ///   answer an unknown field gets.
    ///
    /// `fraiseql compile` refuses a name that is no query or mutation, a name listed
    /// twice, and a subscription.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operations: Option<Vec<String>>,

    /// The environment variables this function reads through `env_var`, by name.
    ///
    /// A function reads a variable only when it declares it here **and** the operator
    /// grants it in `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS`, the ceiling over every function.
    /// Empty, the default: it reads none.
    ///
    /// `fraiseql compile` refuses a name that is not a variable name, a name listed twice,
    /// and the key on a `before:mutation` hook, which reads no variable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
}

impl FunctionDefinition {
    /// Create a new function definition.
    #[must_use]
    pub fn new(name: &str, trigger: &str, runtime: RuntimeType) -> Self {
        Self {
            name: name.to_string(),
            trigger: trigger.to_string(),
            runtime,
            timeout_ms: None,
            run_as: None,
            when: Vec::new(),
            re_runnable: false,
            retry: None,
            timezone: None,
            operations: None,
            env: Vec::new(),
        }
    }

    /// Set the [`operations`](Self::operations) this function may call.
    #[must_use]
    pub fn with_operations(mut self, operations: Vec<String>) -> Self {
        self.operations = Some(operations);
        self
    }

    /// Set the [`env`](Self::env) variables this function reads.
    #[must_use]
    pub fn with_env(mut self, env: Vec<String>) -> Self {
        self.env = env;
        self
    }

    /// Set the [`run_as`](Self::run_as) authority ceiling (#594).
    #[must_use]
    pub fn with_run_as(mut self, run_as: RunAs) -> Self {
        self.run_as = Some(run_as);
        self
    }

    /// The background [`SecurityContext`] this function's `fraiseql_query` bridge
    /// writes run under (#594).
    ///
    /// Built from [`run_as`](Self::run_as) via [`SecurityContext::system_job`], so a
    /// function write is audited as `system_job:<function-name>` under
    /// [`ActorType::SystemJob`] — the same envelope a source write carries. **Absent
    /// `run_as` yields a fail-closed identity** (no roles, no scopes, no tenant →
    /// every authz/RLS decision denies). `request_id` correlates one dispatch
    /// (typically its per-dispatch idempotency token).
    ///
    /// [`SecurityContext`]: fraiseql_core::security::SecurityContext
    /// [`SecurityContext::system_job`]: fraiseql_core::security::SecurityContext::system_job
    /// [`ActorType::SystemJob`]: fraiseql_core::security::ActorType::SystemJob
    #[cfg(feature = "host-live")]
    #[must_use]
    pub fn identity(
        &self,
        request_id: impl Into<String>,
    ) -> fraiseql_core::security::SecurityContext {
        self.run_as.clone().unwrap_or_default().identity(&self.name, request_id)
    }

    /// Mark this function as re-runnable (fire-and-forget) dispatch.
    ///
    /// See [`re_runnable`](Self::re_runnable) and ADR 0015.
    #[must_use]
    pub const fn re_runnable(mut self) -> Self {
        self.re_runnable = true;
        self
    }

    /// Set a custom timeout for this function.
    #[must_use]
    pub const fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// The module file this definition resolves to under `module_dir`, if one is
    /// there — [`RuntimeType::resolve_module_path`] for the declared runtime and name,
    /// the one rule for where code lives (#1325, #1399).
    ///
    /// Returns `None` when no module is present, which the caller reports in its own
    /// terms: a compile error, a boot failure, or a harness error.
    #[must_use]
    pub fn resolve_module_path(&self, module_dir: &Path) -> Option<PathBuf> {
        self.runtime.resolve_module_path(module_dir, &self.name)
    }

    /// The module-file candidates this definition names, rendered for a diagnostic:
    /// `<module_dir>/<name>.{ext,ext}`.
    #[must_use]
    pub fn module_path_pattern(&self, module_dir: &Path) -> String {
        self.runtime.module_path_pattern(module_dir, &self.name)
    }
}

/// The compiled schema's `"functions"` section — the whole of what an author
/// declares about functions, and the single definition of that shape.
///
/// It is a **sibling** of the core `CompiledSchema` in `schema.compiled.json`, not a
/// field of it: `fraiseql-core` knows nothing about functions, and the dependency
/// runs the other way (`fraiseql-functions` optionally uses core, never the
/// reverse). The server reads it through its `Artifact`; the CLI writes it
/// there and reads it back in `fraiseql functions invoke`.
///
/// ```json
/// {
///   "functions": {
///     "module_dir": "functions",
///     "definitions": [
///       { "name": "on_create_user", "trigger": "after:mutation:createUser", "runtime": "Wasm" }
///     ]
///   }
/// }
/// ```
///
/// # One definition, deliberately
///
/// This shape used to exist three times: `fraiseql-server`'s `FunctionsConfig`, the
/// CLI harness's private `FunctionsSection` ("a local mirror … so the harness does
/// not pull the whole server crate in"), and — had #1325 followed the same instinct —
/// an authoring mirror in `IntermediateSchema`. Three copies of a rule lose the
/// fourth. It lives here, in the crate that owns [`FunctionDefinition`], so the
/// producer and both consumers deserialize the same struct.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionsConfig {
    /// Directory containing the function modules (`.wasm`, `.js`, `.ts`), resolved
    /// relative to the server's working directory.
    ///
    /// Required on the wire. The *authoring* default (`functions/`) lives in the
    /// compiler, which always emits an explicit value — so a hand-written compiled
    /// schema that omits it still fails loudly rather than silently resolving
    /// somewhere the author did not choose.
    pub module_dir: PathBuf,

    /// The one directory a Deno function may import from, as `@shared/<path>`.
    ///
    /// Absent ⇒ a function imports nothing: every `import` is refused. Present, it
    /// must be a directory that is neither `module_dir` nor an ancestor of it, so no
    /// function's own file is importable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dir: Option<PathBuf>,

    /// The declared functions.
    #[serde(default)]
    pub definitions: Vec<FunctionDefinition>,

    /// Which dead-letter store backs function dispatch (#598): `"memory"` (the
    /// default — dead-letters vanish on restart) or `"postgres"` (durable, survives
    /// a restart; requires a database pool). Overridable by the
    /// `FRAISEQL_FUNCTIONS_DLQ_STORE` env var. Absent ⇒ memory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dlq_store: Option<String>,
}

/// Log level for structured logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LogLevel {
    /// Debug level.
    Debug,
    /// Info level.
    Info,
    /// Warning level.
    Warn,
    /// Error level.
    Error,
}

/// A single log entry from function execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Log level.
    pub level:     LogLevel,
    /// Log message.
    pub message:   String,
    /// When the log was written.
    pub timestamp: fraiseql_time::Timestamp,
}

/// Result of a function invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionResult {
    /// Return value from the function (may be None if function returns void).
    pub value:             Option<serde_json::Value>,
    /// All logs captured during execution.
    pub logs:              Vec<LogEntry>,
    /// Total execution duration.
    pub duration:          Duration,
    /// Peak memory usage in bytes.
    pub memory_peak_bytes: u64,
}

/// Resource limits for function execution.
#[derive(Debug, Clone)]
pub struct ResourceLimits {
    /// Maximum memory allocation in bytes.
    pub max_memory_bytes: u64,
    /// Maximum execution duration.
    pub max_duration:     Duration,
    /// Maximum number of log entries to capture.
    pub max_log_entries:  usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_memory_bytes: 128 * 1024 * 1024,      // 128 MB
            max_duration:     Duration::from_secs(5), // 5 seconds
            max_log_entries:  10_000,
        }
    }
}

impl ResourceLimits {
    /// The limits a function runs under: its declared `timeout_ms` as the duration
    /// ceiling, every other limit at its default (#1627).
    ///
    /// The one rule for every trigger kind. A caller with a tighter ceiling of its
    /// own — the `before:mutation` chain budget, the `request:query` budget — lowers
    /// `max_duration` from here, never raises it.
    #[must_use]
    pub fn for_function(definition: &FunctionDefinition) -> Self {
        let default = Self::default();
        Self {
            max_duration: definition.timeout_ms.map_or(default.max_duration, Duration::from_millis),
            ..default
        }
    }
}

#[cfg(test)]
mod tests;
