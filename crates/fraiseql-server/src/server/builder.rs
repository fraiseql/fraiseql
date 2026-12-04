//! Server constructors and builder methods.

use std::sync::Arc;

#[cfg(feature = "arrow")]
use fraiseql_arrow::FraiseQLFlightService;
use fraiseql_core::{
    cache::CachedDatabaseAdapter,
    db::traits::{DatabaseAdapter, Writer},
    runtime::{Executor, SubscriptionManager},
    schema::CompiledSchema,
    security::OidcValidator,
};
use fraiseql_guard::deployment::Deployment;
use tracing::info;

use super::{RateLimiter, Result, Server, ServerConfig, ServerError};

/// Load `[saml.sp]` key material off disk / out of the environment (#948).
///
/// Every failure here is a boot refusal rather than a degraded start: a configured-but-
/// unreadable SP key means signed `AuthnRequest`s the `IdP` would reject and encrypted
/// assertions we cannot open, both of which surface as "SSO is broken" long after deploy.
#[cfg(feature = "auth-saml")]
fn load_saml_sp_keys(
    sp: &crate::server_config::saml::SamlSpKeyConfig,
) -> Result<fraiseql_auth::saml::SpKeyMaterial> {
    fn read_env(var: &str, field: &str) -> Result<Vec<u8>> {
        std::env::var(var).map(String::into_bytes).map_err(|_| {
            ServerError::ConfigError(format!(
                "[saml.sp] {field} names environment variable {var}, which is not set"
            ))
        })
    }
    fn read_file(path: &std::path::Path, field: &str) -> Result<Vec<u8>> {
        std::fs::read(path).map_err(|e| {
            ServerError::ConfigError(format!(
                "[saml.sp] {field} cannot read {}: {e}",
                path.display()
            ))
        })
    }

    let private_key = match (&sp.private_key_env, &sp.private_key_path) {
        (Some(var), _) => read_env(var, "private_key_env")?,
        (None, Some(path)) => read_file(path, "private_key_path")?,
        // validate() enforces exactly one; belt-and-braces for programmatic configs.
        (None, None) => {
            return Err(ServerError::ConfigError(
                "[saml.sp] needs exactly one of private_key_env / private_key_path".to_string(),
            ));
        },
    };
    let certificate = match (&sp.certificate_path, &sp.certificate_pem) {
        (Some(path), _) => read_file(path, "certificate_path")?,
        (None, Some(pem)) => pem.clone().into_bytes(),
        (None, None) => {
            return Err(ServerError::ConfigError(
                "[saml.sp] needs exactly one of certificate_path / certificate_pem".to_string(),
            ));
        },
    };

    let previous_private_key = match (&sp.previous_private_key_env, &sp.previous_private_key_path) {
        (Some(var), _) => Some(read_env(var, "previous_private_key_env")?),
        (None, Some(path)) => Some(read_file(path, "previous_private_key_path")?),
        (None, None) => None,
    };
    let previous_certificate = match (&sp.previous_certificate_path, &sp.previous_certificate_pem) {
        (Some(path), _) => Some(read_file(path, "previous_certificate_path")?),
        (None, Some(pem)) => Some(pem.clone().into_bytes()),
        (None, None) => None,
    };
    if previous_private_key.is_some() != previous_certificate.is_some() {
        return Err(ServerError::ConfigError(
            "[saml.sp] a rotation window needs both a previous key and a previous certificate \
             — half of one publishes a certificate we cannot decrypt to, or holds a key no IdP \
             is told about"
                .to_string(),
        ));
    }

    Ok(fraiseql_auth::saml::SpKeyMaterial {
        private_key,
        certificate,
        sign_authn_requests: sp.sign_authn_requests,
        previous_private_key,
        previous_certificate,
    })
}

/// Every subsystem a constructor reads out of the compiled schema (and the
/// resolved server config) before the schema is moved into the executor.
///
/// This exists so the three public constructors cannot disagree about *which*
/// subsystems a compiled schema produces. Each one used to build this set
/// inline, and `with_flight_service`'s copy had drifted: it gated the OIDC
/// validator behind `#[cfg(feature = "auth")]` where the others did not, so a
/// lean arrow build silently discarded `[auth]` and served every request
/// anonymously (#783).
pub(super) struct SchemaSubsystems {
    /// The deployment every boot guard above was judged against, read once.
    pub deployment: Deployment,
    #[cfg(feature = "federation")]
    pub circuit_breaker:
        Option<Arc<crate::federation::circuit_breaker::FederationCircuitBreakerManager>>,
    pub error_sanitizer: Arc<crate::config::error_sanitization::ErrorSanitizer>,
    #[cfg(feature = "auth")]
    pub state_encryption: Option<Arc<crate::auth::state_encryption::StateEncryptionService>>,
    #[cfg(feature = "auth")]
    pub pkce_store: Option<Arc<crate::auth::PkceStateStore>>,
    #[cfg(feature = "auth")]
    pub oidc_server_client: Option<Arc<crate::auth::OidcServerClient>>,
    pub rate_limiter: Option<Arc<RateLimiter>>,
    /// How a client's address is read, with the rate limit's proxy trust.
    pub client_address: crate::middleware::ClientAddress,
    /// The `[webhooks.*]` routes, built and validated here so the mount serves
    /// exactly what boot accepted (#1321).
    #[cfg(feature = "inbound")]
    pub webhook_routes: crate::inbound::WebhookRoutes,
    /// Parsed `[security.api_keys]` config. The authenticator is built in
    /// `from_executor`, where the database pool is in scope — `storage =
    /// "postgres"` needs it, and a config that demands it without one refuses
    /// to boot there (#627).
    pub api_key_config: Option<crate::api_key::ApiKeyConfig>,
    pub service_account_authenticator:
        Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    pub revocation_manager: Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    pub trusted_docs: Option<Arc<crate::trusted_documents::TrustedDocumentStore>>,
    /// Lifecycle tasks spawned during subsystem construction; moved onto the
    /// `Server` so graceful shutdown can await them.
    pub tasks: tokio::task::JoinSet<()>,
}

impl Server {
    /// Create new server.
    ///
    /// Relay pagination queries will return a `Validation` error at runtime. Use
    /// [`Server::with_relay_pagination`] when the adapter implements
    /// [`RelayDatabaseAdapter`](fraiseql_core::db::traits::RelayDatabaseAdapter)
    /// and relay support is required.
    ///
    /// # Arguments
    ///
    /// * `config` - Server configuration
    /// * `schema` - Compiled GraphQL schema
    /// * `adapter` - Database adapter
    /// * `pools` - The PostgreSQL pools: a [`ServerPools`](super::pools::ServerPools), or an
    ///   `Option<sqlx::PgPool>` that serves as both the application pool and the observer
    ///   runtime's. `None` leaves every pool-backed capability off.
    ///
    /// # Errors
    ///
    /// Returns error if OIDC validator initialization fails (e.g., unable to
    /// fetch discovery document or JWKS).
    ///
    /// # Panics
    ///
    /// Panics if the `adapter` `Arc` has been cloned before calling this constructor
    /// (refcount > 1). The builder must have exclusive ownership to unwrap the adapter
    /// for `CachedDatabaseAdapter` construction.
    ///
    /// # Example
    ///
    /// ```text
    /// // Requires: running PostgreSQL database and compiled schema file.
    /// let config = ServerConfig::default();
    /// let schema = CompiledSchema::from_json(schema_json, false)?;
    /// let adapter = Arc::new(PostgresAdapter::new(db_url).await?);
    ///
    /// let server = Server::new(config, schema, adapter, None).await?;
    /// server.serve().await?;
    /// ```
    pub async fn new<A: Writer + Clone + Send + Sync + 'static>(
        config: ServerConfig,
        schema: CompiledSchema,
        adapter: Arc<A>,
        pools: impl Into<super::pools::ServerPools>,
    ) -> Result<Self> {
        // The write-capable arm: `Executor::with_config` is bounded on `Writer`, and
        // naming it here is what requires this impl block's bound. `new_read_only` names the other
        // constructor and carries no bound. Boxed here rather than at every call site:
        // `new_inner` nests the whole subsystem-construction future inside this one, which
        // puts it past clippy's 16-KiB `large_futures` threshold. One allocation at
        // startup.
        Box::pin(Self::new_inner(
            config,
            schema,
            adapter,
            pools.into(),
            Deployment::current(),
            Executor::with_config,
            #[cfg(feature = "arrow")]
            None,
        ))
        .await
    }
}

impl Server {
    /// Create a new server that cannot write.
    ///
    /// The entry for a backend that is not a [`Writer`] — today `FraiseWireAdapter`, a
    /// library adapter an embedder may serve (the binary boots on `PostgresAdapter` only,
    /// #1566). Such a server is read-only; its construction states it, and mutations are
    /// refused with a diagnostic instead of failing somewhere further in.
    ///
    /// # Errors
    ///
    /// Same as [`new`](Server::new).
    pub async fn new_read_only<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
        config: ServerConfig,
        schema: CompiledSchema,
        adapter: Arc<A>,
        pools: impl Into<super::pools::ServerPools>,
    ) -> Result<Self> {
        // Boxed here rather than at every call site: `new_inner` nests the whole
        // subsystem-construction future inside this one, which puts it past clippy's
        // 16-KiB `large_futures` threshold. One allocation at startup.
        Box::pin(Self::new_inner(
            config,
            schema,
            adapter,
            pools.into(),
            Deployment::current(),
            Executor::read_only_with_config,
            #[cfg(feature = "arrow")]
            None,
        ))
        .await
    }

    /// The shared body of every public constructor, so each runs the same boot gates.
    /// They differ only in which `Executor` constructor builds the engine and, under
    /// `arrow`, the Flight service handed in. `parity_tests.rs` pins each gate through
    /// every constructor.
    #[allow(clippy::cognitive_complexity)] // Reason: server construction with subsystem initialization (auth, rate-limit, observers, etc.)
    pub(super) async fn new_inner<A: DatabaseAdapter + Clone + Send + Sync + 'static>(
        config: ServerConfig,
        schema: CompiledSchema,
        adapter: Arc<A>,
        pools: super::pools::ServerPools,
        deployment: Deployment,
        make_executor: fn(
            CompiledSchema,
            Arc<CachedDatabaseAdapter<A>>,
            fraiseql_core::runtime::RuntimeConfig,
        ) -> Executor,
        #[cfg(feature = "arrow")] flight_service: Option<FraiseQLFlightService>,
    ) -> Result<Self> {
        // Build the runtime config from the compiled schema. This is the single
        // seam every server constructor routes through (H16): it validates the
        // schema format version (warns on legacy, rejects incompatible), reads the
        // audit-logging flag, applies the #421 page-size ceiling, the change-log
        // toggle, and the runtime [validation] override on the executor gate
        // (#379). Doing it first preserves "reject bad version before any
        // further setup".
        let executor_config =
            crate::server::initialization::executor_runtime_config(&schema, &config, deployment)
                .map_err(|msg| {
                    ServerError::ConfigError(format!("Incompatible compiled schema: {msg}"))
                })?;

        // Refuse to boot if any field is marked for at-rest encryption: the write path does
        // not encrypt (H12), so those fields would be stored in plaintext. Fail loud rather
        // than silently storing sensitive data unencrypted.
        crate::server::initialization::field_encryption_unsupported_check(&schema)?;

        // Refuse a schema that reads enriched identity with no resolver configured
        // (#1336) — the misconfiguration whose only previous symptom was a 100%
        // failure rate on enriched reads, found in production.
        #[cfg(feature = "auth")]
        crate::server::initialization::enrichment_consumer_without_resolver_check(
            &schema, &config,
        )?;
        #[cfg(not(feature = "auth"))]
        crate::server::enrichment_without_auth::enrichment_readers_need_auth_check(&schema)?;
        #[cfg(feature = "auth")]
        crate::server::initialization::locale_enrichment_fields_check(&schema, &config)?;
        // A `static_enriched` field the schema never reads answers nothing.
        crate::server::initialization::static_enriched_fields_check(&schema)?;

        // #1115: a schema whose reads carry session variables needs an adapter that applies
        // them.
        crate::server::initialization::session_variables_supported_check(
            &schema,
            adapter.as_ref(),
        )?;

        // #1512: every allowed locale's collation must exist, or the first sorted query in
        // that locale would fail at runtime.
        crate::server::initialization::locale_collations_check(&schema, adapter.as_ref()).await?;

        // A row-level security policy must never read a session variable a client sets.
        crate::server::initialization::header_session_variables_in_rls_check(
            &schema,
            adapter.as_ref(),
        )
        .await?;

        // Read every schema-derived subsystem through the one shared seam.
        let subsystems = Self::schema_subsystems(&schema, &config, deployment).await?;

        // Build the result cache and wrap the adapter — the one seam every
        // constructor shares, so `cache_enabled` cannot mean three different
        // things by constructor (#889). Runs the cache+RLS gates.
        let (cached, cache_config, cache_feed, tviews_feed) =
            crate::server::initialization::build_cached_adapter(
                &schema,
                config.cache_enabled,
                config.cache_cross_instance,
                adapter,
            )
            .await?;

        // `executor_config` was built from the compiled schema at the top of this
        // constructor (the H16 seam — audit flag, #421 page-size, change-log toggle).
        let executor = Arc::new(make_executor(schema.clone(), Arc::new(cached), executor_config));
        let subscription_manager = Arc::new(
            SubscriptionManager::new(Arc::new(schema))
                .with_suggestions(config.suggestions_enabled_in(deployment)),
        );
        crate::server::initialization::warn_when_production_gives_suggestions(
            config.suggestions_enabled,
            deployment,
        );

        // Boxed: `from_executor` constructs every subsystem, and its future is
        // large enough that inlining it tips each public constructor past
        // clippy's `large_futures` stack budget — and, more to the point, puts a
        // multi-KiB frame on every caller's stack.
        let mut server = Box::pin(Self::from_executor(
            config,
            executor,
            subscription_manager,
            subsystems,
            pools,
            #[cfg(feature = "arrow")]
            flight_service,
        ))
        .await?;

        server.adapter_cache_enabled = cache_config.enabled;
        server.cache_feed = cache_feed;
        server.tviews_feed = tviews_feed;

        server.apply_compiled_config()
    }
}

impl Server {
    /// Build every subsystem the compiled schema declares.
    ///
    /// The **one** place a compiled schema is turned into subsystems. Every
    /// public constructor calls it, so none can quietly build a different set —
    /// which is how `with_flight_service` came to gate the OIDC validator behind
    /// `#[cfg(feature = "auth")]` while `Server::new` did not (#783).
    ///
    /// # Errors
    ///
    /// Propagates every boot-time refusal these subsystems raise: an invalid
    /// state-encryption key, a rate-limiter guard violation (#837/#774), an
    /// unusable token-revocation backend.
    pub(super) async fn schema_subsystems(
        schema: &CompiledSchema,
        config: &ServerConfig,
        deployment: Deployment,
    ) -> Result<SchemaSubsystems> {
        #[cfg(feature = "federation")]
        let circuit_breaker = schema.federation.as_ref().and_then(
            crate::federation::circuit_breaker::FederationCircuitBreakerManager::from_config,
        );
        let error_sanitizer = Self::error_sanitizer_from_schema(schema, deployment);
        super::initialization::database_explain_check(schema.debug_config.as_ref(), deployment)?;
        #[cfg(feature = "auth")]
        let state_encryption = Self::state_encryption_from_schema(schema)?;
        #[cfg(feature = "auth")]
        let pkce_store = super::initialization::pkce_store_from_schema_in(
            schema,
            state_encryption.as_ref(),
            deployment,
        )
        .await?;
        #[cfg(feature = "auth")]
        let oidc_server_client =
            Self::oidc_server_client_from_schema(schema, pkce_store.is_some()).await?;
        // Both configuration sources resolved together, so the boot guards run on
        // whatever actually takes effect (#837) and CLI/env overrides win (#774).
        let rate_limiter =
            super::initialization::resolve_rate_limiter(schema, config, deployment).await?;
        let client_address =
            super::initialization::resolve_client_address(schema, config, deployment)?;
        // #787/#781: a configured inbound webhook route must be servable — known
        // provider, its secret env set (production), and a public_url when the
        // provider signs the request URL — or the server refuses to boot instead
        // of mounting routes that 404/500 every genuine delivery.
        #[cfg(feature = "inbound")]
        let webhook_routes = crate::inbound::webhook_routes_check(
            &config.webhooks,
            |name| std::env::var(name).ok(),
            deployment,
        )?;
        let api_key_config = crate::api_key::api_key_config_from_schema(schema);
        let service_account_authenticator =
            crate::service_account::service_account_authenticator_from_schema(schema);
        if service_account_authenticator.is_some() {
            info!("Service-account authentication enabled");
        }
        let revoke_all_ttl_secs =
            crate::revoke_all_ttl::for_server(config.auth_issuer.as_ref(), schema)?;
        let revocation_manager = crate::token_revocation::revocation_manager_from_schema_in(
            schema,
            deployment,
            revoke_all_ttl_secs,
        )
        .await?;
        if revocation_manager.is_some() {
            info!("Token revocation enabled");
        }
        // Collect lifecycle task handles into a JoinSet that will be moved onto
        // the `Server` so graceful shutdown can await them.
        let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
        let trusted_docs = Self::trusted_docs_from_schema(schema, &mut tasks)?;

        Ok(SchemaSubsystems {
            deployment,
            #[cfg(feature = "federation")]
            circuit_breaker,
            error_sanitizer,
            #[cfg(feature = "auth")]
            state_encryption,
            #[cfg(feature = "auth")]
            pkce_store,
            #[cfg(feature = "auth")]
            oidc_server_client,
            rate_limiter,
            client_address,
            #[cfg(feature = "inbound")]
            webhook_routes,
            api_key_config,
            service_account_authenticator,
            revocation_manager,
            trusted_docs,
            tasks,
        })
    }

    /// Apply every setting that lands on the `Server` *after* the executor is
    /// built: the compiled `[mcp]` and `[subscriptions]` blocks, and the server
    /// config's APQ and `[pool_tuning]` switches.
    ///
    /// The **one** place these are applied. `Server::new` used to do it inline
    /// and its two siblings each applied a different subset — `with_relay_pagination`
    /// and `with_flight_service` both dropped `[subscriptions]` (turning the
    /// documented fail-closed `on_connect`/`on_subscribe` webhook gates into a
    /// silent fail-open) and `[pool_tuning]` (#754).
    ///
    /// # Errors
    ///
    /// Returns `ServerError::ConfigError` when `[pool_tuning]` fails validation.
    pub(super) fn apply_compiled_config(mut self) -> Result<Self> {
        // Initialize MCP config from compiled schema when the feature is compiled in.
        #[cfg(feature = "mcp")]
        if let Some(cfg) = self.executor.schema().mcp_config.clone() {
            if cfg.enabled {
                let tool_count =
                    crate::mcp::tools::schema_to_tools(self.executor.schema(), &cfg).len();
                info!(
                    path = %cfg.path,
                    transport = %cfg.transport,
                    tools = tool_count,
                    "MCP server configured"
                );
                self.mcp_config = Some(cfg);
            }
        }

        // Initialize APQ store when enabled.
        if self.config.apq_enabled {
            let apq_store: fraiseql_core::apq::ArcApqStorage =
                Arc::new(fraiseql_core::apq::InMemoryApqStorage::default());
            self.apq_store = Some(apq_store);
            info!("APQ (Automatic Persisted Queries) enabled — in-memory backend");
        }

        // Apply subscription lifecycle/limits from compiled schema.
        if let Some(subs) = self.executor.schema().subscriptions_config.clone() {
            if let Some(max) = subs.max_subscriptions_per_connection {
                self.max_subscriptions_per_connection = Some(max);
            }
            self.subscription_connections = crate::subscriptions::OpenConnections::new(
                crate::subscriptions::ConnectionCaps::DEFAULT.configured_by(&subs),
            );
            if let Some(lifecycle) = crate::subscriptions::WebhookLifecycle::from_config(&subs) {
                info!(
                    "Subscription lifecycle webhooks enabled (on_connect/on_subscribe are \
                     fail-closed)"
                );
                self.subscription_lifecycle = Arc::new(lifecycle);
            }
        }

        // Apply pool tuning config from ServerConfig (if present).
        if let Some(pt) = self.config.pool_tuning.clone() {
            if pt.enabled {
                self = self
                    .with_pool_tuning(pt)
                    .map_err(|e| ServerError::ConfigError(format!("pool_tuning: {e}")))?;
            }
        }

        Ok(self)
    }

    /// Shared initialization path used by every public constructor.
    ///
    /// Accepts a pre-built executor so that relay vs. non-relay vs. Flight
    /// constructors can supply the appropriate variant without duplicating
    /// auth/rate-limiter/observer setup.
    ///
    /// `flight_service` is the caller-supplied Arrow Flight service (`None` to
    /// build a fresh one). Whichever it is, the OIDC validator built here is
    /// installed into it — the single place that wiring happens, so a service
    /// handed in by `main.rs` cannot be mounted without authentication (#783).
    #[allow(clippy::cognitive_complexity)] // Reason: internal constructor that assembles server from pre-built subsystems
    pub(super) async fn from_executor(
        config: ServerConfig,
        executor: Arc<Executor>,
        subscription_manager: Arc<SubscriptionManager>,
        subsystems: SchemaSubsystems,
        // The application pool every pool-backed capability runs against, and the
        // observer runtime's own.
        pools: super::pools::ServerPools,
        #[cfg(feature = "arrow")] flight_service: Option<FraiseQLFlightService>,
    ) -> Result<Self> {
        // #874: every entry point — the binary, `fraiseql run`, and the
        // documented library embedding (`from_file` + `Server::new`) — faces the
        // same production safety gates. `main.rs` also validates (earlier, for a
        // friendlier error before any subsystem work); this is the backstop the
        // library path used to lack, which let a public playground or a zero pool
        // timeout boot without complaint.
        config.validate().map_err(ServerError::ConfigError)?;
        super::hmac_secret::resolve(config.hmac_secret_env.as_deref(), |name| {
            std::env::var(name).ok()
        })?;
        // Every capability below except the observer runtime reads this pool.
        let db_pool = pools.application().map(|pool| pool.pool().clone());
        crate::server::initialization::refuse_scim_it_cannot_mount(
            &config,
            cfg!(feature = "auth"),
            db_pool.is_some(),
        )?;

        let SchemaSubsystems {
            deployment,
            #[cfg(feature = "federation")]
            circuit_breaker,
            error_sanitizer,
            #[cfg(feature = "auth")]
            state_encryption,
            #[cfg(feature = "auth")]
            pkce_store,
            #[cfg(feature = "auth")]
            oidc_server_client,
            rate_limiter,
            client_address,
            #[cfg(feature = "inbound")]
            webhook_routes,
            api_key_config,
            service_account_authenticator,
            revocation_manager,
            trusted_docs,
            // Reason: `tasks` is only mutated by the auth-gated PKCE cleanup spawn below
            #[cfg_attr(not(feature = "auth"), allow(unused_mut))]
            mut tasks,
        } = subsystems;

        // Build the API-key authenticator here, where the application pool is in scope.
        // `storage = "postgres"` without a pool must refuse to boot — the
        // alternative is #627's original defect: an authenticator with zero
        // keys that authenticates nothing, silently.
        let api_key_authenticator = match &api_key_config {
            Some(cfg) if cfg.enabled && cfg.storage == "postgres" => {
                let pool = db_pool.clone().ok_or_else(|| {
                    ServerError::ConfigError(
                        "[security.api_keys] storage = \"postgres\" requires a database \
                         pool, and this server was constructed without one. Pass a PgPool \
                         to Server::new (the binary does this automatically when \
                         database_url is set), or use storage = \"env\"."
                            .to_string(),
                    )
                })?;
                let authenticator = crate::api_key::ApiKeyAuthenticator::from_config(cfg)
                    .ok_or_else(|| {
                        ServerError::ConfigError(
                            "[security.api_keys] is enabled but invalid — see the warnings \
                             above for the offending field"
                                .to_string(),
                        )
                    })?
                    .with_postgres(crate::api_key::postgres::PgApiKeyStore::new(pool));
                info!("API key authentication enabled (postgres-backed store)");
                Some(Arc::new(authenticator))
            },
            Some(cfg) => {
                let authenticator =
                    crate::api_key::ApiKeyAuthenticator::from_config(cfg).map(Arc::new);
                if authenticator.is_some() {
                    info!("API key authentication enabled");
                }
                authenticator
            },
            None => None,
        };

        // Build the async-operations subsystem (#391) here, where `db_pool` is
        // in scope. A configured surface whose table cannot be initialised
        // refuses to boot — the routes and workers must never half-mount.
        let async_operations = Self::build_async_operations(&config, db_pool.as_ref())?;

        // Build the outbound CDC drains (#382) here, where `db_pool` is in
        // scope: a configured section whose broker is unreachable or whose
        // delivery-state DDL fails must refuse to boot, not start a server
        // that silently replicates nothing.
        #[cfg(feature = "cdc-outbound")]
        let cdc_drains =
            crate::cdc_outbound::build_drains(config.cdc_outbound.as_ref(), db_pool.as_ref())
                .await
                .map_err(ServerError::ConfigError)?
                .unwrap_or_default();

        // Build the subscription Kafka mirror (#1102) before the server exists. A
        // refused endpoint — no scheme, unopted-in plaintext, a blocked broker — must
        // stop the boot: this transport carries entity after-images and pre-images, and
        // a server that starts having quietly declined to build the producer an
        // operator asked for is the shape the issue is about.
        #[cfg(feature = "subscription-kafka")]
        let subscription_kafka =
            crate::subscription_kafka::build_mirror(config.subscription_kafka.as_ref())
                .map_err(ServerError::ConfigError)?;

        // Build the session-state subsystem (#389) here, where `db_pool` is in
        // scope. `backend = "postgres"` without a pool, or with a table that
        // cannot be initialised, must refuse to boot — never downgrade to the
        // volatile in-memory backend (the P21 backend rule).
        #[cfg(feature = "auth")]
        let session_state = Self::build_session_state(&config, db_pool.as_ref())?;

        // `[auth.database]`: first-party auth's own pool, on its own role. Every
        // store below that reads or writes schema `auth` takes this pool, never `db_pool`.
        #[cfg(feature = "auth")]
        let auth_pool = {
            let schema_auth = executor.schema().auth.as_ref();
            let mut surfaces = Vec::new();
            if schema_auth.is_some_and(|auth| auth.local.is_some()) {
                surfaces.push("[auth.local]");
            }
            if schema_auth.is_some_and(|auth| auth.social.is_some()) {
                surfaces.push("[auth.social]");
            }
            #[cfg(feature = "auth-saml")]
            if config.saml.is_some() {
                surfaces.push("[saml]");
            }
            if config.scim.as_ref().is_some_and(|scim| scim.enabled) {
                surfaces.push("[scim]");
            }
            if config.auth_issuer.is_some() {
                surfaces.push("[auth_issuer]");
            }
            crate::auth_database::build_auth_pool(
                schema_auth.and_then(|auth| auth.database.as_ref()),
                &surfaces,
            )?
        };

        // Initialize OIDC validator if auth is configured.
        //
        // Deliberately *not* `#[cfg(feature = "auth")]`-gated: `OidcValidator`
        // lives in `fraiseql-core` and does not depend on the server's `auth`
        // feature. `with_flight_service` used to gate it, so a
        // `--no-default-features --features cli,arrow` build silently discarded
        // `config.auth` and served every request as an anonymous principal (#783).
        let oidc_validator = if let Some(ref auth_config) = config.auth {
            info!(
                issuer = ?auth_config.issuer,
                "Initializing OIDC authentication"
            );
            let validator = OidcValidator::new(auth_config.clone())
                .await
                .map_err(|e| ServerError::ConfigError(format!("Failed to initialize OIDC: {e}")))?;
            Some(validator)
        } else {
            None
        };

        // `[auth_issuer]`: this server signs the sessions it mints with its own
        // keys, and validates them like any issuer's, beside the external one if any.
        #[cfg(feature = "auth")]
        let first_party = match config.auth_issuer.as_ref() {
            Some(issuer) => {
                let schema_auth = executor.schema().auth.as_ref();
                Some(Arc::new(crate::first_party::FirstPartyIssuer::new(
                    issuer,
                    schema_auth.and_then(|auth| auth.session.as_ref()),
                    schema_auth
                        .and_then(|auth| auth.local.as_ref())
                        .is_some_and(|local| local.anonymous),
                    auth_pool.as_ref(),
                )?))
            },
            None => None,
        };
        #[cfg(not(feature = "auth"))]
        if config.auth_issuer.is_some() {
            return Err(ServerError::ConfigError(
                "[auth_issuer] needs a build with the `auth` feature".to_string(),
            ));
        }
        #[cfg(feature = "auth")]
        let oidc_validator = match (oidc_validator, first_party.as_deref()) {
            (validator, None) => validator,
            (Some(validator), Some(issuer)) => {
                Some(validator.and_issuer_keys(issuer.oidc_config(), issuer.keys()).map_err(
                    |e| ServerError::ConfigError(format!("[auth_issuer] beside [auth]: {e}")),
                )?)
            },
            (None, Some(issuer)) => Some(
                OidcValidator::from_issuer_keys(issuer.oidc_config(), issuer.keys())
                    .map_err(|e| ServerError::ConfigError(format!("[auth_issuer]: {e}")))?,
            ),
        };
        let oidc_validator = oidc_validator.map(Arc::new);

        // Initialize observer runtime
        #[cfg(feature = "observers")]
        let observer_runtime = Self::init_observer_runtime(
            &config,
            executor.schema().observers_config.as_ref(),
            pools.observer(),
            deployment,
            crate::observers::runtime::decimal_documents(Arc::clone(&executor)),
        )
        .await?;
        // A declared observer's variables are checked before its row is written at start:
        // a refused boot stores nothing.
        #[cfg(feature = "observers")]
        if observer_runtime.is_some() {
            crate::observers::declared_env::check_declared_variables(
                &executor.schema().observers,
                deployment,
            )?;
        }
        #[cfg(feature = "observers")]
        if observer_runtime.is_none() && !executor.schema().observers.is_empty() {
            tracing::warn!(
                declared = executor.schema().observers.len(),
                "The schema declares observers and no observer runtime runs on this server: \
                 none of them will fire"
            );
        }

        // The REST stream's fan-out (#1309), created iff there will be a producer for
        // it. `serve` hands this exact handle to the `EventBridge`; `build_router` hands
        // it to `AppState`. Deriving it from `observer_runtime` rather than from the REST
        // config is what keeps `/{resource}/stream` honest: with no runtime there is
        // nothing to stream, and the endpoint must say 501 rather than open a connection
        // that only ever emits heartbeats.
        #[cfg(feature = "observers")]
        let entity_event_fanout = observer_runtime
            .as_ref()
            .map(|_| crate::subscriptions::EntityEventFanout::default());

        // What a resumed stream reads its catch-up from (#1310). Derived from the
        // runtime rather than from the pool: only the runtime knows whether its events
        // reach the fan-out through the local change-log poller, whose dispatch ledger
        // is the record of what was delivered and in what order. A broker-backed
        // runtime returns `None` here and the endpoint keeps refusing resumption, which
        // is then the truth about that deployment rather than a missing feature.
        #[cfg(feature = "observers")]
        let stream_replay = match observer_runtime.as_ref() {
            Some(runtime) => runtime.read().await.stream_replay_reader(),
            None => None,
        };

        // Install the OIDC validator into the Flight service — the caller's when
        // one was supplied, otherwise a fresh one. The Flight handshake is
        // fail-closed on a missing validator, so skipping this leaves the whole
        // Arrow Flight surface unreachable no matter how `[auth]` is set (#783).
        //
        // Flight signs its session tokens with its session secret. Without a non-empty one it
        // can open no session, so it is not kept: the server serves on without Flight and
        // `/health` reports it not started.
        #[cfg(feature = "arrow")]
        let (flight_service, flight_without_secret) = {
            let mut service = flight_service.unwrap_or_default();
            if service.has_session_secret() {
                if let Some(ref validator) = oidc_validator {
                    info!("Enabling OIDC authentication for Arrow Flight");
                    service.set_oidc_validator(validator.clone());
                } else {
                    info!("Arrow Flight initialized without authentication (dev mode)");
                }
                (Some(service), false)
            } else {
                let why = fraiseql_arrow::FlightSessionSecret::from_env().err().map_or_else(
                    || "its service was built without a session secret".to_string(),
                    |missing| missing.to_string(),
                );
                tracing::error!(
                    variable = fraiseql_arrow::FLIGHT_SESSION_SECRET,
                    "Arrow Flight is not started: {why}, and Flight session tokens are signed \
                     with it. Set {} to a non-empty secret. {}",
                    fraiseql_arrow::FLIGHT_SESSION_SECRET,
                    fraiseql_arrow::GENERATE_A_SECRET,
                );
                (None, true)
            }
        };

        // Social-login state (#368): built here, where the pool is in scope.
        // The compiled `[auth.social]` block declares the providers; every
        // configured-but-unusable shape (missing [auth_issuer], unset secret
        // env, no pool, unreachable Google discovery) refuses to boot.
        // `[auth.session]`: how long every minted session lasts, and whether it can
        // be refreshed. The compiler runs the same check; this one covers a hand-written
        // schema.
        #[cfg(feature = "auth")]
        let session_config = executor.schema().auth.as_ref().and_then(|a| a.session.as_ref());
        #[cfg(feature = "auth")]
        if let Some(session) = session_config {
            session.check().map_err(ServerError::ConfigError)?;
        }
        #[cfg(feature = "auth")]
        let session_lifetime = crate::auth_local::session_lifetime(session_config);
        #[cfg(feature = "auth")]
        let session_cookies =
            crate::auth_local::session_cookies(executor.schema().auth.as_ref(), &config)?;

        #[cfg(feature = "auth")]
        let social_login = match executor.schema().auth.as_ref().and_then(|a| a.social.as_ref()) {
            Some(social_cfg) => {
                // Boxed for the same reason as `build_local_auth_states` below.
                Some(
                    Box::pin(Self::build_social_state(
                        social_cfg,
                        first_party.as_deref(),
                        auth_pool.clone(),
                        executor.schema().tenant_claim(),
                        session_lifetime,
                        session_cookies,
                    ))
                    .await?,
                )
            },
            None => None,
        };

        // `[auth.local]` states (#367): password / OTP / MFA / anonymous. Built
        // here for the same reason as the social states — the pool is in scope,
        // and every enabled method needs it.
        #[cfg(feature = "auth")]
        let local_auth = match executor.schema().auth.as_ref().and_then(|a| a.local.as_ref()) {
            // Boxed: this builds four route states plus their stores, and
            // inlining that into `from_executor`'s future tips it past clippy's
            // `large_futures` stack budget at every call site.
            Some(local_cfg) => {
                Box::pin(crate::auth_local::build_local_auth_states(
                    local_cfg,
                    &config,
                    first_party.as_deref(),
                    auth_pool.clone(),
                    executor.schema().tenant_claim(),
                    session_lifetime,
                    session_cookies,
                    &super::initialization::rate_limiting_section(executor.schema(), &config)?
                        .unwrap_or_default(),
                ))
                .await?
            },
            None => crate::auth_local::LocalAuthStates {
                otp:                None,
                mfa:                None,
                password:           None,
                anon:               None,
                email_verification: None,
            },
        };

        // With MFA off, an account enrolled in it could not sign in through any path that
        // mints a session here: refuse loudly. Without such a path the enrollments are
        // inert.
        #[cfg(feature = "auth")]
        {
            #[cfg(feature = "auth-saml")]
            let saml_mints = config.saml.is_some();
            #[cfg(not(feature = "auth-saml"))]
            let saml_mints = false;
            let mints_sessions = local_auth.password.is_some()
                || local_auth.otp.is_some()
                || local_auth.anon.is_some()
                || social_login.is_some()
                || saml_mints;
            if let (true, None, Some(pool)) = (mints_sessions, &local_auth.mfa, &auth_pool) {
                crate::auth_local::refuse_stranded_mfa_enrollments(pool).await?;
            }
        }

        // `POST /auth/v1/session/{refresh,logout}`: only when `[auth.session]`
        // opts in to refresh. Anonymous sign-up mints sessions that never refresh, so it
        // alone does not count.
        #[cfg(feature = "auth")]
        let session_routes_store = {
            #[cfg(feature = "auth-saml")]
            let saml_mints = config.saml.is_some();
            #[cfg(not(feature = "auth-saml"))]
            let saml_mints = false;
            crate::auth_local::session_routes_store(
                first_party.as_deref(),
                auth_pool.as_ref(),
                executor.schema().tenant_claim(),
                session_lifetime,
                local_auth.password.is_some()
                    || local_auth.otp.is_some()
                    || social_login.is_some()
                    || saml_mints,
            )?
        };

        // Every session-minting server sweeps `auth.sessions`: a row past its
        // `expires_at` can no longer be used, refreshable or not.
        #[cfg(feature = "auth")]
        let session_sweep = {
            #[cfg(feature = "auth-saml")]
            let saml_mints = config.saml.is_some();
            #[cfg(not(feature = "auth-saml"))]
            let saml_mints = false;
            let mints_sessions = local_auth.password.is_some()
                || local_auth.otp.is_some()
                || local_auth.anon.is_some()
                || social_login.is_some()
                || saml_mints;
            auth_pool
                .as_ref()
                .filter(|_| mints_sessions)
                .map(|pool| Arc::new(fraiseql_auth::PostgresSessionStore::new(pool.clone())))
        };

        // SAML SP state (#381): built here, where the pool is in scope. The
        // `[saml]` section is validated by ServerConfig::validate (shape +
        // [auth_issuer] requirement); this adds the runtime requirements — auth's
        // pool (sessions + account linking, in schema `auth`) and parseable IdP
        // metadata — failing loud on each.
        #[cfg(feature = "auth-saml")]
        let saml_state = match &config.saml {
            Some(saml_cfg) => {
                // Built above whenever `[saml]` is set, or the boot refused.
                let pool = auth_pool.clone().ok_or_else(|| {
                    ServerError::ConfigError(
                        "[saml] requires [auth.database]: verified assertions mint \
                         sessions and resolve accounts in schema `auth`"
                            .to_string(),
                    )
                })?;
                let issuer = first_party.as_deref().ok_or_else(|| {
                    // validate() enforces this; belt-and-braces for embedders that
                    // construct ServerConfig programmatically and skip nothing else.
                    ServerError::ConfigError("[saml] requires [auth_issuer]".to_string())
                })?;
                // Mint sessions with the claims the issuer's validator demands — defaults
                // would 401 on the first validated request.
                let session_store = Arc::new(crate::auth_local::minting_session_store(
                    pool.clone(),
                    issuer,
                    executor.schema().tenant_claim(),
                    session_lifetime,
                ));
                let account_store =
                    Arc::new(fraiseql_auth::PostgresAccountStore::new(pool.clone()));
                let state_store = Arc::new(fraiseql_auth::InMemoryStateStore::new());
                // Replay protection is shared across replicas (#949). The in-process
                // default holds only within one server, so a captured assertion replays
                // against a replica that has never seen its ID — the signature is valid
                // and nothing else would stop it. Postgres because `[saml]` already
                // requires this pool, so it adds no infrastructure. Its table is the SAML
                // capability's provisioning step.
                let replay_store = Arc::new(fraiseql_auth::PgSamlReplayStore::new(pool.clone()));
                let mut state = fraiseql_auth::saml::SamlAuthState::new(state_store, session_store)
                    .with_user_store(account_store)
                    .with_replay_store(replay_store);
                match (session_cookies, saml_cfg.post_login_redirect_uri.clone()) {
                    (Some(cookies), Some(redirect)) => {
                        state = state.with_cookie_delivery(cookies, redirect);
                    },
                    (Some(_), None) => {
                        return Err(ServerError::ConfigError(
                            "[auth.session] transport = \"cookie\" requires [saml] \
                             post_login_redirect_uri: the ACS sets the session cookies on its \
                             redirect to the front end, and needs that page to send the \
                             browser to"
                                .to_string(),
                        ));
                    },
                    (None, Some(_)) => {
                        return Err(ServerError::ConfigError(
                            "[saml] post_login_redirect_uri is read only in cookie transport \
                             ([auth.session] transport = \"cookie\"): in JSON transport the \
                             ACS answers the tokens in its body. Remove the key, or set the \
                             transport"
                                .to_string(),
                        ));
                    },
                    (None, None) => {},
                }
                // This SP's own key material (#948) — one pair for the whole deployment, so
                // stored IdPs get signing and decryption without private keys ever living
                // in a database row.
                let sp_keys = match saml_cfg.sp.as_ref() {
                    Some(sp) => Some(load_saml_sp_keys(sp)?),
                    None => None,
                };
                let mut registry = fraiseql_auth::saml::SamlIdpRegistry::new();
                if let Some(keys) = sp_keys.clone() {
                    info!(
                        sign_authn_requests = keys.sign_authn_requests,
                        rotation_key = keys.previous_private_key.is_some(),
                        "SAML SP key pair loaded (metadata at /auth/saml/metadata)"
                    );
                    registry = registry.with_sp_keys(keys);
                }
                for (name, entry) in &saml_cfg.idps {
                    let xml = match (&entry.metadata_xml, &entry.metadata_xml_path) {
                        (Some(xml), _) => xml.clone(),
                        (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                            ServerError::ConfigError(format!(
                                "[saml.idps.{name}] cannot read metadata_xml_path {}: {e}",
                                path.display()
                            ))
                        })?,
                        (None, None) => {
                            // validate() enforces exactly one source; a
                            // programmatic config that skips validate is
                            // caught by the same gate in from_executor.
                            return Err(ServerError::ConfigError(format!(
                                "[saml.idps.{name}] needs exactly one of metadata_xml / \
                                 metadata_xml_path"
                            )));
                        },
                    };
                    // The tenant is the account space this IdP signs people into, keyed by
                    // UUID in every auth table; a value that is not one would be a tenant no
                    // account, SCIM token or stored IdP could ever share.
                    let tenant_id =
                        entry.tenant_id.as_deref().map(uuid::Uuid::parse_str).transpose().map_err(
                            |e| {
                                ServerError::ConfigError(format!(
                                    "[saml.idps.{name}] tenant_id must be a UUID: {e}"
                                ))
                            },
                        )?;
                    let mut idp_builder = fraiseql_auth::saml::SamlIdpConfig::builder(
                        name.clone(),
                        entry.sp_entity_id.clone(),
                        entry.acs_url.clone(),
                    )
                    .idp_metadata_xml(&xml)
                    .map_err(|e| {
                        ServerError::ConfigError(format!(
                            "[saml.idps.{name}] metadata does not parse: {e}"
                        ))
                    })?
                    .tenant_id(tenant_id)
                    .trust_asserted_email(entry.trust_asserted_email);
                    // The SP key pair is deployment-level, so a config-file IdP gets the
                    // same signing/decryption posture as a stored one (#948).
                    if let Some(keys) = sp_keys.as_ref() {
                        idp_builder = idp_builder
                            .sp_key_pair(&keys.private_key, &keys.certificate)
                            .and_then(|b| {
                                match (
                                    keys.previous_private_key.as_deref(),
                                    keys.previous_certificate.as_deref(),
                                ) {
                                    (Some(key), Some(cert)) => b.sp_previous_key_pair(key, cert),
                                    _ => Ok(b),
                                }
                            })
                            .map_err(|e| {
                                ServerError::ConfigError(format!("[saml.sp] invalid: {e}"))
                            })?
                            .sign_authn_requests(keys.sign_authn_requests);
                    }
                    let idp = idp_builder.build().map_err(|e| {
                        ServerError::ConfigError(format!(
                            "[saml.idps.{name}] configuration invalid: {e}"
                        ))
                    })?;
                    registry = registry.with_config_idp(idp);
                }

                // The durable per-tenant store (#947). Its table is provisioned, and its
                // first load runs when SAML starts, before the first request is served.
                if saml_cfg.store_enabled {
                    let idp_store = Arc::new(fraiseql_auth::saml::PgSamlIdpStore::new(pool));
                    registry = registry.with_store(idp_store);
                }

                info!(
                    idps = saml_cfg.idps.len(),
                    "SAML SP-initiated SSO enabled (/auth/saml/login, /auth/saml/acs)"
                );
                Some(state.with_registry(registry))
            },
            None => None,
        };

        // Refuse to start if FRAISEQL_REQUIRE_REDIS is set and any running
        // shared-auth-state subsystem is per-process (#874): PKCE, rate
        // limiting, and token revocation are all part of the operator's
        // "distributed state" assertion, not just PKCE.
        Self::check_redis_requirement(&crate::server::initialization::SharedStateBackends {
            #[cfg(feature = "auth")]
            pkce_in_memory: pkce_store.as_ref().is_some_and(|s| s.is_in_memory()),
            #[cfg(not(feature = "auth"))]
            pkce_in_memory: false,
            rate_limiter_in_memory: rate_limiter.as_ref().is_some_and(|rl| !rl.is_distributed()),
            revocation_in_memory: revocation_manager
                .as_ref()
                .is_some_and(|rm| !rm.is_distributed()),
            // Gated on `auth-saml`, not `auth`: `saml_state` itself only exists on an
            // `auth-saml` build, so a plain `auth` build has no SAML replay store to
            // report on. Only reachable for a library embedder anyway — the binary
            // always passes the pool `[saml]` already requires, so the store is
            // Postgres-backed (#949).
            #[cfg(feature = "auth-saml")]
            saml_replay_in_memory: saml_state.as_ref().is_some_and(|s| !s.replay_is_distributed()),
            #[cfg(not(feature = "auth-saml"))]
            saml_replay_in_memory: false,
        })?;

        // Spawn background PKCE state cleanup task (every 5 minutes).
        #[cfg(feature = "auth")]
        Self::spawn_pkce_cleanup(pkce_store.as_ref(), &mut tasks);

        // Spawn the MFA/OTP expiry sweeps (#950). Every read of those tables already
        // checks expiry, so this is about table growth: an abandoned challenge is never
        // consumed and never observed expired, and the OTP send-budget table keeps a row
        // for every address that has ever asked for a code.
        #[cfg(feature = "auth")]
        Self::spawn_local_auth_sweeps(&local_auth, &mut tasks);
        #[cfg(feature = "auth")]
        Self::spawn_session_sweep(session_sweep, &mut tasks);

        // Spawn the session-state eviction sweep (#389) at the configured cadence.
        #[cfg(feature = "auth")]
        Self::spawn_session_state_eviction(
            session_state.as_ref(),
            config.session_state.as_ref().map_or(300, |c| c.evict_interval_secs),
            &mut tasks,
        );

        // Spawn the in-memory rate-limiter bucket sweep (#1080).
        //
        // ⚠ Deliberately NOT `#[cfg(feature = "auth")]` like its three neighbours above.
        // Rate limiting is not auth-gated — `routing/middleware.rs` mounts it whenever a
        // limiter resolves — so inheriting that attribute by copy-paste would leave the
        // sweep absent from exactly the builds that can still fill a bucket map.
        Self::spawn_rate_limit_cleanup(rate_limiter.as_ref(), &mut tasks);

        // Tenant admin credentials (#1089): read by the admin gate on every feature set, built
        // on the application pool the binary opens on every build.
        let admin_tokens = config
            .admin_token
            .as_ref()
            .and(db_pool.as_ref())
            .map(|pool| std::sync::Arc::new(crate::api::PgAdminTokenStore::new(pool.clone())));

        // Role assignments (#1632) are written by the RBAC API and by SCIM group sync, both
        // behind the admin token, and read on every request. The RBAC API is core: it mounts
        // on every build that has the token and a pool.
        let admin_failure_limiter =
            crate::middleware::auth::FailureLimiter::new(config.admin_auth_max_failures);

        let rbac = config.admin_token.as_ref().and(db_pool.as_ref()).map(|pool| {
            std::sync::Arc::new(crate::api::rbac_management::db_backend::RbacDbBackend::new(
                pool.clone(),
            ))
        });

        let federation_enabled = cfg!(feature = "federation")
            && executor.schema().federation.as_ref().is_some_and(|fed| fed.enabled);
        crate::server::initialization::refuse_strict_trusted_documents_under_federation(
            federation_enabled,
            trusted_docs.as_deref(),
        )?;
        crate::server::initialization::refuse_async_operations_under_strict_trusted_documents(
            async_operations.is_some(),
            trusted_docs.as_deref(),
        )?;
        crate::server::initialization::warn_when_no_caller_can_read_the_service_sdl(
            federation_enabled,
            config.service_sdl_requires_auth(),
            oidc_validator.is_some()
                || api_key_authenticator.is_some()
                || service_account_authenticator.is_some(),
        );

        Ok(Self {
            config,
            deployment,
            #[cfg(feature = "inbound")]
            webhook_routes,
            executor,
            subscription_manager,
            subscription_lifecycle: Arc::new(crate::subscriptions::NoopLifecycle),
            subscription_drain: Arc::new(tokio::sync::watch::channel(false).0),
            max_subscriptions_per_connection: None,
            subscription_connections: crate::subscriptions::OpenConnections::new(
                crate::subscriptions::ConnectionCaps::DEFAULT,
            ),
            client_address,
            oidc_validator,
            #[cfg(feature = "auth")]
            first_party,
            rate_limiter,
            #[cfg(feature = "secrets")]
            secrets_manager: None,
            #[cfg(feature = "federation")]
            circuit_breaker,
            error_sanitizer,
            #[cfg(feature = "auth")]
            state_encryption,
            #[cfg(feature = "auth")]
            pkce_store,
            #[cfg(feature = "auth")]
            oidc_server_client,
            #[cfg(feature = "auth")]
            social_login,
            #[cfg(feature = "auth")]
            mfa_state: local_auth.mfa,
            #[cfg(feature = "auth")]
            anon_signup_state: local_auth.anon,
            #[cfg(feature = "auth")]
            otp_state: local_auth.otp,
            #[cfg(feature = "auth")]
            local_password_state: local_auth.password,
            #[cfg(feature = "auth")]
            email_verification_state: local_auth.email_verification,
            #[cfg(feature = "auth")]
            session_state,
            #[cfg(feature = "auth")]
            session_routes_store,
            #[cfg(feature = "auth")]
            session_cookies,
            async_operations,
            #[cfg(feature = "cdc-outbound")]
            cdc_drains,
            #[cfg(feature = "subscription-kafka")]
            subscription_kafka,
            #[cfg(feature = "auth-saml")]
            saml_state,
            api_key_authenticator,
            service_account_authenticator,
            revocation_manager,
            apq_store: None,
            trusted_docs,
            #[cfg(feature = "observers")]
            observer_runtime,
            #[cfg(feature = "observers")]
            entity_event_fanout,
            #[cfg(feature = "observers")]
            stream_replay,
            admin_tokens,
            admin_failure_limiter,
            rbac,
            #[cfg(feature = "auth")]
            enrichment_pool: db_pool,
            #[cfg(feature = "auth")]
            auth_pool,
            pools,
            storage_state: None,
            #[cfg(feature = "functions-runtime")]
            functions_hooks: None,
            #[cfg(feature = "functions-runtime")]
            after_mutation_observer: None,
            #[cfg(feature = "functions-runtime")]
            functions_config: None,
            #[cfg(feature = "functions-runtime")]
            dispatches_after_writes: false,
            tenant_executor_factory: None,
            #[cfg(feature = "rest")]
            rest_router_builder: None,
            #[cfg(feature = "arrow")]
            flight_service,
            #[cfg(feature = "arrow")]
            flight_without_secret,
            #[cfg(feature = "arrow")]
            flight_bound_addr: Arc::default(),
            #[cfg(feature = "mcp")]
            mcp_config: None,
            pool_tuning_config: None,
            adapter_cache_enabled: false,
            cache_feed: None,
            tviews_feed: None,
            storage_max_upload_bytes: 100 * 1024 * 1024, // 100 MiB default
            usage: Arc::clone(crate::usage::aggregator::global_aggregator()),
            tasks,
            capability_starts: Arc::default(),
            mounts: super::mount_ledger::MountLedger::default(),
            usage_flush_interval: None,
        })
    }

    /// Spawn the periodic PKCE state-cleanup task into the server's [`JoinSet`].
    ///
    /// Cleanup runs every 5 minutes for the lifetime of the server. The handle
    /// is owned by `tasks` so graceful shutdown awaits its termination.
    #[cfg(feature = "auth")]
    pub(super) fn spawn_pkce_cleanup(
        pkce_store: Option<&Arc<crate::auth::PkceStateStore>>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        use std::time::Duration;

        use tokio::time::MissedTickBehavior;

        if let Some(store) = pkce_store {
            let store_clone = Arc::clone(store);
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_mins(5));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    store_clone.cleanup_expired().await;
                }
            });
        }
    }

    /// Spawn the in-memory rate limiter's stale-bucket sweep onto the server's
    /// [`JoinSet`](tokio::task::JoinSet), so graceful shutdown awaits it (#1080).
    ///
    /// `InMemoryRateLimiter::cleanup()` and the `cleanup_interval_secs` knob both existed;
    /// what did not exist was any caller. Once `ip_buckets` reached `max_buckets` the
    /// capacity branch denied every previously-unseen key, and nothing could ever free a
    /// slot — so `max_buckets` was not a cap but a permanent lockout of new unauthenticated
    /// clients, cleared only by a restart. The knob's own documentation promised this task.
    ///
    /// Cadence comes from `cleanup_interval_secs` rather than a hardcoded 300: the operator
    /// configured a number and the docs said it was used. A zero is floored to one second —
    /// `tokio::time::interval` panics on a zero period, and spinning would be worse than
    /// either.
    ///
    /// **Skipped for a distributed limiter.** Redis expires its own keys via `PEXPIRE`, and
    /// `RateLimiter::cleanup()`'s Redis arm is a deliberate no-op — a ticker there would
    /// wake forever to do nothing.
    fn spawn_rate_limit_cleanup(
        rate_limiter: Option<&Arc<crate::middleware::RateLimiter>>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        use std::time::Duration;

        use tokio::time::MissedTickBehavior;

        let Some(limiter) = rate_limiter else { return };
        if limiter.is_distributed() {
            return;
        }

        let period = Duration::from_secs(limiter.config().cleanup_interval_secs.max(1));
        let limiter = Arc::clone(limiter);
        tasks.spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                limiter.cleanup().await;
            }
        });
    }

    /// Spawn the `[auth.local]` MFA/OTP expiry sweeps onto the server's
    /// [`JoinSet`](tokio::task::JoinSet), so graceful shutdown awaits them.
    ///
    /// One ticker per configured store, on the same five-minute cadence as the PKCE
    /// cleanup next door. A sweep that errors is logged and the ticker continues: a
    /// transient database error must not silently retire the task and let the tables
    /// resume growing for the life of the process.
    #[cfg(feature = "auth")]
    pub(super) fn spawn_local_auth_sweeps(
        local_auth: &crate::auth_local::LocalAuthStates,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        use std::time::Duration;

        use tokio::time::MissedTickBehavior;

        const SWEEP_INTERVAL: Duration = Duration::from_mins(5);

        if let Some(ref mfa) = local_auth.mfa {
            let store = Arc::clone(&mfa.mfa_store);
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    match store.sweep_expired().await {
                        Ok(0) => {},
                        Ok(n) => tracing::debug!(removed = n, "swept expired MFA challenges"),
                        Err(e) => tracing::warn!(error = %e, "MFA expiry sweep failed"),
                    }
                }
            });
        }

        if let Some(ref otp) = local_auth.otp {
            let store = Arc::clone(&otp.otp_store);
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    match store.sweep_expired().await {
                        Ok(0) => {},
                        Ok(n) => tracing::debug!(removed = n, "swept expired OTP rows"),
                        Err(e) => tracing::warn!(error = %e, "OTP expiry sweep failed"),
                    }
                }
            });
        }
    }

    /// Spawn the `auth.sessions` expiry sweep (#1853) on the same cadence and terms as
    /// the `MFA`/`OTP` sweeps: a failed pass is logged and the ticker continues.
    #[cfg(feature = "auth")]
    fn spawn_session_sweep(
        store: Option<Arc<fraiseql_auth::PostgresSessionStore>>,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        use std::time::Duration;

        use tokio::time::MissedTickBehavior;

        const SWEEP_INTERVAL: Duration = Duration::from_mins(5);

        let Some(store) = store else {
            return;
        };
        tasks.spawn(async move {
            let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                match store.sweep_expired().await {
                    Ok(0) => {},
                    Ok(n) => tracing::debug!(removed = n, "swept expired sessions"),
                    Err(e) => tracing::warn!(error = %e, "session expiry sweep failed"),
                }
            }
        });
    }

    /// The resolved rate limiter, if one is configured.
    ///
    /// `Arc`, so a caller can clone it and keep observing after the server has been
    /// moved into `serve_on_listener` — which is what
    /// `tests/rate_limit_sweep_is_scheduled_test.rs` needs in order to assert that the
    /// sweep is SCHEDULED rather than merely callable (#1173).
    #[must_use]
    pub const fn rate_limiter(&self) -> Option<&Arc<crate::middleware::RateLimiter>> {
        self.rate_limiter.as_ref()
    }

    /// The session-state subsystem (#389), when `[session_state]` is configured.
    ///
    /// The per-request consumer surface: the MCP session-continuity binding
    /// reads it, and library embedders can reach the store here to share
    /// threads with their own transports.
    #[cfg(feature = "auth")]
    #[must_use]
    pub const fn session_state(&self) -> Option<&Arc<fraiseql_auth::session_state::SessionState>> {
        self.session_state.as_ref()
    }

    /// Spawn the configured number of async-operation workers (#391) onto the
    /// server's [`JoinSet`](tokio::task::JoinSet). No-op when the subsystem is
    /// not configured.
    pub(super) fn spawn_async_operation_workers(
        &mut self,
        state: &crate::routes::graphql::AppState,
    ) {
        let Some(runtime) = self.async_operations.clone() else {
            return;
        };
        for _ in 0..runtime.config.workers {
            let runtime = runtime.clone();
            let state = state.clone();
            self.tasks.spawn(crate::async_operations::worker::run(runtime, state));
        }
    }

    /// Start every lifecycle task a serving state needs: the async-operation workers, the
    /// `after:ingest` dispatch sweep, and the tenant storage-quota sweep.
    ///
    /// Reached only through `start_capabilities`, which every serve entry point calls
    /// (#858's construction-path rule), so the entry points cannot start different sets.
    pub(crate) fn spawn_lifecycle_tasks(&mut self, state: &crate::routes::graphql::AppState) {
        self.spawn_async_operation_workers(state);
        #[cfg(feature = "inbound")]
        self.spawn_inbound_dispatch_sweep(state);
        #[cfg(feature = "functions-runtime")]
        self.spawn_function_dispatch_sweep(state);
        self.spawn_storage_quota_sweep(state);
        #[cfg(feature = "auth")]
        self.spawn_signing_key_tick();
    }

    /// Start the first-party issuer's tick (#1964) on the server's
    /// [`JoinSet`](tokio::task::JoinSet): every [`TICK_INTERVAL`], rotate an active key past
    /// its period, sweep keys past their publish window and re-read the ring, so this
    /// replica stops signing with a key another one retired. The boot ran the first one.
    /// A failed tick is logged and the next one retries; it never stops the server.
    ///
    /// [`TICK_INTERVAL`]: crate::first_party::TICK_INTERVAL
    #[cfg(feature = "auth")]
    fn spawn_signing_key_tick(&mut self) {
        let Some(issuer) = self.first_party.clone() else {
            return;
        };
        self.tasks.spawn(async move {
            let mut tick = tokio::time::interval(crate::first_party::TICK_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // The first tick completes at once; the boot already read the ring.
            tick.tick().await;
            loop {
                tick.tick().await;
                let outcome = match crate::first_party::unix_now() {
                    Ok(now) => issuer.ring().tick(now).await.map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                };
                if let Err(error) = outcome {
                    tracing::error!(
                        %error,
                        "[auth_issuer] signing-key tick failed; the next tick retries"
                    );
                }
            }
        });
        tracing::info!(
            interval_secs = crate::first_party::TICK_INTERVAL.as_secs(),
            "[auth_issuer] signing-key tick started"
        );
    }

    /// Start the tenant storage-quota sweep (#633) on the server's
    /// [`JoinSet`](tokio::task::JoinSet): once now, then every
    /// `[tenancy.storage_quota] interval_secs`. A no-op without the tenancy runtime.
    fn spawn_storage_quota_sweep(&mut self, state: &crate::routes::graphql::AppState) {
        let Some(registry) = state.tenant_registry().cloned() else {
            return;
        };
        let interval =
            std::time::Duration::from_secs(self.config.tenancy.storage_quota.interval_secs);
        self.tasks.spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                registry.sweep_storage().await;
            }
        });
        tracing::info!(interval_secs = interval.as_secs(), "tenant storage-quota sweep started");
    }

    /// Start the `after:ingest` dispatch-ledger sweep (#1175) on the server's
    /// [`JoinSet`](tokio::task::JoinSet): once now (the startup scan), then on its interval.
    /// It re-runs every recorded dispatch whose lease ran out before it settled, which is
    /// what makes inbound dispatch at-least-once. A no-op unless an inbound path records
    /// dispatches: a database, a webhook route or polled mailbox, and function hooks.
    #[cfg(feature = "inbound")]
    pub(crate) fn spawn_inbound_dispatch_sweep(
        &mut self,
        state: &crate::routes::graphql::AppState,
    ) {
        let (Some(pool), Some(hooks)) =
            (self.application_pool().cloned(), state.before_mutation_hooks.clone())
        else {
            return;
        };
        #[cfg(feature = "inbound-email")]
        let mailboxes = self.config.mailbox.values().any(|mailbox| mailbox.imap.is_some());
        #[cfg(not(feature = "inbound-email"))]
        let mailboxes = false;
        if self.config.webhooks.is_empty() && !mailboxes {
            return;
        }
        // Validated in `provision_persistent_schemas`, which every entry point runs first.
        let Ok(settings) = self.config.inbound_dispatch.settings() else {
            return;
        };
        let dispatcher =
            std::sync::Arc::new(crate::routes::after_mutation::HooksIngestDispatcher::new(
                hooks,
                Some(crate::routes::after_mutation::make_query_executor_factory(
                    crate::query_bridge::ExecutorSource::of(state),
                )),
                settings.lease,
            ));
        self.tasks
            .spawn(crate::inbound::dispatch_ledger::run_sweeper(pool, dispatcher, settings));
        tracing::info!(
            lease_secs = settings.lease.as_secs(),
            sweep_interval_secs = settings.sweep_interval.as_secs(),
            "after:ingest dispatch sweep started"
        );
    }

    /// Start the `after:mutation` / `after:capture` dispatch-ledger sweep (#1628) on the
    /// server's [`JoinSet`](tokio::task::JoinSet): once now (the startup scan), then on its
    /// interval, over the serving executor and every active tenant's. It re-runs every
    /// recorded dispatch whose lease ran out before it settled, which is what makes those
    /// dispatches at-least-once. A no-op unless the server records them.
    #[cfg(feature = "functions-runtime")]
    fn spawn_function_dispatch_sweep(&mut self, state: &crate::routes::graphql::AppState) {
        let Some(hooks) = state.before_mutation_hooks.clone() else {
            return;
        };
        if !self.records_function_dispatches() {
            return;
        }
        // Validated in `provision_persistent_schemas`, which every entry point runs first.
        let Ok(settings) = self.config.function_dispatch.settings() else {
            return;
        };
        self.tasks.spawn(crate::function_dispatch::run_sweeper(
            crate::query_bridge::ExecutorSource::of(state),
            crate::function_dispatch::Replay {
                hooks,
                // D1: a stored caller is re-verified by its authenticator's rule.
                revocation: state.revocation_manager.clone(),
                service_accounts: state.service_account_authenticator.clone(),
                // Its identity is resolved again, as the async worker resolves it.
                #[cfg(feature = "auth")]
                identity: state.identity.clone(),
            },
            settings,
        ));
        tracing::info!(
            lease_secs = settings.lease.as_secs(),
            sweep_interval_secs = settings.sweep_interval.as_secs(),
            "function dispatch sweep started"
        );
    }

    /// How many lifecycle tasks the server holds (test observability for what a serve
    /// entry point starts).
    #[cfg(test)]
    pub(crate) fn lifecycle_task_count(&self) -> usize {
        self.tasks.len()
    }

    /// Build the async-operations subsystem from `[async_operations]` (#391).
    ///
    /// `None` when the section is absent. A configured section without a
    /// database pool, or whose `_system.async_operations` table cannot be
    /// initialised, is a **boot refusal** — the surface must never half-mount
    /// (routes accepting submissions no worker will ever execute).
    ///
    /// `#[doc(hidden)] pub`: the boot-refusal matrix is pinned by tests that
    /// drive this seam directly.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::ConfigError`] on a missing pool or failed init.
    #[doc(hidden)]
    pub fn build_async_operations(
        config: &ServerConfig,
        db_pool: Option<&sqlx::PgPool>,
    ) -> std::result::Result<Option<crate::async_operations::AsyncOperationsRuntime>, ServerError>
    {
        let Some(cfg) = config.async_operations.as_ref() else {
            return Ok(None);
        };
        let pool = db_pool.cloned().ok_or_else(|| {
            ServerError::ConfigError(
                "[async_operations] requires a database pool — operations are durable state. \
                 The binary provides one when database_url is set; library embedders must pass \
                 a PgPool to Server::new."
                    .to_string(),
            )
        })?;
        // `_system.async_operations` is a provisioning step: a server that cannot create
        // it refuses to serve rather than mount a surface whose submissions nothing could
        // execute.
        let store = crate::async_operations::AsyncOperationStore::new(pool);
        info!(
            operations = ?cfg.operations,
            workers = cfg.workers,
            "Async operations enabled"
        );
        Ok(Some(crate::async_operations::AsyncOperationsRuntime {
            store:  Arc::new(store),
            config: Arc::new(cfg.clone()),
        }))
    }

    /// Build the session-state subsystem from `[session_state]` (#389).
    ///
    /// `None` when the section is absent. `backend = "postgres"` without a
    /// database pool, or whose `_system.session_state` table cannot be
    /// initialised, is a **boot refusal** — the alternative is a silent
    /// downgrade to the volatile in-memory backend, which is exactly the
    /// configured-but-unusable-backend defect class this program exists to
    /// close (the P21 rule).
    ///
    /// `#[doc(hidden)] pub`: the boot-refusal matrix is pinned by tests that
    /// must drive this seam directly (`Server::new` needs a bound listener).
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::ConfigError`] on an unsupported backend token, a
    /// missing pool, or a failed table initialisation.
    #[cfg(feature = "auth")]
    #[doc(hidden)]
    pub fn build_session_state(
        config: &ServerConfig,
        db_pool: Option<&sqlx::PgPool>,
    ) -> std::result::Result<Option<Arc<fraiseql_auth::session_state::SessionState>>, ServerError>
    {
        use fraiseql_auth::session_state::{
            InMemorySessionStateStore, PostgresSessionStateStore, SessionState, SessionStateBackend,
        };

        let Some(cfg) = config.session_state.as_ref() else {
            return Ok(None);
        };
        let backend = match cfg.backend.as_str() {
            "memory" => {
                tracing::warn!(
                    "[session_state] backend = \"memory\" is volatile — every thread is lost on \
                     restart. Use backend = \"postgres\" in production."
                );
                SessionStateBackend::InMemory(InMemorySessionStateStore::new())
            },
            "postgres" => {
                let pool = db_pool.cloned().ok_or_else(|| {
                    ServerError::ConfigError(
                        "[session_state] backend = \"postgres\" requires a database pool, and \
                         this server was constructed without one. Pass a PgPool to Server::new \
                         (the binary does this automatically when database_url is set), or use \
                         backend = \"memory\" for local development."
                            .to_string(),
                    )
                })?;
                // `_system.session_state` is a provisioning step: a server that cannot
                // create it refuses to serve rather than silently downgrade to the volatile
                // in-memory backend.
                let store = PostgresSessionStateStore::new(pool);
                info!("Session state enabled (postgres-backed, durable)");
                SessionStateBackend::Postgres(store)
            },
            // ServerConfig::validate() refuses unknown tokens before this runs;
            // kept as a hard error so this seam is safe to drive directly.
            other => {
                return Err(ServerError::ConfigError(format!(
                    "[session_state] backend = \"{other}\" is not supported — use \"memory\" or \
                     \"postgres\"."
                )));
            },
        };
        Ok(Some(Arc::new(SessionState::new(backend, cfg.default_ttl_secs))))
    }

    /// Spawn the periodic session-state eviction sweep into the server's [`JoinSet`].
    ///
    /// Expired entries are already invisible to reads; the sweep reclaims their
    /// storage at the configured cadence. Owned by `tasks` so graceful shutdown
    /// awaits its termination.
    #[cfg(feature = "auth")]
    pub(super) fn spawn_session_state_eviction(
        state: Option<&Arc<fraiseql_auth::session_state::SessionState>>,
        interval_secs: u64,
        tasks: &mut tokio::task::JoinSet<()>,
    ) {
        use std::time::Duration;

        use tokio::time::MissedTickBehavior;

        if let Some(state) = state {
            let state = Arc::clone(state);
            tasks.spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs.max(1)));
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
                ticker.tick().await; // skip the immediate first tick
                loop {
                    ticker.tick().await;
                    match state.evict_expired().await {
                        Ok(0) => {},
                        Ok(n) => tracing::debug!(evicted = n, "session-state eviction sweep"),
                        Err(e) => {
                            tracing::warn!(error = %e, "session-state eviction sweep failed");
                        },
                    }
                }
            });
        }
    }

    /// Build the social-login state from the compiled `[auth.social]` block
    /// (#368) — the trust-gated `multi_provider` flow, backed by
    /// Postgres-backed sessions and account linking.
    ///
    /// Fail-loud on every configured-but-unusable shape, in config-first order
    /// so DB-less misconfigurations surface before the pool requirement:
    /// missing `[auth_issuer]`, an unset provider `client_secret_env`, an
    /// invalid provider endpoint (SSRF-guarded), an unreachable Google
    /// discovery document, and finally a missing database pool.
    ///
    /// # Errors
    ///
    /// Returns [`ServerError::ConfigError`] naming the offending section for
    /// each of the shapes above.
    #[cfg(feature = "auth")]
    async fn build_social_state(
        social: &fraiseql_core::schema::SocialAuthConfig,
        issuer: Option<&crate::first_party::FirstPartyIssuer>,
        db_pool: Option<sqlx::PgPool>,
        tenant_claim: &str,
        lifetime: fraiseql_auth::SessionLifetime,
        session_cookies: Option<fraiseql_auth::SessionCookies>,
    ) -> Result<Arc<fraiseql_auth::MultiProviderAuthState>> {
        use fraiseql_auth::provider::OAuthProvider;
        use fraiseql_core::schema::SessionTransport;

        // The compiler runs the same check; this one covers a hand-written schema.
        let transport = if session_cookies.is_some() {
            SessionTransport::Cookie
        } else {
            SessionTransport::Json
        };
        social.check_transport(transport).map_err(ServerError::ConfigError)?;

        let issuer = issuer.ok_or_else(|| {
            ServerError::ConfigError(
                "[auth.social] requires [auth_issuer]: the OAuth callback mints sessions this \
                 server itself signs and validates. Add [auth_issuer] to the server config."
                    .to_string(),
            )
        })?;

        let read_secret = |provider: &str, env_name: &str| match std::env::var(env_name) {
            Ok(secret) if !secret.is_empty() => Ok(secret),
            found => Err(ServerError::ConfigError(format!(
                "[auth.social.{provider}] client_secret_env {env_name} is {}. The provider \
                 cannot exchange authorization codes without it — refusing to mount a login \
                 flow that can never complete.",
                if found.is_ok() {
                    "set but empty"
                } else {
                    "not set"
                }
            ))),
        };

        let mut providers: Vec<(&'static str, Arc<dyn OAuthProvider>)> = Vec::new();
        if let Some(g) = &social.google {
            let secret = read_secret("google", &g.client_secret_env)?;
            let issuer = g.discovery_url.as_deref().unwrap_or("https://accounts.google.com");
            let provider = fraiseql_auth::GoogleOAuth::with_issuer(
                g.client_id.clone(),
                secret,
                g.redirect_uri.clone(),
                issuer,
            )
            .await
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "[auth.social.google] provider construction failed (boot-time OIDC \
                     discovery against {issuer}): {e}"
                ))
            })?;
            providers.push(("google", Arc::new(provider)));
        }
        if let Some(g) = &social.github {
            let secret = read_secret("github", &g.client_secret_env)?;
            let provider = fraiseql_auth::GitHubOAuth::with_endpoints(
                g.client_id.clone(),
                secret,
                g.redirect_uri.clone(),
                g.base_url.clone().unwrap_or_else(|| "https://github.com".to_string()),
                g.api_base_url.clone().unwrap_or_else(|| "https://api.github.com".to_string()),
            )
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "[auth.social.github] provider construction failed: {e}"
                ))
            })?;
            providers.push(("github", Arc::new(provider)));
        }
        if let Some(a) = &social.apple {
            // Apple's client secret is a signed assertion, not a stored string,
            // so what the operator supplies is the `.p8` key itself — through
            // exactly one of the two sources. Naming both is ambiguous and
            // naming neither is unusable; both refuse rather than pick.
            let private_key = match (&a.private_key_env, &a.private_key_path) {
                (Some(env_name), None) => std::env::var(env_name).map_err(|_| {
                    ServerError::ConfigError(format!(
                        "[auth.social.apple] private_key_env {env_name} is not set. Apple's \
                         client secret is an ES256 assertion signed with the .p8 key — without \
                         it no authorization code can ever be exchanged."
                    ))
                })?,
                (None, Some(path)) => std::fs::read_to_string(path).map_err(|e| {
                    ServerError::ConfigError(format!(
                        "[auth.social.apple] cannot read private_key_path {path}: {e}"
                    ))
                })?,
                (Some(_), Some(_)) => {
                    return Err(ServerError::ConfigError(
                        "[auth.social.apple] names both private_key_env and private_key_path — \
                         set exactly one."
                            .to_string(),
                    ));
                },
                (None, None) => {
                    return Err(ServerError::ConfigError(
                        "[auth.social.apple] needs exactly one of private_key_env / \
                         private_key_path: the .p8 key is what signs the client-secret assertion."
                            .to_string(),
                    ));
                },
            };
            let provider = fraiseql_auth::AppleOAuth::with_base_url(
                a.client_id.clone(),
                a.team_id.clone(),
                a.key_id.clone(),
                private_key,
                a.redirect_uri.clone(),
                a.base_url.clone().unwrap_or_else(|| "https://appleid.apple.com".to_string()),
            )
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "[auth.social.apple] provider construction failed: {e}"
                ))
            })?;
            providers.push(("apple", Arc::new(provider)));
        }
        if let Some(d) = &social.discord {
            let secret = read_secret("discord", &d.client_secret_env)?;
            let provider = fraiseql_auth::DiscordOAuth::with_base_url(
                d.client_id.clone(),
                secret,
                d.redirect_uri.clone(),
                d.base_url.clone().unwrap_or_else(|| "https://discord.com".to_string()),
            )
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "[auth.social.discord] provider construction failed: {e}"
                ))
            })?;
            providers.push(("discord", Arc::new(provider)));
        }
        if let Some(f) = &social.facebook {
            let secret = read_secret("facebook", &f.client_secret_env)?;
            let provider = fraiseql_auth::FacebookOAuth::with_endpoints(
                f.client_id.clone(),
                secret,
                f.redirect_uri.clone(),
                f.base_url.clone().unwrap_or_else(|| "https://www.facebook.com".to_string()),
                f.graph_base_url
                    .clone()
                    .unwrap_or_else(|| "https://graph.facebook.com".to_string()),
                f.api_version.clone().unwrap_or_else(|| {
                    fraiseql_auth::providers::facebook::DEFAULT_API_VERSION.to_string()
                }),
            )
            .map_err(|e| {
                ServerError::ConfigError(format!(
                    "[auth.social.facebook] provider construction failed: {e}"
                ))
            })?;
            providers.push(("facebook", Arc::new(provider)));
        }
        if providers.is_empty() {
            // The CLI refuses this at compile time; belt-and-braces for
            // programmatically constructed schemas.
            return Err(ServerError::ConfigError(
                "[auth.social] is configured but names no provider".to_string(),
            ));
        }

        let pool = db_pool.ok_or_else(|| {
            ServerError::ConfigError(
                "[auth.social] requires [auth.database]: the callback mints Postgres-backed \
                 sessions and resolves accounts through the account store, both in schema \
                 `auth`, which first-party auth reaches through its own pool. Add \
                 [auth.database] with url_env naming that role's connection URL."
                    .to_string(),
            )
        })?;

        // Mint sessions with the claims the issuer's validator demands — defaults would
        // 401 on the first validated request.
        let session_store = Arc::new(crate::auth_local::minting_session_store(
            pool.clone(),
            issuer,
            tenant_claim,
            lifetime,
        ));
        let account_store = Arc::new(fraiseql_auth::PostgresAccountStore::new(pool));
        let state_store = Arc::new(fraiseql_auth::InMemoryStateStore::new());
        let mut state = fraiseql_auth::MultiProviderAuthState::new(state_store, session_store)
            .with_user_store(account_store)
            .with_redirect_uri_allowlist(social.redirect_uri_allowlist.clone())
            .with_session_cookies(session_cookies);
        let names: Vec<&str> = providers.iter().map(|(n, _)| *n).collect();
        for (name, provider) in providers {
            state.register_provider(name, provider);
        }
        info!(
            providers = ?names,
            allowlisted_redirects = social.redirect_uri_allowlist.len(),
            "Social login enabled (/auth/v1/authorize, /auth/v1/callback)"
        );
        Ok(Arc::new(state))
    }

    /// Set lifecycle hooks for `WebSocket` subscriptions.
    #[must_use]
    pub fn with_subscription_lifecycle(
        mut self,
        lifecycle: Arc<dyn crate::subscriptions::SubscriptionLifecycle>,
    ) -> Self {
        self.subscription_lifecycle = lifecycle;
        self
    }

    /// Set maximum subscriptions allowed per `WebSocket` connection.
    #[must_use]
    pub const fn with_max_subscriptions_per_connection(mut self, max: u32) -> Self {
        self.max_subscriptions_per_connection = Some(max);
        self
    }

    /// Attach the per-tenant executor factory used to provision tenants at
    /// runtime (`PUT /api/v1/admin/tenants/{key}`).
    ///
    /// Build it with
    /// [`make_executor_factory`](crate::tenancy::make_executor_factory) from the
    /// concrete adapter type (which must implement
    /// [`FromPoolConfig`](crate::tenancy::FromPoolConfig)). When the multi-tenant
    /// runtime is enabled (`[tenancy.runtime] enabled = true`), `build_app_state`
    /// installs it into `AppState`. Call this before `serve`.
    #[must_use]
    pub fn with_tenant_executor_factory(
        mut self,
        factory: crate::tenancy::TenantExecutorFactory,
    ) -> Self {
        self.tenant_executor_factory = Some(factory);
        self
    }

    /// Enable adaptive connection pool sizing.
    ///
    /// When `config.enabled` is `true`, the server will spawn a background
    /// polling task that samples pool metrics and recommends or applies resizes.
    ///
    /// # Errors
    ///
    /// Returns an error string if the configuration fails validation (e.g. `min >= max`).
    pub fn with_pool_tuning(
        mut self,
        config: crate::config::pool_tuning::PoolPressureMonitorConfig,
    ) -> std::result::Result<Self, String> {
        config.validate()?;
        self.pool_tuning_config = Some(config);
        Ok(self)
    }

    /// Attach a pre-built social-login state, replacing whatever the compiled
    /// `[auth.social]` block produced (#368).
    ///
    /// When set, the server mounts `GET /auth/v1/providers`,
    /// `GET /auth/v1/authorize` and `GET /auth/v1/callback` — the trust-gated
    /// `multi_provider` flow. Prefer configuring `[auth.social]` in
    /// `fraiseql.toml`; this hook exists for library embedders wiring custom
    /// providers.
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_social_login(
        mut self,
        social_login: Arc<crate::auth::MultiProviderAuthState>,
    ) -> Self {
        self.social_login = Some(social_login);
        self
    }

    /// Attach anonymous signup state to mount `POST /auth/v1/signup`.
    ///
    /// When set, any client can obtain a guest session without credentials.
    /// The returned `user_id` carries an `anon_` prefix and the session lasts
    /// 7 days.  Signups are rate-limited per client IP.
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_anon_signup(mut self, state: Arc<crate::auth::AnonSignupState>) -> Self {
        self.anon_signup_state = Some(state);
        self
    }

    /// Attach `TOTP` `MFA` state to mount the `/auth/v1/mfa/` endpoints.
    ///
    /// Mounts four routes:
    /// - `POST /auth/v1/mfa/enroll` — begin enrollment, returns `otpauth://` `URI`
    /// - `POST /auth/v1/mfa/confirm` — confirm enrollment with a live `TOTP` code
    /// - `POST /auth/v1/mfa/challenge` — issue a short-lived challenge token
    /// - `POST /auth/v1/mfa/verify` — verify code and issue session
    /// - `POST /auth/v1/mfa/unenroll` — remove `MFA` from an account
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn with_mfa(mut self, mfa_state: Arc<crate::auth::MfaRouteState>) -> Self {
        self.mfa_state = Some(mfa_state);
        self
    }

    /// Override the maximum allowed upload size for storage endpoints.
    ///
    /// Defaults to 100 `MiB`. Uploads exceeding this size are rejected with HTTP 413
    /// before the body is forwarded to the storage backend.
    #[must_use]
    pub const fn with_storage_max_upload_bytes(mut self, bytes: usize) -> Self {
        self.storage_max_upload_bytes = bytes;
        self
    }

    /// Attach a pre-built [`StorageState`](fraiseql_storage::StorageState) and
    /// mount the bucket-scoped `/storage/v1/*` routes (object upload/download/
    /// delete, list, presign) with per-bucket access policy and RLS.
    ///
    /// This is the **only** storage path. Until #813/#866 there was a second one
    /// — `with_storage`, mounting a metadata-less router with no per-object
    /// ownership — which duplicated the key validator and the Azure key encoder
    /// and carried its own copy of both defects. It has been removed; see the
    /// `### Breaking` note in the changelog.
    ///
    /// The attached backend also serves as the inbound-email attachment sink
    /// when `[mailbox]` names an `attachment_bucket`.
    ///
    /// Authentication is applied by `mount_storage_state`: a configured
    /// `storage_token` acts as an admin bearer and, when an OIDC validator is
    /// present, per-user tokens populate the request's `StorageUser` for RLS.
    #[must_use]
    pub fn with_storage_state(mut self, state: fraiseql_storage::StorageState) -> Self {
        self.storage_state = Some(state);
        self
    }

    /// Supply the compiled schema's `functions` section (#896).
    ///
    /// The functions subsystem is built from this value at serve time, on **both**
    /// entry points. Without it the server runs no functions — it no longer reaches
    /// behind the caller to read `config.schema_path`, which could name a different
    /// artifact than the schema the server is serving.
    ///
    /// `main.rs` fills it from `CompiledSchemaLoader::load_extended`, so an operator
    /// running the binary sees no change. A library caller that constructs a `Server`
    /// from a schema it loaded, transformed or hot-reloaded itself must pass the
    /// matching section here — which is the point: the two artifacts can no longer
    /// disagree by accident.
    #[cfg(feature = "functions-runtime")]
    #[must_use]
    pub fn with_functions_config(
        mut self,
        functions: Option<crate::schema::loader::FunctionsConfig>,
    ) -> Self {
        self.functions_config = functions;
        self.dispatches_after_writes = self.has_function_trigger(|trigger| {
            matches!(
                trigger,
                fraiseql_functions::triggers::ParsedTrigger::AfterMutation { .. }
                    | fraiseql_functions::triggers::ParsedTrigger::AfterCapture { .. }
            )
        });
        self
    }

    /// Install a pre-built token-revocation manager, replacing whatever the generic
    /// construction path produced.
    ///
    /// Used by the PostgreSQL runtime path to install the Postgres-backed store
    /// (#357): `revocation_manager_from_schema` defers the `postgres` backend because
    /// it needs a database connection, so `main.rs` builds it with
    /// `build_postgres_revocation_manager` and installs it here.
    #[must_use]
    pub fn with_revocation_manager(
        mut self,
        manager: Arc<crate::token_revocation::TokenRevocationManager>,
    ) -> Self {
        self.revocation_manager = Some(manager);
        self
    }

    /// The line the binary logs as it starts serving, naming the listeners it opens:
    /// Arrow Flight only when this server kept a Flight service to start.
    #[must_use]
    pub fn starting_message(&self) -> String {
        #[cfg(feature = "arrow")]
        let flight = self.flight_service.is_some();
        #[cfg(not(feature = "arrow"))]
        let flight = false;
        let listeners = if flight {
            "HTTP + Arrow Flight"
        } else {
            "HTTP only"
        };
        format!("FraiseQL Server {} starting ({listeners})", env!("CARGO_PKG_VERSION"))
    }

    /// Set secrets manager for the server.
    ///
    /// This allows attaching a secrets manager after server creation for credential management.
    #[cfg(feature = "secrets")]
    pub fn set_secrets_manager(&mut self, manager: Arc<crate::secrets_manager::SecretsManager>) {
        self.secrets_manager = Some(manager);
        info!("Secrets manager attached to server");
    }

    /// Serve MCP over stdio (stdin/stdout) instead of HTTP.
    ///
    /// This is used when `FRAISEQL_MCP_STDIO=1` is set.  The server reads JSON-RPC
    /// messages from stdin and writes responses to stdout, following the MCP stdio
    /// transport specification.
    ///
    /// # Errors
    ///
    /// Returns an error if MCP is not configured or the stdio transport fails.
    #[cfg(feature = "mcp")]
    pub async fn serve_mcp_stdio(mut self) -> Result<()> {
        use rmcp::ServiceExt;

        let mcp_cfg = self.mcp_config.clone().ok_or_else(|| {
            ServerError::ConfigError(
                "FRAISEQL_MCP_STDIO=1 but MCP is not configured. \
                 Add [mcp] enabled = true to fraiseql.toml and recompile the schema."
                    .into(),
            )
        })?;

        // Provisioned like every other entry point (#1332): without it no declared
        // function is loaded, so an MCP client's mutation skips its before-mutation
        // chain and fires no after-mutation function.
        let app_state = self.provisioned_app_state().await?;
        // The workers this transport's own requests need: async operations it submits,
        // the inbound dispatch sweep, and the storage quota sweep (an MCP write is
        // tenant-dispatched like an HTTP one, so a tenant over its storage quota is
        // refused here too, which needs the quota measured, #633).
        Box::pin(self.start_capabilities(&app_state, super::start::EntryPoint::McpStdio)).await?;

        // Built from the same `AppState` the HTTP mount uses (#858): stdio carries
        // no headers, but the tenant registry, the suspended-tenant gate and the
        // error sanitizer must apply on both transports, not just the one whose
        // construction path happened to be wired to them.
        // The same validator as the HTTP mount (#376 parity) — inert on stdio itself (no
        // per-request credentials there), but kept identical so the construction paths
        // cannot drift (#858's lesson).
        let validator =
            self.oidc_validator.clone().map(crate::mcp::handler::McpTokenValidator::Oidc);
        let service = crate::mcp::handler::FraiseQLMcpService::new(app_state, mcp_cfg)
            .with_token_validator(validator);
        // Same store as the HTTP transport (#967). stdio carries no
        // `mcp-session-id` header, so continuity resolves to none there — but the
        // construction paths stay identical rather than differing by omission,
        // which is #858's lesson about these two sites.
        #[cfg(feature = "auth")]
        let service = service.with_session_state(self.session_state.clone());

        info!("MCP stdio transport starting — reading from stdin, writing to stdout");

        let running = service
            .serve((tokio::io::stdin(), tokio::io::stdout()))
            .await
            .map_err(|e| ServerError::ConfigError(format!("MCP stdio init failed: {e}")))?;

        running
            .waiting()
            .await
            .map_err(|e| ServerError::ConfigError(format!("MCP stdio error: {e}")))?;

        Ok(())
    }
}

/// Builder methods for the REST **write** surface.
///
/// This block used to be bounded on the write capability, which is what kept the write
/// routes off a read-only adapter. The bound has nowhere left to sit: `Server` no
/// longer names the adapter type, so there is no `A` to constrain here. What stands in
/// its place is not a compile error at this call site — it is a refusal underneath
/// every write path. The executor holds a write handle only when a constructor bounded
/// on `Writer` built it, and no dispatch can happen without that handle. Mounting these routes over
/// a read-only executor therefore mounts routes that refuse, naming both gates, rather than routes
/// that could not be mounted.
#[cfg(feature = "rest")]
impl Server {
    /// Mount the REST **write** surface — `POST`/`PUT`/`PATCH`/`DELETE` on derived
    /// resources, plus the collection-level bulk update and delete routes.
    ///
    /// Without this call the server mounts `rest_query_router`, which serves reads and
    /// SSE only. That was the shipped state for two releases: `rest_router` had no
    /// production caller at all while the served `OpenAPI` document advertised every
    /// write path, so a client that followed the published contract received `405`
    /// (fraiseql/fraiseql#865, a regression of #227).
    ///
    /// Call it from the boot path, before `serve`. Mounting it over an executor built
    /// by [`Executor::read_only`](fraiseql_core::runtime::Executor::read_only) — the
    /// entry for `FraiseWireAdapter` and any other adapter that is not a `Writer` — is not
    /// an error: the routes mount and every one of them
    /// refuses at dispatch, because the executor holds no write handle to give them.
    ///
    /// The router still passes through `Server::attach_auth` at the shared mount site,
    /// so enabling writes cannot accidentally place them on an unauthenticated
    /// transport (#812).
    #[must_use]
    pub fn with_rest_write_surface(mut self) -> Self {
        self.rest_router_builder = Some(Arc::new(crate::routes::rest::rest_router));
        self
    }
}
