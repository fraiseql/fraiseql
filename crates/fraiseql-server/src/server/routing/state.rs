//! `AppState` construction and configuration wiring for the server router.

use fraiseql_core::security::IntrospectionPolicy;
use tracing::info;

use super::super::Server;
use crate::routes::graphql::AppState;

impl Server {
    /// Provision what the routes depend on, then build the `AppState` every transport
    /// shares — the one way a serve entry point obtains its state.
    ///
    /// Provisioning loads the declared functions and installs their before-mutation
    /// gate, and creates the persistent auth schemas; the state built afterwards
    /// carries what it produced. A state built without it serves a server with no
    /// functions and no tables behind its auth routes, so the unprovisioned builder
    /// exists only in test builds and no entry point can reach for it. #896 and #1332
    /// were each an entry point that built its state without provisioning first.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::Database`](crate::ServerError::Database) if a configured
    /// subsystem's tables cannot be created, and
    /// [`ServerError::ConfigError`](crate::ServerError::ConfigError) if its configuration
    /// cannot be honoured.
    pub(in crate::server) async fn provisioned_app_state(&mut self) -> crate::Result<AppState> {
        self.provision_persistent_schemas().await?;
        // After every table is in place, so a boot that fails provisioning starts nothing.
        self.start_provisioned_tasks()?;
        let state = self.assemble_app_state();
        // The ledger was provisioned above, so writes may record into it from here on. Bound
        // before the stored tenants are restored: a restored tenant creates its own ledger
        // only when the server's writes record their dispatches, as a registration does.
        // Its settings were validated in `provision_persistent_schemas`.
        #[cfg(feature = "functions-runtime")]
        if let Some(observer) = &self.after_mutation_observer {
            if self.records_function_dispatches() {
                if let Ok(settings) = self.config.function_dispatch.settings() {
                    observer.bind_ledger(settings, state.service_account_authenticator.clone());
                }
            }
        }
        // The stored tenants serve again before the listener opens. A registry that cannot
        // be read refuses the boot.
        if let Some(store) = self.tenant_store.as_ref() {
            let pending =
                crate::routes::api::tenant_reload::restore(&state, store).await.map_err(|e| {
                    crate::ServerError::Database(format!(
                        "the tenant registry could not be read: {e}"
                    ))
                })?;
            // A tenant held because its database did not answer is tried again, on the
            // server's task set so a graceful shutdown ends the retry.
            let interval =
                std::time::Duration::from_secs(self.config.tenancy.persistence.retry_interval_secs);
            self.tasks.spawn(crate::routes::api::tenant_reload::retry(
                state.clone(),
                pending,
                interval,
            ));
            // A tenant a change leaves unsettled is read again from the store until it is
            // not, on the same task set.
            self.tasks.spawn(crate::routes::api::tenant_reload::settle(state.clone()));
        }
        // The dispatched functions' query bridge runs against the executor this state
        // serves, so the observer learns it here, the one place every entry point's state
        // is made.
        // A function naming a tenant for an object is held to the same registry.
        #[cfg(feature = "functions-runtime")]
        if let Some(storage) =
            self.functions_hooks.as_ref().and_then(|hooks| hooks.storage.as_ref())
        {
            storage.bind_tenants(&crate::query_bridge::ExecutorSource::of(&state));
        }
        #[cfg(feature = "functions-runtime")]
        if let Some(observer) = &self.after_mutation_observer {
            observer.bind_executor(&crate::query_bridge::ExecutorSource::of(&state));
        }
        Ok(state)
    }

    /// The `AppState` without provisioning, for tests that drive a router or a
    /// transport and have nothing to provision. Not available to production code: see
    /// [`Self::provisioned_app_state`].
    #[cfg(test)]
    pub(crate) fn build_app_state(&self) -> AppState {
        self.assemble_app_state()
    }

    /// Build the shared `AppState` with all configured subsystems attached.
    fn assemble_app_state(&self) -> AppState {
        let mut state = AppState::new(self.executor.clone())
            .with_reload_config(self.config.schema_path.clone());
        state.capability_starts = std::sync::Arc::clone(&self.capability_starts);
        state.client_address = self.client_address.clone();

        // The validation-error budget, from the policy the rate limiter was built from. A
        // server holding two policies (compiled and server file) never got this far:
        // `resolve_rate_limiter` refused it at construction, so the one error
        // `rate_limiting_section` returns cannot arise here.
        #[cfg(feature = "auth")]
        {
            let policy = super::super::initialization::rate_limiting_section(
                self.executor.public_schema(),
                &self.config,
            )
            .ok()
            .flatten()
            .unwrap_or_default();
            state.graphql_rate_limiter = std::sync::Arc::new(
                crate::middleware::rate_limit::graphql_validation_error_limiter(&policy),
            );
        }

        // Attach secrets manager if configured
        #[cfg(feature = "secrets")]
        if let Some(ref secrets_manager) = self.secrets_manager {
            state = state.with_secrets_manager(secrets_manager.clone());
            info!("SecretsManager attached to AppState");

            // Wire field encryption: scan schema for encrypted fields and build the service.
            // Requires the secrets manager (for key fetch) and the schema field map.
            let field_keys: std::collections::HashMap<String, String> = self
                .executor
                .public_schema()
                .types
                .iter()
                .flat_map(|t| t.fields.iter())
                .filter_map(|f| {
                    f.encryption.as_ref().map(|enc| (f.name.to_string(), enc.key_reference.clone()))
                })
                .collect();

            if !field_keys.is_empty() {
                use fraiseql_secrets::encryption::{
                    database_adapter::DatabaseFieldAdapter, middleware::FieldEncryptionService,
                };
                let adapter = std::sync::Arc::new(DatabaseFieldAdapter::new(
                    secrets_manager.clone(),
                    field_keys,
                ));
                let svc = std::sync::Arc::new(FieldEncryptionService::from_schema(
                    self.executor.public_schema(),
                    adapter,
                ));
                state = state.with_field_encryption(svc);
                info!("Field encryption service wired from schema");
            }
        }

        // Attach federation circuit breaker if configured
        #[cfg(feature = "federation")]
        if let Some(ref cb) = self.circuit_breaker {
            state = state.with_circuit_breaker(cb.clone());
            info!("Federation circuit breaker attached to AppState");
        }

        // Attach observer runtime for health probes
        #[cfg(feature = "observers")]
        if let Some(ref runtime) = self.observer_runtime {
            state = state.with_observer_runtime(runtime.clone());
            info!("Observer runtime attached to AppState for health probes");
        }

        // The REST stream's fan-out (#1309). The same handle `serve` gives the
        // `EventBridge`, so what the bridge publishes is what `/{resource}/stream`
        // reads. Attached here rather than inside the REST mount because `RestState` is
        // built from `AppState` and has no other route to the server's own fields.
        #[cfg(feature = "observers")]
        if let Some(ref fanout) = self.entity_event_fanout {
            state = state.with_entity_event_fanout(fanout.clone());
            info!("Entity-event fan-out attached to AppState for REST /{{resource}}/stream");
        }

        // What that stream replays for a client reconnecting with `Last-Event-ID`
        // (#1310). Asked of the runtime rather than derived from the pool, because only
        // the runtime knows whether its events pass through the local dispatch ledger:
        // a broker-backed runtime forwards events that ledger never saw, and a resume
        // served from the change log would then answer for a delivery order this
        // deployment never had.
        #[cfg(feature = "observers")]
        if let Some(ref reader) = self.stream_replay {
            state = state.with_stream_replay(reader.clone());
            info!("Change-log replay reader attached for REST /{{resource}}/stream resumption");
        }

        // Thread adapter-level cache state through to admin handlers.
        state = state.with_adapter_cache_enabled(self.adapter_cache_enabled);
        // A reload runs the schema gates under boot's context.
        state = state
            .with_schema_gates(super::super::schema_gates::GateContext::for_boot(&self.config));

        // Wire usage aggregator (shared with MutationAuditLayer tracing subscriber).
        state = state.with_usage(self.usage.clone());

        // Thread the revocation manager through so the Studio admin revoke endpoint
        // can perform the revocation it reports (#749). Without this the manager is
        // reachable only from `Server`, which is why that handler fabricated success.
        if let Some(ref rev_mgr) = self.revocation_manager {
            state = state.with_revocation_manager(rev_mgr.clone());
        }
        // ...and the first-party sessions it ends with them, so a refresh cannot mint an
        // access token issued after the revocation.
        #[cfg(feature = "auth")]
        if let Some(ref pool) = self.auth_pool {
            state = state.with_session_store(std::sync::Arc::new(
                fraiseql_auth::PostgresSessionStore::new(pool.clone()),
            ));
        }

        // Attach error sanitizer (always present; disabled by default)
        state = state.with_error_sanitizer(self.error_sanitizer.clone());
        if self.error_sanitizer.is_enabled() {
            info!(
                "Error sanitizer enabled — internal error details will be stripped from responses"
            );
        }

        // Attach API key authenticator if configured
        if let Some(ref api_key_auth) = self.api_key_authenticator {
            state = state.with_api_key_authenticator(api_key_auth.clone());
            info!("API key authenticator attached to AppState");
        }

        // Attach service-account authenticator if configured
        if let Some(ref sa_auth) = self.service_account_authenticator {
            state = state.with_service_account_authenticator(sa_auth.clone());
            info!("Service-account authenticator attached to AppState");
        }

        // Attach the functions-runtime before-mutation hooks prepared at serve time
        // (modules loaded, runtimes registered, send_email wiring attached), so
        // after:mutation functions fire on the I/O-capable live host.
        #[cfg(feature = "functions-runtime")]
        if let Some(hooks) = self.functions_hooks.as_ref() {
            state = state.with_functions(hooks.clone());
        }

        // Enriched-identity resolution (#539). When `[identity.enrichment]` is
        // enabled, build the resolver on the unscoped auth pool and attach it, so
        // every authenticated request resolves its DB identity and fail-closes
        // before dispatch. `enabled = true` alone is the trigger (DESIGN §7).
        #[cfg(feature = "auth")]
        if let Some(enrichment) =
            self.config.identity.as_ref().and_then(|identity| identity.enrichment.as_ref())
        {
            if enrichment.enabled {
                state = state.with_enrichment_enabled();
                if let Some(pool) = self.enrichment_pool.as_ref() {
                    state = state.with_identity_resolver(std::sync::Arc::new(
                        crate::identity::IdentityResolver::postgres(
                            enrichment.clone(),
                            pool.clone(),
                            self.executor.public_schema().tenant_claim(),
                        ),
                    ));
                    match crate::identity::unread_enrichment_warning(self.executor.public_schema())
                    {
                        None => info!(
                            "Enriched-identity resolution enabled (#539): every authenticated \
                             request resolves and fail-closes"
                        ),
                        Some(warning) => tracing::warn!("{warning}"),
                    }
                } else {
                    tracing::warn!(
                        "[identity.enrichment] is enabled but no auth database pool is available \
                         — enrichment cannot run (a non-PostgreSQL backend, or DATABASE_URL is \
                         unset). Requests will NOT be enriched."
                    );
                }
            }
        }

        // Role assignments (#1632): read through the same store the RBAC API and SCIM write
        // through, so their writes flush what every transport reads.
        #[cfg(feature = "auth")]
        if let Some(rbac) = self.rbac.as_ref() {
            state = state.with_assigned_roles(rbac.assigned_roles());
            info!("RBAC role assignments apply to human principals on every transport (#1632)");
        }

        // Attach state encryption service if configured
        #[cfg(feature = "auth")]
        match &self.state_encryption {
            Some(svc) => {
                state = state.with_state_encryption(svc.clone());
                info!("State encryption: enabled");
            },
            None => {
                info!("State encryption: disabled (no key configured)");
            },
        }

        // Build RequestValidator from validation config.
        // Priority: runtime TOML > compiled schema > defaults. The merge is the
        // shared `effective_validation_limits`, also used to install the
        // executor gate (#379), so the two enforcement points cannot disagree.
        // Scored against the executor's schema: a list read without a page scores its
        // default page, a field that reads one object 1.
        let mut validator = crate::validation::RequestValidator::new(self.executor.list_shapes());
        let runtime_vc = self.config.validation.as_ref();
        let compiled_vc = self.executor.public_schema().validation_config.as_ref();

        let (effective_depth, effective_complexity) =
            crate::server::initialization::effective_validation_limits(runtime_vc, compiled_vc);

        if let Some(depth) = effective_depth {
            validator = validator.with_max_depth(depth as usize);
            let source = if runtime_vc.and_then(|v| v.max_query_depth).is_some() {
                "runtime toml"
            } else if compiled_vc.and_then(|v| v.max_query_depth).is_some() {
                "compiled schema"
            } else {
                "default"
            };
            info!(max_query_depth = depth, source, "Query depth limit configured");
        }
        if let Some(complexity) = effective_complexity {
            validator = validator.with_max_complexity(complexity as usize);
            let source = if runtime_vc.and_then(|v| v.max_query_complexity).is_some() {
                "runtime toml"
            } else if compiled_vc.and_then(|v| v.max_query_complexity).is_some() {
                "compiled schema"
            } else {
                "default"
            };
            info!(max_query_complexity = complexity, source, "Query complexity limit configured");
        }
        state = state.with_validator(validator);

        // Start pool auto-tuner if configured and enabled
        if let Some(ref cfg) = self.pool_tuning_config {
            if cfg.enabled {
                let tuner = std::sync::Arc::new(crate::pool::PoolSizingAdvisor::new(cfg.clone()));
                // Spawn background polling task (recommendation mode — no resize_fn supplied
                // because deadpool-postgres does not expose runtime resize).
                let _handle = std::sync::Arc::clone(&tuner).start(self.executor.clone(), None);
                state = state.with_pool_tuner(tuner);
                info!(
                    tuning_interval_ms = cfg.tuning_interval_ms,
                    min = cfg.min_pool_size,
                    max = cfg.max_pool_size,
                    "Pool auto-tuner started (recommendation mode)"
                );
            }
        }

        // Attach debug config from compiled schema
        state.debug_config.clone_from(&self.executor.public_schema().debug_config);

        // Apply GET query size limit from server config.
        state.max_get_query_bytes = self.config.max_get_query_bytes;

        // GraphQL-over-SSE transport (#387): opt-in, with the batch-size default
        // resolved through the single ServerConfig seam.
        state.graphql_incremental_enabled = self.config.enable_graphql_incremental;
        state.graphql_incremental_batch_size = self.config.graphql_incremental_batch_size();
        // A long-lived response admitted by an API key looks its key up again on the
        // subscription re-check's cadence.
        state.stream_key_recheck_interval =
            std::time::Duration::from_secs(self.config.subscription_auth_recheck_secs);

        // Derive the introspection policy from the two server-config booleans.
        // This is the single source of truth shared with the REST
        // `/introspection` mount decision (`admin.rs`), so the GraphQL request
        // path and the REST endpoint agree by construction.
        state = state.with_introspection_policy(IntrospectionPolicy::from_config(
            self.config.introspection_enabled,
            self.config.introspection_require_auth,
        ));
        state = state.with_service_sdl_require_auth(self.config.service_sdl_requires_auth());

        // Attach APQ store if configured
        if let Some(ref store) = self.apq_store {
            state = state.with_apq_store(store.clone());
        }

        // Attach trusted document store if configured
        if let Some(ref store) = self.trusted_docs {
            state = state.with_trusted_docs(store.clone());
        }

        // Multi-tenant executor runtime (#330). When enabled via
        // `[tenancy.runtime] enabled = true`, install the per-tenant executor
        // registry (seeded with the default executor), an in-memory audit log,
        // and — when the binary's PostgreSQL boot path supplied one — the executor
        // factory that `PUT /api/v1/admin/tenants/{key}` uses to provision tenants.
        // The domain registry is replaced by one with the configured answer for a host
        // no tenant is served on, and is populated at runtime via
        // `PUT /api/v1/admin/domains/{domain}`.
        if self.config.tenancy.runtime.enabled {
            use crate::tenancy::{audit::InMemoryAuditLog, registry::TenantExecutorRegistry};

            // Seed the registry with the default executor (the `ArcSwap`-wrapped
            // one `AppState` holds), so requests with no/unknown tenant fall back
            // to it exactly as the GraphQL handler expects.
            let registry = TenantExecutorRegistry::new(state.executor.clone());
            // Validated with the rest of the config before the server is built.
            let default_hosts =
                self.config.tenancy.runtime.normalised_default_hosts().unwrap_or_default();
            let domains = crate::tenancy::key::DomainRegistry::with_default_hosts(
                self.config.tenancy.runtime.unmapped_host,
                default_hosts,
            );
            domains.report_policy();
            state = state
                .with_domain_registry(std::sync::Arc::new(domains))
                .with_tenant_registry(std::sync::Arc::new(registry));
            // With `[tenancy.persistence]`, every change is written through the tenant
            // registry with its event, and the events are read back from it.
            state = match self.tenant_store.clone() {
                Some(store) => state.with_tenant_store(store.clone()).with_tenant_audit_log(store),
                None => state.with_tenant_audit_log(std::sync::Arc::new(InMemoryAuditLog::new())),
            };
            #[cfg(feature = "secrets")]
            if let Some(resolver) = self.tenant_secrets.clone() {
                state = state.with_tenant_secrets(resolver);
            }

            if let Some(ref factory) = self.tenant_executor_factory {
                state = state.with_tenant_executor_factory(factory.clone());
            }

            info!(
                provisioning = self.tenant_executor_factory.is_some(),
                "Multi-tenant runtime enabled: tenant registry, dispatch, and \
                 /api/v1/admin/tenants/* mounted"
            );
        }

        state
    }
}
