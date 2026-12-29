//! Tenant pool creation and executor construction.
//!
//! Provides [`TenantPoolConfig`] and [`create_tenant_executor`] to build a
//! fully-formed `Executor` from a compiled schema JSON string and database
//! connection configuration. Used by the management API to register
//! tenants at runtime.

use std::sync::Arc;

use fraiseql_core::{
    cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
    db::{
        postgres::{
            PoolPrewarmConfig, PostgresAdapter, PostgresTlsConfig, ReadReplicaPolicy, SearchPath,
        },
        traits::{DatabaseAdapter, Writer},
    },
    runtime::Executor,
    schema::{CompiledSchema, TenancyMode},
};
use fraiseql_error::{FraiseQLError, Result};
use serde::Deserialize;
use tracing::info;

use super::schema_isolation;

/// Connection configuration for a tenant database pool.
#[derive(Clone, Deserialize)]
pub struct TenantPoolConfig {
    /// Database connection string (e.g. `postgres://user:pass@host:5432/db`).
    pub connection_string:    String,
    /// Maximum number of connections in the pool.
    #[serde(default = "default_max_connections")]
    pub max_connections:      u32,
    /// Connection timeout in seconds.
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs: u64,
    /// Idle connection timeout in seconds.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs:    u64,
    /// Schema isolation for this tenant, derived from the compiled schema's
    /// tenancy mode and the tenant key — never supplied by the caller.
    ///
    /// `#[serde(skip)]` is load-bearing: this field is the isolation boundary, and
    /// the struct is deserialised straight from an admin-API request body. Letting
    /// a registration request name its own search path would let a caller point a
    /// tenant at another tenant's schema.
    ///
    /// [`create_tenant_executor`] populates it before the adapter is built, so an
    /// adapter cannot exist in a state where the isolation "has not been applied
    /// yet" — the defect the removed `configure_search_path` used to have (#809).
    #[serde(skip)]
    pub search_path:          Option<SearchPath>,
    /// Transport security for this tenant's connections, inherited from the
    /// server's `[database_tls]` settings — never supplied by the caller.
    ///
    /// `#[serde(skip)]` for the same reason as [`search_path`](Self::search_path):
    /// the struct is deserialised straight from an admin-API request body, so an
    /// attacker-controlled registration could otherwise send
    /// `{"tls": {"mode": "disable"}}` and downgrade its own tenant's database
    /// traffic to cleartext — turning a server-wide `verify-full` into a
    /// per-tenant opt-out. [`create_tenant_executor`] populates it from the
    /// server configuration before the adapter is built.
    #[serde(skip)]
    pub tls:                  PostgresTlsConfig,

    /// pgvector scan behaviour for this tenant's connections, inherited from the
    /// server's settings — never supplied by the caller (#1116).
    ///
    /// `#[serde(skip)]` for the same reason as [`tls`](Self::tls): the struct is
    /// deserialised straight from an admin-API request body, and a registration
    /// that could send `{"vector_scan": {"hnsw": "off"}}` would be opting its own
    /// tenant back into filtered searches that silently return fewer rows than
    /// asked for. [`create_tenant_executor`] populates it from the server
    /// configuration before the adapter is built.
    #[serde(skip)]
    pub vector_scan: fraiseql_core::db::postgres::VectorScanConfig,

    /// How often a mutation's transaction runs when PostgreSQL aborts it, inherited from
    /// the server's `[transaction_retry]` — never supplied by the caller (#1879).
    ///
    /// `#[serde(skip)]` for the same reason as [`tls`](Self::tls): whether a tenant's
    /// function bodies may run twice is the operator's answer, not the registration
    /// payload's.
    #[serde(skip)]
    pub transaction_retry: fraiseql_core::db::postgres::TransactionRetry,

    /// Read-replica URLs for this tenant, or empty for a primary-only tenant
    /// (#957).
    ///
    /// Caller-supplied, unlike [`search_path`](Self::search_path) and
    /// [`tls`](Self::tls): a replica URL is topology, of exactly the same kind as
    /// [`connection_string`](Self::connection_string), and a registration that
    /// names its own primary is already naming its own database. What a
    /// registration may **not** choose is how routing behaves — see
    /// [`read_replica_policy`](Self::read_replica_policy).
    ///
    /// Every replica pool is built from this same struct, so a schema-isolated
    /// tenant's `search_path` and the server's `[database_tls]` apply to its
    /// replicas too (#809 generalised).
    #[serde(default)]
    pub read_replica_urls: Vec<String>,

    /// How replica routing behaves for this tenant — pin window, staleness
    /// budget, probe cadence (#957).
    ///
    /// `#[serde(skip)]` for the same reason as [`tls`](Self::tls): this is the
    /// operator's policy, and a registration body that could send its own
    /// `max_lag` would be deciding how stale its own reads may be against a
    /// server whose operator already decided. `make_executor_factory` populates
    /// it from `ServerConfig::read_replica_policy()`, the same seam the server's
    /// own pool uses.
    #[serde(skip)]
    pub read_replica_policy: ReadReplicaPolicy,
}

impl std::fmt::Debug for TenantPoolConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("TenantPoolConfig");
        s.field("connection_string", &fraiseql_guard::redact::Url(&self.connection_string));
        s.field("max_connections", &self.max_connections);
        s.field("connect_timeout_secs", &self.connect_timeout_secs);
        s.field("idle_timeout_secs", &self.idle_timeout_secs);
        s.field("search_path", &self.search_path);
        s.field("tls", &self.tls);
        s.field("vector_scan", &self.vector_scan);
        s.field("transaction_retry", &self.transaction_retry);
        s.field(
            "read_replica_urls",
            &self
                .read_replica_urls
                .iter()
                .map(String::as_str)
                .map(fraiseql_guard::redact::Url)
                .collect::<Vec<_>>(),
        );
        s.field("read_replica_policy", &self.read_replica_policy);
        s.finish()
    }
}

pub(super) const fn default_max_connections() -> u32 {
    10
}
pub(super) const fn default_connect_timeout() -> u64 {
    5
}
pub(super) const fn default_idle_timeout() -> u64 {
    300
}

/// Trait for database adapters that can be created from a connection string.
///
/// Implemented by adapters that support dynamic pool creation at runtime
/// (as opposed to static initialization at server startup).
#[async_trait::async_trait]
pub trait FromPoolConfig: DatabaseAdapter + Sized {
    /// Create a new adapter from connection configuration.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::ConnectionPool` or `FraiseQLError::Database`
    /// if the connection cannot be established.
    async fn from_pool_config(config: &TenantPoolConfig) -> Result<Self>;
}

#[async_trait::async_trait]
impl FromPoolConfig for PostgresAdapter {
    async fn from_pool_config(config: &TenantPoolConfig) -> Result<Self> {
        Self::with_pool_config(
            &config.connection_string,
            PoolPrewarmConfig {
                // Per-tenant pools are created on demand at registration; don't eagerly
                // pre-warm (min_size = 0). `with_pool_config` still opens one connection
                // for the startup health check, validating the connection string.
                min_size: 0,
                // Reason: `max_connections` is a small operator-set pool bound; usize is
                // at least 32-bit on every supported target, so the cast cannot truncate.
                #[allow(clippy::cast_possible_truncation)]
                max_size: config.max_connections as usize,
                timeout_secs: Some(config.connect_timeout_secs),
                search_path: config.search_path.clone(),
                tls: config.tls.clone(),
                // The tenant names its replicas; the operator's policy decides how
                // they are routed to (#957). Both halves land in the SAME
                // PoolPrewarmConfig as the primary, so a schema-isolated tenant's
                // search path and the server's TLS settings reach its replica pools
                // too — isolation is a property of how every pool's connections are
                // made, not of which pool a statement happens to use.
                read_replicas: config
                    .read_replica_policy
                    .with_urls(config.read_replica_urls.clone()),
                // Derived per tenant from that tenant's own `max_connections`
                // (#958): the bound protects the pool it is a fraction of, and a
                // tenant with four connections and a server with two hundred want
                // different absolute numbers for the same reason.
                max_streaming_reads: None,
                // Inherited from the server, like `tls` and unlike `read_replica_urls`
                // (#1116). A tenant that registered its own would be choosing how
                // complete its own similarity searches are, and the value is not a
                // property of the tenant's topology; it is the operator's answer to
                // "may a filtered ANN search return fewer rows than asked for".
                vector_scan: config.vector_scan,
            },
        )
        .await
        .map(|adapter| adapter.with_transaction_retry(config.transaction_retry.clone()))
    }
}

/// Whether a tenant's query result cache is on.
///
/// It is off: a tenant's cache would be its own, built without the server's tuned
/// configuration. Read by the cache [`FromPoolConfig`] builds and by the schema gates a
/// registration runs, so the gates check a tenant's schema under the cache it gets.
pub const TENANT_CACHE_ENABLED: bool = false;

/// The query result cache configuration each tenant's adapter is built with.
#[must_use]
pub fn tenant_cache_config() -> CacheConfig {
    CacheConfig {
        enabled: TENANT_CACHE_ENABLED,
        ..CacheConfig::default()
    }
}

/// The binary's `Server` wraps its adapter in a [`CachedDatabaseAdapter`], so the
/// per-tenant executor registry stores `Executor` and the
/// factory must build that wrapped type. Each tenant gets its own fresh, isolated
/// [`QueryResultCache`]; on a schema update the whole executor is replaced
/// (`TenantExecutorRegistry::upsert`), so the cache is rebuilt rather than
/// version-invalidated — an empty `schema_version` namespace is sufficient and
/// collision-free. Per-tenant caches use [`tenant_cache_config`] (they do not
/// inherit the server's tuned view-TTL / cacheable-view configuration).
#[async_trait::async_trait]
impl<A: FromPoolConfig> FromPoolConfig for CachedDatabaseAdapter<A> {
    async fn from_pool_config(config: &TenantPoolConfig) -> Result<Self> {
        let inner = A::from_pool_config(config).await?;
        let cache = QueryResultCache::new(tenant_cache_config());
        Ok(Self::new(inner, cache, String::new()))
    }
}

/// Creates a complete tenant executor from a compiled schema JSON string and
/// connection configuration.
///
/// This is the primary entry point for tenant registration: it parses the schema,
/// validates its format version, creates a database pool, and assembles an
/// `Executor` with both baked in.
///
/// When the compiled schema specifies `tenancy.mode = "schema"`, the tenant's
/// search path is baked into the pool **before** it is built, so every connection
/// the pool ever opens carries it. The tenant's PostgreSQL schema is provisioned
/// (`CREATE SCHEMA IF NOT EXISTS tenant_{key}`) last, once every check that can refuse
/// the registration has passed, so a refused registration leaves no schema behind.
///
/// The ordering matters and is the fix for #809: isolation is a property of the
/// pool, established at construction, not a statement issued afterwards against
/// one borrowed connection. Registration then *verifies* the isolation actually
/// took (see [`schema_isolation::verify_search_path`]) and refuses to hand back an
/// executor that would serve `public`.
///
/// # Arguments
///
/// * `tenant_key` - The tenant identifier used for schema naming
/// * `schema_json` - Compiled schema JSON string
/// * `pool_config` - Database connection configuration. Its `search_path` is ignored and recomputed
///   here; the tenant key is the only source of truth.
///
/// # Errors
///
/// Returns `FraiseQLError::Parse` if the schema JSON is invalid.
/// Returns `FraiseQLError::Validation` if the schema format version is unsupported
/// or the tenant key would produce an invalid PostgreSQL schema name.
/// Returns `FraiseQLError::ConnectionPool` / `FraiseQLError::Database` if the pool
/// cannot be created, schema DDL fails, or the pool's connections do not carry the
/// tenant search path.
/// Returns `FraiseQLError::Validation` if the live half of the schema gates
/// ([`check_live`](crate::server::schema_gates::check_live)) refuses the schema against
/// the tenant's database, and `FraiseQLError::Database` if a catalog it reads cannot be
/// read.
#[doc(hidden)] // Internal-pub: tenant pool builder used by TenantExecutorRegistry; downstream wires tenants via TenancyConfig, not this fn directly.
pub async fn create_tenant_executor<A: FromPoolConfig + Writer>(
    tenant_key: &str,
    schema_json: &str,
    pool_config: &TenantPoolConfig,
    runtime_config: &fraiseql_core::runtime::RuntimeConfig,
) -> Result<Arc<Executor>> {
    create_tenant_executor_with_adapter::<A>(tenant_key, schema_json, pool_config, runtime_config)
        .await
        .map(|(executor, _adapter)| executor)
}

/// As [`create_tenant_executor`], and also hands back the adapter it built.
///
/// The adapter is *returned* rather than reachable from the executor, which is the
/// distinction the boundary work draws: whoever constructs a pool may hold it, and
/// no transport can pry one out of an executor it was merely handed.
///
/// The second value exists for the schema-isolation tests, which have to issue their
/// probes over **this pool's** connections. A separately-built adapter would connect
/// with its own pool options and so could not witness whether *these* connections
/// carry the tenant search path — which is the property under test.
///
/// # Errors
///
/// As [`create_tenant_executor`].
#[doc(hidden)] // Internal-pub: see `create_tenant_executor`.
pub async fn create_tenant_executor_with_adapter<A: FromPoolConfig + Writer>(
    tenant_key: &str,
    schema_json: &str,
    pool_config: &TenantPoolConfig,
    runtime_config: &fraiseql_core::runtime::RuntimeConfig,
) -> Result<(Arc<Executor>, Arc<A>)> {
    // 1. Parse and validate schema
    let schema =
        CompiledSchema::from_json_with_function_operations(schema_json, false).map_err(|e| {
            FraiseQLError::Parse {
                message:  format!("Invalid compiled schema JSON: {e}"),
                location: String::new(),
            }
        })?;

    schema
        .validate_producer_version()
        .map_err(|msg| FraiseQLError::validation(format!("Incompatible compiled schema: {msg}")))?;

    #[cfg(feature = "auth")]
    crate::admission::audit::limiter::note_tenant_settings(tenant_key, &schema);
    let tenancy_mode = schema.tenancy_mode();

    // 2. Derive the isolation the tenancy mode calls for, and put it in the config the pool is
    //    built from. Recomputed rather than trusted: `search_path` is `#[serde(skip)]`, but an
    //    in-process caller could still have set it.
    let pool_config = TenantPoolConfig {
        search_path: if tenancy_mode == TenancyMode::Schema {
            Some(schema_isolation::tenant_search_path(tenant_key)?)
        } else {
            None
        },
        ..pool_config.clone()
    };

    // 3. Create database adapter/pool — isolation applies from the first connection
    let adapter = A::from_pool_config(&pool_config).await?;

    // 4. Schema isolation: prove the pool's connections carry the tenant's search path. The
    //    tenant's schema is provisioned last (step 9), once nothing can refuse the registration.
    if tenancy_mode == TenancyMode::Schema {
        schema_isolation::verify_search_path(tenant_key, &adapter).await?;
    }

    // 5. The live half of the schema gates reads the database through the executor, so it runs once
    //    the executor is built (step 8).
    //
    // 6. Assemble the executor through the same composition every other constructor uses (#1333).
    //    `Executor::new` is `with_config(..., RuntimeConfig::default())`, so this path used to run
    //    with the `Authorizer`, the `before:mutation` gate, the RLS policy, field filters, the
    //    page-size and cost ceilings and the change-log toggle all absent — a fourth constructor
    //    beside the seam whose own doc calls itself "the single seam every server entry point
    //    routes through (H16)".
    //
    //    `with_compiled_schema` re-derives the schema-owned settings on top of the live
    //    config, so the split is exactly right: the operator's policy is carried
    //    through, and `[validation]` / `[security.cost_budget]` / `[changelog]` come
    //    from **this tenant's** schema rather than the server's — except the ceilings
    //    the operator sets in the server configuration, which bind every tenant. Today
    //    that is the runtime `[validation] max_response_bytes` (#1534), carried as
    //    `RuntimeConfig::operator_max_response_bytes`.
    let mut config = runtime_config
        .clone()
        .with_compiled_schema(&schema)
        .map_err(|msg| FraiseQLError::validation(format!("Incompatible compiled schema: {msg}")))?;

    // 7. The server's after-mutation observer, bound to this tenant. A write this executor commits
    //    is the tenant's even when no principal says so (an unauthenticated request addressed by
    //    its host or `X-Tenant-ID`), and what the observer runs in response must stay within it.
    if let Some(bound) = config
        .after_mutation_observer
        .as_ref()
        .and_then(|observer| observer.bind_tenant(tenant_key))
    {
        config = config.with_after_mutation_observer(bound);
    }

    let adapter = Arc::new(adapter);
    let executor = Arc::new(Executor::with_config(schema, Arc::clone(&adapter), config));

    // 8. The live half of the schema gates boot and reload run, through this executor: it reads as
    //    the roles of the tenant's own pools, and from its own replicas when it has them. A refusal
    //    drops the executor and its pools, so nothing is registered.
    crate::server::schema_gates::check_live(executor.whole_schema(), &*executor)
        .await
        .map_err(live_gate_refusal)?;

    // 9. Provision the tenant's schema, after every check that can refuse the registration: a
    //    refused registration creates nothing. Nothing before this keeps a name resolved while the
    //    schema was absent: every statement above is a single unnamed query, and an empty schema
    //    holds nothing a name could resolve to.
    if tenancy_mode == TenancyMode::Schema {
        info!(tenant_key, "provisioning schema for tenant (schema isolation mode)");
        schema_isolation::provision_tenant_schema(tenant_key, &*adapter).await?;
    }
    Ok((executor, adapter))
}

/// A live gate's refusal as the factory reports it: a schema the tenant's database cannot
/// serve is invalid input to the registration, and a catalog that cannot be read is the
/// database's failure.
fn live_gate_refusal(error: crate::ServerError) -> FraiseQLError {
    match error {
        crate::ServerError::Database(message) => FraiseQLError::database(message),
        crate::ServerError::ConfigError(message) => FraiseQLError::validation(message),
        other => FraiseQLError::validation(other.to_string()),
    }
}

/// Drop a tenant's PostgreSQL schema if schema isolation mode is active.
///
/// Executes `DROP SCHEMA IF EXISTS tenant_{key} CASCADE` against the provided
/// adapter. This is a no-op if the tenant key does not correspond to an existing
/// schema. Called from the delete tenant handler when `tenancy.mode = "schema"`.
///
/// # Errors
///
/// Returns `FraiseQLError::Validation` if the tenant key is invalid.
/// Returns `FraiseQLError::Database` if the DDL execution fails.
pub async fn destroy_tenant_schema(
    tenant_key: &str,
    executor: &fraiseql_core::runtime::Executor,
) -> Result<()> {
    schema_isolation::drop_tenant_schema(tenant_key, executor).await
}
