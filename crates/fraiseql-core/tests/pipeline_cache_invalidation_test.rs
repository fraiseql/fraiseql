#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

//! Pipeline 4 integration tests — cache invalidation.
//!
//! Drives the **cache invalidation pipeline** after a successful mutation:
//!
//!   `Executor::execute(mutation)` → success → `adapter.invalidate_views()`
//!   → cache entries for `invalidates_views` are evicted
//!
//! Also tests fact table version bumping:
//!   mutation success → `adapter.bump_fact_table_versions(invalidates_fact_tables)`
//!   → `FactTableVersionProvider` version counter incremented
//!
//! Tests use `CachedDatabaseAdapter` wrapping a plain mock so the actual
//! invalidation / version-bumping logic is exercised through the same code path
//! the production executor uses.

#[path = "common/documents.rs"]
mod documents;

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use fraiseql_core::{
    cache::{
        CacheConfig, CachedDatabaseAdapter, FactTableCacheConfig, FactTableVersionStrategy,
        QueryResultCache,
    },
    db::{
        traits::DatabaseAdapter,
        types::{DatabaseType, JsonbValue, OrderByClause, PoolMetrics},
        where_clause::WhereClause,
    },
    error::Result,
    runtime::Executor,
    schema::{CompiledSchema, SqlProjectionHint},
    security::SecurityContext,
};
use serde_json::json;

// ---------------------------------------------------------------------------
// Inner mock adapter
// ---------------------------------------------------------------------------

struct InnerMockAdapter {
    mutation_row: HashMap<String, serde_json::Value>,
}

impl InnerMockAdapter {
    const fn with_row(mutation_row: HashMap<String, serde_json::Value>) -> Self {
        Self { mutation_row }
    }
}

// Reason: DatabaseAdapter is defined with #[async_trait]; all implementations must match
// its transformed method signatures to satisfy the trait contract
#[async_trait]
impl DatabaseAdapter for InnerMockAdapter {
    // A test double: the session variables a read carries are accepted (#1115).
    fn applies_session_variables(&self) -> bool {
        true
    }

    async fn execute_with_projection(
        &self,
        _view: &str,
        _projection: Option<&SqlProjectionHint>,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        Ok(vec![])
    }

    async fn execute_where_query(
        &self,
        _view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[OrderByClause]>,
    ) -> Result<Vec<JsonbValue>> {
        Ok(vec![])
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics {
            total_connections:  1,
            active_connections: 0,
            idle_connections:   1,
            waiting_requests:   0,
        }
    }

    async fn execute_raw_query(
        &self,
        _sql: &str,
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }
}

// The writes this double answers, called by its `Writer` impl below.
impl InnerMockAdapter {
    fn execute_function_call(
        &self,
        function_name: &str,
        _args: &[serde_json::Value],
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        // When the executor calls `bump_tf_version` for fact table version bumping,
        // return a row with the new version number.
        if function_name == "bump_tf_version" {
            let mut row = HashMap::new();
            row.insert("version".to_string(), json!(2_i64));
            return Ok(vec![row]);
        }
        Ok(vec![self.mutation_row.clone()])
    }

    fn execute_function_call_gated(
        &self,
        function_name: &str,
        args: &[serde_json::Value],
        _session_vars: &[(&str, &str)],
        _changelog: Option<&fraiseql_core::db::traits::ChangeLogWrite<'_>>,
        gate: fraiseql_core::db::traits::MutationRowGate<'_>,
    ) -> Result<Vec<HashMap<String, serde_json::Value>>> {
        let rows = self.execute_function_call(function_name, args)?;
        gate(&rows)?;
        Ok(rows)
    }
}

// async_trait: dyn-dispatch required; remove when RTN + Send is stable (RFC 3425)
#[async_trait::async_trait]
impl fraiseql_core::db::traits::Writer for InnerMockAdapter {
    async fn execute_write(
        &self,
        request: &fraiseql_core::db::traits::WriteRequest<'_>,
        gate: fraiseql_core::db::traits::MutationRowGate<'_>,
    ) -> std::result::Result<
        Vec<std::collections::HashMap<String, serde_json::Value>>,
        fraiseql_core::error::FraiseQLError,
    > {
        self.execute_function_call_gated(
            request.function,
            request.args,
            request.session_vars,
            request.changelog,
            gate,
        )
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn order_success_row() -> HashMap<String, serde_json::Value> {
    let mut row = HashMap::new();
    row.insert("succeeded".to_string(), json!(true));
    row.insert("state_changed".to_string(), json!(true));
    row.insert("message".to_string(), json!("ok"));
    row.insert(
        "entity".to_string(),
        json!({"id": "order-1", "tenant_id": "t-1", "amount": "99.99", "status": "open"}),
    );
    row.insert("entity_type".to_string(), json!("Order"));
    row.insert("cascade".to_string(), serde_json::Value::Null);
    row.insert("metadata".to_string(), serde_json::Value::Null);
    row
}

fn admin_security_context() -> SecurityContext {
    SecurityContext {
        user_id:          fraiseql_core::types::UserId::new("user-123"),
        tenant_id:        Some(fraiseql_core::types::TenantId::new("tenant-456")),
        roles:            vec!["admin".to_string()],
        scopes:           vec![],
        attributes:       std::collections::HashMap::from([
            ("tenant_id".to_string(), serde_json::json!("tenant-456")),
            ("org_id".to_string(), serde_json::json!("tenant-456")),
        ]),
        request_id:       "req-test".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

// ---------------------------------------------------------------------------
// Mutation → cache invalidation
// ---------------------------------------------------------------------------

/// Pipeline 4: successful mutation invalidates listed views in the cache.
///
/// After `createOrder` succeeds, the `QueryResultCache` entries for views
/// listed in `invalidates_views` (`v_order_summary`, `v_order_items`) must be
/// evicted. Entries are pre-populated with the view name in their `accessed_views`
/// list so that `QueryResultCache::invalidate_views` can find and remove them.
///
/// The `cached_adapter` reference is retained as `Arc<CachedDatabaseAdapter<…>>`
/// so we can inspect the cache state via `cached_adapter.cache()` after execution.
#[tokio::test]
async fn mutation_invalidates_listed_views_in_cache() {
    let json = include_str!("../../../tests/fixtures/golden/05-security-inject-cache.json");
    let schema = CompiledSchema::from_json(json, false).expect("golden fixture must parse");

    // Verify fixture has invalidates_views
    let m = schema
        .find_mutation("createOrder")
        .expect("'createOrder' must be in golden fixture 05");
    assert!(
        !m.invalidates_views.is_empty(),
        "pre-condition: createOrder must have invalidates_views in fixture 05"
    );
    let views = m.invalidates_views.clone();

    // Build an enabled cache and pre-populate a stale entry for each view. One
    // row is deliberate: row count must not decide whether a mutation reaches
    // an entry (#742).
    let cache = QueryResultCache::new(CacheConfig::enabled());
    for (i, view) in views.iter().enumerate() {
        let key = (i + 1) as u64;
        cache
            .put(
                key,
                vec![JsonbValue::new(json!({"stale": true}))],
                vec![view.clone()],
                None,
                None,
                None,
            )
            .expect("pre-population must succeed");
        assert!(
            cache.get(key).unwrap().is_some(),
            "pre-condition: stale entry for '{view}' must exist before mutation"
        );
    }

    // Build the adapter with a concrete type so Executor can infer A: Sized.
    // We clone the Arc to retain access to the cache after the executor runs.
    let inner = InnerMockAdapter::with_row(order_success_row());
    let cached_adapter = Arc::new(CachedDatabaseAdapter::new(inner, cache, "test-v1".to_string()));

    // Executor — concrete, Sized.
    let executor = Executor::new(schema, Arc::clone(&cached_adapter));

    let ctx = admin_security_context();
    let vars = serde_json::json!({"amount": "99.99"});
    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                r"mutation { createOrder { id } }",
                &vars,
            ),
            Some(&vars),
            &fraiseql_core::security::AdmittedCaller::for_test(ctx.clone()),
        )
        .await
        .expect("mutation must succeed");

    // After the mutation, all stale view entries must be gone
    for (i, view) in views.iter().enumerate() {
        let key = (i + 1) as u64;
        let entry = cached_adapter.cache().get(key).expect("cache.get must not error");
        assert!(entry.is_none(), "mutation must have invalidated cache entry for view '{view}'");
    }
}

/// Pipeline 4: failed mutation does NOT invalidate cache entries.
///
/// When the database function returns a failure status (`failed:conflict`),
/// no data was written, so existing cache entries must remain intact.
#[tokio::test]
async fn failed_mutation_does_not_invalidate_cache() {
    let json = include_str!("../../../tests/fixtures/golden/05-security-inject-cache.json");
    let schema = CompiledSchema::from_json(json, false).expect("golden fixture must parse");

    let m = schema.find_mutation("createOrder").expect("createOrder must exist");
    let views = m.invalidates_views.clone();

    let cache = QueryResultCache::new(CacheConfig::enabled());
    for (i, view) in views.iter().enumerate() {
        let key = (i + 100) as u64;
        cache
            .put(
                key,
                vec![JsonbValue::new(json!({"valid": true}))],
                vec![view.clone()],
                None,
                None,
                None,
            )
            .expect("pre-population must succeed");
    }

    let mut failed_row = HashMap::new();
    failed_row.insert("succeeded".to_string(), json!(false));
    failed_row.insert("state_changed".to_string(), json!(false));
    failed_row.insert("error_class".to_string(), json!("conflict"));
    failed_row.insert("message".to_string(), json!("already exists"));
    failed_row.insert("entity".to_string(), serde_json::Value::Null);
    failed_row.insert("entity_type".to_string(), serde_json::Value::Null);
    failed_row.insert("cascade".to_string(), serde_json::Value::Null);
    failed_row.insert(
        "metadata".to_string(),
        json!({"code": "DUPLICATE", "message": "already exists"}),
    );

    let inner = InnerMockAdapter::with_row(failed_row);
    let cached_adapter = Arc::new(CachedDatabaseAdapter::new(inner, cache, "test-v1".to_string()));

    let executor = Executor::new(schema, Arc::clone(&cached_adapter));
    let ctx = admin_security_context();

    // Execute — may return data or errors at the GraphQL level; either is fine
    let vars = serde_json::json!({"amount": "99.99"});
    let _ = executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                r"mutation { createOrder { id } }",
                &vars,
            ),
            Some(&vars),
            &fraiseql_core::security::AdmittedCaller::for_test(ctx.clone()),
        )
        .await;

    // Regardless of GraphQL-level result, valid cache entries must remain intact
    for (i, view) in views.iter().enumerate() {
        let key = (i + 100) as u64;
        let entry = cached_adapter.cache().get(key).expect("cache.get must not error");
        assert!(
            entry.is_some(),
            "failed mutation must NOT invalidate cache entry for view '{view}'"
        );
    }
}

// ---------------------------------------------------------------------------
// Fact table version bumping
// ---------------------------------------------------------------------------

/// Pipeline 4: successful mutation bumps fact table version counters.
///
/// When `createOrder` succeeds with `VersionTable` strategy configured for
/// the fact tables in `invalidates_fact_tables`, the executor calls
/// `bump_fact_table_versions`. The inner mock returns `version=2` for
/// `bump_tf_version` calls, so the `FactTableVersionProvider` must record that.
#[tokio::test]
async fn mutation_bumps_fact_table_version_counter() {
    let json = include_str!("../../../tests/fixtures/golden/05-security-inject-cache.json");
    let schema = CompiledSchema::from_json(json, false).expect("golden fixture must parse");

    // Verify fixture has invalidates_fact_tables
    let m = schema
        .find_mutation("createOrder")
        .expect("'createOrder' must be in golden fixture 05");
    assert!(
        !m.invalidates_fact_tables.is_empty(),
        "pre-condition: createOrder must have invalidates_fact_tables in fixture 05"
    );
    let fact_tables = m.invalidates_fact_tables.clone();

    // Configure VersionTable strategy for each fact table
    let mut ft_config = FactTableCacheConfig::default();
    for table in &fact_tables {
        ft_config.set_strategy(table, FactTableVersionStrategy::VersionTable);
    }

    let inner = InnerMockAdapter::with_row(order_success_row());
    let cached_adapter = Arc::new(CachedDatabaseAdapter::with_fact_table_config(
        inner,
        QueryResultCache::new(CacheConfig::default()),
        "test-v1".to_string(),
        ft_config,
    ));

    // All versions must be None before the mutation
    for table in &fact_tables {
        assert!(
            cached_adapter.version_provider().get_cached_version(table).is_none(),
            "pre-condition: version for '{table}' must be None before mutation"
        );
    }

    let executor = Executor::new(schema, Arc::clone(&cached_adapter));
    let ctx = admin_security_context();
    let vars = serde_json::json!({"amount": "99.99"});

    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                r"mutation { createOrder { id } }",
                &vars,
            ),
            Some(&vars),
            &fraiseql_core::security::AdmittedCaller::for_test(ctx.clone()),
        )
        .await
        .expect("mutation must succeed");

    // After the mutation, versions must have been bumped (inner mock returns version=2
    // for bump_tf_version calls).
    for table in &fact_tables {
        let version = cached_adapter.version_provider().get_cached_version(table);
        assert_eq!(
            version,
            Some(2),
            "fact table '{table}' version must be bumped to 2 after successful mutation"
        );
    }
}

/// Pipeline 4: fact table version bump is skipped for `TimeBased` strategy.
///
/// When the strategy for a table is `TimeBased`, `bump_fact_table_versions` is a
/// no-op — no database call is made and the version cache stays empty.
#[tokio::test]
async fn mutation_skips_bump_for_time_based_strategy() {
    let json = include_str!("../../../tests/fixtures/golden/05-security-inject-cache.json");
    let schema = CompiledSchema::from_json(json, false).expect("golden fixture must parse");

    let m = schema.find_mutation("createOrder").expect("createOrder must exist");
    assert!(
        !m.invalidates_fact_tables.is_empty(),
        "pre-condition: createOrder must have invalidates_fact_tables"
    );

    // Use TimeBased strategy — no bump_tf_version call should be made
    let mut ft_config = FactTableCacheConfig::default();
    for table in &m.invalidates_fact_tables {
        ft_config.set_strategy(table, FactTableVersionStrategy::time_based(300));
    }
    let fact_tables = m.invalidates_fact_tables.clone();

    let inner = InnerMockAdapter::with_row(order_success_row());
    let cached_adapter = Arc::new(CachedDatabaseAdapter::with_fact_table_config(
        inner,
        QueryResultCache::new(CacheConfig::default()),
        "test-v1".to_string(),
        ft_config,
    ));

    let executor = Executor::new(schema, Arc::clone(&cached_adapter));
    let ctx = admin_security_context();

    // Must succeed without error
    let vars = serde_json::json!({"amount": "99.99"});
    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                r"mutation { createOrder { id } }",
                &vars,
            ),
            Some(&vars),
            &fraiseql_core::security::AdmittedCaller::for_test(ctx.clone()),
        )
        .await
        .expect("mutation with TimeBased fact-table strategy must succeed");

    // Version counter must remain None — TimeBased strategy does not bump
    for table in &fact_tables {
        assert!(
            cached_adapter.version_provider().get_cached_version(table).is_none(),
            "TimeBased strategy must not bump version for '{table}'"
        );
    }
}
