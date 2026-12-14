//! Shared execution context — holds all state shared across executor sub-components.
//!
//! [`ExecutorContext`] is the single source of truth for the schema, adapter,
//! configuration, and caches used during query execution. It is always accessed
//! via `Arc<ExecutorContext>` so sub-executors can be cheaply cloned.

use std::{collections::HashMap, sync::Arc};

use moka::sync::Cache as MokaCache;

use super::support::relay::RelayDispatch;
use crate::{
    backend::{
        AdminSqlOutcome, AdminSqlRequest, ResultCacheStats,
        traits::DatabaseAdapter,
        types::{DatabaseType, PoolMetrics, QueryStatEntry},
    },
    cache::ViewName,
    error::Result,
    runtime::{QueryMatcher, QueryPlanner, RuntimeConfig},
    schema::{CallerIntrospection, CompiledSchema},
};

/// All shared state for an executor instance.
///
/// Constructed once at `Executor::new()` / `Executor::with_config()` and then
/// stored as `Arc<ExecutorContext>`. Sub-executors (query runner, mutation
/// runner, etc.) each hold a clone of this `Arc`.
pub(super) struct ExecutorContext {
    /// Compiled schema with optimized SQL templates.
    pub(super) schema: CompiledSchema,

    /// The compiled schema's version (its content hash), computed **once** here
    /// at construction (`CompiledSchema::content_hash()` re-serialises + hashes
    /// the whole schema — far too expensive to call per-mutation). Stamped onto
    /// every change-log outbox row's `schema_version` column so a row records the
    /// deployment that produced it (the #378 replay / zero-downtime correctness
    /// handle). A per-deployment constant — it changes on any schema change.
    pub(super) schema_version: Arc<str>,

    /// The context of the same executor that clients are served from, when this one is its
    /// [functions view](super::Executor::for_functions); `None` when this one is it. A
    /// request-path reader built on this context reads that one.
    pub(super) public: Option<Arc<ExecutorContext>>,

    /// How each nested object field's rows are gated by its type's row security —
    /// decided once, here, from the schema and the RLS policy's declared paths.
    pub(super) nested_row_gates: super::runners::query_nested::NestedRowGates,

    /// Which fields of the schema read a page of rows, for the complexity score and
    /// the cost budget — decided once, here, from the schema and `max_page_size`.
    pub(super) list_shapes: Arc<crate::graphql::list_shapes::ListShapes>,

    /// Shared database adapter for query execution.
    pub(super) adapter: Arc<dyn DatabaseAdapter>,

    /// The adapter's type, named by the constructor that still knew it — the erased
    /// `adapter` cannot say — and carried over by a rebuild with the adapter itself.
    pub(super) adapter_name: &'static str,

    /// Type-erased **write** capability slot.
    ///
    /// The write handle: `Some` exactly when the executor was built through a constructor
    /// bounded on [`Writer`](crate::backend::Writer) — implementing `execute_write` is the
    /// capability (ruling AA 6).
    ///
    /// Every write dispatch takes its handle from here, so **obtaining the handle is
    /// the check**. That is the property a boolean does not have: there is no way to
    /// reach the database and forget to consult it. It is the shape `relay` next door
    /// already uses.
    pub(super) writer: Option<Arc<dyn crate::backend::Writer>>,

    /// Type-erased relay capability slot.
    ///
    /// `Some` when constructed via `new_with_relay`. `None` returns a
    /// `FraiseQLError::Validation` for relay queries — no `unreachable!()`.
    pub(super) relay: Option<Arc<dyn RelayDispatch>>,

    /// Query matching engine (stateless).
    pub(super) matcher: QueryMatcher,

    /// Query execution planner (stateless).
    pub(super) planner: QueryPlanner,

    /// Runtime configuration (timeouts, complexity limits, etc.).
    pub(super) config: RuntimeConfig,

    /// Pre-built introspection responses for `__schema` and `__type`, answered per
    /// caller: a `requires_role` operation is listed only to a caller who may run it.
    pub(super) introspection: CallerIntrospection,

    /// The output types introspection publishes, which every response is completed
    /// against (§ 6.4.4, #1522).
    pub(super) output_types: crate::runtime::completion::OutputTypes,

    /// O(1) lookup index for Relay `node(id)` queries.
    pub(super) node_type_index: HashMap<String, Arc<str>>,

    /// Where each type's documents hold a `Decimal`, so a read keeps their digits.
    pub(super) decimals: crate::runtime::DecimalIndex,

    /// GATE-1 query-structure validator (depth / complexity / alias / size),
    /// resolved once at construction: the embedder-installed
    /// `RuntimeConfig::query_validation` when set, otherwise derived from the
    /// compiled schema's declared `[validation]` limits (#379), an undeclared
    /// depth being `DEFAULT_MAX_QUERY_DEPTH`. Always present: a bound binds on
    /// every transport that reaches the executor, not just the `/graphql` stage.
    pub(super) gate1: crate::security::QueryValidator,

    /// Classified documents, keyed by an xxh3 hash of the document and the selected
    /// operation; each entry carries both, and a hit is confirmed against them.
    pub(super) parse_cache: MokaCache<u64, Arc<super::support::classify::CachedClassification>>,

    /// The documents this executor's requests parsed, by source (see
    /// [`DocumentCache`](crate::graphql::DocumentCache)).
    pub(super) documents: crate::graphql::DocumentCache,

    /// Projected introspection responses, keyed by a hash of the normalised
    /// selection set (#F7).
    ///
    /// `__schema` must follow the client's selection set (GraphQL § 6.3), which
    /// the pre-built response could not do. Projecting per request would trade
    /// away the "zero-cost at runtime" property the canned response existed for
    /// — except that projection is a **pure function of the selection set**, and
    /// the space of introspection selection sets seen in the wild is tiny and
    /// repetitive: `GraphiQL` sends one canonical query, Apollo sends one, each
    /// codegen tool sends one, and they do not vary between page loads. Memoised
    /// by shape, it is a table lookup again after the first hit.
    ///
    /// Stores the projected `Value` behind an `Arc` so a hit is an O(1)
    /// ref-count bump, matching how the unprojected response was served.
    pub(super) introspection_projections: MokaCache<u64, Arc<serde_json::Value>>,
}

impl ExecutorContext {
    /// The write handle, or the refusal that names both gates.
    ///
    /// The single adjudication of "may this executor write?". Both the document path
    /// (`execute_mutation_query`) and the five typed write entries resolve it here, so
    /// there is one decision rather than one per entry point — and the entries that
    /// used to have no check at all cannot regain that state, because they need the
    /// return value to dispatch.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Validation`] naming the mutation when the executor was built
    /// read-only.
    pub(super) fn writer(&self, mutation_name: &str) -> Result<&dyn crate::backend::Writer> {
        self.writer.as_deref().ok_or_else(|| crate::error::FraiseQLError::Validation {
            message: format!(
                "Mutation '{mutation_name}' cannot be executed: the configured database \
                 adapter is read-only, so this executor runs no mutations. A write-capable \
                 adapter implements `Writer` \
                 (`execute_write`), and the executor is built with `Executor::new` or \
                 `Executor::with_config`. `PostgresAdapter` does; `FraiseWireAdapter` \
                 deliberately does not."
            ),
            path:    None,
        })
    }

    /// Return current connection pool metrics.
    pub(super) fn pool_metrics(&self) -> PoolMetrics {
        self.adapter.pool_metrics()
    }

    /// Which backend this executor is bound to.
    pub(super) fn database_type(&self) -> DatabaseType {
        self.adapter.database_type()
    }

    /// Whether the backend is reachable.
    pub(super) async fn health_check(&self) -> Result<()> {
        self.adapter.health_check().await
    }

    /// The role the adapter's connections log in as.
    pub(super) async fn connected_role(&self) -> Result<String> {
        let rows = self.adapter.execute_raw_query("SELECT current_user::text AS role").await?;
        rows.first()
            .and_then(|row| row.get("role"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| crate::error::FraiseQLError::Internal {
                message: "`SELECT current_user` returned no role".to_string(),
                source:  None,
            })
    }

    /// The slowest `limit` statements the backend is willing to report.
    pub(super) async fn query_stats(&self, limit: u32) -> Result<Vec<QueryStatEntry>> {
        self.adapter.query_stats(limit).await
    }

    /// One statement's stats by backend-assigned id.
    pub(super) async fn query_stats_by_id(&self, id: &str) -> Result<Option<QueryStatEntry>> {
        self.adapter.query_stats_by_id(id).await
    }

    /// Discard the backend's accumulated statement statistics.
    pub(super) async fn reset_query_stats(&self) -> Result<()> {
        self.adapter.reset_query_stats().await
    }

    /// Adapter-level result-cache counters, or `None` when no cache is active.
    pub(super) fn result_cache_stats(&self) -> Option<ResultCacheStats> {
        self.adapter.result_cache_stats()
    }

    /// Evict every entry from the adapter-level result cache.
    pub(super) async fn clear_result_cache(&self) -> Result<Option<usize>> {
        self.adapter.clear_result_cache().await
    }

    /// Refuse adapter-level result-cache entries derived from the given views.
    pub(super) async fn invalidate_views(&self, views: &[ViewName]) -> Result<()> {
        self.adapter.invalidate_views(views).await
    }

    /// The backend's plan for a statement, as its own JSON shape.
    pub(super) async fn explain_query(
        &self,
        sql: &str,
        params: &[serde_json::Value],
    ) -> Result<serde_json::Value> {
        self.adapter.explain_query(sql, params).await
    }

    /// Tell the backend the compiled schema changed, so it can drop anything it
    /// derived from the old one.
    pub(super) fn on_schema_reload(&self) {
        self.adapter.on_schema_reload();
    }

    /// See [`Executor::refuse_standby_unreadable_sources`](super::Executor).
    pub(super) async fn refuse_standby_unreadable_sources(
        &self,
        schema: &CompiledSchema,
    ) -> Result<()> {
        crate::schema::refuse_standby_unreadable_sources(&*self.adapter, schema).await
    }

    /// See [`Executor::refuse_unbound_rls_sources`](super::Executor).
    pub(super) async fn refuse_unbound_rls_sources(&self, schema: &CompiledSchema) -> Result<()> {
        crate::schema::refuse_unbound_rls_sources(&*self.adapter, schema).await
    }

    /// See [`Executor::refuse_unfiltered_relation_scopes`](super::Executor).
    pub(super) async fn refuse_unfiltered_relation_scopes(
        &self,
        schema: &CompiledSchema,
    ) -> Result<()> {
        crate::schema::refuse_unfiltered_relation_scopes(&*self.adapter, schema).await
    }

    /// See [`Executor::refuse_unproven_native_joins`](super::Executor).
    pub(super) async fn refuse_unproven_native_joins(&self, schema: &CompiledSchema) -> Result<()> {
        crate::schema::refuse_unproven_native_joins(&*self.adapter, schema).await
    }

    /// See [`Executor::header_variables_read_by_policies`](super::Executor).
    pub(super) async fn header_variables_read_by_policies(
        &self,
        schema: &CompiledSchema,
    ) -> Result<Vec<crate::schema::PolicySettingRead>> {
        crate::schema::header_variables_read_by_policies(schema, &*self.adapter).await
    }

    /// See [`Executor::missing_locale_collations`](super::Executor).
    pub(super) async fn missing_locale_collations(
        &self,
        schema: &CompiledSchema,
    ) -> Result<Vec<String>> {
        crate::schema::missing_locale_collations(&*self.adapter, schema).await
    }

    /// Execute one server-composed DDL statement.
    ///
    /// Private to this module: the only public door onto it is
    /// [`Executor::drop_tenant_schema`], which composes the statement itself.
    pub(super) async fn execute_ddl(&self, ddl: &str) -> Result<()> {
        self.adapter.execute_raw_query(ddl).await.map(|_| ())
    }

    /// Run the admin-SQL route's bounded statement.
    pub(super) async fn execute_admin_sql(
        &self,
        request: &AdminSqlRequest,
    ) -> Result<AdminSqlOutcome> {
        self.adapter.execute_admin_sql(request).await
    }
}
