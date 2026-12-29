//! The schema gates: every check a compiled schema must pass before a server serves it.
//!
//! One set, run wherever a schema comes into service, so a gate added here reaches each of
//! them and none can be skipped by one path alone. A schema's checks are in two halves:
//!
//! - [`check_static`] reads only the schema and the [`GateContext`] it is served under;
//! - [`check_live`] reads the database the schema is served from, through [`LiveGates`].
//!
//! Each gate's rule, and the words it refuses with, stay with the gate in
//! [`initialization`](super::initialization); this module decides which run.

use fraiseql_core::{
    db::DatabaseAdapter,
    error::Result as CoreResult,
    schema::{CompiledSchema, PolicySettingRead},
};

use super::initialization;
use crate::server_config::{CacheCrossInstance, ServerConfig};

/// What a schema is served under, as far as its gates need to know.
///
/// The default is a server with no cache and no enrichment resolver.
#[derive(Debug, Clone, Default)]
pub struct GateContext {
    /// Whether the query result cache in front of the schema's reads is on.
    cache_enabled:       bool,
    /// How the cache hears of other servers' writes.
    cross_instance:      CacheCrossInstance,
    /// Whether something resolves the enriched identity the schema may read.
    #[cfg(feature = "auth")]
    resolves_enrichment: bool,
    /// The enriched fields `[identity.enrichment]` `map` produces.
    #[cfg(feature = "auth")]
    enrichment_produces: Vec<String>,
}

impl GateContext {
    /// The context boot serves a schema under: everything read from `config`.
    #[must_use]
    #[cfg_attr(not(feature = "auth"), allow(clippy::missing_const_for_fn))] // Reason: without `auth` it only copies two fields
    pub fn for_boot(config: &ServerConfig) -> Self {
        Self {
            cache_enabled: config.cache_enabled,
            cross_instance: config.cache_cross_instance,
            #[cfg(feature = "auth")]
            resolves_enrichment: enrichment_enabled(config),
            #[cfg(feature = "auth")]
            enrichment_produces: config
                .identity
                .as_ref()
                .and_then(|identity| identity.enrichment.as_ref())
                .map_or_default(|enrichment| enrichment.map.values().cloned().collect()),
        }
    }

    /// This context with the query result cache on or off, as the server that serves the
    /// schema has it.
    #[must_use]
    pub const fn with_cache_enabled(mut self, cache_enabled: bool) -> Self {
        self.cache_enabled = cache_enabled;
        self
    }

    /// This context with something resolving the enriched identity, or not, as the server
    /// that serves the schema has it: after boot, the configured resolver or an embedder's.
    #[cfg(feature = "auth")]
    #[must_use]
    pub const fn with_resolves_enrichment(mut self, resolves_enrichment: bool) -> Self {
        self.resolves_enrichment = resolves_enrichment;
        self
    }
}

/// Whether `config` resolves the enriched identity: `[identity.enrichment].enabled`.
#[cfg(feature = "auth")]
pub fn enrichment_enabled(config: &ServerConfig) -> bool {
    config
        .identity
        .as_ref()
        .and_then(|identity| identity.enrichment.as_ref())
        .is_some_and(|enrichment| enrichment.enabled)
}

/// Run every gate that reads only `schema` and the context it is served under.
///
/// # Errors
///
/// The first gate's refusal: `ServerError::ConfigError` naming what the schema declares
/// that cannot be served.
pub fn check_static(schema: &CompiledSchema, ctx: &GateContext) -> crate::Result<()> {
    // At-rest field encryption: the write path does not encrypt (H12), so a field marked
    // for it would be stored in plaintext.
    initialization::field_encryption_unsupported_check(schema)?;
    // A relay query that does not return a Relay type: the loader refuses one, and a schema
    // built in memory reaches the server without passing it.
    let violations = schema.relay_query_type_violations();
    if !violations.is_empty() {
        return Err(crate::ServerError::ConfigError(format!(
            "a relay query does not return a Relay type:\n  - {}",
            violations.join("\n  - ")
        )));
    }
    // A relay query keyed on a restricted field: the loader refuses one, and a schema built
    // in memory reaches the server without passing it.
    let violations = schema.relay_cursor_field_violations();
    if !violations.is_empty() {
        return Err(crate::ServerError::ConfigError(format!(
            "a relay query is keyed on a restricted field:\n  - {}",
            violations.join("\n  - ")
        )));
    }
    // A schema that reads enriched identity needs something to resolve it.
    #[cfg(feature = "auth")]
    initialization::enrichment_readers_resolved_check(schema, ctx.resolves_enrichment)?;
    #[cfg(not(feature = "auth"))]
    super::enrichment_without_auth::enrichment_readers_need_auth_check(schema)?;
    #[cfg(feature = "auth")]
    initialization::locale_enrichment_fields_check(schema, &ctx.enrichment_produces)?;
    // A `static_enriched` field the schema never reads answers nothing.
    initialization::static_enriched_fields_check(schema)?;
    // Cache + RLS safety, the declarations-only half.
    initialization::tenant_isolation_declaration_check(schema, ctx.cache_enabled)?;
    // The compiler refuses an unattributable mutation, so a schema carrying one was
    // hand-authored or compiled by an older CLI.
    initialization::unattributable_mutation_check(schema, ctx.cache_enabled)?;
    // Declared cache TTLs with the cache off are silently inert — say so.
    initialization::warn_on_inert_cache_ttls(schema, ctx.cache_enabled);
    // And the converse: the cache is on and no query opted into it.
    initialization::warn_when_nothing_is_cacheable(schema, ctx.cache_enabled);
    // The cache is per process, so an entry without expiry is stale on every other.
    initialization::warn_on_entries_no_other_server_evicts(
        schema,
        ctx.cache_enabled,
        ctx.cross_instance,
    );
    Ok(())
}

/// What the live gates read from the database a schema is served from.
///
/// Implemented for the adapter boot serves from and for an executor, through which a
/// schema reached after boot is served.
#[async_trait::async_trait]
pub trait LiveGates: Send + Sync {
    /// Whether reads apply session variables.
    fn applies_session_variables(&self) -> bool;
    /// The ICU collations `schema`'s `[locale]` allows that the database does not have.
    async fn missing_locale_collations(&self, schema: &CompiledSchema) -> CoreResult<Vec<String>>;
    /// The row-level security policies that read a session variable taken from a header.
    async fn header_variables_read_by_policies(
        &self,
        schema: &CompiledSchema,
    ) -> CoreResult<Vec<PolicySettingRead>>;
    /// Refuse a declared RLS posture that does not bind the roles reads run as.
    async fn refuse_unbound_rls_sources(&self, schema: &CompiledSchema) -> CoreResult<()>;
    /// Refuse a relation-scoped fact table its relation does not filter.
    async fn refuse_unfiltered_relation_scopes(&self, schema: &CompiledSchema) -> CoreResult<()>;
    /// Refuse a source a hot standby cannot read, when reads go to standbys.
    async fn refuse_standby_unreadable_sources(&self, schema: &CompiledSchema) -> CoreResult<()>;
    /// Refuse a proven native join whose column the database does not have.
    async fn refuse_unproven_native_joins(&self, schema: &CompiledSchema) -> CoreResult<()>;
}

#[async_trait::async_trait]
impl<A: DatabaseAdapter + Send + Sync> LiveGates
    for fraiseql_core::cache::CachedDatabaseAdapter<A>
{
    fn applies_session_variables(&self) -> bool {
        DatabaseAdapter::applies_session_variables(self)
    }

    async fn missing_locale_collations(&self, schema: &CompiledSchema) -> CoreResult<Vec<String>> {
        fraiseql_core::schema::missing_locale_collations(self, schema).await
    }

    async fn header_variables_read_by_policies(
        &self,
        schema: &CompiledSchema,
    ) -> CoreResult<Vec<PolicySettingRead>> {
        fraiseql_core::schema::header_variables_read_by_policies(schema, self).await
    }

    async fn refuse_unbound_rls_sources(&self, schema: &CompiledSchema) -> CoreResult<()> {
        fraiseql_core::schema::refuse_unbound_rls_sources(self, schema).await
    }

    async fn refuse_unfiltered_relation_scopes(&self, schema: &CompiledSchema) -> CoreResult<()> {
        fraiseql_core::schema::refuse_unfiltered_relation_scopes(self, schema).await
    }

    async fn refuse_standby_unreadable_sources(&self, schema: &CompiledSchema) -> CoreResult<()> {
        fraiseql_core::schema::refuse_standby_unreadable_sources(self, schema).await
    }

    async fn refuse_unproven_native_joins(&self, schema: &CompiledSchema) -> CoreResult<()> {
        fraiseql_core::schema::refuse_unproven_native_joins(self, schema).await
    }
}

#[async_trait::async_trait]
impl LiveGates for fraiseql_core::runtime::Executor {
    fn applies_session_variables(&self) -> bool {
        Self::applies_session_variables(self)
    }

    async fn missing_locale_collations(&self, schema: &CompiledSchema) -> CoreResult<Vec<String>> {
        Self::missing_locale_collations(self, schema).await
    }

    async fn header_variables_read_by_policies(
        &self,
        schema: &CompiledSchema,
    ) -> CoreResult<Vec<PolicySettingRead>> {
        Self::header_variables_read_by_policies(self, schema).await
    }

    async fn refuse_unbound_rls_sources(&self, schema: &CompiledSchema) -> CoreResult<()> {
        Self::refuse_unbound_rls_sources(self, schema).await
    }

    async fn refuse_unfiltered_relation_scopes(&self, schema: &CompiledSchema) -> CoreResult<()> {
        Self::refuse_unfiltered_relation_scopes(self, schema).await
    }

    async fn refuse_standby_unreadable_sources(&self, schema: &CompiledSchema) -> CoreResult<()> {
        Self::refuse_standby_unreadable_sources(self, schema).await
    }

    async fn refuse_unproven_native_joins(&self, schema: &CompiledSchema) -> CoreResult<()> {
        Self::refuse_unproven_native_joins(self, schema).await
    }
}

/// Run every gate that reads the database `schema` is served from, through `live`.
///
/// # Errors
///
/// The first gate's refusal: `ServerError::ConfigError` naming what the database does not
/// provide, or `ServerError::Database` when a catalog it reads cannot be read.
pub async fn check_live<G: LiveGates + ?Sized>(
    schema: &CompiledSchema,
    live: &G,
) -> crate::Result<()> {
    let config =
        |e: fraiseql_core::error::FraiseQLError| crate::ServerError::ConfigError(e.to_string());
    // Reads that carry session variables need an adapter that applies them.
    initialization::session_variables_applied_check(schema, live.applies_session_variables())?;
    // Every allowed locale's collation must exist.
    let missing = live
        .missing_locale_collations(schema)
        .await
        .map_err(|e| crate::ServerError::Database(format!("reading pg_collation: {e}")))?;
    initialization::locale_collations_refusal(&missing)?;
    // A row-level security policy must never read a session variable a client sets.
    let reads = live
        .header_variables_read_by_policies(schema)
        .await
        .map_err(|e| crate::ServerError::Database(format!("reading pg_policies: {e}")))?;
    initialization::header_session_variables_refusal(&reads)?;
    // A declared RLS posture is a claim; this checks it against the live catalog.
    if initialization::declares_rls_isolation(schema) {
        live.refuse_unbound_rls_sources(schema).await.map_err(config)?;
    }
    // A relation-scoped fact table gets no tenant predicate: its relation must filter.
    live.refuse_unfiltered_relation_scopes(schema).await.map_err(config)?;
    // With read replicas, every source must be readable on a hot standby.
    live.refuse_standby_unreadable_sources(schema).await.map_err(config)?;
    // The native joins `compile --database` proved must exist in this database.
    live.refuse_unproven_native_joins(schema).await.map_err(config)?;
    Ok(())
}

#[cfg(test)]
#[path = "schema_gates_tests.rs"]
mod tests;
