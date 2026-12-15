//! HTTP server implementation.

use std::sync::Arc;

#[cfg(feature = "arrow")]
use fraiseql_arrow::FraiseQLFlightService;
use fraiseql_core::{
    runtime::{Executor, SubscriptionManager},
    security::OidcValidator,
};
#[cfg(feature = "observers")]
use {
    crate::observers::{ObserverRuntime, ObserverRuntimeConfig},
    tokio::sync::RwLock,
};

#[cfg(feature = "auth")]
use crate::routes::{AuthMeState, AuthPkceState, auth_callback, auth_me, auth_start};
use crate::{
    Result, ServerError,
    middleware::{
        BearerAuthState, OidcAuthState, RateLimiter, admin_auth_middleware, bearer_auth_middleware,
        metrics_middleware, oidc_auth_middleware, require_json_content_type,
        required_auth_middleware, trace_layer,
    },
    routes::{
        PlaygroundState, SubscriptionState, api, graphql_get_handler, graphql_handler,
        health_handler, introspection_handler, liveness_handler, metrics_handler,
        metrics_json_handler, playground_handler, readiness_handler, subscription_handler,
    },
    server_config::ServerConfig,
    tls::TlsSetup,
};

mod bound;
mod builder;
pub use bound::BoundAddresses;
pub(crate) mod cache_feed;
pub(crate) mod capabilities;
#[cfg(not(feature = "auth"))]
pub(crate) mod enrichment_without_auth;
mod extensions;
#[cfg(feature = "functions-runtime")]
mod functions_setup;
pub(crate) mod initialization;
mod lifecycle;
pub(crate) mod mount_ledger;
mod notify_session;
pub mod pools;
pub(crate) mod provision;
mod routing;
pub(crate) mod schema_gates;
mod start;
pub(crate) mod tviews_feed;

#[cfg(test)]
#[path = "admin_cache_vocabulary_tests.rs"]
mod admin_cache_vocabulary_tests;
#[cfg(all(test, feature = "functions-runtime"))]
mod after_mutation_wiring_tests;
#[cfg(test)]
#[path = "bucket_cap_tests.rs"]
mod bucket_cap_tests;
#[cfg(test)]
#[path = "cache_cross_instance_pg_tests.rs"]
mod cache_cross_instance_pg_tests;
#[cfg(test)]
#[path = "cache_tviews_feed_pg_tests.rs"]
mod cache_tviews_feed_pg_tests;
#[cfg(test)]
#[path = "cache_wiring_tests.rs"]
mod cache_wiring_tests;
#[cfg(all(test, feature = "observers"))]
mod declared_observer_env_tests;
#[cfg(all(test, feature = "observers"))]
mod entry_point_parity_tests;
#[cfg(all(test, feature = "arrow"))]
mod flight_secret_tests;
#[cfg(all(test, feature = "auth"))]
#[path = "handler_budget_tests.rs"]
mod handler_budget_tests;
#[cfg(test)]
mod health_capabilities_tests;
mod hmac_secret;
#[cfg(test)]
#[path = "hmac_secret_tests.rs"]
mod hmac_secret_tests;
#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod provision_boot_locks_tests;
#[cfg(test)]
mod provision_tests;
#[cfg(test)]
mod rbac_mount_tests;
#[cfg(test)]
#[path = "require_redis_tests.rs"]
mod require_redis_tests;
#[cfg(test)]
mod scim_mount_tests;
#[cfg(test)]
mod service_sdl_wiring_tests;
#[cfg(all(test, feature = "auth"))]
#[path = "state_encryption_boot_tests.rs"]
mod state_encryption_boot_tests;
#[cfg(test)]
mod storage_quota_sweep_tests;
#[cfg(test)]
mod transport_refusal_matrix_tests;
#[cfg(test)]
mod trusted_documents_boot_tests;

#[cfg(test)]
mod routing_tests;

#[cfg(test)]
mod tests;

/// Builds the REST router for a server whose adapter supports mutations.
///
/// The arguments mirror [`rest_router`](crate::routes::rest::rest_router):
/// `(app state, compression enabled, auth layer attached)`.
///
/// This exists as a stored closure rather than a direct call because
/// `SupportsMutations` is not — and must not become — a bound on `Server`'s
/// lifecycle: adding it would lock read-only adapters such as `FraiseWireAdapter`
/// out of every deployment. The closure is installed from the one
/// place where the concrete adapter is known to support mutations (the binary's boot
/// path), which is the same idiom as
/// [`tenant_executor_factory`](Server::with_tenant_executor_factory).
#[cfg(feature = "rest")]
pub(super) type RestRouterBuilder = Arc<
    dyn Fn(
            &crate::routes::graphql::AppState,
            &crate::routes::rest::RestMountConfig,
        ) -> Option<axum::Router>
        + Send
        + Sync,
>;

/// FraiseQL HTTP Server.
///
/// `Server` names no adapter type. It is handed an adapter by its constructor, which
/// passes it straight to the executor and keeps nothing typed: swapping backends and
/// injecting mocks in tests is a choice made at construction, not a parameter the
/// server and its nine state types carry around. What the server holds afterwards is
/// an `Executor`, whose surface is the only way to the database.
///
/// # Database pools
///
/// Besides the `DatabaseAdapter` the executor runs application queries on, a server
/// takes PostgreSQL pools ([`ServerPools`](pools::ServerPools)): the
/// **application pool**, which the RBAC API, SCIM, tenant admin tokens, API keys, async
/// operations, the `postgres` session-state backend, sources, inbound and the observer
/// management API run on, and, with the `observers` feature, the **observer pool** the
/// observer runtime runs on. Passing `Some(pg_pool)` to `Server::new` puts one pool in
/// both roles; passing `None` leaves every pool-backed capability off (a section that
/// needs one refuses the boot, naming it).
pub struct Server {
    pub(super) config: ServerConfig,
    pub(super) executor: Arc<Executor>,
    pub(super) subscription_manager: Arc<SubscriptionManager>,
    pub(super) subscription_lifecycle: Arc<dyn crate::subscriptions::SubscriptionLifecycle>,
    /// #571: drain signal for live `WebSocket` subscription connections. Flipped to
    /// `true` when graceful shutdown begins; every connection then sends a
    /// `Complete` frame per active operation and closes with 1001 (Going Away),
    /// so a rolling deploy ends streams cleanly instead of aborting them.
    pub(super) subscription_drain: Arc<tokio::sync::watch::Sender<bool>>,
    pub(super) max_subscriptions_per_connection: Option<u32>,
    /// The `/ws` connections open now, by principal, tenant and client address, against
    /// the `[subscriptions]` bounds.
    pub(super) subscription_connections: Arc<crate::subscriptions::OpenConnections>,
    /// How `/ws` reads an unauthenticated client's address, with the rate limit's proxy
    /// trust.
    pub(super) client_address: crate::middleware::ClientAddress,
    pub(super) oidc_validator: Option<Arc<OidcValidator>>,
    /// The first-party issuer (`[auth_issuer]`, #1964): the ring every minted session
    /// is signed with. Its first read runs once the tables are provisioned, and it
    /// rotates, sweeps and re-reads on
    /// [`first_party::TICK_INTERVAL`](crate::first_party::TICK_INTERVAL).
    #[cfg(feature = "auth")]
    pub(super) first_party: Option<Arc<crate::first_party::FirstPartyIssuer>>,
    pub(super) rate_limiter: Option<Arc<RateLimiter>>,
    #[cfg(feature = "secrets")]
    pub(super) secrets_manager: Option<Arc<crate::secrets_manager::SecretsManager>>,
    #[cfg(feature = "federation")]
    pub(super) circuit_breaker:
        Option<Arc<crate::federation::circuit_breaker::FederationCircuitBreakerManager>>,
    pub(super) error_sanitizer: Arc<crate::config::error_sanitization::ErrorSanitizer>,
    #[cfg(feature = "auth")]
    pub(super) state_encryption: Option<Arc<crate::auth::state_encryption::StateEncryptionService>>,
    #[cfg(feature = "auth")]
    pub(super) pkce_store: Option<Arc<crate::auth::PkceStateStore>>,
    #[cfg(feature = "auth")]
    pub(super) oidc_server_client: Option<Arc<crate::auth::OidcServerClient>>,
    /// Social-login state (#368) — the trust-gated `multi_provider` flow.
    ///
    /// When `Some`, the server mounts `GET /auth/v1/providers`,
    /// `GET /auth/v1/authorize` and `GET /auth/v1/callback`. Built from the
    /// compiled `[auth.social]` block in `from_executor`; library embedders
    /// may override via [`Server::with_social_login`].
    #[cfg(feature = "auth")]
    pub(super) social_login: Option<Arc<crate::auth::MultiProviderAuthState>>,
    /// Anonymous session signup state.
    ///
    /// When `Some`, mounts `POST /auth/v1/signup`. Built from the compiled `[auth.local]`
    /// block in `from_executor`.
    #[cfg(feature = "auth")]
    pub(super) anon_signup_state: Option<Arc<crate::auth::AnonSignupState>>,
    /// `TOTP` `MFA` route state (`[auth.local] mfa = true`, #367).
    ///
    /// When `Some`, the server mounts the four `MFA` endpoints under
    /// `/auth/v1/mfa/`, backed by the Postgres enrollment store.
    #[cfg(feature = "auth")]
    pub(super) mfa_state: Option<Arc<crate::auth::MfaRouteState>>,
    /// Email `OTP` / magic-link route state (`[auth.local] otp = true`, #367).
    ///
    /// When `Some`, mounts `POST /auth/v1/otp` and `POST /auth/v1/verify`.
    #[cfg(feature = "auth")]
    pub(super) otp_state: Option<Arc<crate::auth::OtpRouteState>>,
    /// Local email+password route state (`[auth.local] password = true`, #367).
    ///
    /// When `Some`, mounts `/auth/v1/password/{signup,login,reset,reset/confirm}`.
    #[cfg(feature = "auth")]
    pub(super) local_password_state: Option<Arc<crate::auth::LocalPasswordRouteState>>,
    /// Email-verification route state (`[auth.local] email_verification = true`, #945).
    ///
    /// When `Some`, mounts the authenticated `/auth/v1/email/verify/{start,confirm}`
    /// pair.
    #[cfg(feature = "auth")]
    pub(super) email_verification_state: Option<Arc<crate::auth::EmailVerificationRouteState>>,
    /// Session-state subsystem (#389) — present when `[session_state]` is
    /// configured. The lifecycle spawns its periodic eviction sweep; the MCP
    /// session-continuity binding is its per-request consumer.
    #[cfg(feature = "auth")]
    pub(super) session_state: Option<Arc<fraiseql_auth::session_state::SessionState>>,
    /// The store behind `POST /auth/v1/session/{refresh,logout}` (#1853): present only when
    /// `[auth.session] absolute_ttl_secs` opts in to refresh.
    #[cfg(feature = "auth")]
    pub(super) session_routes_store: Option<Arc<fraiseql_auth::PostgresSessionStore>>,
    /// Cookie transport (`[auth.session] transport = "cookie"`, #1856): the session
    /// routes read and set the cookies, and the session layer reads the access cookie on the
    /// mounts that refuse a non-`JSON` body. `None` in the default `json` transport.
    #[cfg(feature = "auth")]
    pub(super) session_cookies: Option<fraiseql_auth::SessionCookies>,
    /// Async-operations subsystem (#391) — present when `[async_operations]`
    /// is configured. `mount_extensions` mounts the HTTP surface and the
    /// lifecycle spawns the worker pool.
    pub(super) async_operations: Option<crate::async_operations::AsyncOperationsRuntime>,
    pub(super) api_key_authenticator: Option<Arc<crate::api_key::ApiKeyAuthenticator>>,
    /// SAML SP state (#381) — present when `[saml]` is configured on an
    /// `auth-saml` build; `mount_auth_routes` mounts the login/ACS routes.
    #[cfg(feature = "auth-saml")]
    pub(super) saml_state: Option<fraiseql_auth::saml::SamlAuthState>,
    pub(super) service_account_authenticator:
        Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    // Reason: only read inside #[cfg(feature = "auth")] blocks in routing.rs
    #[allow(dead_code)] // Reason: field kept for API completeness; may be used in future features
    pub(super) revocation_manager: Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    pub(super) apq_store: Option<fraiseql_core::apq::ArcApqStorage>,
    pub(super) trusted_docs: Option<Arc<crate::trusted_documents::TrustedDocumentStore>>,

    #[cfg(feature = "observers")]
    pub(super) observer_runtime: Option<Arc<RwLock<ObserverRuntime>>>,

    /// Multi-consumer fan-out of the entity events the observer runtime forwards
    /// (#1309). Created here, at the one place that knows whether the runtime will
    /// exist, because two unrelated consumers must hold the SAME channel: `serve`
    /// gives it to the `EventBridge` that publishes into it, and `build_router` gives
    /// it to `AppState` so the REST `/{resource}/stream` mount can read from it.
    /// `None` when no observer runtime is configured — there is then no producer, and
    /// a fan-out nothing publishes to is exactly the silent-but-healthy stream #873.4
    /// removed from that endpoint.
    #[cfg(feature = "observers")]
    pub(super) entity_event_fanout: Option<crate::subscriptions::EntityEventFanout>,

    /// Reads back what `/{resource}/stream` delivered, for a client reconnecting with
    /// `Last-Event-ID` (#1310). Derived at construction from the observer runtime,
    /// which is the only thing that knows whether its events passed through the local
    /// dispatch ledger; `None` leaves the endpoint refusing resumption, honestly.
    #[cfg(feature = "observers")]
    pub(super) stream_replay:
        Option<std::sync::Arc<fraiseql_observers::listener::ChangeLogReplayReader>>,

    /// The pools the server was constructed with. Read through
    /// [`Self::application_pool`] and [`Self::observer_pool`], never the field.
    pub(super) pools: pools::ServerPools,

    /// Tenant admin credentials (#1089): `Some` when `admin_token` is set and the server has a
    /// database pool.
    pub(super) admin_tokens: Option<std::sync::Arc<crate::api::PgAdminTokenStore>>,

    /// The tenant registry (#1637): `Some` when `[tenancy.persistence]` is enabled and the
    /// server has a control pool.
    pub(super) tenant_store: Option<std::sync::Arc<crate::tenancy::pg_store::PgTenantStore>>,

    /// What a stored tenant's `connection_ref` resolves through (#1637): set at provisioning,
    /// from the secrets manager, when there is a tenant registry.
    #[cfg(feature = "secrets")]
    pub(super) tenant_secrets:
        Option<std::sync::Arc<crate::tenancy::credentials::TenantSecretResolver>>,

    /// The one per-client failure budget against the admin credentials (#1760): every admin
    /// router's auth state holds a handle to it, so a client refused on one is refused on
    /// all. Each router used to build its own, which gave a client the configured
    /// `admin_auth_max_failures` once per router.
    pub(super) admin_failure_limiter: crate::middleware::auth::FailureLimiter,

    /// The role-assignment store (#1632): one instance for the RBAC API, SCIM group sync
    /// and the request-path reader, so a write flushes the cache the reader serves from.
    /// Present when one of those writers can mount.
    pub(super) rbac: Option<std::sync::Arc<crate::api::rbac_management::db_backend::RbacDbBackend>>,

    /// Outbound CDC drains built at construction (#382), spawned onto the
    /// task set at serve time. Built in the builder — where the pool is in
    /// scope unconditionally — so a broken `[cdc_outbound]` refuses to boot
    /// at `Server::new`, not at first request.
    #[cfg(feature = "cdc-outbound")]
    pub(super) cdc_drains: Vec<crate::cdc_outbound::SinkDrain>,

    /// The `[webhooks.*]` routes, **built and validated at boot** (#1321).
    ///
    /// Built in the builder, where a refused configuration can still stop the boot,
    /// and carried here so the mount serves exactly what was validated. The mount
    /// used to build its own set from the same `config.webhooks`: pure, so the two
    /// agreed, but only because they were written to — and a construction that can
    /// fail at mount time has nowhere to report it, since the router is assembled
    /// infallibly.
    #[cfg(feature = "inbound")]
    pub(super) webhook_routes: crate::inbound::WebhookRoutes,

    /// The `[subscription_kafka]` mirror, built at boot and started with the task set.
    ///
    /// Built early — where a refused endpoint can still stop the boot — rather than at
    /// `run`, because a server already serving traffic cannot refuse anything (#1102).
    #[cfg(feature = "subscription-kafka")]
    pub(super) subscription_kafka: Option<crate::subscription_kafka::SubscriptionKafkaMirror>,

    /// PostgreSQL pool for claims enrichment queries (independent of observers).
    #[cfg(feature = "auth")]
    #[allow(dead_code)] // Reason: read by enrichment routing code (ported in sub-phase 4e)
    pub(super) enrichment_pool: Option<sqlx::PgPool>,

    /// First-party auth's pool (`[auth.database]`): the one pool that reads and
    /// writes schema `auth`. `None` when no auth surface is configured.
    #[cfg(feature = "auth")]
    pub(crate) auth_pool: Option<sqlx::PgPool>,

    #[cfg(feature = "arrow")]
    pub(super) flight_service: Option<FraiseQLFlightService>,

    /// Flight was not kept for want of a non-empty session secret: it is still a
    /// capability this server runs, reported not started.
    #[cfg(feature = "arrow")]
    pub(super) flight_without_secret: bool,

    /// The address the HTTP listener bound, set once when it binds. Shared, as
    /// `flight_bound_addr` is.
    pub(super) http_bound_addr: Arc<std::sync::OnceLock<std::net::SocketAddr>>,

    /// The address the Arrow Flight service bound, set once when it starts; empty while it
    /// has not, and on an entry point that serves no Flight. Shared, so a caller holding it
    /// reads what the running server bound rather than probing a port.
    #[cfg(feature = "arrow")]
    pub(super) flight_bound_addr: Arc<std::sync::OnceLock<std::net::SocketAddr>>,

    /// The deployment this server's boot guards were judged against, read once at
    /// construction so a later guard cannot answer differently.
    // Reason: read after construction only by the observer runtime's start.
    #[cfg_attr(not(feature = "observers"), allow(dead_code))]
    pub(crate) deployment: fraiseql_guard::deployment::Deployment,

    #[cfg(feature = "mcp")]
    pub(super) mcp_config: Option<fraiseql_core::schema::McpConfig>,

    /// Pre-built storage state for mounting storage routes.
    ///
    /// Populated during server construction when `[storage]` is configured and
    /// a PostgreSQL pool is available for metadata tracking.
    pub(super) storage_state: Option<fraiseql_storage::StorageState>,

    /// Before-mutation function-dispatch hooks, prepared at serve time from the
    /// compiled schema's functions config (modules loaded, runtimes registered,
    /// `send_email` wiring attached). When `Some`, `build_app_state` attaches them
    /// so after:mutation functions fire. `None` when no functions are declared or
    /// the `functions-runtime` feature is off.
    #[cfg(feature = "functions-runtime")]
    pub(super) functions_hooks: Option<Arc<crate::subsystems::BeforeMutationHooks>>,

    /// The after-mutation observer installed on the executor alongside the hooks (#1340,
    /// #1440). Held here so the serve path can give it the `AppState`'s executor handle,
    /// which its functions' query bridge runs against.
    #[cfg(feature = "functions-runtime")]
    pub(super) after_mutation_observer:
        Option<Arc<crate::routes::after_mutation::FunctionDispatchObserver>>,

    /// The compiled schema's `functions` section, supplied by whoever built this
    /// server (#896).
    ///
    /// `prepare_functions_runtime` used to re-read it from `config.schema_path`
    /// instead — so the functions subsystem could be configured from a *different*
    /// artifact than the one serving queries (an older revision, or a file the
    /// process's CWD resolved elsewhere), with nothing checking the two matched. It
    /// also meant the step could only run where a file existed, which is why it sat
    /// on `serve_with_shutdown` alone and `serve_on_listener` mounted no functions at
    /// all. Carried here, both entry points provision from the same value.
    ///
    /// `None` means no functions — the schema declared none, or the caller supplied
    /// none. Every constructor fills it from the `Artifact` it is given.
    #[cfg(feature = "functions-runtime")]
    pub(super) functions_config: Option<crate::schema::loader::FunctionsConfig>,

    /// Whether a function runs after a mutation or a captured change (#1628), read when the
    /// functions section is set: [`prepare_functions_runtime`](Self::prepare_functions_runtime)
    /// takes that section, and the ledger's binding and sweep are decided after it does.
    #[cfg(feature = "functions-runtime")]
    pub(super) dispatches_after_writes: bool,

    /// Factory for building per-tenant executors at registration time.
    ///
    /// Set by the binary's PostgreSQL boot path (where the concrete adapter
    /// implements [`FromPoolConfig`](crate::tenancy::FromPoolConfig)) via
    /// [`Server::with_tenant_executor_factory`]. When the multi-tenant runtime is
    /// enabled, `build_app_state` installs it into `AppState` so
    /// `PUT /api/v1/admin/tenants/{key}` can provision tenants. `None` leaves
    /// runtime provisioning unavailable (dispatch to pre-registered tenants still
    /// works).
    pub(super) tenant_executor_factory: Option<crate::tenancy::TenantExecutorFactory>,

    /// Builds the REST router *including its write half* (POST/PUT/PATCH/DELETE and
    /// the collection-level bulk routes).
    ///
    /// Set by [`build_server`](crate::build_server), via
    /// [`Server::with_rest_write_surface`], on every server it builds. `None` — what the
    /// crate's own constructors leave — mounts only the read-only `rest_query_router`.
    ///
    /// `mount_extensions` chooses between this and `rest_query_router` at the single
    /// REST mount site, so both routers pass through the same
    /// [`attach_auth`](Server::attach_auth) call. Mounting writes on a router that
    /// bypassed that call would put the whole write surface behind no authentication
    /// (#812).
    #[cfg(feature = "rest")]
    pub(super) rest_router_builder: Option<RestRouterBuilder>,

    /// Pool pressure monitoring configuration (loaded from `[pool_tuning]` in `fraiseql.toml`).
    pub(super) pool_tuning_config: Option<crate::config::pool_tuning::PoolPressureMonitorConfig>,

    /// Whether the adapter-level query result cache (`CachedDatabaseAdapter`) is active.
    ///
    /// Set to `true` when `ServerConfig::cache_enabled = true` and the server was built
    /// with `Server::new` or `Server::with_relay_pagination`.
    pub(super) adapter_cache_enabled: bool,

    /// The result cache's feed to every other server, started when the server serves
    /// (#1577). `None` unless `cache_cross_instance = "notify"` and the cache is on.
    pub(super) cache_feed: Option<cache_feed::CacheFeedParts>,

    /// The result cache's listener on `pg_tviews`' change feed, started when the server
    /// serves (#1589). `None` unless the cache is on and the database publishes rows.
    pub(super) tviews_feed: Option<fraiseql_core::cache::tviews_feed::TviewsListener>,

    /// Shared usage aggregator — written by [`MutationAuditLayer`] and read by
    /// the `GET /api/v1/admin/usage` endpoint via [`AppState::usage`].
    ///
    /// [`MutationAuditLayer`]: crate::usage::layer::MutationAuditLayer
    /// [`AppState::usage`]: crate::routes::graphql::AppState::usage
    pub(super) usage: Arc<crate::usage::aggregator::UsageAggregator>,

    /// Background lifecycle tasks owned by the server.
    ///
    /// Long-running tasks spawned during server construction or `serve_with_shutdown`
    /// (e.g. SIGUSR1 schema reload, PKCE state cleanup, trusted-documents manifest
    /// reload, usage persistence flush, Arrow Flight gRPC server) are tracked on
    /// this [`tokio::task::JoinSet`]. On graceful shutdown the server aborts and
    /// awaits the set so per-process state is not abandoned mid-flight.
    pub(super) tasks: tokio::task::JoinSet<()>,

    /// What the start loop started, read by `/health`.
    pub(super) capability_starts: Arc<crate::capability::CapabilityStarts>,

    /// Every router `build_router` mounted, and what admits a caller on it.
    pub(super) mounts: mount_ledger::MountLedger,

    /// The usage flush interval, once provisioning has loaded the persisted counters; the
    /// flush loop starts with the other provisioned tasks.
    pub(super) usage_flush_interval: Option<std::time::Duration>,
}
