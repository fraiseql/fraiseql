//! `FraiseQLFlightService` construction and state management methods.

use std::sync::Arc;

use arrow::array::RecordBatch;
use arrow_flight::{FlightData, flight_service_server::FlightServiceServer};
use fraiseql_core::security::OidcValidator;
use futures::Stream;
use tokio::sync::{Semaphore, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Response, Status};
use tracing::{debug, info, warn};

#[cfg(any(test, feature = "testing"))]
use super::execute_placeholder_query;
use super::{
    ActionResultStream, FlightDataStream, FlightSessionSecret, FraiseQLFlightService,
    QueryExecutor, SecurityContext, build_optimized_sql, encode_json_to_arrow_batch,
    record_batch_to_flight_data, schema_to_flight_data,
};
use crate::{
    cache::QueryCache,
    convert::{ConvertConfig, RowToArrowConverter},
    db::ArrowDatabaseAdapter,
    db_convert::convert_db_rows_to_arrow,
    event_storage::ArrowEventStorage,
    export::{BatchExportWriter, ExportFormat},
    metadata::SchemaRegistry,
    subscription::SubscriptionManager,
};

/// Split converted rows into Arrow record batches of at most `batch_size` rows.
///
/// Floors `batch_size` at 1: `slice::chunks(0)` panics, and the one call site
/// that derives the batch size from a client ticket could pass `limit = 0`
/// (audit H38, a remotely-triggerable abort in `do_get`). Routing every chunk
/// loop through this helper makes a zero-sized chunk impossible at any site.
fn chunk_into_batches(
    arrow_rows: &[Vec<Option<crate::convert::Value>>],
    converter: &RowToArrowConverter,
    batch_size: usize,
) -> std::result::Result<Vec<arrow::array::RecordBatch>, arrow::error::ArrowError> {
    arrow_rows
        .chunks(batch_size.max(1))
        .map(|chunk| converter.convert_batch(chunk.to_vec()))
        .collect()
}

/// Refuse a registered schema that types a `numeric` column of `read` as anything but
/// `Decimal128` or `Utf8`: a float would round its digits, an integer drop its scale.
///
/// The registry is filled by [`crate::schema_gen::schema_for_read`], which never does that,
/// but an embedder can register a schema of its own for a view.
///
/// # Errors
///
/// Returns `Status::failed_precondition` naming the view, the column and the fix.
fn refuse_narrowed_numerics(
    view: &str,
    schema: &arrow::datatypes::Schema,
    read: &crate::db::DescribedRows,
) -> std::result::Result<(), Status> {
    for (column, numeric) in read.numeric_columns() {
        let Ok(field) = schema.field_with_name(column) else {
            continue;
        };
        if !matches!(
            field.data_type(),
            arrow::datatypes::DataType::Decimal128(..) | arrow::datatypes::DataType::Utf8
        ) {
            return Err(Status::failed_precondition(format!(
                "view `{view}`: column `{column}` is a numeric, and the schema registered for \
                 it types the column {:?}, which cannot carry its digits. Register it as {:?} \
                 or as Utf8.",
                field.data_type(),
                crate::schema_gen::numeric_arrow_type(numeric),
            )));
        }
    }
    Ok(())
}

/// Read `FLIGHT_SESSION_SECRET` from the environment once.
///
/// Returns `None` if the variable is unset or empty. Silent: a server serving a service
/// without one does not start Flight, and reports that itself.
/// This is called at service construction so every request reuses the cached value.
fn read_flight_session_secret() -> Option<String> {
    FlightSessionSecret::from_env().ok().map(|secret| secret.expose().to_owned())
}

/// Default maximum number of concurrent Arrow Flight `do_get` streams.
///
/// When all permits are taken, new `do_get` requests immediately receive
/// `Status::resource_exhausted` rather than being queued indefinitely.
const DEFAULT_MAX_CONCURRENT_STREAMS: usize = 50;

/// Channel buffer size for the per-stream `FlightData` producer task (F011).
///
/// Each in-flight Arrow Flight stream uses a bounded `mpsc` channel between the
/// `FlightData` encoder and the gRPC consumer. A small buffer keeps peak memory
/// per request to a few materialised `FlightData` payloads while still letting
/// the encoder run a few batches ahead of the network.
const FLIGHT_DATA_CHANNEL_BUFFER: usize = 4;

/// Spawn a `FlightData` producer task that encodes `RecordBatch`es into
/// `FlightData` messages and sends them through a bounded channel.
///
/// Returns a `ReceiverStream` whose `Stream::poll_next` exerts backpressure on
/// the producer via the bounded channel: once `FLIGHT_DATA_CHANNEL_BUFFER`
/// messages are queued, the producer's `send().await` parks until the
/// consumer pulls a message.
///
/// The encoder is `FnOnce` because the producer task takes ownership of any
/// captured state (batches, schema, exporter) and drops it when the stream
/// ends.
fn spawn_flight_data_stream<F, Fut>(
    producer: F,
) -> impl Stream<Item = std::result::Result<FlightData, Status>>
where
    F: FnOnce(mpsc::Sender<std::result::Result<FlightData, Status>>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let (tx, rx) =
        mpsc::channel::<std::result::Result<FlightData, Status>>(FLIGHT_DATA_CHANNEL_BUFFER);
    tokio::spawn(producer(tx));
    ReceiverStream::new(rx)
}

impl FraiseQLFlightService {
    /// Create a new Flight service with placeholder data (for testing/development).
    #[must_use]
    pub fn new() -> Self {
        let schema_registry = Arc::new(SchemaRegistry::new());
        schema_registry.register_defaults(); // Register va_orders, va_users, ta_orders, ta_users, etc.

        Self {
            schema_registry,
            db_adapter: None,
            executor: None,
            cache: None,
            identity_enricher: None,
            revocation_check: None,
            session_call_limit: None,
            tenant_claim: None,
            security_context: None,
            oidc_validator: None,
            event_storage: None,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            allow_raw_sql: false,
            bulk_export_allowed_tables: None,
            upload_allowed_tables: None,
            session_secret: read_flight_session_secret(),
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_STREAMS)),
        }
    }

    /// Create a new Flight service connected to a database adapter.
    ///
    /// # Arguments
    ///
    /// * `db_adapter` - Database adapter for executing real queries
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: running PostgreSQL database and a ArrowDatabaseAdapter implementation.
    /// use fraiseql_arrow::flight_server::FraiseQLFlightService;
    /// use fraiseql_arrow::ArrowDatabaseAdapter;
    /// use std::sync::Arc;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # struct MyAdapter;
    /// # #[async_trait::async_trait]
    /// # impl ArrowDatabaseAdapter for MyAdapter {
    /// #     async fn execute_described_query(&self, _sql: &str) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> { panic!("example stub") }
    /// # }
    /// // In production, create a real PostgresAdapter from fraiseql-core
    /// // and wrap it to implement the local ArrowDatabaseAdapter trait
    /// let db_adapter: Arc<dyn ArrowDatabaseAdapter> = Arc::new(MyAdapter);
    ///
    /// let service = FraiseQLFlightService::new_with_db(db_adapter);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn new_with_db(db_adapter: Arc<dyn ArrowDatabaseAdapter>) -> Self {
        let schema_registry = Arc::new(SchemaRegistry::new());
        schema_registry.register_defaults(); // Register va_orders, va_users, ta_orders, ta_users, etc.

        Self {
            schema_registry,
            db_adapter: Some(db_adapter),
            executor: None,
            cache: None,
            identity_enricher: None,
            revocation_check: None,
            session_call_limit: None,
            tenant_claim: None,
            security_context: None,
            oidc_validator: None,
            event_storage: None,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            allow_raw_sql: false,
            bulk_export_allowed_tables: None,
            upload_allowed_tables: None,
            session_secret: read_flight_session_secret(),
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_STREAMS)),
        }
    }

    /// Create a new Flight service with database adapter and query cache.
    ///
    /// # Arguments
    ///
    /// * `db_adapter` - Database adapter for executing real queries
    /// * `cache_ttl_secs` - Query result cache TTL in seconds
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: running PostgreSQL database and a ArrowDatabaseAdapter implementation.
    /// use fraiseql_arrow::flight_server::FraiseQLFlightService;
    /// use fraiseql_arrow::ArrowDatabaseAdapter;
    /// use std::sync::Arc;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # struct MyAdapter;
    /// # #[async_trait::async_trait]
    /// # impl ArrowDatabaseAdapter for MyAdapter {
    /// #     async fn execute_described_query(&self, _sql: &str) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> { panic!("example stub") }
    /// # }
    /// let db_adapter: Arc<dyn ArrowDatabaseAdapter> = Arc::new(MyAdapter);
    /// let service = FraiseQLFlightService::new_with_cache(db_adapter, 60); // 60-second cache
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn new_with_cache(db_adapter: Arc<dyn ArrowDatabaseAdapter>, cache_ttl_secs: u64) -> Self {
        let schema_registry = Arc::new(SchemaRegistry::new());
        schema_registry.register_defaults();

        Self {
            schema_registry,
            db_adapter: Some(db_adapter),
            executor: None,
            cache: Some(Arc::new(QueryCache::new(cache_ttl_secs))),
            identity_enricher: None,
            revocation_check: None,
            session_call_limit: None,
            tenant_claim: None,
            security_context: None,
            oidc_validator: None,
            event_storage: None,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            allow_raw_sql: false,
            bulk_export_allowed_tables: None,
            upload_allowed_tables: None,
            session_secret: read_flight_session_secret(),
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_STREAMS)),
        }
    }

    /// Create a new Flight service with OIDC authentication.
    ///
    /// # Arguments
    ///
    /// * `db_adapter` - Database adapter for executing real queries
    /// * `cache_ttl_secs` - Query result cache TTL in seconds (optional)
    /// * `oidc_validator` - OIDC validator for JWT authentication
    ///
    /// # Panics
    ///
    /// Panics if `FLIGHT_SESSION_SECRET` environment variable is not set.
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: running PostgreSQL database and OIDC provider for JWT validation.
    /// use fraiseql_arrow::flight_server::FraiseQLFlightService;
    /// use fraiseql_arrow::ArrowDatabaseAdapter;
    /// use fraiseql_core::security::OidcValidator;
    /// use fraiseql_core::security::oidc::OidcConfig;
    /// use std::sync::Arc;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # struct MyAdapter;
    /// # #[async_trait::async_trait]
    /// # impl ArrowDatabaseAdapter for MyAdapter {
    /// #     async fn execute_described_query(&self, _sql: &str) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> { panic!("example stub") }
    /// # }
    /// // Create your adapter and OIDC validator for JWT authentication
    /// let db_adapter: Arc<dyn ArrowDatabaseAdapter> = Arc::new(MyAdapter);
    /// # let config: OidcConfig = panic!("example stub");
    /// let validator: Arc<OidcValidator> = Arc::new(OidcValidator::new(config).await?);
    /// let service = FraiseQLFlightService::new_with_auth(
    ///     db_adapter,
    ///     Some(60),
    ///     validator
    /// );
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn new_with_auth(
        db_adapter: Arc<dyn ArrowDatabaseAdapter>,
        cache_ttl_secs: Option<u64>,
        oidc_validator: Arc<OidcValidator>,
    ) -> Self {
        let schema_registry = Arc::new(SchemaRegistry::new());
        schema_registry.register_defaults();

        let cache = cache_ttl_secs.map(|ttl| Arc::new(QueryCache::new(ttl)));

        // Fail fast: authenticated Flight services require FLIGHT_SESSION_SECRET.
        // Without it, every handshake will fail with an opaque internal error at
        // request time.  Panicking here gives a clear startup message instead.
        let session_secret = read_flight_session_secret().unwrap_or_else(|| {
            // Reason: startup-time fail-fast on missing configuration; the
            // alternative (returning an opaque internal error per handshake)
            // is significantly worse.
            #[allow(clippy::panic)]
            {
                panic!(
                    "FLIGHT_SESSION_SECRET must be set when using authenticated Arrow Flight. \
                     Generate one with: openssl rand -hex 32"
                )
            }
        });

        Self {
            schema_registry,
            db_adapter: Some(db_adapter),
            executor: None,
            cache,
            identity_enricher: None,
            revocation_check: None,
            session_call_limit: None,
            tenant_claim: None,
            security_context: None,
            oidc_validator: Some(oidc_validator),
            event_storage: None,
            subscription_manager: Arc::new(SubscriptionManager::new()),
            allow_raw_sql: false,
            bulk_export_allowed_tables: None,
            upload_allowed_tables: None,
            session_secret: Some(session_secret),
            stream_semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_STREAMS)),
        }
    }

    /// Pre-load schemas from database at startup.
    ///
    /// For production deployments, call this method after creating the service to pre-load
    /// all va_* and ta_* view schemas from the database. This reduces first-query latency
    /// by discovering schemas at startup instead of on first query.
    ///
    /// # Errors
    ///
    /// Returns error if database queries fail. Falls back to hardcoded defaults if
    /// no schemas are preloaded.
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: running PostgreSQL database with va_* and ta_* views.
    /// use fraiseql_arrow::flight_server::FraiseQLFlightService;
    /// use fraiseql_arrow::ArrowDatabaseAdapter;
    /// use std::sync::Arc;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # struct MyAdapter;
    /// # #[async_trait::async_trait]
    /// # impl ArrowDatabaseAdapter for MyAdapter {
    /// #     async fn execute_described_query(&self, _sql: &str) -> fraiseql_arrow::db::DatabaseResult<fraiseql_arrow::db::DescribedRows> { panic!("example stub") }
    /// # }
    /// let db_adapter: Arc<dyn ArrowDatabaseAdapter> = Arc::new(MyAdapter);
    /// let mut service = FraiseQLFlightService::new_with_db(db_adapter.clone());
    ///
    /// // Pre-load schemas from database at startup
    /// let preloaded = service.preload_schemas_from_db().await?;
    /// eprintln!("Preloaded {} schemas from database", preloaded);
    ///
    /// // Schemas now available immediately for queries
    /// // Without preloading, first query would trigger schema inference
    /// # Ok(())
    /// # }
    /// ```
    pub async fn preload_schemas_from_db(&self) -> crate::error::Result<usize> {
        if let Some(ref db_adapter) = self.db_adapter {
            self.schema_registry.preload_all_schemas(&**db_adapter).await
        } else {
            // No database adapter, use defaults
            self.schema_registry.register_defaults();
            Ok(0)
        }
    }

    /// Register exactly `views` for `OptimizedView`, typed from the database (see
    /// [`crate::metadata::SchemaRegistry::preload_views`]). Returns the names registered; none
    /// without a database adapter.
    pub async fn preload_views(&self, views: &[String]) -> Vec<String> {
        match self.db_adapter {
            Some(ref db_adapter) => self.schema_registry.preload_views(&**db_adapter, views).await,
            None => Vec::new(),
        }
    }

    /// Get a reference to the schema registry.
    ///
    /// Useful for testing and schema introspection.
    #[must_use]
    pub fn schema_registry(&self) -> &SchemaRegistry {
        &self.schema_registry
    }

    /// Set the HMAC-SHA256 secret used to sign Flight session tokens.
    ///
    /// Overrides the value read from the `FLIGHT_SESSION_SECRET` environment variable
    /// at construction. Use this in tests or when managing the secret programmatically.
    #[must_use]
    pub fn with_session_secret(mut self, secret: impl Into<String>) -> Self {
        self.session_secret = Some(secret.into());
        self
    }

    /// Sign session tokens with `secret`, in place of the value read from the
    /// `FLIGHT_SESSION_SECRET` environment variable at construction.
    #[must_use]
    pub fn with_flight_session_secret(self, secret: FlightSessionSecret) -> Self {
        self.with_session_secret(secret.expose())
    }

    /// Whether this service holds a non-empty session secret: without one it can open
    /// no session, and every session call fails.
    #[must_use]
    pub fn has_session_secret(&self) -> bool {
        self.session_secret.as_deref().is_some_and(|secret| !secret.is_empty())
    }

    /// Enable raw SQL execution via `BatchedQueries` tickets.
    ///
    /// **SECURITY WARNING**: Only call this for trusted internal tooling.
    /// Enabling raw SQL allows authenticated clients to bypass RLS and execute
    /// arbitrary queries. It is disabled by default.
    #[must_use]
    pub const fn with_raw_sql_enabled(mut self) -> Self {
        self.allow_raw_sql = true;
        self
    }

    /// Allow-list the tables an authenticated client may `BulkExport`.
    ///
    /// **SECURITY WARNING**: `BulkExport` runs `SELECT * FROM "<table>"` and applies **no
    /// per-user RLS filtering** — every `BulkExport`-capable client receives the table's
    /// full contents. `BulkExport` is disabled by default (the allow-list is `None`); call
    /// this only for tables whose entire contents those clients are permitted to read.
    #[must_use]
    pub fn with_bulk_export_tables<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.bulk_export_allowed_tables = Some(
            tables
                .into_iter()
                .map(Into::into)
                .collect::<std::collections::HashSet<String>>(),
        );
        self
    }

    /// Allow-list the tables an authenticated client may `Upload` into (#953).
    ///
    /// **SECURITY WARNING**: an `Upload` is a raw, client-directed INSERT. The target
    /// table comes from the request, and the rows do not pass through the mutation
    /// pipeline — no operation authorizer, no field RBAC. `Upload` is disabled by
    /// default (the allow-list is `None`); call this only for tables every
    /// `Upload`-capable client is permitted to write. Allow-listing an audit, `_system`
    /// or outbox table hands those clients the ledger.
    #[must_use]
    pub fn with_upload_tables<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.upload_allowed_tables = Some(
            tables
                .into_iter()
                .map(Into::into)
                .collect::<std::collections::HashSet<String>>(),
        );
        self
    }

    /// The tables `Upload` may write, or `None` when `Upload` is disabled (#953).
    ///
    /// Exposed so a consumer can assert what its own configuration produced —
    /// "the operator wrote an allow-list and the service received it" is otherwise
    /// only observable by attempting a write.
    #[must_use]
    pub const fn upload_allowed_tables(&self) -> Option<&std::collections::HashSet<String>> {
        self.upload_allowed_tables.as_ref()
    }

    /// Set the query executor for GraphQL query execution.
    ///
    /// The executor must be passed as `Arc<Executor>` wrapped in Arc for shared ownership.
    ///
    /// **What you attach here decides the transport's policy.** Without an
    /// executor the Flight GraphQL paths (`do_get`, `do_exchange` `Query`) refuse
    /// fail-closed. A **bare** executor bypasses tenant resolution, the
    /// suspended-tenant gate, per-tenant quotas and trusted-documents mode — the
    /// executor's own GATE-1 and `[security.cost_budget] per_request_max` (#379)
    /// still apply, but they are the floor, not the policy.
    ///
    /// fraiseql-server therefore attaches its `PolicyGatedExecutor` at serve
    /// time, which runs the same chokepoints the HTTP handler runs (#954). Any
    /// other consumer wiring this seam owes its transport the same.
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: a type implementing `fraiseql_arrow::flight_server::QueryExecutor`.
    /// use fraiseql_arrow::flight_server::QueryExecutor;
    /// use fraiseql_core::security::SecurityContext;
    /// use std::sync::Arc;
    ///
    /// # fn example(service: &mut fraiseql_arrow::flight_server::FraiseQLFlightService) {
    /// # struct MyExecutor;
    /// # #[async_trait::async_trait]
    /// # impl QueryExecutor for MyExecutor {
    /// #     async fn execute_with_security(&self, _query: &str, _variables: Option<&serde_json::Value>, _ctx: &SecurityContext) -> Result<serde_json::Value, fraiseql_core::error::FraiseQLError> { panic!("example stub") }
    /// # }
    /// let executor: Arc<dyn QueryExecutor> = Arc::new(MyExecutor);
    /// service.set_executor(executor);
    /// # }
    /// ```
    pub fn set_executor(&mut self, executor: Arc<dyn QueryExecutor>) {
        self.executor = Some(executor);
    }

    /// Install the claim a session token names its tenant by, so a Flight principal is
    /// built as every transport builds one from a token.
    pub fn set_tenant_claim(&mut self, tenant_claim: impl Into<String>) {
        self.tenant_claim = Some(tenant_claim.into());
    }

    /// The claim a session token names its tenant by, if one was installed.
    #[must_use]
    pub fn tenant_claim(&self) -> Option<&str> {
        self.tenant_claim.as_deref()
    }

    /// Install the identity enricher (#1349).
    ///
    /// Set at serve time, beside [`set_executor`](Self::set_executor) and for the same
    /// reason: `create_flight_service` builds the service before there is any server
    /// state to read a resolver from, so anything captured in the constructor would be
    /// whatever existed then rather than what the server ends up with.
    pub fn set_identity_enricher(
        &mut self,
        enricher: Arc<dyn fraiseql_core::security::IdentityEnricher>,
    ) {
        self.identity_enricher = Some(enricher);
    }

    /// Install the token revocation check, for the same reason and at the same point as
    /// [`set_identity_enricher`](Self::set_identity_enricher): the server's store exists
    /// only at serve time.
    pub fn set_revocation_check(
        &mut self,
        check: Arc<dyn fraiseql_core::security::TokenRevocationCheck>,
    ) {
        self.revocation_check = Some(check);
    }

    /// Install the per-user rate limit every session-authenticated call is charged to, at
    /// serve time, as [`set_revocation_check`](Self::set_revocation_check) is.
    pub fn set_session_call_limit(&mut self, limit: Arc<dyn super::SessionCallLimit>) {
        self.session_call_limit = Some(limit);
    }

    /// Get a reference to the query executor, if set.
    #[must_use]
    pub fn executor(&self) -> Option<&Arc<dyn QueryExecutor>> {
        self.executor.as_ref()
    }

    /// Check if executor is configured for real query execution.
    ///
    /// Returns true if an executor has been set via `set_executor()`.
    /// When false, queries return placeholder data.
    #[must_use]
    pub fn has_executor(&self) -> bool {
        self.executor.is_some()
    }

    /// Set the event storage for historical observer event queries.
    ///
    /// # Example
    ///
    /// ```no_run
    /// // Requires: an ArrowEventStorage implementation (e.g., backed by a database or Redis).
    /// use fraiseql_arrow::event_storage::{ArrowEventStorage, HistoricalEvent};
    /// use fraiseql_arrow::fraiseql_time::Timestamp;
    /// use std::sync::Arc;
    ///
    /// # fn example(service: &mut fraiseql_arrow::flight_server::FraiseQLFlightService) {
    /// # struct MyEventStorage;
    /// # #[async_trait::async_trait]
    /// # impl ArrowEventStorage for MyEventStorage {
    /// #     async fn query_events(&self, _entity_type: &str, _start: Option<Timestamp>, _end: Option<Timestamp>, _limit: Option<usize>) -> Result<Vec<HistoricalEvent>, String> { panic!("example stub") }
    /// #     async fn count_events(&self, _entity_type: &str, _start: Option<Timestamp>, _end: Option<Timestamp>) -> Result<usize, String> { panic!("example stub") }
    /// # }
    /// // Provide your ArrowEventStorage implementation (e.g., backed by a database or Redis)
    /// let storage: Arc<dyn ArrowEventStorage> = Arc::new(MyEventStorage);
    /// service.set_event_storage(storage);
    /// # }
    /// ```
    pub fn set_event_storage(&mut self, event_storage: Arc<dyn ArrowEventStorage>) {
        self.event_storage = Some(event_storage);
    }

    /// Get a reference to the event storage, if set.
    #[must_use]
    pub fn event_storage(&self) -> Option<&Arc<dyn ArrowEventStorage>> {
        self.event_storage.as_ref()
    }

    /// Check if event storage is configured for historical event queries.
    ///
    /// Returns true if event storage has been set via `set_event_storage()`.
    #[must_use]
    pub fn has_event_storage(&self) -> bool {
        self.event_storage.is_some()
    }

    /// Get a reference to the subscription manager for real-time event subscriptions.
    #[must_use]
    pub const fn subscription_manager(&self) -> &Arc<SubscriptionManager> {
        &self.subscription_manager
    }

    /// Check if service has authenticated security context.
    ///
    /// Returns true if handshake was successful and security context is set.
    /// Subsequent Flight RPC calls require valid authentication.
    #[must_use]
    pub const fn is_authenticated(&self) -> bool {
        self.security_context.is_some()
    }

    /// Get security context if authenticated.
    ///
    /// Returns the current security context if authentication succeeded.
    /// Contains session token, user ID, and expiration information.
    #[must_use]
    pub const fn security_context(&self) -> Option<&SecurityContext> {
        self.security_context.as_ref()
    }

    /// Set security context after successful authentication.
    ///
    /// Called internally after handshake succeeds to establish authenticated session.
    /// In production, this would be called after JWT validation succeeds.
    pub fn set_security_context(&mut self, context: SecurityContext) {
        self.security_context = Some(context);
    }

    /// Set OIDC validator for JWT authentication.
    ///
    /// Enables JWT validation during the Flight handshake.
    pub fn set_oidc_validator(&mut self, validator: Arc<OidcValidator>) {
        self.oidc_validator = Some(validator);
    }

    /// Whether a validator is installed, i.e. whether the handshake can succeed.
    ///
    /// The Flight handshake is fail-closed: without a validator every handshake
    /// returns `Authentication not configured`, and no data-plane call can mint
    /// the session token it requires. Exposed so the server's construction path
    /// can assert it wired the validator it built rather than mounting a Flight
    /// surface that is permanently unreachable (#783).
    #[must_use]
    pub const fn has_oidc_validator(&self) -> bool {
        self.oidc_validator.is_some()
    }

    /// Convert this service into a gRPC server.
    #[must_use]
    pub fn into_server(self) -> FlightServiceServer<Self> {
        FlightServiceServer::new(self)
    }

    /// Execute GraphQL query and stream Arrow batches.
    ///
    /// Converts GraphQL query results to Arrow Flight format for efficient columnar transfer.
    ///
    /// # Security Integration
    ///
    /// `SecurityContext` flows through the executor for row-level security (RLS):
    ///
    /// **Setup (in fraiseql-server)**:
    /// 1. Import `fraiseql_core::runtime::Executor`
    /// 2. Create `Executor::new(schema, adapter)` with database adapter
    /// 3. Wrap executor in Arc and cast as trait object: `Arc::new(executor) as Arc<dyn
    ///    QueryExecutor>`
    /// 4. Call `flight_service.set_executor(executor_trait_object)`
    ///
    /// **Query Execution with RLS**:
    /// 1. Check `has_executor()` - if true, real execution available
    /// 2. Downcast executor: `executor.downcast_ref::<Executor>()`
    /// 3. Call `executor.execute_with_security(query, variables, &security_context).await`
    /// 4. Convert JSON to Arrow `RecordBatches`
    ///
    /// **Result Streaming**:
    /// 1. Schema message (first)
    /// 2. Data batches (`RecordBatch` messages)
    /// 3. Empty payload signals completion
    pub(crate) async fn execute_graphql_query(
        &self,
        query: &str,
        variables: Option<serde_json::Value>,
        security_context: &fraiseql_core::security::SecurityContext,
    ) -> std::result::Result<impl Stream<Item = std::result::Result<FlightData, Status>>, Status>
    {
        info!(
            user_id = %security_context.user_id,
            "Executing GraphQL query with RLS: {}",
            query
        );

        // Execute query with RLS filtering via executor
        if let Some(executor) = self.executor() {
            // Call executor.execute_with_security() to get JSON result with RLS applied
            let parsed = executor
                .execute_with_security(query, variables.as_ref(), security_context)
                .await
                // #1201: the classification the HTTP transport already routes on,
                // rather than a blanket INTERNAL that tells every gRPC client to
                // retry a query that can never succeed.
                .map_err(|e| crate::flight_server::grpc_status("Query execution failed", &e))?;

            // Convert JSON to Arrow RecordBatches
            let batches = self
                .convert_json_to_arrow_batches(&parsed)
                .map_err(|e| Status::internal(format!("Arrow conversion failed: {e}")))?;

            // Encode the schema header eagerly (must precede the batches so the
            // client can decode the rest of the stream).
            let schema_header =
                batches.first().map(|b| schema_to_flight_data(&b.schema())).transpose()?;

            // Stream the batches through a bounded mpsc channel so the encode
            // step pauses when the consumer is slow (F011 backpressure).
            let stream = spawn_flight_data_stream(move |tx| async move {
                if let Some(header) = schema_header {
                    if tx.send(Ok(header)).await.is_err() {
                        return;
                    }
                }
                for batch in batches {
                    let msg = record_batch_to_flight_data(&batch);
                    if tx.send(msg).await.is_err() {
                        return;
                    }
                }
            });
            Ok(stream)
        } else {
            // No executor configured: refuse rather than return unauthenticated fake data
            tracing::warn!(
                user_id = %security_context.user_id,
                "Arrow Flight query rejected: no database executor configured"
            );
            Err(Status::unavailable(
                "Arrow Flight server has no database executor configured. \
                 Initialize the flight server with FraiseFlightServer::with_executor().",
            ))
        }
    }

    /// Convert a GraphQL JSON result to Arrow `RecordBatch`es.
    ///
    /// Handles the standard GraphQL response envelope `{"data": {...}}`.
    /// Finds the first field inside `data` that is a non-empty array of objects,
    /// infers an Arrow schema from the first row, and converts all rows to columnar
    /// Arrow format.
    ///
    /// Falls back to wrapping the entire JSON as a single `result` string column when:
    /// - The result is a scalar (no array of objects found)
    /// - The `data` field contains only non-array values
    ///
    /// # Errors
    ///
    /// Returns an error string if schema inference or Arrow conversion fails.
    fn convert_json_to_arrow_batches(
        &self,
        json: &serde_json::Value,
    ) -> Result<Vec<RecordBatch>, String> {
        // Extract the data payload from a GraphQL response envelope.
        // Typical structure: {"data": {"field": [...]}, "errors": [...]}.
        let data = json.get("data").unwrap_or(json);

        // Find a non-empty array of objects to convert to columnar Arrow format.
        let rows: Vec<std::collections::HashMap<String, serde_json::Value>> = match data {
            serde_json::Value::Array(arr) => arr
                .iter()
                .filter_map(|v| {
                    v.as_object()
                        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                })
                .collect(),
            serde_json::Value::Object(map) => map
                .values()
                .find_map(|v| {
                    if let serde_json::Value::Array(arr) = v {
                        let converted: Vec<_> = arr
                            .iter()
                            .filter_map(|item| {
                                item.as_object().map(|obj| {
                                    obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                                })
                            })
                            .collect();
                        (!converted.is_empty()).then_some(converted)
                    } else {
                        None
                    }
                })
                .unwrap_or_default(),
            _ => vec![],
        };

        if rows.is_empty() {
            // No columnar data found — wrap the entire JSON as a single string column.
            // This handles scalar results and error-only responses gracefully.
            return encode_json_to_arrow_batch(&json.to_string()).map(|b| vec![b]);
        }

        // Infer Arrow schema from the first row, then convert all rows.
        let schema = crate::schema_gen::infer_schema_from_rows(&rows)
            .map_err(|e| format!("Schema inference failed: {e}"))?;

        let arrow_rows = convert_db_rows_to_arrow(&rows, &schema)
            .map_err(|e| format!("Row conversion failed: {e}"))?;

        let config = ConvertConfig { batch_size: 10_000 };
        let converter = RowToArrowConverter::new(schema, config);
        chunk_into_batches(&arrow_rows, &converter, config.batch_size)
            .map_err(|e| format!("Arrow conversion failed: {e}"))
    }

    /// Execute optimized query on pre-compiled va_* view.
    ///
    /// Uses pre-compiled Arrow schemas, eliminating runtime type inference.
    /// Results are cached if caching is enabled.
    ///
    /// # Security — this path applies no row scoping of any kind
    ///
    /// The built SQL runs directly against the raw database adapter
    /// (`db_adapter.execute_described_query`); the RLS-aware query executor is not
    /// involved, so **no per-user row-level filtering is applied**.
    ///
    /// Nor can the view scope itself. [`ArrowDatabaseAdapter::execute_described_query`]
    /// takes a SQL string and nothing else — there is no per-request session
    /// mechanism on this path, so a `va_*` view that filters on
    /// `current_setting('app.tenant_id')` or any other session variable has
    /// nothing to read. (Earlier revisions of this doc recommended exactly that
    /// as the mitigation; it was never implementable here, and combined with a
    /// cache keyed on SQL text it read as a working isolation story — #716.)
    ///
    /// **Only expose a `va_*` view over Flight if its full contents are readable
    /// by every Flight-authenticated principal.** `security_context` is used for
    /// audit logging and to scope the result cache, so one principal is never
    /// served another's cached rows; that is a containment property of the cache,
    /// not a substitute for authorization.
    ///
    /// # Arguments
    ///
    /// * `view` - View name (e.g., "`va_orders`")
    /// * `filter` - Optional WHERE clause
    /// * `order_by` - Optional ORDER BY clause
    /// * `limit` - Optional LIMIT
    /// * `offset` - Optional OFFSET for pagination
    /// * `security_context` - User's security context (audit logging only; not an RLS filter)
    ///
    /// # Implementation Status
    ///
    /// Currently functional with optimizations:
    /// - Pre-load and cache pre-compiled Arrow schemas from metadata
    /// - Schema optimization with registry
    /// - Database adapter for real data execution (fallback to placeholder if not configured)
    pub(crate) async fn execute_optimized_view(
        &self,
        view: &str,
        filter: Option<String>,
        order_by: Option<String>,
        limit: Option<usize>,
        offset: Option<usize>,
        security_context: &fraiseql_core::security::SecurityContext,
    ) -> std::result::Result<impl Stream<Item = std::result::Result<FlightData, Status>>, Status>
    {
        // Reject a zero limit fail-loud: it is a meaningless request and
        // previously produced a zero-sized batch chunk (`chunks(0)` panics).
        // The clamp at the batch-size site below is defence-in-depth (H38).
        if limit == Some(0) {
            return Err(Status::invalid_argument("OptimizedView `limit` must be greater than 0"));
        }

        // 1. Load pre-compiled Arrow schema from registry
        let schema = self
            .schema_registry
            .get(view)
            .map_err(|e| Status::not_found(format!("Schema not found for view {view}: {e}")))?;

        // 2. Build optimized SQL query (validates filter/order_by for injection safety).
        let sql = build_optimized_sql(view, filter, order_by, limit, offset)?;
        info!(
            user_id = %security_context.user_id,
            "Executing optimized view (no per-user RLS on this path): {}",
            sql
        );

        // 3. Check cache before executing query. Entries are scoped to the requesting principal:
        //    this path applies no row filtering, so the cache must not become a way for one
        //    principal to observe another principal's read (#716).
        let scope = crate::cache::principal_scope(security_context);
        let read = if let Some(cache) = &self.cache {
            if let Some(cached_result) = cache.get(scope, &sql) {
                debug!("Cache hit for query: {}", sql);
                (*cached_result).clone()
            } else {
                // Cache miss: execute query and cache result
                let result = self.execute_described_query_and_cache(scope, &sql).await?;
                result
            }
        } else {
            // No cache: execute query normally
            if let Some(db) = &self.db_adapter {
                db.execute_described_query(&sql)
                    .await
                    .map_err(|e| Status::internal(format!("Database query failed: {e}")))?
            } else {
                #[cfg(any(test, feature = "testing"))]
                {
                    crate::db::DescribedRows::undescribed(execute_placeholder_query(view, limit))
                }
                #[cfg(not(any(test, feature = "testing")))]
                {
                    return Err(Status::failed_precondition(
                        "Arrow Flight server started without a database adapter. \
                         Configure a database adapter or enable the `testing` feature \
                         for development use.",
                    ));
                }
            }
        };

        // 4. Convert database rows to Arrow Values, refusing a registered type that would round a
        //    `numeric`.
        refuse_narrowed_numerics(view, &schema, &read)?;
        let arrow_rows = convert_db_rows_to_arrow(&read.rows, &schema)
            .map_err(|e| Status::internal(format!("Row conversion failed: {e}")))?;

        // 5. Convert to RecordBatches. Clamp the client-derived batch size to
        // [1, 10_000] so it can never be zero (defence-in-depth for H38).
        let config = ConvertConfig {
            batch_size: limit.unwrap_or(10_000).clamp(1, 10_000),
        };
        let converter = RowToArrowConverter::new(schema.clone(), config);

        let batches = chunk_into_batches(&arrow_rows, &converter, config.batch_size)
            .map_err(|e| Status::internal(format!("Arrow conversion failed: {e}")))?;

        info!("Generated {} Arrow batches", batches.len());

        // 6. Convert batches to FlightData and stream to client.
        // Schema header is encoded eagerly so any encoding error surfaces
        // before the stream starts; data batches stream through a bounded
        // channel so the encode step backpressures on the consumer (F011).
        let schema_message = schema_to_flight_data(&schema)?;
        let stream = spawn_flight_data_stream(move |tx| async move {
            if tx.send(Ok(schema_message)).await.is_err() {
                return;
            }
            for batch in batches {
                let msg = record_batch_to_flight_data(&batch);
                if tx.send(msg).await.is_err() {
                    return;
                }
            }
        });
        Ok(stream)
    }

    /// Execute raw query and cache the result under `scope` if caching is enabled.
    ///
    /// `scope` is the requesting principal ([`crate::cache::principal_scope`]) —
    /// required, not optional, so no call site can store an entry that another
    /// principal could read back (#716).
    pub(crate) async fn execute_described_query_and_cache(
        &self,
        scope: crate::cache::CacheScope,
        sql: &str,
    ) -> std::result::Result<crate::db::DescribedRows, Status> {
        let result = if let Some(db) = &self.db_adapter {
            db.execute_described_query(sql)
                .await
                .map_err(|e| Status::internal(format!("Database query failed: {e}")))?
        } else {
            crate::db::DescribedRows::default()
        };

        // Store in cache if available
        if let Some(cache) = &self.cache {
            cache.put(scope, sql.to_string(), Arc::new(result.clone()));
        }

        Ok(result)
    }

    /// Execute multiple SQL queries and stream combined results.
    ///
    /// Efficiently executes multiple queries in sequence and returns combined Arrow results.
    /// Improves throughput by 20-30% compared to individual requests.
    /// Results are cached if caching is enabled, improving throughput further for repeated batches.
    ///
    /// `SecurityContext` is passed through for RLS filtering.
    /// When executor is configured, each query respects RLS policies.
    ///
    /// # Arguments
    ///
    /// * `queries` - Vec of SQL query strings to execute
    /// * `security_context` - User's security context for RLS filtering
    ///
    /// # Returns
    ///
    /// Stream of `FlightData` with combined results from all queries
    #[allow(clippy::cognitive_complexity)] // Reason: multi-query batching with per-query error handling and result aggregation
    pub(crate) async fn execute_batched_queries(
        &self,
        queries: Vec<String>,
        security_context: &fraiseql_core::security::SecurityContext,
    ) -> std::result::Result<impl Stream<Item = std::result::Result<FlightData, Status>>, Status>
    {
        // SECURITY: Raw SQL execution is disabled by default.
        // Clients can supply arbitrary SQL in BatchedQueries tickets, bypassing RLS.
        // Only allow this if explicitly enabled via `with_raw_sql_enabled()`.
        if !self.allow_raw_sql {
            return Err(Status::permission_denied(
                "BatchedQueries raw SQL execution is disabled. Enable with with_raw_sql_enabled().",
            ));
        }

        if queries.is_empty() {
            return Err(Status::invalid_argument("BatchedQueries must contain at least one query"));
        }

        info!(
            user_id = %security_context.user_id,
            query_count = queries.len(),
            "Executing batched queries with RLS"
        );

        let scope = crate::cache::principal_scope(security_context);

        // Execute all queries sequentially
        let mut all_messages: Vec<std::result::Result<FlightData, Status>> = Vec::new();
        // The single stream carries ONE schema message, so every query's
        // inferred schema must match it. Emitting the first query's header for
        // N different schemas produces an undecodable stream (#717).
        let mut emitted_schema: Option<std::sync::Arc<arrow::datatypes::Schema>> = None;

        for query in &queries {
            debug!("Executing batched query: {}", query);

            // Try to get from cache first, scoped to this principal (#716).
            let read = if let Some(cache) = &self.cache {
                if let Some(cached_result) = cache.get(scope, query) {
                    debug!("Cache hit for batched query: {}", query);
                    (*cached_result).clone()
                } else {
                    // Cache miss: execute and cache
                    let result = self.execute_described_query_and_cache(scope, query).await?;
                    result
                }
            } else {
                // No cache: execute normally
                if let Some(db) = &self.db_adapter {
                    db.execute_described_query(query)
                        .await
                        .map_err(|e| Status::internal(format!("Database query failed: {e}")))?
                } else {
                    crate::db::DescribedRows::default()
                }
            };

            // Infer schema from the rows, a `numeric` from its description
            if read.rows.is_empty() {
                continue;
            }

            let inferred_schema = crate::schema_gen::schema_for_read(&read)
                .map_err(|e| Status::internal(format!("Schema inference failed: {e}")))?;

            // Convert to Arrow
            let arrow_rows = convert_db_rows_to_arrow(&read.rows, &inferred_schema)
                .map_err(|e| Status::internal(format!("Row conversion failed: {e}")))?;

            // Convert to RecordBatches
            let config = ConvertConfig { batch_size: 10_000 };
            let converter = RowToArrowConverter::new(inferred_schema.clone(), config);

            let batches = chunk_into_batches(&arrow_rows, &converter, config.batch_size)
                .map_err(|e| Status::internal(format!("Arrow conversion failed: {e}")))?;

            // One schema message describes the whole stream: verify every
            // later query's inferred schema equals it, and error loudly when
            // it does not — a mismatched batch under the first header is
            // undecodable on the client (#717).
            match &emitted_schema {
                None => {
                    all_messages.push(schema_to_flight_data(&inferred_schema));
                    emitted_schema = Some(inferred_schema);
                },
                Some(first) if **first != *inferred_schema => {
                    return Err(Status::invalid_argument(format!(
                        "batched queries produced heterogeneous schemas: a Flight stream \
                         carries one schema header, so every query must return the same \
                         shape. First schema: [{}]; query {:?} returned: [{}]. Run \
                         differently-shaped queries as separate requests.",
                        first
                            .fields()
                            .iter()
                            .map(|f| f.name().as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                        query,
                        inferred_schema
                            .fields()
                            .iter()
                            .map(|f| f.name().as_str())
                            .collect::<Vec<_>>()
                            .join(", "),
                    )));
                },
                Some(_) => {},
            }

            // Add batch messages
            for batch in batches {
                all_messages.push(record_batch_to_flight_data(&batch));
            }
        }

        if all_messages.is_empty() {
            return Err(Status::not_found("All batched queries returned empty results"));
        }

        // Stream the pre-encoded messages through a bounded channel so the
        // gRPC write half exerts backpressure on this task if the client
        // is slow (F011). The messages are already materialised here — the
        // backpressure window is between this task and the gRPC consumer.
        let stream = spawn_flight_data_stream(move |tx| async move {
            for msg in all_messages {
                if tx.send(msg).await.is_err() {
                    return;
                }
            }
        });
        Ok(stream)
    }

    /// Query historical observer events and stream as Arrow data.
    ///
    /// Refuses. This emitted a raw JSON array in `data_body` with an **empty**
    /// `data_header` and `app_metadata: application/json`, on a stream whose
    /// metadata RPCs had advertised a concrete 8-field Arrow schema. There is no
    /// IPC message header, so an Arrow client either decodes nothing or fails at
    /// stream level — it never receives the advertised columns (#1038).
    ///
    /// The advertised schema also disagreed with the payload in three places: it
    /// declared `event_id` where [`HistoricalEvent`] serializes `id`, `org_id` where
    /// the JSON key is `tenant_id`, and typed `data` as `Utf8` where the payload
    /// carries a nested JSON object. So a client hand-decoding the JSON against the
    /// advertised schema mis-mapped two keys and one type. The builder that produced
    /// it (`schema::observer_event_schema`) is deleted as of #1181 — it had no caller
    /// and certified a shape nothing produces.
    ///
    /// [`HistoricalEvent`]: crate::HistoricalEvent
    ///
    /// Implementing it properly means choosing an event contract, and the shape
    /// above is not evidence of one that was ever agreed with a consumer. The
    /// interface boundary is kept and the body left empty until something needs it.
    ///
    /// `ArrowEventStorage` and `set_event_storage` remain, so an embedder keeps the
    /// building blocks; what is withdrawn is this handler's fabricated stream.
    ///
    /// # Arguments
    ///
    /// * `entity_type` - Entity type to filter (e.g., "Order", "User")
    /// * `start_date` - Optional ISO 8601 start date
    /// * `end_date` - Optional ISO 8601 end date
    /// * `limit` - Optional maximum number of events
    pub(crate) fn execute_observer_events(
        &self,
        entity_type: &str,
        _start_date: Option<String>,
        _end_date: Option<String>,
        _limit: Option<usize>,
    ) -> std::result::Result<Response<FlightDataStream>, Status> {
        info!(
            entity_type = %entity_type,
            "Refusing ObserverEvents: the handler produced a JSON blob with no IPC header"
        );

        Err(Status::unimplemented(
            "ObserverEvents is not implemented: this server does not produce an Arrow \
             event stream. Query historical events through the GraphQL API instead.",
        ))
    }

    /// Export table data in bulk with multiple format support.
    ///
    /// # Arguments
    ///
    /// * `table` - Table name to export
    /// * `filter` - Optional WHERE clause filter
    /// * `limit` - Optional row limit
    /// * `format` - Export format: "parquet", "csv", or "json" (default: "parquet")
    /// * `security_context` - Security context for RLS
    #[allow(clippy::cognitive_complexity)] // Reason: multi-format export with format negotiation, query construction, and encoding
    pub(crate) async fn execute_bulk_export(
        &self,
        table: &str,
        filter: Option<String>,
        limit: Option<usize>,
        format: Option<String>,
        security_context: &fraiseql_core::security::SecurityContext,
    ) -> std::result::Result<Response<FlightDataStream>, Status> {
        // H39: BulkExport runs `SELECT * FROM "<table>"` with NO per-user RLS filtering, so
        // it is fail-closed — rejected unless the operator explicitly allow-lists the table
        // via `with_bulk_export_tables`. `None` ⇒ BulkExport disabled entirely.
        let Some(allowed_tables) = self.bulk_export_allowed_tables.as_ref() else {
            return Err(Status::permission_denied(
                "BulkExport is disabled. Enable specific tables with with_bulk_export_tables().",
            ));
        };
        if !allowed_tables.contains(table) {
            return Err(Status::permission_denied(format!(
                "BulkExport is not permitted for table '{table}'."
            )));
        }

        // Parse export format. Default is Parquet when the `parquet` feature is enabled,
        // otherwise JSON Lines (Parquet pulls in the unmaintained thrift 0.17 crate;
        // see deny.toml / security-vulnerabilities.md for context).
        let export_format = match format.as_deref() {
            Some(f) => f
                .parse::<ExportFormat>()
                .map_err(|e| Status::invalid_argument(format!("Invalid format: {}", e)))?,
            #[cfg(feature = "parquet")]
            None => ExportFormat::Parquet,
            #[cfg(not(feature = "parquet"))]
            None => ExportFormat::Json,
        };

        info!(
            user_id = %security_context.user_id,
            table = %table,
            format = ?export_format,
            "Starting bulk export"
        );

        // SECURITY: Reject raw WHERE clause filters — they allow SQL injection. BulkExport
        // applies no per-user row filtering of its own; access is controlled by the table
        // allow-list above, so an allow-listed table is exported in full.
        if filter.is_some() {
            return Err(Status::invalid_argument("BulkExport filter parameter is not supported."));
        }

        // Get database adapter
        let db_adapter = self.db_adapter.as_ref().ok_or_else(|| {
            Status::failed_precondition("Database adapter not configured - cannot export data")
        })?;

        // Build SQL query with quoted table identifier to prevent SQL injection.
        let quoted_table = format!("\"{}\"", table.replace('"', "\"\""));
        let mut sql = format!("SELECT * FROM {quoted_table}");

        if let Some(l) = limit {
            sql.push_str(" LIMIT ");
            sql.push_str(&l.to_string());
        }

        debug!(sql = %sql, "Executing export query");

        // Execute query
        let read = db_adapter
            .execute_described_query(&sql)
            .await
            // A raw-SQL failure here is `DatabaseError`, which classifies as
            // server-side whichever route it takes — unchanged by #1201.
            .map_err(|e| Status::internal(format!("Query execution failed: {e}")))?;

        if read.rows.is_empty() {
            info!(table = %table, "Export returned no rows");
            return Err(Status::not_found(format!(
                "No rows found for export from table: {}",
                table
            )));
        }

        info!(
            table = %table,
            row_count = read.rows.len(),
            "Query returned rows for export"
        );

        // Infer schema from the rows, a `numeric` from its description
        let schema = crate::schema_gen::schema_for_read(&read)
            .map_err(|e| Status::internal(format!("Schema inference failed: {}", e)))?;

        // Convert database rows to Arrow format
        let arrow_rows = convert_db_rows_to_arrow(&read.rows, &schema)
            .map_err(|e| Status::internal(format!("Row conversion failed: {}", e)))?;

        // Convert to RecordBatches
        let config = ConvertConfig { batch_size: 10_000 };
        let converter = RowToArrowConverter::new(schema, config);

        let batches: Vec<RecordBatch> =
            chunk_into_batches(&arrow_rows, &converter, config.batch_size)
                .map_err(|e| Status::internal(format!("Arrow conversion failed: {}", e)))?;

        if batches.is_empty() {
            return Err(Status::internal("No Arrow batches created".to_string()));
        }

        info!(
            table = %table,
            batch_count = batches.len(),
            format = ?export_format,
            "Bulk export started"
        );

        // Export and stream batches through a bounded channel so each batch is
        // serialised only when the consumer is ready for it — peak memory holds
        // the channel-buffer-sized window of serialised payloads rather than the
        // full Vec<FlightData> (F011).
        //
        // One `BatchExportWriter` spans the whole export. Exporting each batch
        // independently emitted a complete, self-contained document per message —
        // N CSV headers, or N Parquet files each with its own footer — which is
        // invisible below the 10 000-row batch size and silently corrupts every
        // export above it (#1036).
        let mime = export_format.mime_type().as_bytes().to_vec();
        let stream = spawn_flight_data_stream(move |tx| async move {
            let mut writer = BatchExportWriter::new(export_format);

            for (index, batch) in batches.iter().enumerate() {
                let msg = match writer.write(batch) {
                    Ok(exported_bytes) => {
                        // Formats that can only emit a complete document (Parquet)
                        // buffer here and produce their bytes in `finish`.
                        if exported_bytes.is_empty() {
                            continue;
                        }
                        info!(
                            batch_index = index,
                            bytes_size = exported_bytes.len(),
                            "Exported batch"
                        );
                        Ok(FlightData {
                            data_body: exported_bytes.into(),
                            app_metadata: mime.clone().into(),
                            ..Default::default()
                        })
                    },
                    Err(e) => Err(Status::internal(format!("Export failed: {e}"))),
                };
                let is_err = msg.is_err();
                if tx.send(msg).await.is_err() || is_err {
                    return;
                }
            }

            // Trailing bytes that complete the document. Empty for the
            // row-oriented formats, which are already complete.
            let trailer = match writer.finish() {
                Ok(trailer) => trailer,
                Err(e) => {
                    let _ = tx.send(Err(Status::internal(format!("Export failed: {e}")))).await;
                    return;
                },
            };
            if !trailer.is_empty() {
                info!(bytes_size = trailer.len(), "Exported document trailer");
                let _ = tx
                    .send(Ok(FlightData {
                        data_body: trailer.into(),
                        app_metadata: mime.clone().into(),
                        ..Default::default()
                    }))
                    .await;
            }
        });
        Ok(Response::new(Box::pin(stream)))
    }

    /// Handle `ClearCache` action
    pub(crate) fn handle_clear_cache(&self) -> ActionResultStream {
        info!("ClearCache action triggered");

        // Clear cache if present
        if let Some(cache) = &self.cache {
            cache.clear();
        }

        let message = "Cache cleared successfully".to_string();
        let result = Ok(arrow_flight::Result {
            body: message.into_bytes().into(),
        });

        let stream = futures::stream::iter(vec![result]);
        Box::pin(stream)
    }

    /// Handle `RefreshSchemaRegistry` action.
    ///
    /// Admin-only action that reloads schema definitions from the database without
    /// disrupting running queries (copy-on-write via `Arc<Schema>`).
    ///
    /// Returns a JSON result with:
    /// - `success`: whether every registered view reloaded
    /// - `reloaded_count`: number of successfully reloaded schemas
    /// - `failed`: one entry per view that did not reload, with its error
    /// - `message`: descriptive message
    ///
    /// The response reports the outcome (#1039). It previously returned
    /// `success: true` unconditionally, *outside* the `if let Some(adapter)` guard,
    /// so a service with no database adapter reported that a reload had started when
    /// nothing had been spawned at all. It never carried `reloaded_count` despite
    /// this doc promising it, and per-view failures were only `warn!`-logged — so an
    /// operator whose refresh silently did nothing was told it had succeeded, and
    /// subsequent queries kept being shaped by the stale schema.
    ///
    /// The reload is awaited rather than spawned. It is a handful of admin-triggered
    /// queries, and a result the caller cannot observe is worth less than the latency
    /// it saves.
    pub(crate) async fn handle_refresh_schema_registry(&self) -> ActionResultStream {
        info!("RefreshSchemaRegistry action triggered");

        let Some(adapter) = self.db_adapter.as_ref() else {
            warn!("RefreshSchemaRegistry: no database adapter is configured");
            return Self::action_json(&serde_json::json!({
                "success": false,
                "reloaded_count": 0,
                "failed": [],
                "message": "No database adapter is configured; no schema could be reloaded.",
            }));
        };

        let outcome = self.schema_registry.reload_all_schemas(adapter.as_ref()).await;

        let message = if outcome.is_complete() {
            format!("Reloaded {} schema(s)", outcome.reloaded)
        } else {
            format!("Reloaded {} schema(s); {} failed", outcome.reloaded, outcome.failed.len())
        };

        if outcome.is_complete() {
            info!(reloaded = outcome.reloaded, "Schema reload completed");
        } else {
            warn!(
                reloaded = outcome.reloaded,
                failed = outcome.failed.len(),
                "Schema reload completed with failures"
            );
        }

        Self::action_json(&serde_json::json!({
            "success": outcome.is_complete(),
            "reloaded_count": outcome.reloaded,
            "failed": outcome.failed,
            "message": message,
        }))
    }

    /// Wrap a JSON value as a single-result action stream.
    fn action_json(value: &serde_json::Value) -> ActionResultStream {
        let result = Ok(arrow_flight::Result {
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()).into(),
        });
        Box::pin(futures::stream::iter(vec![result]))
    }

    /// Handle `GetSchemaVersions` action.
    ///
    /// Returns information about all registered schemas and their versions.
    /// Useful for debugging schema reload issues.
    ///
    /// Returns a JSON result with array of:
    /// - `view_name`: the view name (e.g., "`va_orders`")
    /// - `version`: current schema version number
    /// - `created_at`: when this version was created (ISO 8601)
    pub(crate) fn handle_get_schema_versions(&self) -> ActionResultStream {
        info!("GetSchemaVersions action triggered");

        let versions = self.schema_registry.get_all_versions();

        let schema_infos: Vec<serde_json::Value> = versions
            .iter()
            .map(|(view_name, version, created_at)| {
                serde_json::json!({
                    "view_name": view_name,
                    "version": version,
                    "created_at": created_at.to_rfc3339(),
                })
            })
            .collect();

        let response = serde_json::json!({
            "schemas": schema_infos,
            "count": versions.len(),
        });

        let result = Ok(arrow_flight::Result {
            body: serde_json::to_vec(&response).unwrap_or_else(|_| b"{}".to_vec()).into(),
        });

        let stream = futures::stream::iter(vec![result]);
        Box::pin(stream)
    }

    /// Handle `HealthCheck` action
    pub(crate) fn handle_health_check(&self) -> ActionResultStream {
        info!("HealthCheck action triggered");

        let health_status = serde_json::json!({
            "status": "healthy",
            "version": env!("CARGO_PKG_VERSION"),
            "timestamp": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        });

        let message = health_status.to_string();
        let result = Ok(arrow_flight::Result {
            body: message.into_bytes().into(),
        });

        let stream = futures::stream::iter(vec![result]);
        Box::pin(stream)
    }
}

impl Default for FraiseQLFlightService {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod convert_tests;

#[cfg(test)]
mod backpressure_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use arrow_flight::FlightData;
    use futures::StreamExt;
    use tonic::Status;

    use super::{FLIGHT_DATA_CHANNEL_BUFFER, spawn_flight_data_stream};

    /// F011: when the consumer is slow, the producer must park on
    /// `tx.send()` once `FLIGHT_DATA_CHANNEL_BUFFER` messages are in flight
    /// rather than continuing to produce ahead.
    #[tokio::test]
    async fn producer_parks_when_channel_buffer_full() {
        // Total messages exceed the channel buffer by a healthy margin.
        let total = FLIGHT_DATA_CHANNEL_BUFFER + 6;
        let produced = Arc::new(AtomicUsize::new(0));
        let produced_clone = Arc::clone(&produced);

        let stream = spawn_flight_data_stream(move |tx| async move {
            for i in 0..total {
                let msg: std::result::Result<FlightData, Status> = Ok(FlightData {
                    data_body: vec![i as u8].into(),
                    ..Default::default()
                });
                if tx.send(msg).await.is_err() {
                    return;
                }
                produced_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        // Pin the stream so we can poll it incrementally.
        let mut stream = Box::pin(stream);

        // Let the producer run ahead as far as the channel allows.
        // ReceiverStream + bounded channel(N) means the producer can
        // enqueue up to N + 1 messages before parking (N in the channel,
        // 1 in the `send()` future).
        tokio::time::sleep(Duration::from_millis(50)).await;

        let ahead = produced.load(Ordering::SeqCst);
        assert!(
            ahead <= FLIGHT_DATA_CHANNEL_BUFFER + 1,
            "producer ran ahead by {ahead} messages (buffer is {FLIGHT_DATA_CHANNEL_BUFFER}); \
             backpressure is not engaged"
        );
        assert!(
            ahead >= FLIGHT_DATA_CHANNEL_BUFFER,
            "producer only produced {ahead} messages before parking; expected to fill the buffer"
        );

        // Consume the stream and verify we receive all messages.
        let mut received = 0_usize;
        while stream.next().await.is_some() {
            received += 1;
        }
        assert_eq!(received, total);
        assert_eq!(produced.load(Ordering::SeqCst), total);
    }

    /// If the consumer drops the stream, the producer must terminate cleanly
    /// without leaking the spawned task.
    #[tokio::test]
    async fn producer_exits_when_consumer_drops() {
        let produced = Arc::new(AtomicUsize::new(0));
        let produced_clone = Arc::clone(&produced);

        let stream = spawn_flight_data_stream(move |tx| async move {
            for i in 0..1_000_usize {
                let msg: std::result::Result<FlightData, Status> = Ok(FlightData {
                    data_body: vec![(i % 256) as u8].into(),
                    ..Default::default()
                });
                if tx.send(msg).await.is_err() {
                    return;
                }
                produced_clone.fetch_add(1, Ordering::SeqCst);
            }
        });

        let mut stream = Box::pin(stream);

        // Pull two messages, then drop the consumer.
        for _ in 0..2 {
            stream.next().await.unwrap().unwrap();
        }
        drop(stream);

        // Give the producer task a moment to observe the channel close
        // and exit.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // The producer should not have iterated the full 1000 items.
        let final_count = produced.load(Ordering::SeqCst);
        assert!(
            final_count < 1_000,
            "producer kept running after consumer dropped (produced {final_count})"
        );
    }
}

#[cfg(test)]
mod bulk_export_authz_tests {
    #![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

    use tonic::Code;

    use super::FraiseQLFlightService;

    /// Build a minimal authenticated core `SecurityContext` for the export call.
    fn test_security_context() -> fraiseql_core::security::SecurityContext {
        let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("user-1".to_string()),
            scopes:       vec![],
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            email:        None,
            display_name: None,
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        };
        fraiseql_core::security::SecurityContext::from_user(&user, "req-1".to_string())
    }

    #[test]
    fn bulk_export_disabled_by_default() {
        assert!(FraiseQLFlightService::new().bulk_export_allowed_tables.is_none());
    }

    /// `Response<FlightDataStream>` is not `Debug`, so `unwrap_err()` is unavailable;
    /// pull the `Status` out by hand.
    async fn export_err_code(svc: &FraiseQLFlightService, table: &str) -> Code {
        match svc.execute_bulk_export(table, None, None, None, &test_security_context()).await {
            Ok(_) => panic!("expected BulkExport to error for table '{table}'"),
            Err(status) => status.code(),
        }
    }

    #[tokio::test]
    async fn bulk_export_rejected_when_disabled() {
        let svc = FraiseQLFlightService::new();
        assert_eq!(
            export_err_code(&svc, "orders").await,
            Code::PermissionDenied,
            "H39: BulkExport must be fail-closed (disabled) by default"
        );
    }

    #[tokio::test]
    async fn bulk_export_rejected_for_non_allowlisted_table() {
        let svc = FraiseQLFlightService::new().with_bulk_export_tables(["orders"]);
        assert_eq!(
            export_err_code(&svc, "users").await,
            Code::PermissionDenied,
            "H39: a table not on the allow-list must be denied"
        );
    }

    #[tokio::test]
    async fn bulk_export_allowlisted_table_passes_authz_gate() {
        // An allow-listed table passes the authz gate; with no db adapter configured the
        // call then fails at the adapter check (failed_precondition) — proving the gate
        // itself did NOT deny (it would otherwise be permission_denied).
        let svc = FraiseQLFlightService::new().with_bulk_export_tables(["orders"]);
        assert_eq!(
            export_err_code(&svc, "orders").await,
            Code::FailedPrecondition,
            "an allow-listed table must pass the authz gate (then fail on the missing adapter)"
        );
    }
}

#[cfg(test)]
mod chunk_into_batches_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema};

    use super::chunk_into_batches;
    use crate::convert::{ConvertConfig, RowToArrowConverter, Value};

    fn converter(batch_size: usize) -> RowToArrowConverter {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("name", DataType::Utf8, true),
        ]));
        RowToArrowConverter::new(schema, ConvertConfig { batch_size })
    }

    #[test]
    fn zero_batch_size_does_not_panic_on_empty_input() {
        // `slice::chunks(0)` panics regardless of length — even on an empty
        // slice. The helper floors the size at 1, so a client `limit = 0`
        // (audit H38) can no longer abort the worker.
        let batches = chunk_into_batches(&[], &converter(0), 0).expect("must not panic");
        assert!(batches.is_empty(), "{batches:?}");
    }

    #[test]
    fn zero_batch_size_still_returns_all_rows() {
        let rows = vec![
            vec![Some(Value::Int(1)), Some(Value::String("a".to_string()))],
            vec![Some(Value::Int(2)), Some(Value::String("b".to_string()))],
            vec![Some(Value::Int(3)), None],
        ];
        let batches = chunk_into_batches(&rows, &converter(0), 0).expect("must not panic");
        let total: usize = batches.iter().map(arrow::array::RecordBatch::num_rows).sum();
        assert_eq!(total, 3, "all rows convert even when batch_size is 0 (floored to 1)");
    }
}

/// #1036 — the bytes a `BulkExport` actually puts on the wire must form ONE document.
///
/// These drive `execute_bulk_export` itself rather than the exporter, because the
/// export layer being correct does not make the stream correct: the service is what
/// decides whether the document framing is emitted once or once per batch.
#[cfg(test)]
mod bulk_export_document_tests {
    #![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

    use std::{collections::HashMap, sync::Arc};

    use async_trait::async_trait;
    use futures::StreamExt;

    use super::FraiseQLFlightService;
    use crate::db::{ArrowDatabaseAdapter, DatabaseResult, DescribedRows};

    /// Returns `rows` single-column rows for any query.
    ///
    /// Shared by every Flight test in this file — enough rows to cross the
    /// 10 000-row bulk-export boundary, exactly one to let a schema reload infer,
    /// or none to make inference fail. One mock rather than three keeps the
    /// `lint-async-trait` ratchet honest: every `async_trait` impl under `src/`
    /// counts against it, and test mocks should not inflate a budget meant for
    /// production dyn-dispatch. (The ratchet greps for the attribute as text, so
    /// naming it in prose would count too.)
    pub(super) struct RowsAdapter {
        pub(super) rows: usize,
    }

    // Reason: the adapter trait's methods are async; impls must match its signatures.
    #[async_trait]
    impl ArrowDatabaseAdapter for RowsAdapter {
        async fn execute_described_query(&self, _sql: &str) -> DatabaseResult<DescribedRows> {
            Ok(DescribedRows::undescribed(
                (0..self.rows)
                    .map(|i| {
                        let mut row = HashMap::new();
                        row.insert("id".to_string(), serde_json::json!(i.to_string()));
                        row
                    })
                    .collect(),
            ))
        }
    }

    fn test_security_context() -> fraiseql_core::security::SecurityContext {
        let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
            user_id:      fraiseql_core::types::UserId::new("user-1".to_string()),
            scopes:       vec![],
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            email:        None,
            display_name: None,
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        };
        fraiseql_core::security::SecurityContext::from_user(&user, "req-1".to_string())
    }

    /// Reassemble the export the way a consumer must: concatenate every message's
    /// `data_body` in stream order.
    async fn exported_csv_document(rows: usize) -> String {
        let svc = FraiseQLFlightService::new_with_db(Arc::new(RowsAdapter { rows }))
            .with_bulk_export_tables(["orders"]);

        let response = svc
            .execute_bulk_export(
                "orders",
                None,
                None,
                Some("csv".to_string()),
                &test_security_context(),
            )
            .await
            .unwrap_or_else(|status| panic!("export failed: {status:?}"));

        let mut stream = response.into_inner();
        let mut document = Vec::new();
        while let Some(item) = stream.next().await {
            document.extend_from_slice(&item.unwrap().data_body);
        }
        String::from_utf8(document).unwrap()
    }

    /// A single-batch export was always correct, which is why every pre-#1036 test
    /// passed. Pinned so the boundary case stays covered from both sides.
    #[tokio::test]
    async fn single_batch_export_carries_one_header() {
        let document = exported_csv_document(3).await;
        let headers = document.lines().filter(|line| *line == "id").count();
        assert_eq!(headers, 1, "a single-batch export must carry one header:\n{document}");
    }

    /// 10 001 rows chunk into two batches, so this is the smallest export that
    /// exercises the multi-batch path at the service's own `batch_size: 10_000`.
    #[tokio::test]
    async fn multi_batch_export_streams_exactly_one_header() {
        let document = exported_csv_document(10_001).await;
        let headers = document.lines().filter(|line| *line == "id").count();
        assert_eq!(
            headers, 1,
            "a multi-batch export must carry exactly one header row, got {headers}"
        );
    }

    /// One header, but still every row — the fix must not drop batches.
    #[tokio::test]
    async fn multi_batch_export_streams_every_row() {
        let document = exported_csv_document(10_001).await;
        let non_empty = document.lines().filter(|line| !line.trim().is_empty()).count();
        assert_eq!(non_empty, 10_002, "expected 1 header + 10 001 data rows");
    }
}

/// #1039 — the `RefreshSchemaRegistry` response must report what the reload did.
///
/// The only pre-existing test built a service with no adapter and asserted that
/// `do_action` returned `Ok`. Because the handler answered `success: true`
/// unconditionally and no adapter meant no reload was even spawned, that assertion
/// held for every possible implementation — including one that did nothing at all.
#[cfg(test)]
mod refresh_schema_registry_tests {
    #![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

    use std::sync::Arc;

    use futures::StreamExt;

    use super::{FraiseQLFlightService, bulk_export_document_tests::RowsAdapter};

    /// Run the action and decode its single JSON result.
    async fn refresh_body(svc: &FraiseQLFlightService) -> serde_json::Value {
        let mut stream = svc.handle_refresh_schema_registry().await;
        let result = stream
            .next()
            .await
            .expect("the action must produce a result")
            .expect("the result must not be an error");
        serde_json::from_slice(&result.body).expect("the body must be JSON")
    }

    /// With no adapter nothing can reload, so the response must not claim success.
    #[tokio::test]
    async fn no_adapter_reports_failure_rather_than_a_started_reload() {
        let body = refresh_body(&FraiseQLFlightService::new()).await;

        assert_eq!(body["success"], serde_json::json!(false), "body: {body}");
        assert_eq!(body["reloaded_count"], serde_json::json!(0), "body: {body}");
    }

    /// A successful reload reports the count the documented contract promises, and
    /// covers every *registered* view.
    ///
    /// The extra view matters: the reload used to iterate a hardcoded
    /// `["va_orders", "va_users", "ta_orders", "ta_users"]`, so asserting against
    /// only the defaults would pass whether or not the hardcoding was fixed. A view
    /// that list can never contain is what makes this test discriminate.
    #[tokio::test]
    async fn successful_reload_covers_every_registered_view() {
        use arrow::datatypes::{DataType, Field, Schema};

        let svc = FraiseQLFlightService::new_with_db(Arc::new(RowsAdapter { rows: 1 }));

        let defaults = svc.schema_registry.len();
        assert!(defaults > 0, "the fixture needs registered views");

        svc.schema_registry.register(
            "va_invoices",
            Arc::new(Schema::new(vec![Field::new("id", DataType::Utf8, true)])),
        );
        let registered = svc.schema_registry.len();
        assert_eq!(registered, defaults + 1, "the extra view must be registered");

        let body = refresh_body(&svc).await;

        assert_eq!(body["success"], serde_json::json!(true), "body: {body}");
        assert_eq!(
            body["reloaded_count"],
            serde_json::json!(registered),
            "every registered view must reload, not a hardcoded list: {body}"
        );
    }

    /// A per-view failure must reach the operator instead of being `warn!`-logged
    /// and reported as success.
    #[tokio::test]
    async fn a_failing_reload_is_reported_not_swallowed() {
        let svc = FraiseQLFlightService::new_with_db(Arc::new(RowsAdapter { rows: 0 }));

        let body = refresh_body(&svc).await;

        assert_eq!(body["success"], serde_json::json!(false), "body: {body}");
        assert_eq!(body["reloaded_count"], serde_json::json!(0), "body: {body}");
        assert!(
            !body["failed"].as_array().expect("failed must be an array").is_empty(),
            "the failing views must be named: {body}"
        );
    }
}

#[cfg(test)]
mod graphql_decimal_tests {
    #![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

    use arrow::{array::StringArray, datatypes::DataType};

    use super::FraiseQLFlightService;

    /// A GraphQL `Decimal` travels as a string of its digits, so a `GraphQLQuery` ticket's
    /// result carries it as `Utf8` with every digit: typing it from its value is
    /// what keeps it exact here.
    #[test]
    fn a_graphql_decimal_arrives_as_its_digits() {
        let result = serde_json::json!({
            "data": { "orders": [{ "total": "12345678901234567.89" }, { "total": "1.50" }] }
        });
        let batches = FraiseQLFlightService::new().convert_json_to_arrow_batches(&result).unwrap();
        let total = batches[0].column_by_name("total").unwrap();
        assert_eq!(total.data_type(), &DataType::Utf8);
        let total = total.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(total.value(0), "12345678901234567.89");
        assert_eq!(total.value(1), "1.50");
    }
}
