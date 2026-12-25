//! `AppState` — server state passed to all GraphQL route handlers.

use std::{path::PathBuf, sync::Arc};

use arc_swap::ArcSwap;
use fraiseql_core::{
    apq::{ApqMetrics, ArcApqStorage},
    runtime::Executor,
    schema::CompiledSchema,
    security::IntrospectionPolicy,
};
use tracing::{info, warn};

#[cfg(feature = "auth")]
use crate::auth::rate_limiting::KeyedRateLimiter;
use crate::{
    config::error_sanitization::ErrorSanitizer,
    error::GraphQLError,
    metrics_server::MetricsCollector,
    tenancy::{DomainRegistry, TenantExecutorRegistry},
    usage::aggregator::UsageAggregator,
};

/// Server state containing executor and configuration.
#[derive(Clone)]
pub struct AppState {
    /// What the serve entry point started, for `/health`.
    pub capability_starts: Arc<crate::capability::CapabilityStarts>,
    /// Query executor (atomically swappable for schema hot-reload).
    pub executor: Arc<ArcSwap<Executor>>,
    /// Metrics collector.
    pub metrics: Arc<MetricsCollector>,
    /// Query result cache (optional).
    #[cfg(feature = "arrow")]
    pub cache: Option<Arc<fraiseql_arrow::cache::QueryCache>>,
    /// Rate limiter for GraphQL validation errors (per IP).
    #[cfg(feature = "auth")]
    pub graphql_rate_limiter: Arc<KeyedRateLimiter>,
    /// Secrets manager (optional, configured by `FRAISEQL_SECRETS_BACKEND` and its backend's
    /// environment variables).
    #[cfg(feature = "secrets")]
    pub secrets_manager: Option<Arc<crate::secrets_manager::SecretsManager>>,
    /// Field encryption service for transparent encrypt/decrypt of marked fields.
    #[cfg(feature = "secrets")]
    pub field_encryption: Option<Arc<crate::encryption::middleware::FieldEncryptionService>>,
    /// Federation circuit breaker manager (optional, enabled via `fraiseql.toml`).
    #[cfg(feature = "federation")]
    pub circuit_breaker:
        Option<Arc<crate::federation::circuit_breaker::FederationCircuitBreakerManager>>,
    /// Federation subgraph latency histogram tracker.
    #[cfg(feature = "federation")]
    pub federation_latency: Arc<fraiseql_core::federation::SubgraphLatencyTracker>,
    /// Federation entity resolution counter metrics.
    #[cfg(feature = "federation")]
    pub federation_entity_metrics: Arc<fraiseql_core::federation::EntityResolutionMetrics>,
    /// Federation query plan cache for plan visualization.
    #[cfg(feature = "federation")]
    pub federation_plan_cache: Option<Arc<fraiseql_core::federation::QueryPlanCache>>,
    /// Error sanitizer — strips internal details before sending responses to clients.
    pub error_sanitizer: Arc<ErrorSanitizer>,
    /// State encryption service (optional, enabled via `[security.state_encryption]`).
    #[cfg(feature = "auth")]
    pub state_encryption: Option<Arc<crate::auth::state_encryption::StateEncryptionService>>,
    /// API key authenticator (optional, enabled via `[security.api_keys]`).
    pub api_key_authenticator: Option<Arc<crate::api_key::ApiKeyAuthenticator>>,
    /// Service-account authenticator (optional, enabled via `[security.service_accounts]`;
    /// ADR-0018).
    pub service_account_authenticator:
        Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    /// How a client's address is read: by the rate limiter's proxy rule. Admission names
    /// it in a refusal's audit record.
    pub client_address: crate::middleware::ClientAddress,
    /// APQ persistent query store (optional, enabled via compiled schema config).
    pub apq_store: Option<ArcApqStorage>,
    /// Trusted document store (optional, enabled via `[security.trusted_documents]`).
    pub trusted_docs: Option<Arc<crate::trusted_documents::TrustedDocumentStore>>,
    /// APQ metrics tracker.
    pub apq_metrics: Arc<ApqMetrics>,
    /// Request validator (depth/complexity limits, configured from compiled schema).
    pub validator: crate::validation::RequestValidator,
    /// Debug configuration (optional, from `[debug]` in `fraiseql.toml`).
    pub debug_config: Option<fraiseql_core::schema::DebugConfig>,
    /// Maximum byte length for a query string delivered via HTTP GET.
    ///
    /// Defaults to `100_000` (100 `KiB`).  Configurable via
    /// `ServerConfig::max_get_query_bytes`.
    pub max_get_query_bytes: usize,
    /// Whether the GraphQL-over-SSE response transport is enabled (#387).
    ///
    /// Defaults to `false` (the `Accept: text/event-stream` header is ignored).
    /// Set from `ServerConfig::enable_graphql_incremental` in `build_app_state`.
    pub graphql_incremental_enabled: bool,
    /// Continuation batch size for `@stream` deliveries (#387).
    ///
    /// Set from `ServerConfig::graphql_incremental_batch_size()` in `build_app_state`.
    pub graphql_incremental_batch_size: u32,
    /// How often an open REST `/stream` or `@stream` delivery admitted by an API key
    /// looks its key up again: at most once per interval, the first one interval after it
    /// opened. Zero looks it up at every re-check.
    ///
    /// Set from `ServerConfig::subscription_auth_recheck_secs` in `build_app_state`.
    pub stream_key_recheck_interval: std::time::Duration,
    /// Introspection policy for the GraphQL request path.
    ///
    /// Derived from `ServerConfig::introspection_enabled` /
    /// `introspection_require_auth` via [`IntrospectionPolicy::from_config`] in
    /// `build_app_state`. Defaults to [`IntrospectionPolicy::Disabled`]
    /// (fail-closed) when no config is wired, matching the server's
    /// introspection-off-by-default posture.
    pub introspection_policy: IntrospectionPolicy,
    /// Whether the federation service SDL (`_service`) is refused to an anonymous caller.
    ///
    /// Resolved in `build_app_state` from `ServerConfig::service_sdl_require_auth`, which
    /// is `true` unless set and does not follow `introspection_require_auth`. It is its own
    /// switch, not part of
    /// [`introspection_policy`](Self::introspection_policy): a gateway composes the
    /// service SDL from a subgraph whose introspection is off. Defaults to `true`
    /// (fail-closed) when no config is wired.
    pub service_sdl_require_auth: bool,
    /// Connection pool auto-tuner (optional, enabled via `[pool_tuning]` config).
    pub pool_tuner: Option<Arc<crate::pool::PoolSizingAdvisor>>,
    /// Observer runtime handle for health probes (optional, requires `observers` feature).
    #[cfg(feature = "observers")]
    pub observer_runtime: Option<Arc<tokio::sync::RwLock<crate::observers::ObserverRuntime>>>,
    /// Multi-consumer fan-out of the entity events the observer runtime forwards
    /// through the `EventBridge` (#1309). Read by the REST `/{resource}/stream` mount.
    /// `Some` exactly when an observer runtime is configured, so a stream request can
    /// tell "no producer" from "no events yet".
    #[cfg(feature = "observers")]
    pub entity_event_fanout: Option<crate::subscriptions::EntityEventFanout>,
    /// Reads back what the REST `/{resource}/stream` mount already delivered, for a
    /// client reconnecting with `Last-Event-ID` (#1310). `Some` exactly when an observer
    /// runtime polls the local change log — the ledger whose recorded order it replays.
    #[cfg(feature = "observers")]
    pub stream_replay: Option<std::sync::Arc<fraiseql_observers::listener::ChangeLogReplayReader>>,
    /// Schema file path for reload operations.
    pub schema_path: Option<PathBuf>,
    /// Database adapter reference for constructing new executors on reload.
    /// How the booting constructor built its executor, so a reload rebuilds the
    /// *same kind*.
    ///
    /// Relay dispatch requires `A: RelayDatabaseAdapter`, a bound `AppState` does
    /// not carry — so only the constructor that had it can say how to rebuild.
    /// Reload used to call `Executor::new` unconditionally, which dropped relay
    /// dispatch and made every relay query fail validation until the process
    /// restarted (#750).
    /// Reload mutex to serialize concurrent reload attempts.
    pub(crate) reload_lock: Arc<tokio::sync::Mutex<()>>,
    /// Whether the adapter-level query result cache is active.
    ///
    /// Set to `true` when `ServerConfig::cache_enabled = true` and the server
    /// was built via `Server::new` or `Server::with_relay_pagination`.
    /// This reflects the adapter-level `CachedDatabaseAdapter` state, NOT the
    /// Arrow flight cache (`AppState::cache`).
    pub adapter_cache_enabled: bool,
    /// What a reloaded schema's gates are run under: boot's context, from the server's
    /// configuration. The default, for a directly assembled state, has no enrichment
    /// resolver; the cache is read from [`Self::adapter_cache_enabled`] at each reload.
    pub(crate) schema_gates: crate::server::schema_gates::GateContext,
    /// Multi-tenant executor registry (optional).
    ///
    /// When `Some`, the server operates in multi-tenant mode: each request's
    /// tenant key selects an executor from this registry. When `None`,
    /// single-tenant mode is in effect and all requests use `self.executor`.
    ///
    /// Set only by [`with_tenant_registry`](Self::with_tenant_registry), which marks the
    /// registry as serving tenants.
    pub(crate) tenant_registry: Option<Arc<TenantExecutorRegistry>>,
    /// Factory for creating tenant executors from schema JSON + pool config.
    ///
    /// Type-erased so that the management API handler does not need
    /// `A: FromPoolConfig` on its generic bounds.
    pub tenant_executor_factory: Option<crate::tenancy::TenantExecutorFactory>,
    /// Domain-to-tenant mapping for Host header-based tenant resolution.
    pub domain_registry: Arc<DomainRegistry>,
    /// Tenant audit log (optional, for lifecycle event recording).
    pub tenant_audit_log: Option<crate::tenancy::audit::AuditLogHandle>,
    /// Where tenant changes are written before they are served (`[tenancy.persistence]`).
    /// `None` keeps tenants in memory only.
    pub tenant_store: Option<crate::tenancy::store::TenantStoreHandle>,
    /// What a stored tenant's `connection_ref` resolves through (`[tenancy.persistence]`).
    #[cfg(feature = "secrets")]
    pub tenant_secrets: Option<Arc<crate::tenancy::credentials::TenantSecretResolver>>,
    /// The admin changes in progress, one lock per tenant key: see
    /// [`TenantKeyLocks`](crate::routes::api::tenant_admin::TenantKeyLocks).
    pub(crate) tenant_key_locks: Arc<crate::routes::api::tenant_admin::TenantKeyLocks>,
    /// The domain changes in progress, one lock per domain: see
    /// [`TenantKeyLocks`](crate::routes::api::tenant_admin::TenantKeyLocks).
    pub(crate) tenant_domain_locks: Arc<crate::routes::api::tenant_admin::TenantKeyLocks>,
    /// Wakes the task that reads the store for unsettled tenants: see
    /// [`settle`](crate::routes::api::tenant_reload::settle).
    pub(crate) tenant_settle_wake: Arc<tokio::sync::Notify>,
    /// Usage aggregator — shared with the `MutationAuditLayer` tracing subscriber.
    ///
    /// Always present (never `Option`): when audit logging is disabled the
    /// aggregator simply receives no events and every query returns empty counts.
    pub usage: Arc<UsageAggregator>,
    /// Before-mutation hooks from the functions subsystem (optional).
    ///
    /// When `Some`, every GraphQL mutation is checked against the trigger registry
    /// before execution. The check is a single `HashMap::get` returning `None`
    /// when no hooks are registered — zero overhead for mutations without hooks.
    pub before_mutation_hooks: Option<Arc<crate::subsystems::BeforeMutationHooks>>,

    /// What every transport resolves a principal against before dispatch: the
    /// enrichment-profile resolver (#539), present when `[identity.enrichment].enabled`
    /// and an auth DB pool is, and the RBAC role assignments (#1632), present when the
    /// RBAC API or SCIM can write them.
    #[cfg(feature = "auth")]
    pub identity: crate::identity::RequestIdentity,

    /// Token revocation manager, when `[security.token_revocation]` is configured.
    ///
    /// Reachable from `AppState` so `POST /admin/v1/users/{id}/revoke` can actually
    /// revoke. It used to answer `{"success": true, "message": "All sessions
    /// revoked"}` without touching any store, because the manager lived on `Server`
    /// and the handler had no way to reach it (#749). `None` is now an explicit
    /// `501`, never a fabricated success.
    pub revocation_manager: Option<Arc<crate::token_revocation::TokenRevocationManager>>,

    /// First-party sessions, which `POST /admin/v1/users/{id}/revoke` ends along with the
    /// access tokens. `None` when this server mints no sessions.
    #[cfg(feature = "auth")]
    pub session_store: Option<Arc<dyn fraiseql_auth::SessionStore>>,

    /// When this state was constructed — i.e. when the server started.
    ///
    /// `GET /admin/v1/health/detailed` reported `uptime_secs` as *seconds since the
    /// Unix epoch*, so a freshly-booted server claimed roughly 1.8 billion seconds
    /// of uptime. A real instant is the only way to answer the question asked.
    pub started_at: std::time::Instant,

    /// #611 (layer 2): schema hot-reload signal for live subscriptions.
    ///
    /// Bumped by [`swap_in_schema`](Self::reload_schema) on every successful
    /// executor swap. The `/ws` mount subscribes each connection to it (via
    /// [`subscribe_policy_reload`](Self::subscribe_policy_reload)); on a bump,
    /// active subscriptions re-derive their row-visibility conditions against
    /// the current policies — re-scoped in place, or terminated when the new
    /// policy refuses (fail-closed).
    pub policy_reload:     Arc<tokio::sync::watch::Sender<u64>>,
    /// Idempotency store for the GraphQL mutation path (#747).
    ///
    /// A POST mutation carrying an `Idempotency-Key` header is deduplicated
    /// against it: a repeat of an already-executed mutation replays the stored
    /// response instead of executing again. This is the receiving half of the
    /// saga at-least-once dispatch contract — a peer coordinator retries
    /// ambiguous failures (timeouts, connection resets) under the same key, and
    /// this store is what turns those retries into one logical effect.
    /// In-memory with TTL expiry: replicas do not share it, so a load balancer
    /// that re-routes a retry to another replica re-executes (document
    /// `Idempotency-Key` affinity or use sticky routing for saga peers).
    pub idempotency_store: Arc<dyn crate::routes::idempotency::IdempotencyStore>,
}

impl AppState {
    /// Create new application state.
    #[must_use]
    pub fn new(executor: Arc<Executor>) -> Self {
        let list_shapes = executor.list_shapes();
        Self {
            capability_starts: Arc::default(),
            executor: Arc::new(ArcSwap::from(executor)),
            metrics: Arc::new(MetricsCollector::new()),
            #[cfg(feature = "arrow")]
            cache: None,
            #[cfg(feature = "auth")]
            graphql_rate_limiter: Arc::new(
                crate::middleware::rate_limit::graphql_validation_error_limiter(
                    &fraiseql_core::schema::RateLimitingSecurityConfig::DEFAULT,
                ),
            ),
            #[cfg(feature = "secrets")]
            secrets_manager: None,
            #[cfg(feature = "secrets")]
            field_encryption: None,
            #[cfg(feature = "federation")]
            circuit_breaker: None,
            #[cfg(feature = "federation")]
            federation_latency: Arc::new(fraiseql_core::federation::SubgraphLatencyTracker::new()),
            #[cfg(feature = "federation")]
            federation_entity_metrics: Arc::new(
                fraiseql_core::federation::EntityResolutionMetrics::new(),
            ),
            #[cfg(feature = "federation")]
            federation_plan_cache: None,
            error_sanitizer: Arc::new(ErrorSanitizer::disabled()),
            #[cfg(feature = "auth")]
            state_encryption: None,
            api_key_authenticator: None,
            service_account_authenticator: None,
            client_address: crate::middleware::ClientAddress::default(),
            apq_store: None,
            trusted_docs: None,
            apq_metrics: Arc::new(ApqMetrics::default()),
            validator: crate::validation::RequestValidator::new(list_shapes),
            debug_config: None,
            pool_tuner: None,
            #[cfg(feature = "observers")]
            observer_runtime: None,
            #[cfg(feature = "observers")]
            entity_event_fanout: None,
            #[cfg(feature = "observers")]
            stream_replay: None,
            max_get_query_bytes: 100_000,
            graphql_incremental_enabled: false,
            graphql_incremental_batch_size: 100,
            stream_key_recheck_interval: std::time::Duration::from_secs(
                crate::server_config::defaults::default_subscription_auth_recheck_secs(),
            ),
            introspection_policy: IntrospectionPolicy::Disabled,
            service_sdl_require_auth: true,
            schema_path: None,
            reload_lock: Arc::new(tokio::sync::Mutex::new(())),
            adapter_cache_enabled: false,
            schema_gates: crate::server::schema_gates::GateContext::default(),
            tenant_registry: None,
            tenant_executor_factory: None,
            domain_registry: Arc::new(DomainRegistry::new()),
            tenant_audit_log: None,
            tenant_store: None,
            #[cfg(feature = "secrets")]
            tenant_secrets: None,
            tenant_key_locks: Arc::default(),
            tenant_domain_locks: Arc::default(),
            tenant_settle_wake: Arc::default(),
            usage: Arc::clone(crate::usage::aggregator::global_aggregator()),
            before_mutation_hooks: None,
            #[cfg(feature = "auth")]
            identity: crate::identity::RequestIdentity::default(),
            revocation_manager: None,
            #[cfg(feature = "auth")]
            session_store: None,
            started_at: std::time::Instant::now(),
            policy_reload: Arc::new(tokio::sync::watch::channel(0).0),
            idempotency_store: crate::routes::idempotency::create_store(
                crate::routes::idempotency::GRAPHQL_IDEMPOTENCY_TTL_SECS,
            ),
        }
    }

    /// Subscribe to the schema hot-reload signal (#611 layer 2). Each live
    /// `/ws` connection holds one receiver; a bump makes it re-derive its
    /// active subscriptions' row-visibility conditions.
    #[must_use]
    pub fn subscribe_policy_reload(&self) -> tokio::sync::watch::Receiver<u64> {
        self.policy_reload.subscribe()
    }

    /// Attach the token revocation manager so the admin revoke endpoint can use it.
    #[must_use]
    pub fn with_revocation_manager(
        mut self,
        manager: Arc<crate::token_revocation::TokenRevocationManager>,
    ) -> Self {
        self.revocation_manager = Some(manager);
        self
    }

    /// Attach the first-party sessions the admin revoke endpoint ends.
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_session_store(mut self, sessions: Arc<dyn fraiseql_auth::SessionStore>) -> Self {
        self.session_store = Some(sessions);
        self
    }

    /// Record that `[identity.enrichment]` is enabled, so a reload is checked against the
    /// configuration boot was checked against (#2005).
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_enrichment_enabled(mut self) -> Self {
        self.identity = self.identity.with_enrichment_enabled();
        self
    }

    /// Attach the enrichment-profile identity resolver (#539).
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_identity_resolver(
        mut self,
        resolver: Arc<crate::identity::IdentityResolver>,
    ) -> Self {
        self.identity = self.identity.with_resolver(resolver);
        self.identity.refresh_role_names(self.executor.load().public_schema());
        self
    }

    /// Grant human principals the roles assigned through the RBAC API and SCIM (#1632).
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_assigned_roles(
        mut self,
        assigned_roles: Arc<crate::api::rbac_management::assigned_roles::AssignedRoles>,
    ) -> Self {
        self.identity = self.identity.with_assigned_roles(assigned_roles);
        self
    }

    /// Load the current executor.
    ///
    /// Returns a guard that keeps the executor alive for the duration of the
    /// request. This is wait-free (no lock).
    #[must_use]
    pub fn executor(&self) -> arc_swap::Guard<Arc<Executor>> {
        self.executor.load()
    }

    /// Atomically swap the executor.
    ///
    /// In-flight requests that already called `executor()` continue using
    /// the old executor until their guard is dropped.
    pub fn swap_executor(&self, new_executor: Arc<Executor>) {
        self.store_executor(new_executor);
    }

    /// Store `executor` and re-derive what is read from its schema at swap time: the
    /// role names identity enrichment may grant (#1858).
    fn store_executor(&self, executor: Arc<Executor>) {
        #[cfg(feature = "auth")]
        self.identity.refresh_role_names(executor.public_schema());
        self.executor.store(executor);
    }

    /// Returns the executor for the given tenant key.
    ///
    /// In multi-tenant mode, delegates to the `TenantExecutorRegistry`. In
    /// single-tenant mode (no registry), ignores the key and returns the
    /// default executor.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Authorization` if multi-tenant mode is enabled
    /// and the tenant key is explicit but not registered.
    pub fn executor_for_tenant(
        &self,
        tenant_key: Option<&str>,
    ) -> fraiseql_error::Result<arc_swap::Guard<Arc<Executor>>> {
        match &self.tenant_registry {
            Some(registry) => registry.executor_for(tenant_key),
            None => Ok(self.executor()),
        }
    }

    /// Attach a multi-tenant executor registry: this state's requests dispatch tenants
    /// through it from now on, and the registry reports
    /// [`serves_tenants`](TenantExecutorRegistry::serves_tenants) for good.
    #[must_use]
    pub fn with_tenant_registry(mut self, registry: Arc<TenantExecutorRegistry>) -> Self {
        registry.mark_serving_tenants();
        self.tenant_registry = Some(registry);
        self
    }

    /// Get the tenant registry if multi-tenant mode is enabled.
    #[must_use]
    pub const fn tenant_registry(&self) -> Option<&Arc<TenantExecutorRegistry>> {
        self.tenant_registry.as_ref()
    }

    /// Attach a tenant executor factory for the management API.
    #[must_use]
    pub fn with_tenant_executor_factory(
        mut self,
        factory: crate::tenancy::TenantExecutorFactory,
    ) -> Self {
        self.tenant_executor_factory = Some(factory);
        self
    }

    /// Get the tenant executor factory if configured.
    #[must_use]
    pub const fn tenant_executor_factory(&self) -> Option<&crate::tenancy::TenantExecutorFactory> {
        self.tenant_executor_factory.as_ref()
    }

    /// Get the domain registry for Host header-based tenant resolution.
    #[must_use]
    pub const fn domain_registry(&self) -> &Arc<DomainRegistry> {
        &self.domain_registry
    }

    /// Attach a custom domain registry.
    #[must_use]
    pub fn with_domain_registry(mut self, registry: Arc<DomainRegistry>) -> Self {
        self.domain_registry = registry;
        self
    }

    /// Read a client's address by `client_address`, the rate limiter's proxy rule.
    #[must_use]
    pub fn with_client_address(mut self, client_address: crate::middleware::ClientAddress) -> Self {
        self.client_address = client_address;
        self
    }

    /// Replace the usage aggregator (primarily for testing with an isolated aggregator).
    #[must_use]
    pub fn with_usage(mut self, usage: Arc<UsageAggregator>) -> Self {
        self.usage = usage;
        self
    }

    /// Attach a tenant audit log for lifecycle event recording.
    #[must_use]
    pub fn with_tenant_audit_log(mut self, log: crate::tenancy::audit::AuditLogHandle) -> Self {
        self.tenant_audit_log = Some(log);
        self
    }

    /// Get the tenant audit log if configured.
    #[must_use]
    pub const fn tenant_audit_log(&self) -> Option<&crate::tenancy::audit::AuditLogHandle> {
        self.tenant_audit_log.as_ref()
    }

    /// Write tenant changes through `store` before they are served.
    #[must_use]
    pub fn with_tenant_store(mut self, store: crate::tenancy::store::TenantStoreHandle) -> Self {
        self.tenant_store = Some(store);
        self
    }

    /// The tenant store, when tenants are kept across restarts.
    #[must_use]
    pub const fn tenant_store(&self) -> Option<&crate::tenancy::store::TenantStoreHandle> {
        self.tenant_store.as_ref()
    }

    /// Resolve stored tenants' `connection_ref` through `resolver`.
    #[cfg(feature = "secrets")]
    #[must_use]
    pub fn with_tenant_secrets(
        mut self,
        resolver: Arc<crate::tenancy::credentials::TenantSecretResolver>,
    ) -> Self {
        self.tenant_secrets = Some(resolver);
        self
    }

    /// What stored tenants' `connection_ref` resolves through, when tenants are stored.
    #[cfg(feature = "secrets")]
    #[must_use]
    pub const fn tenant_secrets(
        &self,
    ) -> Option<&Arc<crate::tenancy::credentials::TenantSecretResolver>> {
        self.tenant_secrets.as_ref()
    }

    /// Attach before-mutation hooks from the functions subsystem.
    ///
    /// When set, every incoming GraphQL mutation is checked against the trigger
    /// registry before execution. The check is a single `HashMap::get` returning
    /// `None` when no hooks exist — zero overhead for mutations without hooks.
    #[must_use]
    pub fn with_functions(mut self, hooks: Arc<crate::subsystems::BeforeMutationHooks>) -> Self {
        self.before_mutation_hooks = Some(hooks);
        self
    }

    /// Configure reload support with the schema file path to reload from.
    ///
    /// Took an adapter and the booting constructor's executor rebuilder until the
    /// boundary work: a reload had to re-run the constructor that had the
    /// `RelayDatabaseAdapter` bound in scope, and #750 guarded by hand against
    /// recording the wrong one. [`Executor::rebuild_with`] carries relay dispatch
    /// over by construction, so there is nothing left to record or to get wrong, and
    /// a directly-assembled test `AppState` can now reload like any other.
    #[must_use]
    pub fn with_reload_config(mut self, schema_path: PathBuf) -> Self {
        self.schema_path = Some(schema_path);
        self
    }

    /// Reload the compiled schema from a file path.
    ///
    /// Reads the schema file and hands it to the shared `swap_in_schema` seam.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, the JSON is invalid, schema
    /// validation fails, a boot-time safety gate refuses the new schema, or the
    /// new schema changes configuration that only a restart can apply. On error,
    /// the current executor is unchanged.
    pub async fn reload_schema(&self, path: &std::path::Path) -> Result<(), String> {
        // Take the lock and check the preconditions before touching the disk: the
        // lock exists to serialize *reloads*, and a second reload must be refused
        // before it starts reading, not after.
        let guard = self.begin_reload()?;
        let json = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| format!("Failed to read schema file {}: {e}", path.display()))?;
        let schema = CompiledSchema::from_json_with_function_operations(&json, false)
            .map_err(|e| format!("Invalid schema JSON: {e}"))?;
        Box::pin(self.swap_in_schema(schema, &guard)).await
    }

    /// Reload the compiled schema from already-validated JSON bytes.
    ///
    /// This avoids re-reading the schema file from disk after validation,
    /// preventing TOCTOU race conditions where the file could change between
    /// validation and reload.
    ///
    /// # Errors
    ///
    /// Returns an error if the JSON is invalid, schema validation fails, a
    /// boot-time safety gate refuses the new schema, the new schema changes
    /// configuration that only a restart can apply, or a reload is already in
    /// progress. On error, the current executor is unchanged.
    pub async fn reload_schema_from_json(&self, json: &str) -> Result<(), String> {
        let guard = self.begin_reload()?;
        let schema = CompiledSchema::from_json_with_function_operations(json, false)
            .map_err(|e| format!("Invalid schema JSON: {e}"))?;
        Box::pin(self.swap_in_schema(schema, &guard)).await
    }

    /// Acquire the reload lock and check that reload is configured at all.
    ///
    /// Both preconditions are cheap and both are refusals rather than failures,
    /// so they run before any I/O: a concurrent reload must be told "already in
    /// progress" rather than racing on the file read, and an `AppState` with no
    /// adapter must say so rather than reporting a read error for a reload it
    /// could never have performed.
    fn begin_reload(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, String> {
        let guard = self
            .reload_lock
            .try_lock()
            .map_err(|_| "Reload already in progress".to_string())?;
        Ok(guard)
    }

    /// The single hot-reload seam: validate, gate, rebuild, swap.
    ///
    /// This is a **construction path**, and it must produce the same configured
    /// runtime as boot does. It previously did not: it called `Executor::new`,
    /// which uses `RuntimeConfig::default()`, so a successful reload silently
    /// reverted mutation audit logging, the #421 page-size ceiling, the
    /// change-log toggle and relay dispatch (#750); and it ran none of the
    /// boot-time safety gates, so it could move a running server into a state
    /// boot would have refused (#782).
    ///
    /// # Errors
    ///
    /// Returns the operator-facing message for every refusal: an incompatible
    /// format version, a schema the gates boot runs refuse
    /// ([`schema_gates`](crate::server::schema_gates)), or boot-frozen
    /// configuration drift that requires a restart.
    // Reason: one step of the awaited hot-reload sequence — `begin_reload` and the
    // validation either side of it do I/O. The swap itself is a pointer store.
    #[allow(unknown_lints, clippy::unused_async_trait_impl)]
    async fn swap_in_schema(
        &self,
        schema: CompiledSchema,
        // Held by the caller for the whole reload — taken in `begin_reload`,
        // before any I/O. Threaded through so this seam cannot be reached without
        // it.
        _guard: &tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), String> {
        schema
            .validate_producer_version()
            .map_err(|msg| format!("Incompatible compiled schema: {msg}"))?;

        let current = self.executor.load();
        if current.schema_version() == schema.content_hash() {
            return Ok(()); // Same schema, no-op
        }

        // The schema gates boot runs, under the running server's cache and enrichment
        // resolver. A reload that skips them reaches, at runtime, a configuration the
        // server refused to start in: for the encryption gate, plaintext written into a
        // field declared encrypted; for the tenancy gate, one tenant's cached rows served
        // to another.
        let gates = self.schema_gates.clone().with_cache_enabled(self.adapter_cache_enabled);
        #[cfg(feature = "auth")]
        let gates = gates.with_resolves_enrichment(self.identity.resolves_enrichment());
        crate::server::schema_gates::check_static(&schema, &gates).map_err(|e| e.to_string())?;

        // Refuse rather than half-apply: everything a boot-time subsystem read
        // once cannot be changed by swapping the executor.
        super::reload_gate::check_reloadable(current.whole_schema(), &schema)?;
        // The live half, through the running executor: it reads as the roles of its pools.
        crate::server::schema_gates::check_live(&schema, &**current)
            .await
            .map_err(|e| e.to_string())?;

        // #611: new subscriptions pick up policy changes immediately (layer-1); warn loudly
        // so operators know already-connected streams must reconnect to apply the change.
        warn_on_subscription_policy_reload(current.whole_schema(), &schema);

        // Re-derive the schema-owned runtime settings on top of the *live* config,
        // so programmatically-installed pieces (authorizers, RLS policy, field
        // filter, query validation) survive the swap while the compiled and
        // environment-derived ones are recomputed — exactly what boot does.
        let config = current
            .config()
            .clone()
            .with_compiled_schema(&schema)
            .map_err(|msg| format!("Incompatible compiled schema: {msg}"))?;

        // A changed `observers` section is applied as boot applies it: reconciled into
        // `core.tb_observer`, and the runtime's observers built from the rows, in one
        // transaction committed only once they are built. They are installed after the
        // executor swap, which cannot fail, so a reload refused here leaves the rows and
        // the running observers as they were.
        #[cfg(feature = "observers")]
        let observers = self.prepare_observers(current.whole_schema(), &schema).await?;

        // Notify the backend of the schema change (clears the query result cache if
        // applicable) before the swap, while the stale derivations are still reachable.
        current.on_schema_reload();

        // Rebuild over the same backend. `rebuild_with` carries relay dispatch across
        // by construction, so a reload cannot downgrade a relay executor (#750).
        let new_executor = Arc::new(current.rebuild_with(schema, config));

        // Atomic swap
        self.store_executor(new_executor);
        #[cfg(feature = "observers")]
        if let Some(prepared) = observers {
            prepared.install().await;
        }

        // Clear query plan caches (reference old schema)
        #[cfg(feature = "arrow")]
        if let Some(cache) = &self.cache {
            cache.clear();
        }

        // #611 (layer 2): tell live subscription connections the schema changed, so
        // they re-derive their row-visibility conditions against the new policies
        // (re-scope in place, or terminate fail-closed). Bumped on every successful
        // swap — connections with no policy-declaring subscriptions re-derive for
        // free (the policy lookup short-circuits).
        self.policy_reload.send_modify(|generation| *generation += 1);

        info!("Schema executor swapped successfully");

        Ok(())
    }

    /// Reconcile and build the observers `next` declares when they differ from `current`'s,
    /// as boot does; `None` when they do not, or when no observer runtime runs here (boot
    /// then stores nothing either).
    #[cfg(feature = "observers")]
    async fn prepare_observers(
        &self,
        current: &CompiledSchema,
        next: &CompiledSchema,
    ) -> Result<Option<crate::observers::PreparedObservers>, String> {
        if !super::reload_gate::differs(&current.observers, &next.observers) {
            return Ok(None);
        }
        let Some(runtime) = &self.observer_runtime else {
            if !next.observers.is_empty() {
                warn!(
                    declared = next.observers.len(),
                    "The schema declares observers and no observer runtime runs on this \
                     server: none of them will fire"
                );
            }
            return Ok(None);
        };
        let refused = |e: crate::ServerError| {
            format!("Schema reload refused: the declared observers could not be applied: {e}")
        };
        let owner = crate::observers::declared_owner(next).map_err(refused)?;
        let (outcome, prepared) = runtime
            .read()
            .await
            .reconcile_and_prepare(&owner, &next.observers)
            .await
            .map_err(refused)?;
        crate::observers::log_reconciled(&owner, &outcome);
        Ok(Some(prepared))
    }

    /// Create new application state with custom metrics collector.
    #[must_use]
    pub fn with_metrics(executor: Arc<Executor>, metrics: Arc<MetricsCollector>) -> Self {
        Self::new(executor).set_metrics(metrics)
    }

    /// Create new application state with cache.
    #[cfg(feature = "arrow")]
    #[must_use]
    pub fn with_cache(
        executor: Arc<Executor>,
        cache: Arc<fraiseql_arrow::cache::QueryCache>,
    ) -> Self {
        Self::new(executor).set_cache(cache)
    }

    fn set_metrics(mut self, metrics: Arc<MetricsCollector>) -> Self {
        self.metrics = metrics;
        self
    }

    #[cfg(feature = "arrow")]
    fn set_cache(mut self, cache: Arc<fraiseql_arrow::cache::QueryCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Get query cache if configured.
    #[cfg(feature = "arrow")]
    #[must_use]
    pub const fn cache(&self) -> Option<&Arc<fraiseql_arrow::cache::QueryCache>> {
        self.cache.as_ref()
    }

    /// Set secrets manager (for credential and secret management).
    #[cfg(feature = "secrets")]
    #[must_use]
    pub fn with_secrets_manager(
        mut self,
        secrets_manager: Arc<crate::secrets_manager::SecretsManager>,
    ) -> Self {
        self.secrets_manager = Some(secrets_manager);
        self
    }

    /// Get secrets manager if configured.
    #[cfg(feature = "secrets")]
    #[must_use]
    pub const fn secrets_manager(&self) -> Option<&Arc<crate::secrets_manager::SecretsManager>> {
        self.secrets_manager.as_ref()
    }

    /// Attach a field encryption service (derived from schema and secrets manager).
    #[cfg(feature = "secrets")]
    #[must_use]
    pub fn with_field_encryption(
        mut self,
        service: Arc<crate::encryption::middleware::FieldEncryptionService>,
    ) -> Self {
        self.field_encryption = Some(service);
        self
    }

    /// Attach a federation circuit breaker manager.
    #[cfg(feature = "federation")]
    #[must_use]
    pub fn with_circuit_breaker(
        mut self,
        circuit_breaker: Arc<crate::federation::circuit_breaker::FederationCircuitBreakerManager>,
    ) -> Self {
        self.circuit_breaker = Some(circuit_breaker);
        self
    }

    /// Attach an error sanitizer (loaded from `compiled.security.error_sanitization`).
    #[must_use]
    pub fn with_error_sanitizer(mut self, sanitizer: Arc<ErrorSanitizer>) -> Self {
        self.error_sanitizer = sanitizer;
        self
    }

    /// Attach a state encryption service (loaded from `compiled.security.state_encryption`).
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_state_encryption(
        mut self,
        svc: Arc<crate::auth::state_encryption::StateEncryptionService>,
    ) -> Self {
        self.state_encryption = Some(svc);
        self
    }

    /// Attach an API key authenticator (loaded from `compiled.security.api_keys`).
    #[must_use]
    pub fn with_api_key_authenticator(
        mut self,
        authenticator: Arc<crate::api_key::ApiKeyAuthenticator>,
    ) -> Self {
        self.api_key_authenticator = Some(authenticator);
        self
    }

    /// Attach a service-account authenticator (loaded from
    /// `compiled.security.service_accounts`; ADR-0018).
    #[must_use]
    pub fn with_service_account_authenticator(
        mut self,
        authenticator: Arc<crate::service_account::ServiceAccountAuthenticator>,
    ) -> Self {
        self.service_account_authenticator = Some(authenticator);
        self
    }

    /// Attach an APQ store for Automatic Persisted Queries.
    #[must_use]
    pub fn with_apq_store(mut self, store: ArcApqStorage) -> Self {
        self.apq_store = Some(store);
        self
    }

    /// Attach a trusted document store for query allowlist enforcement.
    #[must_use]
    pub fn with_trusted_docs(
        mut self,
        store: Arc<crate::trusted_documents::TrustedDocumentStore>,
    ) -> Self {
        self.trusted_docs = Some(store);
        self
    }

    /// Set the request validator (query depth/complexity limits).
    #[must_use]
    pub fn with_validator(mut self, validator: crate::validation::RequestValidator) -> Self {
        self.validator = validator;
        self
    }

    /// Set the introspection policy for the GraphQL request path.
    ///
    /// Wired in `build_app_state` from the server config via
    /// [`IntrospectionPolicy::from_config`]; the default is
    /// [`IntrospectionPolicy::Disabled`] (fail-closed).
    #[must_use]
    pub const fn with_introspection_policy(mut self, policy: IntrospectionPolicy) -> Self {
        self.introspection_policy = policy;
        self
    }

    /// Set whether the federation service SDL is refused to an anonymous caller.
    ///
    /// Wired in `build_app_state` from the server config; the default is `true`
    /// (fail-closed).
    #[must_use]
    pub const fn with_service_sdl_require_auth(mut self, required: bool) -> Self {
        self.service_sdl_require_auth = required;
        self
    }

    /// Attach an adaptive connection pool auto-tuner.
    #[must_use]
    pub fn with_pool_tuner(mut self, tuner: Arc<crate::pool::PoolSizingAdvisor>) -> Self {
        self.pool_tuner = Some(tuner);
        self
    }

    /// Set whether the adapter-level cache is active.
    ///
    /// Called from `build_router` to thread the cache state through to admin handlers.
    #[must_use]
    pub const fn with_adapter_cache_enabled(mut self, enabled: bool) -> Self {
        self.adapter_cache_enabled = enabled;
        self
    }

    /// Set the context a reloaded schema's gates are run under.
    ///
    /// Called from `build_router` with boot's context, so a reload checks a schema as
    /// boot did.
    #[must_use]
    #[cfg_attr(not(feature = "auth"), allow(clippy::missing_const_for_fn))] // Reason: with `auth` the context owns a `Vec`, whose drop is not const
    pub(crate) fn with_schema_gates(
        mut self,
        gates: crate::server::schema_gates::GateContext,
    ) -> Self {
        self.schema_gates = gates;
        self
    }

    /// Attach observer runtime for health probes.
    #[cfg(feature = "observers")]
    #[must_use]
    pub fn with_observer_runtime(
        mut self,
        runtime: Arc<tokio::sync::RwLock<crate::observers::ObserverRuntime>>,
    ) -> Self {
        self.observer_runtime = Some(runtime);
        self
    }

    /// Attach the entity-event fan-out the REST `/{resource}/stream` mount reads (#1309).
    #[cfg(feature = "observers")]
    #[must_use]
    pub fn with_entity_event_fanout(
        mut self,
        fanout: crate::subscriptions::EntityEventFanout,
    ) -> Self {
        self.entity_event_fanout = Some(fanout);
        self
    }

    /// Attach the reader a resumed REST stream reads its catch-up from (#1310).
    ///
    /// Separate from [`with_entity_event_fanout`](Self::with_entity_event_fanout)
    /// because the two answer different questions: the fan-out says whether there is a
    /// producer at all, this says whether what it produced was recorded anywhere. A
    /// deployment can have the first without the second, and then a stream is live-only
    /// and says so.
    #[cfg(feature = "observers")]
    #[must_use]
    pub fn with_stream_replay(
        mut self,
        reader: std::sync::Arc<fraiseql_observers::listener::ChangeLogReplayReader>,
    ) -> Self {
        self.stream_replay = Some(reader);
        self
    }

    /// Sanitize a batch of errors before sending them to the client.
    #[must_use]
    pub fn sanitize_errors(&self, errors: Vec<GraphQLError>) -> Vec<GraphQLError> {
        self.error_sanitizer.sanitize_all(errors)
    }
}

/// Warn (loudly) when a schema hot-reload changes the subscription row-visibility
/// policies (#596/#611).
///
/// **New** subscriptions read the live policies (the `/ws` handler resolves them from
/// the reload-aware executor `ArcSwap`, #611 layer-1), and **already-connected**
/// subscriptions re-derive against them on the [`AppState::policy_reload`] bump (#611
/// layer-2) — re-scoped in place, or terminated fail-closed. This warning simply makes
/// a policy-changing reload visible in the operator's log next to the swap itself.
fn warn_on_subscription_policy_reload(
    old_schema: &CompiledSchema,
    new_schema: &CompiledSchema,
) -> bool {
    let old_policies = crate::routes::subscriptions::build_subscription_policies(old_schema);
    let new_policies = crate::routes::subscriptions::build_subscription_policies(new_schema);
    let changed = old_policies != new_policies;
    if changed {
        warn!(
            old = old_policies.len(),
            new = new_policies.len(),
            "SECURITY: schema reload changes subscription row-visibility policies. New \
             subscriptions pick up the change immediately; already-connected subscriptions \
             re-derive on the reload signal — re-scoped in place, or terminated fail-closed \
             (#611)."
        );
    }
    changed
}

#[cfg(test)]
#[path = "app_state_reload_policy_warn_tests.rs"]
mod reload_policy_warn_tests;
