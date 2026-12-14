//! Building a server: the one sequence the `fraiseql-server` binary, `fraiseql run` and a
//! program embedding the server share.
//!
//! [`build_server`] opens its PostgreSQL adapter from `database_url` and constructs the
//! server from the whole [`Artifact`], so the sections beside the schema (its functions)
//! reach it. The application and observer pools, object storage, token revocation,
//! tenancy and the REST write surface are attached from the configuration. A server built
//! any other way would differ from the binary's in one of these, which is why there is no
//! other way.

use std::sync::Arc;

use fraiseql_core::{db::postgres::PostgresAdapter, schema::CompiledSchema};

use crate::{
    Server, ServerConfig,
    capability::REGISTRY,
    schema::loader::{Artifact, FunctionsConfig},
};

/// Build the server the binary serves from `config` and `artifact`, over a PostgreSQL
/// adapter opened from `config.database_url`.
///
/// # Errors
///
/// Returns an error when the configuration is invalid (checked before anything connects),
/// when the adapter cannot be opened, or a configured subsystem cannot be
/// built: `[application_pool]` or `[database_tls]` is invalid, the observer pool cannot
/// connect, object storage or token revocation cannot be set up, or the server constructor
/// refuses the configuration or the artifact.
#[allow(clippy::cognitive_complexity)] // Reason: one guarded step per optional subsystem, in boot order
pub async fn build_server(config: ServerConfig, artifact: Artifact) -> anyhow::Result<Server> {
    // What the configuration alone shows is wrong is reported before anything connects:
    // an unreachable database would otherwise hide it behind a connection error.
    config.validate().map_err(|e| anyhow::anyhow!(e))?;
    refuse_functions_this_build_cannot_run(artifact.functions.as_ref())?;
    let adapter = Arc::new(crate::server_config::build_postgres_adapter(&config).await?);

    // #487: opt-in fail-fast existence check — every declared `sql_source` (query
    // view / mutation function) must be backed by the database. Default OFF (the
    // boot path is unchanged); when on, an unbacked source fails boot with a
    // precise list instead of surfacing as an opaque per-request 500 later. Runs
    // here, after the adapter exists, where schema + adapter coexist.
    if config.validate_sql_sources {
        use crate::sql_source_check as check;
        let schema = &artifact.schema;
        let unbacked = check::find_unbacked_sources(schema, adapter.as_ref()).await?;
        // #1426: present is not enough; the server's own role must be able to use it.
        let unusable = check::find_unusable_sources(schema, adapter.as_ref()).await?;
        if !unbacked.is_empty() || !unusable.is_empty() {
            let role = check::connected_role(adapter.as_ref()).await?;
            anyhow::bail!("{}", check::format_source_problems(&unbacked, &unusable, &role));
        }
        tracing::info!(
            sources = schema.queries.len() + schema.mutations.len(),
            "sql_source validation passed: all declared sources are backed"
        );
    }

    // Two pools on `database_url`: the application pool every pool-backed
    // capability runs against, opened on every build and connecting on first use, and the
    // observer runtime's own, whose listener must not take a request's connection.
    let application_pool = crate::server_config::application_pool::open_application_pool(&config)
        .map_err(|e| anyhow::anyhow!(e))?;
    // A third, on the control role, when a configured subsystem keeps its state in
    // schema `fraiseql_control`.
    let control_pool =
        crate::server_config::control::open_for_control_stores(&config, &artifact.schema)
            .map_err(|e| anyhow::anyhow!(e))?;
    let pools = crate::ServerPools::new(
        Some(crate::ApplicationPool::new(application_pool)),
        build_observer_pool(&config).await?,
    )
    .with_control(control_pool);

    // Wire `[storage.<name>]` into a mounted /storage/v1/* route group. Built
    // before the server is constructed (which moves `config`); a None result
    // means no storage was configured. PostgreSQL-only — see build_storage_state.
    let storage_state = crate::server_config::build_storage_state(
        &config,
        pools.control().map(crate::ControlPool::pool),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(state) = &storage_state {
        tracing::info!(
            buckets = state.buckets.load().len(),
            "Object storage configured; mounting /storage/v1/*"
        );
    }

    // Postgres-backed token revocation (#357): revocation_manager_from_schema defers
    // the "postgres" backend because it needs a database connection, so build it here
    // (where the database URL is available) and install it on the server below.
    let pg_revocation_manager = postgres_revocation_manager(
        &config,
        &artifact.schema,
        pools.control().map(crate::ControlPool::pool),
    )
    .await?;

    // Multi-tenant runtime provisioning (#330): the per-tenant executor factory is
    // built when `[tenancy.runtime] enabled = true`. Its adapter type MUST match the
    // server's — `CachedDatabaseAdapter<PostgresAdapter>` on every PG constructor
    // since #889 gave the arrow path the same result cache as its siblings. Built
    // here, before `config` is moved into the constructor. Tenant pools inherit the
    // server's `[database_tls]`, its read-replica routing policy (#957), its
    // vector-scan settings (#1116) and its `[transaction_retry]`; the registration
    // request body cannot influence any of them (see `make_executor_factory`). It
    // does supply its own replica URLs.
    let tenant_factory = if config.tenancy.runtime.enabled {
        // Validated already by `build_postgres_adapter`, so these cannot be new failures.
        let database_tls = config.postgres_tls().map_err(|e| anyhow::anyhow!(e))?;
        let transaction_retry = config
            .transaction_retry()
            .map_err(|e| anyhow::anyhow!(e))?
            .with_observer(crate::server_config::retry_metrics_observer());
        Some(crate::tenancy::make_executor_factory::<
            fraiseql_core::cache::CachedDatabaseAdapter<PostgresAdapter>,
        >(
            database_tls,
            config.read_replica_policy(),
            config.vector_scan(),
            transaction_retry,
        ))
    } else {
        None
    };

    // Arrow Flight path: only available with the `arrow` feature.
    #[cfg(feature = "arrow")]
    let flight = flight_service(&config, &adapter).await;
    #[cfg(feature = "arrow")]
    let server = Server::with_flight_service(config, artifact, adapter, pools, flight).await?;

    // Non-arrow path: pick the relay-capable constructor when the schema
    // declares relay queries (fraiseql/fraiseql#191).
    #[cfg(not(feature = "arrow"))]
    let server = if artifact.schema.queries.iter().any(|q| q.relay) {
        Server::with_relay_pagination(config, artifact, adapter, pools).await?
    } else {
        Server::new(config, artifact, adapter, pools).await?
    };

    let server = match storage_state {
        Some(state) => server.with_storage_state(state),
        None => server,
    };
    let server = match tenant_factory {
        Some(factory) => server.with_tenant_executor_factory(factory),
        None => server,
    };
    let server = match pg_revocation_manager {
        Some(manager) => server.with_revocation_manager(manager),
        None => server,
    };
    Ok(enable_rest_writes(server))
}

/// The Arrow Flight service over `adapter`, or `None` when no session secret is set: the
/// server builder logs why and serves on without Flight.
#[cfg(feature = "arrow")]
async fn flight_service(
    config: &ServerConfig,
    adapter: &Arc<PostgresAdapter>,
) -> Option<fraiseql_arrow::FraiseQLFlightService> {
    use crate::arrow::create_flight_service;
    // #953: the Upload allow-list is an operator decision, read from
    // `flight_upload_tables`. Empty (the default) leaves Upload disabled.
    let secret = fraiseql_arrow::FlightSessionSecret::from_env().ok()?;
    let flight_service =
        create_flight_service(adapter.clone(), &config.flight_upload_tables, secret);
    // `OptimizedView` serves exactly the operator's `flight_views`, nothing else.
    crate::arrow::register_flight_views(&flight_service, &config.flight_views).await;
    if config.flight_upload_tables.is_empty() {
        tracing::info!(
            "Arrow Flight service initialized with real database adapter (Upload disabled: \
             flight_upload_tables is empty)"
        );
    } else {
        tracing::warn!(
            tables = ?config.flight_upload_tables,
            "Arrow Flight service initialized with real database adapter; Upload is ENABLED \
             for these tables — clients may INSERT into them without passing the mutation \
             pipeline's authorizer or field RBAC"
        );
    }
    Some(flight_service)
}

/// Refuse declared functions when this build has no function runtime.
///
/// # Errors
///
/// When `functions` declares a definition and this build lacks `functions-runtime`.
///
/// The loader refuses a `functions` section this build cannot serve, but `fraiseql run`
/// hands its compiled schema over in memory, past the loader, so the refusal is made
/// again here, where both entry points pass.
pub fn refuse_functions_this_build_cannot_run(
    functions: Option<&FunctionsConfig>,
) -> anyhow::Result<()> {
    let Some(entry) = REGISTRY.iter().find(|entry| entry.meta.name == "functions") else {
        anyhow::bail!("the capability registry has no `functions` entry");
    };
    let declared: Vec<&str> = functions
        .iter()
        .flat_map(|functions| &functions.definitions)
        .map(|definition| definition.name.as_str())
        .collect();
    if entry.compiled_in || declared.is_empty() {
        return Ok(());
    }
    anyhow::bail!(
        "the schema declares functions this build cannot run ({}): it was built without the \
         `{}` feature, so none of them would ever fire. To run them, {}.",
        declared.join(", "),
        entry.meta.feature.unwrap_or_default(),
        entry.meta.remedy()
    )
}

/// The PostgreSQL-backed `TokenRevocationManager` [`build_server`] installs, on the
/// control role's pool `control`, or `None` when `[security.token_revocation]` does not
/// ask for one.
///
/// It keeps a `revoke-all` as long as [`crate::revoke_all_ttl::for_server`] resolves.
///
/// # Errors
///
/// A retention the server refuses, or a store that cannot be set up.
pub async fn postgres_revocation_manager(
    config: &ServerConfig,
    schema: &CompiledSchema,
    control: Option<&sqlx::PgPool>,
) -> anyhow::Result<Option<Arc<crate::token_revocation::TokenRevocationManager>>> {
    let revoke_all_ttl_secs =
        crate::revoke_all_ttl::for_server(config.auth_issuer.as_ref(), schema)?;
    crate::token_revocation::build_postgres_revocation_manager(control, schema, revoke_all_ttl_secs)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// Create a dedicated PostgreSQL pool for the observer runtime.
///
/// Observers require their own pool because the LISTEN/NOTIFY connection
/// occupies a persistent slot that must not be shared with request-serving
/// connections (request connections need to be available for concurrent queries).
///
/// The observer pool is configured independently via `[observers.runtime.pool]`
/// in the server config. When absent, observer-specific defaults are used.
/// `[database_tls]` applies to it as to every pool on `database_url`.
#[cfg(feature = "observers")]
async fn build_observer_pool(config: &ServerConfig) -> anyhow::Result<Option<crate::ObserverPool>> {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;

    let pool_cfg = config.observers.as_ref().map_or_default(|o| o.runtime.pool.clone());

    tracing::info!(
        min = pool_cfg.min_connections,
        max = pool_cfg.max_connections,
        timeout_secs = pool_cfg.acquire_timeout_secs,
        "Initializing observer PostgreSQL pool"
    );

    let pool = PgPoolOptions::new()
        .min_connections(pool_cfg.min_connections)
        .max_connections(pool_cfg.max_connections)
        .acquire_timeout(Duration::from_secs(pool_cfg.acquire_timeout_secs))
        .connect_with(
            crate::server_config::application_pool::connect_options(config)
                .map_err(|e| anyhow::anyhow!(e))?,
        )
        .await?;

    Ok(Some(crate::ObserverPool::new(pool)))
}

/// No observer runtime without the `observers` feature, so no pool.
#[cfg(not(feature = "observers"))]
#[allow(clippy::unused_async)] // Reason: the same signature as the observers build, so the call site has no cfg
async fn build_observer_pool(
    _config: &ServerConfig,
) -> anyhow::Result<Option<crate::ObserverPool>> {
    Ok(None)
}

/// Enable the REST write surface on a server whose adapter supports mutations.
///
/// One helper rather than a copy at each boot path, because "which backends serve REST
/// writes" is precisely the question that drifted out of existence in #865: `rest_router`
/// lost its only production caller while the served `OpenAPI` document went on
/// advertising every write path, so following the published contract earned a 405.
#[cfg(feature = "rest")]
fn enable_rest_writes(server: Server) -> Server {
    server.with_rest_write_surface()
}

/// No-op counterpart for builds without the `rest` feature, where there is no REST
/// transport to mount at all.
#[cfg(not(feature = "rest"))]
const fn enable_rest_writes(server: Server) -> Server {
    server
}

#[cfg(test)]
#[path = "boot_tests.rs"]
mod tests;
