#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test helpers
#![allow(clippy::missing_errors_doc)] // Reason: test helpers
#![allow(missing_docs)] // Reason: test code

use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use fraiseql_core::{
    db::{
        WhereClause,
        traits::DatabaseAdapter,
        types::{DatabaseType, JsonbValue, PoolMetrics},
    },
    error::Result as FraiseQLResult,
    runtime::Executor,
    schema::CompiledSchema,
};
use fraiseql_error::FraiseQLError;

use super::registry::{TenantExecutorRegistry, TenantQuota, TenantStatus, TenantStatusSource};

/// Minimal no-op database adapter for unit tests.
#[derive(Debug, Clone)]
struct StubAdapter {
    /// Label to distinguish adapters in tests. It also decides the storage measurement:
    /// `hung` never answers, `full` reports more than any test quota, others none.
    label: &'static str,
}

impl StubAdapter {
    fn new(label: &'static str) -> Self {
        Self { label }
    }
}

// Reason: async_trait required by DatabaseAdapter trait definition
#[async_trait]
impl DatabaseAdapter for StubAdapter {
    // A test double: the session variables a read carries are accepted (#1115).
    fn applies_session_variables(&self) -> bool {
        true
    }

    async fn schema_storage_bytes(&self, _schema: &str) -> FraiseQLResult<Option<u64>> {
        match self.label {
            "hung" => std::future::pending().await,
            "full" => Ok(Some(1_000_000)),
            _ => Ok(None),
        }
    }

    async fn execute_where_query(
        &self,
        _view: &str,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        Ok(vec![])
    }

    async fn execute_with_projection(
        &self,
        _view: &str,
        _projection: Option<&fraiseql_core::schema::SqlProjectionHint>,
        _where_clause: Option<&WhereClause>,
        _limit: Option<u32>,
        _offset: Option<u32>,
        _order_by: Option<&[fraiseql_core::db::types::OrderByClause]>,
    ) -> FraiseQLResult<Vec<JsonbValue>> {
        Ok(vec![])
    }

    fn database_type(&self) -> DatabaseType {
        DatabaseType::PostgreSQL
    }

    async fn health_check(&self) -> FraiseQLResult<()> {
        Ok(())
    }

    fn pool_metrics(&self) -> PoolMetrics {
        PoolMetrics::default()
    }

    async fn execute_raw_query(
        &self,
        _sql: &str,
    ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }

    async fn execute_parameterized_aggregate(
        &self,
        _sql: &str,
        _params: &[serde_json::Value],
    ) -> FraiseQLResult<Vec<std::collections::HashMap<String, serde_json::Value>>> {
        Ok(vec![])
    }
}

fn default_executor() -> Arc<ArcSwap<Executor>> {
    let schema = CompiledSchema::default();
    let executor = Arc::new(Executor::read_only(schema, Arc::new(StubAdapter::new("default"))));
    Arc::new(ArcSwap::from(executor))
}

fn tenant_executor(label: &'static str) -> Arc<Executor> {
    let mut schema = CompiledSchema::default();
    schema
        .queries
        .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
    Arc::new(Executor::read_only(schema, Arc::new(StubAdapter::new(label))))
}

/// A registry built and filled, and never installed in a server's state, serves no tenants:
/// what a transport lent it only to charge cost budgets sees.
#[test]
fn a_registry_never_installed_does_not_serve_tenants() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("acme", tenant_executor("acme"), TenantQuota::default());

    assert!(!registry.serves_tenants());
}

/// Installing a registry in a server's state marks it for good: the state going away does
/// not clear it.
#[test]
fn an_installed_registry_serves_tenants_for_good() {
    let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
    let state = crate::routes::graphql::AppState::new(Arc::clone(&registry.default_executor()))
        .with_tenant_registry(Arc::clone(&registry));

    assert!(registry.serves_tenants());
    drop(state);
    assert!(registry.serves_tenants());
}

#[test]
fn test_registry_returns_default_when_no_tenant() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let exec = registry.executor_for(None);
    assert!(exec.is_ok());
    assert_eq!(exec.unwrap().public_schema().queries.len(), 0);
}

#[test]
fn test_registry_returns_tenant_executor() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    let exec = registry.executor_for(Some("tenant-abc"));
    assert!(exec.is_ok());
    assert_eq!(exec.unwrap().public_schema().queries.len(), 1);
}

// M-tenant-ws-suspended: the type-erased status source the subscription
// WebSocket path consults.
#[test]
fn tenant_status_source_reports_suspension() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));

    // Active by default; an unknown tenant is reported active (not suspended).
    assert!(!registry.is_suspended("tenant-abc"));
    assert!(!registry.is_suspended("never-registered"));

    registry.suspend("tenant-abc").unwrap();
    assert!(registry.is_suspended("tenant-abc"), "a suspended tenant must report suspended");

    registry.resume("tenant-abc").unwrap();
    assert!(!registry.is_suspended("tenant-abc"), "a resumed tenant is active again");
}

/// An unsettled tenant's subscriptions are withheld as a suspended tenant's are, until it
/// settles: whether it is suspended is not known meanwhile.
#[test]
fn tenant_status_source_reports_an_unsettled_tenant_suspended() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));

    registry.unsettle("tenant-abc");
    assert!(registry.is_suspended("tenant-abc"), "an unsettled tenant must report suspended");

    registry.settle("tenant-abc");
    assert!(!registry.is_suspended("tenant-abc"), "a settled active tenant is active again");
}

#[test]
fn test_registry_falls_back_to_default_for_no_key() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    let exec = registry.executor_for(None);
    assert!(exec.is_ok());
    assert_eq!(exec.unwrap().public_schema().queries.len(), 0);
}

#[test]
fn test_registry_rejects_explicit_but_unregistered_key() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let Err(err) = registry.executor_for(Some("unknown")) else {
        panic!("expected Err for unregistered key");
    };
    assert!(
        matches!(err, FraiseQLError::Authorization { .. }),
        "Expected Authorization error, got: {err:?}"
    );
}

#[test]
fn test_registry_upsert_returns_true_on_insert() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let was_insert = registry.upsert("tenant-abc", tenant_executor("abc"));
    assert!(was_insert);
}

#[test]
fn test_registry_upsert_returns_false_on_update() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    let was_insert = registry.upsert("tenant-abc", tenant_executor("abc-v2"));
    assert!(!was_insert);
}

#[test]
fn test_registry_remove_existing() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    assert_eq!(registry.len(), 1);
    assert!(registry.remove("tenant-abc").is_ok());
    assert_eq!(registry.len(), 0);
}

#[test]
fn test_registry_remove_unknown_returns_error() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let Err(err) = registry.remove("unknown") else {
        panic!("expected Err for unknown key");
    };
    assert!(
        matches!(err, FraiseQLError::NotFound { .. }),
        "Expected NotFound error, got: {err:?}"
    );
}

#[test]
fn test_registry_tenant_keys() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    registry.upsert("tenant-xyz", tenant_executor("xyz"));
    let mut keys = registry.tenant_keys();
    keys.sort();
    assert_eq!(keys, vec!["tenant-abc", "tenant-xyz"]);
}

#[test]
fn test_registry_len_and_is_empty() {
    let registry = TenantExecutorRegistry::new(default_executor());
    assert!(registry.is_empty());
    assert_eq!(registry.len(), 0);
    registry.upsert("tenant-abc", tenant_executor("abc"));
    assert!(!registry.is_empty());
    assert_eq!(registry.len(), 1);
}

#[test]
fn test_registry_hot_reload_tenant() {
    let registry = TenantExecutorRegistry::new(default_executor());

    registry.upsert("tenant-abc", tenant_executor("abc-v1"));

    let guard_v1 = registry.executor_for(Some("tenant-abc")).unwrap();
    assert_eq!(guard_v1.public_schema().queries.len(), 1);

    let mut schema_v2 = CompiledSchema::default();
    schema_v2
        .queries
        .push(fraiseql_core::schema::QueryDefinition::new("users", "User"));
    schema_v2
        .queries
        .push(fraiseql_core::schema::QueryDefinition::new("posts", "Post"));
    let executor_v2 =
        Arc::new(Executor::read_only(schema_v2, Arc::new(StubAdapter::new("abc-v2"))));
    registry.upsert("tenant-abc", executor_v2);

    assert_eq!(guard_v1.public_schema().queries.len(), 1);

    let guard_v2 = registry.executor_for(Some("tenant-abc")).unwrap();
    assert_eq!(guard_v2.public_schema().queries.len(), 2);
}

#[test]
fn test_remove_tenant_in_flight_guard_survives() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));

    let guard = registry.executor_for(Some("tenant-abc")).unwrap();

    let removed = registry.remove("tenant-abc");
    assert!(removed.is_ok());

    assert_eq!(guard.public_schema().queries.len(), 1);

    let result = registry.executor_for(Some("tenant-abc"));
    assert!(result.is_err());
}

#[test]
fn test_suspend_sets_status_to_suspended() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    registry.suspend("tenant-abc").unwrap();
    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
}

#[test]
fn test_suspended_tenant_returns_service_unavailable() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    registry.suspend("tenant-abc").unwrap();

    let Err(err) = registry.executor_for(Some("tenant-abc")) else {
        panic!("expected Err for suspended tenant");
    };
    assert!(
        matches!(
            err,
            FraiseQLError::ServiceUnavailable {
                retry_after: Some(60),
                ..
            }
        ),
        "Expected ServiceUnavailable with retry_after=60, got: {err:?}"
    );
}

#[test]
fn test_resume_restores_active_status() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));

    registry.suspend("tenant-abc").unwrap();
    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);

    registry.resume("tenant-abc").unwrap();
    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Active);

    let exec = registry.executor_for(Some("tenant-abc"));
    assert!(exec.is_ok());
}

#[test]
fn test_new_tenant_starts_active() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Active);
}

#[test]
fn test_upsert_preserves_status() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    registry.suspend("tenant-abc").unwrap();

    registry.upsert("tenant-abc", tenant_executor("abc-v2"));
    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
}

#[test]
fn test_suspend_unknown_tenant_returns_not_found() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let err = registry.suspend("unknown").unwrap_err();
    assert!(matches!(err, FraiseQLError::NotFound { .. }), "Expected NotFound, got: {err:?}");
}

#[test]
fn test_resume_unknown_tenant_returns_not_found() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let err = registry.resume("unknown").unwrap_err();
    assert!(matches!(err, FraiseQLError::NotFound { .. }), "Expected NotFound, got: {err:?}");
}

#[test]
fn test_tenant_status_as_str() {
    assert_eq!(TenantStatus::Active.as_str(), "active");
    assert_eq!(TenantStatus::Suspended.as_str(), "suspended");
}

#[test]
fn test_upsert_with_quota_sets_concurrency_limit() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_concurrent:               Some(2),
        max_requests_per_sec:         None,
        max_storage_bytes:            None,
        cost_budget:                  None,
        cost_budget_per_minute:       None,
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_subscription_connections: None,
    };
    let was_insert = registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);
    assert!(was_insert);

    let p1 = registry.try_acquire_concurrency("tenant-abc").unwrap();
    assert!(p1.is_some());
    let p2 = registry.try_acquire_concurrency("tenant-abc").unwrap();
    assert!(p2.is_some());

    let (_p1, _p2) = (p1, p2);

    let err = registry.try_acquire_concurrency("tenant-abc").unwrap_err();
    assert!(
        matches!(err, FraiseQLError::RateLimited { .. }),
        "Expected RateLimited, got: {err:?}"
    );
}

fn cost_quota(per_request: Option<usize>, per_minute: Option<usize>) -> TenantQuota {
    TenantQuota {
        cost_budget: per_request,
        cost_budget_per_minute: per_minute,
        ..TenantQuota::default()
    }
}

/// The meter a REST request lends bounds the request's running total by the tenant's
/// per-request budget: two reads of 2 against a budget of 3, the second refused.
#[test]
fn a_cost_meter_bounds_the_requests_running_total() {
    let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
    registry.upsert_with_quota("t", tenant_executor("t"), cost_quota(Some(3), None));
    let meter = super::dispatch::registry_cost_meter(&registry, "t", None)
        .expect("a tenant with a cost budget has a meter");

    meter.charge(2).expect("the first read is within the budget");
    let refused = meter.charge(2).expect_err("the request's total of 4 was admitted");
    assert!(matches!(refused, FraiseQLError::CostExceeded { cost: 4, .. }), "{refused:?}");
}

/// The per-minute window takes each charge, across meters: a second request's meter
/// finds the window the first spent.
#[test]
fn a_cost_meter_charges_the_tenants_window() {
    let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
    registry.upsert_with_quota("t", tenant_executor("t"), cost_quota(None, Some(3)));
    let meter = || super::dispatch::registry_cost_meter(&registry, "t", None).unwrap();

    meter().charge(2).expect("within the window");
    let refused = meter().charge(2).expect_err("the window of 3 took 4");
    assert!(
        matches!(
            refused,
            FraiseQLError::CostExceeded {
                retry_after_secs: Some(_),
                ..
            }
        ),
        "{refused:?}"
    );
}

#[test]
fn a_tenant_without_a_cost_budget_has_no_meter() {
    let registry = Arc::new(TenantExecutorRegistry::new(default_executor()));
    registry.upsert_with_quota("t", tenant_executor("t"), TenantQuota::default());
    assert!(super::dispatch::registry_cost_meter(&registry, "t", None).is_none());
}

#[test]
fn test_cost_budget_rejects_over_budget_and_admits_within() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_concurrent:               None,
        max_requests_per_sec:         None,
        max_storage_bytes:            None,
        cost_budget:                  Some(100),
        cost_budget_per_minute:       None,
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_subscription_connections: None,
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

    assert!(registry.has_cost_budget("tenant-abc"));
    // At or below budget → admitted (only cost > budget is rejected).
    registry
        .check_cost_budget("tenant-abc", None, 100)
        .expect("cost == budget is admitted");
    registry.check_cost_budget("tenant-abc", None, 1).expect("cheap query admitted");
    // Over budget → CostExceeded with no retry hint: a per-request ceiling
    // is permanent for this operation, so it must NOT surface as a
    // rate-limit (#379) — retrying cannot succeed.
    let err = registry.check_cost_budget("tenant-abc", None, 101).unwrap_err();
    assert!(
        matches!(
            err,
            FraiseQLError::CostExceeded {
                cost: 101,
                limit: 100,
                retry_after_secs: None,
                ..
            }
        ),
        "got {err:?}"
    );
}

/// #379: the dispatch-error mapping must give a cost rejection its own
/// error code — a client (and an operator's dashboard) must be able to
/// tell "this operation is too expensive, ever" (`OPERATION_COST_EXCEEDED`,
/// 200 + errors[] per GraphQL-over-HTTP §7.1.2) from "slow down"
/// (`COST_BUDGET_EXHAUSTED`, 429 + Retry-After) and from request-count
/// throttling (`RATE_LIMIT_EXCEEDED`).
#[test]
fn cost_rejections_carry_their_own_error_codes() {
    use axum::http::StatusCode;

    let per_request = FraiseQLError::CostExceeded {
        message:          "cost 101 exceeds budget 100".to_string(),
        cost:             101,
        limit:            100,
        retry_after_secs: None,
    };
    let gql = crate::routes::graphql::handler::tenant_dispatch_error(&per_request);
    assert_eq!(gql.code, crate::error::ErrorCode::OperationCostExceeded, "{gql:?}");
    assert_eq!(crate::error::ErrorCode::OperationCostExceeded.status_code(), StatusCode::OK);

    let window = FraiseQLError::CostExceeded {
        message:          "minute budget exhausted".to_string(),
        cost:             50,
        limit:            1000,
        retry_after_secs: Some(37),
    };
    let gql = crate::routes::graphql::handler::tenant_dispatch_error(&window);
    assert_eq!(gql.code, crate::error::ErrorCode::CostBudgetExhausted, "{gql:?}");
    assert_eq!(
        crate::error::ErrorCode::CostBudgetExhausted.status_code(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[test]
fn test_no_cost_budget_admits_any_cost() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    assert!(!registry.has_cost_budget("tenant-abc"));
    registry
        .check_cost_budget("tenant-abc", None, usize::MAX)
        .expect("no budget → unlimited");
}

/// #379: the rolling per-minute budget accumulates cost across requests —
/// each within the per-request ceiling — and rejects with a retryable
/// `CostExceeded` (carrying a `Retry-After` hint) once the window is spent.
#[test]
fn cost_window_accumulates_and_rejects_with_retry_hint() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_concurrent:               None,
        max_requests_per_sec:         None,
        max_storage_bytes:            None,
        cost_budget:                  None,
        cost_budget_per_minute:       Some(1_000),
        max_subscription_connections: None,
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

    // A per-minute budget alone must trigger cost estimation.
    assert!(registry.has_cost_budget("tenant-abc"));

    registry.charge_cost_window("tenant-abc", None, 600).expect("600/1000 admitted");
    registry
        .charge_cost_window("tenant-abc", None, 400)
        .expect("1000/1000 admitted");
    let err = registry.charge_cost_window("tenant-abc", None, 1).unwrap_err();
    assert!(
        matches!(
            err,
            FraiseQLError::CostExceeded {
                retry_after_secs: Some(secs),
                ..
            } if secs <= 60
        ),
        "an exhausted window is retryable with a bounded hint, got {err:?}"
    );
}

/// #379: `[security.cost_budget] per_tenant_per_minute_default` in the
/// default executor's compiled schema seeds a window for every registered
/// tenant that does not set its own `cost_budget_per_minute`.
#[test]
fn schema_default_seeds_cost_window_for_plain_tenants() {
    use fraiseql_core::schema::{CostBudgetConfig, SecurityConfig};

    let mut schema = CompiledSchema::default();
    let mut security = SecurityConfig::new();
    security.cost_budget = Some(CostBudgetConfig {
        per_request_max:               None,
        per_tenant_per_minute_default: Some(1_000),
    });
    schema.security = Some(security);
    let default = Arc::new(ArcSwap::from(Arc::new(Executor::read_only(
        schema,
        Arc::new(StubAdapter::new("default")),
    ))));

    let registry = TenantExecutorRegistry::new(default);
    registry.upsert("tenant-abc", tenant_executor("abc"));

    assert!(
        registry.has_cost_budget("tenant-abc"),
        "the schema-wide default must count as a budget"
    );
    registry.charge_cost_window("tenant-abc", None, 600).expect("600/1000 admitted");
    registry
        .charge_cost_window("tenant-abc", None, 400)
        .expect("1000/1000 admitted");
    let err = registry.charge_cost_window("tenant-abc", None, 1).unwrap_err();
    assert!(
        matches!(
            err,
            FraiseQLError::CostExceeded {
                retry_after_secs: Some(_),
                ..
            }
        ),
        "the default-seeded window must throttle, got {err:?}"
    );
}

/// #379: an explicit per-tenant budget wins over the schema default.
#[test]
fn explicit_minute_budget_wins_over_schema_default() {
    use fraiseql_core::schema::{CostBudgetConfig, SecurityConfig};

    let mut schema = CompiledSchema::default();
    let mut security = SecurityConfig::new();
    security.cost_budget = Some(CostBudgetConfig {
        per_request_max:               None,
        per_tenant_per_minute_default: Some(10),
    });
    schema.security = Some(security);
    let default = Arc::new(ArcSwap::from(Arc::new(Executor::read_only(
        schema,
        Arc::new(StubAdapter::new("default")),
    ))));

    let registry = TenantExecutorRegistry::new(default);
    let quota = TenantQuota {
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_concurrent:               None,
        max_requests_per_sec:         None,
        max_storage_bytes:            None,
        cost_budget:                  None,
        cost_budget_per_minute:       Some(500),
        max_subscription_connections: None,
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

    registry
        .charge_cost_window("tenant-abc", None, 400)
        .expect("the explicit 500 budget applies, not the default 10");
}

/// #379: a tenant with no per-minute budget is never window-throttled.
#[test]
fn no_cost_window_admits_any_volume() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));
    for _ in 0..10 {
        registry
            .charge_cost_window("tenant-abc", None, usize::MAX / 20)
            .expect("no per-minute budget → unlimited");
    }
}

#[test]
fn test_no_concurrency_limit_returns_none() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert("tenant-abc", tenant_executor("abc"));

    let result = registry.try_acquire_concurrency("tenant-abc").unwrap();
    assert!(result.is_none(), "no concurrency limit → None permit");
}

#[test]
fn test_concurrency_permit_released_on_drop() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_concurrent:               Some(1),
        max_requests_per_sec:         None,
        max_storage_bytes:            None,
        cost_budget:                  None,
        cost_budget_per_minute:       None,
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_subscription_connections: None,
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

    let permit = registry.try_acquire_concurrency("tenant-abc").unwrap();
    assert!(permit.is_some());

    assert!(registry.try_acquire_concurrency("tenant-abc").is_err());

    drop(permit);

    let permit2 = registry.try_acquire_concurrency("tenant-abc").unwrap();
    assert!(permit2.is_some());
}

// `test_quota_exceeded_flag` and `test_quota_exceeded_unknown_tenant_returns_false`
// are gone with the flag they exercised. They asserted that an AtomicBool
// round-trips, which was true and told nobody anything: no production code set
// the flag or read it, so the tests passed identically whether tenant storage
// quotas were enforced or entirely absent — and they were entirely absent (#633).

/// #633: `max_storage_bytes` is enforced now, and the advisory spelling it was renamed
/// to while nothing enforced it is refused: a silently-ignored key would leave an
/// operator believing a quota was configured.
#[test]
fn the_advisory_storage_quota_key_is_refused() {
    use crate::routes::api::tenant_admin::TenantRegistrationRequest;

    let body = serde_json::json!({
        "schema": {},
        "connection": {"connection_string": "postgres://localhost/x"},
        "max_storage_bytes_advisory": 1_000_000,
    });
    let err = serde_json::from_value::<TenantRegistrationRequest>(body)
        .expect_err("the advisory key must be refused, not ignored");
    assert!(err.to_string().contains("max_storage_bytes_advisory"), "{err}");

    let accepted = serde_json::json!({
        "schema": {},
        "connection": {"connection_string": "postgres://localhost/x"},
        "max_storage_bytes": 1_000_000,
    });
    let parsed = serde_json::from_value::<TenantRegistrationRequest>(accepted)
        .expect("the enforced key is the supported spelling");
    assert_eq!(parsed.max_storage_bytes, Some(1_000_000));
}

/// A tenant's own bound on open subscription connections reaches its quota, and `0`,
/// which would refuse every connection, is refused at registration.
#[test]
fn a_tenants_subscription_connection_bound_is_registered_and_zero_refused() {
    use crate::routes::api::tenant_admin::TenantRegistrationRequest;

    let body = |bound: serde_json::Value| {
        serde_json::json!({
            "schema": {},
            "connection": {"connection_string": "postgres://localhost/x"},
            "max_subscription_connections": bound,
        })
    };
    let err = serde_json::from_value::<TenantRegistrationRequest>(body(0.into()))
        .expect_err("a bound of 0 must be refused");
    assert!(err.to_string().contains("0 connections would refuse every one"), "{err}");

    let parsed = serde_json::from_value::<TenantRegistrationRequest>(body(8.into())).unwrap();
    assert_eq!(
        parsed.max_subscription_connections,
        Some(fraiseql_core::schema::ConnectionCap::Limit(
            std::num::NonZeroU32::new(8).unwrap()
        ))
    );
    let unlimited =
        serde_json::from_value::<TenantRegistrationRequest>(body("unlimited".into())).unwrap();
    assert_eq!(
        unlimited.max_subscription_connections,
        Some(fraiseql_core::schema::ConnectionCap::Unlimited)
    );
}

fn storage_quota(limit: u64) -> TenantQuota {
    TenantQuota {
        max_storage_bytes: Some(limit),
        ..Default::default()
    }
}

/// #633: a quota is the tenant executor's write gate, and a tenant without one has none.
#[test]
fn a_storage_quota_is_its_executors_write_gate() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
    registry.upsert_with_quota("free", tenant_executor("free"), TenantQuota::default());
    let gate = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
    assert!(gate.expect("the quota gates writes").admit("m").is_ok(), "under it: admitted");
    assert!(registry.executor_for(Some("free")).unwrap().config().write_gate.is_none());

    registry.storage_quota("quota").unwrap().record("quota", 11);
    let refused = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
    let error = refused.unwrap().admit("m").unwrap_err();
    assert_eq!(error.status_code(), 507, "{error}");
}

/// #633: replacing a tenant's executor keeps its quota as the new executor's gate.
#[test]
fn a_replaced_executor_keeps_the_storage_quota_gate() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
    registry.upsert("quota", tenant_executor("quota-2"));
    assert!(
        registry.executor_for(Some("quota")).unwrap().config().write_gate.is_some(),
        "a swapped executor would otherwise write past the quota"
    );
}

/// #633: a tenant over its quota, registered again, stays refused until a measurement
/// finds it back under; it does not get a clean slate until the next sweep.
#[test]
fn a_re_registered_tenant_over_its_quota_stays_refused() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
    registry.storage_quota("quota").unwrap().record("quota", 11);
    registry.upsert_with_quota("quota", tenant_executor("quota"), storage_quota(10));
    let gate = registry.executor_for(Some("quota")).unwrap().config().write_gate.clone();
    assert!(gate.unwrap().admit("m").is_err(), "still over its quota");
}

/// #633: a tenant whose measurement never answers does not stall the sweep: the others
/// are still measured, and the sweep returns for its next tick.
#[tokio::test(start_paused = true)]
async fn a_hung_measurement_does_not_stall_the_sweep() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("hung", tenant_executor("hung"), storage_quota(10));
    registry.upsert_with_quota("full", tenant_executor("full"), storage_quota(10));
    let swept =
        tokio::time::timeout(std::time::Duration::from_hours(1), registry.sweep_storage()).await;
    assert!(swept.is_ok(), "the sweep returned");
    let gate = registry.executor_for(Some("full")).unwrap().config().write_gate.clone();
    assert!(gate.unwrap().admit("m").is_err(), "the other tenant was measured");
}

#[test]
fn test_tenant_quota_retrieval() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_requests_per_sec:         Some(100),
        max_concurrent:               Some(10),
        max_storage_bytes:            Some(1_000_000),
        cost_budget:                  None,
        cost_budget_per_minute:       None,
        cost_budget_per_actor:        std::collections::HashMap::new(),
        max_subscription_connections: None,
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);

    let retrieved = registry.tenant_quota("tenant-abc").unwrap();
    assert_eq!(retrieved.max_requests_per_sec, Some(100));
    assert_eq!(retrieved.max_concurrent, Some(10));
    assert_eq!(retrieved.max_storage_bytes, Some(1_000_000));
}

#[test]
fn test_upsert_with_quota_preserves_status() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_concurrent: Some(5),
        ..Default::default()
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota);
    registry.suspend("tenant-abc").unwrap();

    let new_quota = TenantQuota {
        max_concurrent: Some(10),
        ..Default::default()
    };
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), new_quota);

    assert_eq!(registry.tenant_status("tenant-abc").unwrap(), TenantStatus::Suspended);
    let retrieved = registry.tenant_quota("tenant-abc").unwrap();
    assert_eq!(retrieved.max_concurrent, Some(10));
}

/// Run `competing` once, where the next update has read the entry it replaces and not
/// yet replaced it: at once when nothing holds the entry, else after the update returns,
/// which is when a call waiting on the entry's lock runs. Returns what waited.
fn compete_at_the_pause(
    registry: &TenantExecutorRegistry,
    competing: fn(&TenantExecutorRegistry, &str),
) -> Arc<std::sync::Mutex<Vec<String>>> {
    let waited = Arc::new(std::sync::Mutex::new(Vec::new()));
    let fired = std::sync::atomic::AtomicBool::new(false);
    let waiting = Arc::clone(&waited);
    registry.pause_before_replacing_an_entry(move |registry, key| {
        if fired.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if registry.entry_is_held(key) {
            waiting.lock().unwrap().push(key.to_owned());
        } else {
            competing(registry, key);
        }
    });
    waited
}

fn run_what_waited(
    registry: &TenantExecutorRegistry,
    waited: &std::sync::Mutex<Vec<String>>,
    competing: fn(&TenantExecutorRegistry, &str),
) {
    for key in waited.lock().unwrap().drain(..) {
        competing(registry, &key);
    }
}

fn suspend(registry: &TenantExecutorRegistry, key: &str) {
    registry.suspend(key).unwrap();
}

fn remove(registry: &TenantExecutorRegistry, key: &str) {
    registry.remove(key).unwrap();
}

fn register_and_suspend(registry: &TenantExecutorRegistry, key: &str) {
    registry.upsert(key.to_owned(), tenant_executor("other"));
    registry.suspend(key).unwrap();
}

fn quota(max_concurrent: u32) -> TenantQuota {
    TenantQuota {
        max_concurrent: Some(max_concurrent),
        ..Default::default()
    }
}

#[test]
fn a_suspension_landing_during_a_quota_update_is_kept() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota(5));
    let waited = compete_at_the_pause(&registry, suspend);
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), quota(10));
    run_what_waited(&registry, &waited, suspend);
    assert_eq!(
        registry.tenant_status("tenant-abc").unwrap(),
        TenantStatus::Suspended,
        "the suspension is applied to the entry the update leaves"
    );
}

#[test]
fn a_removal_landing_during_a_quota_update_is_kept() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc"), quota(5));
    let waited = compete_at_the_pause(&registry, remove);
    registry.upsert_with_quota("tenant-abc", tenant_executor("abc-v2"), quota(10));
    run_what_waited(&registry, &waited, remove);
    assert!(
        registry.tenant_status("tenant-abc").is_err(),
        "the update does not bring a removed tenant back"
    );
}

#[test]
fn a_registration_landing_during_a_first_registration_is_not_overwritten() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let waited = compete_at_the_pause(&registry, register_and_suspend);
    registry.upsert("tenant-abc", tenant_executor("abc"));
    run_what_waited(&registry, &waited, register_and_suspend);
    assert_eq!(
        registry.tenant_status("tenant-abc").unwrap(),
        TenantStatus::Suspended,
        "the other registration's suspension is not overwritten"
    );
}

#[test]
fn test_concurrency_independent_between_tenants() {
    let registry = TenantExecutorRegistry::new(default_executor());
    let quota = TenantQuota {
        max_concurrent: Some(1),
        ..Default::default()
    };
    registry.upsert_with_quota("tenant-a", tenant_executor("a"), quota.clone());
    registry.upsert_with_quota("tenant-b", tenant_executor("b"), quota);

    let pa = registry.try_acquire_concurrency("tenant-a").unwrap();
    assert!(pa.is_some());
    let _pa = pa;
    assert!(registry.try_acquire_concurrency("tenant-a").is_err());

    let pb = registry.try_acquire_concurrency("tenant-b").unwrap();
    assert!(pb.is_some());
}

// ── #966: budgets keyed on (tenant, actor_type) ──────────────────────────

use fraiseql_core::security::ActorType;

use super::registry::ActorCostBudget;

fn per_actor(entries: &[(ActorType, ActorCostBudget)]) -> TenantQuota {
    TenantQuota {
        cost_budget: Some(100),
        cost_budget_per_minute: Some(1_000),
        cost_budget_per_actor: entries.iter().copied().collect(),
        ..Default::default()
    }
}

/// A class with its own ceiling uses **it**, not the tenant-wide one — and a
/// class without one still uses the tenant-wide ceiling.
///
/// The override *replaces* rather than stacks: an agent budgeted at 500 on a
/// tenant capped at 100 is a legitimate configuration (agents run the
/// expensive reports), and stacking would make that override unreachable.
#[test]
fn a_per_actor_ceiling_replaces_the_tenant_wide_one() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota(
        "t",
        tenant_executor("t"),
        per_actor(&[
            (
                ActorType::AiAgent,
                ActorCostBudget {
                    per_request: Some(10),
                    per_minute:  None,
                },
            ),
            (
                ActorType::ServiceAccount,
                ActorCostBudget {
                    per_request: Some(500),
                    per_minute:  None,
                },
            ),
        ]),
    );

    // The agent's tighter ceiling binds…
    assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 10).is_ok());
    assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 11).is_err());
    // …the service account's looser one is actually reachable…
    assert!(registry.check_cost_budget("t", Some(ActorType::ServiceAccount), 400).is_ok());
    // …and a class with no override keeps the tenant-wide 100.
    assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 100).is_ok());
    assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 101).is_err());
    // An unclassified request takes the tenant-wide budget rather than
    // whatever `ActorType::default()` happens to be.
    assert!(registry.check_cost_budget("t", None, 101).is_err());
}

/// The refusal names the class whose budget refused it.
#[test]
fn a_per_actor_refusal_names_the_class() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota(
        "t",
        tenant_executor("t"),
        per_actor(&[(
            ActorType::AiAgent,
            ActorCostBudget {
                per_request: Some(10),
                per_minute:  None,
            },
        )]),
    );
    let err = registry.check_cost_budget("t", Some(ActorType::AiAgent), 50).unwrap_err();
    assert!(err.to_string().contains("ai_agent"), "got {err}");
}

/// Each class draws on its **own** rolling window.
///
/// This is the whole point of the feature: a batch job exhausting its minute
/// must leave the humans' minute untouched. An implementation that charged
/// one shared window passes every per-request test above and fails here.
#[test]
fn each_class_draws_on_its_own_rolling_window() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota(
        "t",
        tenant_executor("t"),
        per_actor(&[(
            ActorType::AiAgent,
            ActorCostBudget {
                per_request: None,
                per_minute:  Some(30),
            },
        )]),
    );

    // Spend the agent's whole minute.
    registry
        .charge_cost_window("t", Some(ActorType::AiAgent), 30)
        .expect("first charge fits");
    let err = registry.charge_cost_window("t", Some(ActorType::AiAgent), 1).unwrap_err();
    assert!(
        matches!(
            err,
            FraiseQLError::CostExceeded {
                retry_after_secs: Some(_),
                ..
            }
        ),
        "an exhausted window is retryable: {err:?}"
    );

    // The humans' window is untouched — it is a different counter.
    registry
        .charge_cost_window("t", Some(ActorType::HumanUser), 900)
        .expect("the tenant-wide window still has its 1000");
}

/// A tenant may budget *only* a class, with no tenant-wide budget at all.
///
/// Without this, `has_cost_budget` answers `false`, the caller skips the
/// estimate, and the one budget the tenant configured is never charged — an
/// accepted-and-unconsumed budget of exactly the shape rule 2 forbids.
#[test]
fn a_class_only_budget_is_still_a_budget() {
    let registry = TenantExecutorRegistry::new(default_executor());
    registry.upsert_with_quota(
        "t",
        tenant_executor("t"),
        TenantQuota {
            cost_budget_per_actor: std::iter::once((
                ActorType::AiAgent,
                ActorCostBudget {
                    per_request: Some(5),
                    per_minute:  None,
                },
            ))
            .collect(),
            ..Default::default()
        },
    );
    assert!(registry.has_cost_budget("t"), "a class-only budget must be seen as a budget");
    assert!(registry.check_cost_budget("t", Some(ActorType::AiAgent), 6).is_err());
    assert!(registry.check_cost_budget("t", Some(ActorType::HumanUser), 10_000).is_ok());
}

/// An override that sets neither number is refused, not stored.
#[test]
fn an_override_that_budgets_nothing_is_refused() {
    let quota = TenantQuota {
        cost_budget_per_actor: std::iter::once((ActorType::AiAgent, ActorCostBudget::default()))
            .collect(),
        ..Default::default()
    };
    let err = quota.validate().expect_err("an empty override must be refused");
    assert!(err.contains("ai_agent"), "the refusal names the class: {err}");

    // …and a real one validates.
    assert!(
        per_actor(&[(
            ActorType::AiAgent,
            ActorCostBudget {
                per_request: Some(1),
                per_minute:  None,
            },
        )])
        .validate()
        .is_ok()
    );
}

// ── Held tenants: stored, not restored at boot ───────────────────────────

mod held {
    use super::{
        super::registry::{HoldReason, ServedAgain, TenantQuota},
        *,
    };

    fn registry() -> TenantExecutorRegistry {
        TenantExecutorRegistry::new(default_executor())
    }

    fn unreachable() -> HoldReason {
        HoldReason::Unreachable("connection refused by db-7.internal:5432".to_string())
    }

    /// The answer a data request for `key` gets.
    fn served(registry: &TenantExecutorRegistry, key: &str) -> Result<(), FraiseQLError> {
        registry.executor_for(Some(key)).map(|_| ())
    }

    #[test]
    fn a_held_tenant_answers_503_with_retry_after_and_no_detail() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        match served(&registry, "acme") {
            Err(FraiseQLError::ServiceUnavailable {
                message,
                retry_after: Some(_),
            }) => {
                assert!(message.contains("acme"), "{message}");
                assert!(!message.contains("db-7"), "the reason stays with the operator: {message}");
            },
            other => panic!("a held tenant must answer 503 with Retry-After, got {other:?}"),
        }
    }

    #[test]
    fn a_held_tenant_reports_held() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Held));
        assert_eq!(TenantStatus::Held.as_str(), "held");
    }

    #[test]
    fn an_unknown_key_is_still_unauthorized() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        assert!(matches!(served(&registry, "globex"), Err(FraiseQLError::Authorization { .. })));
    }

    #[test]
    fn held_tenants_are_listed_by_key_with_their_reasons() {
        let registry = registry();
        assert!(registry.hold(
            "globex",
            HoldReason::Refused("schema refused".to_string()),
            None,
            false
        ));
        for key in ["initech", "acme", "umbrella"] {
            assert!(registry.hold(key, unreachable(), None, false));
        }
        let held = registry.held_tenants();
        let keys: Vec<&str> = held.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(keys, ["acme", "globex", "initech", "umbrella"]);
        assert_eq!(held[0].1.reason, unreachable());
        assert_eq!(held[1].1.reason.detail(), "schema refused");
        assert_eq!(registry.held("acme").map(|h| h.reason), Some(unreachable()));
    }

    #[test]
    fn only_an_unreachable_pool_is_retried() {
        assert!(unreachable().retried());
        assert!(!HoldReason::Refused("schema refused".to_string()).retried());
    }

    #[test]
    fn a_hold_never_displaces_a_served_tenant() {
        let registry = registry();
        registry.upsert("acme", tenant_executor("acme"));
        assert!(!registry.hold("acme", unreachable(), None, false));
        assert!(served(&registry, "acme").is_ok());
        assert!(registry.held("acme").is_none());
    }

    #[test]
    fn registering_a_held_tenant_again_serves_it() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        registry.upsert("acme", tenant_executor("acme"));
        assert!(served(&registry, "acme").is_ok());
        assert!(registry.held("acme").is_none());
        assert_eq!(registry.held_tenants().len(), 0);
    }

    #[test]
    fn registering_a_held_tenant_again_with_a_quota_serves_it() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        registry.upsert_with_quota("acme", tenant_executor("acme"), TenantQuota::default());
        assert!(served(&registry, "acme").is_ok());
        assert!(registry.held("acme").is_none());
    }

    /// `fraiseql_tenants_held` follows the held map through holds, a removal and both
    /// kinds of registration.
    #[cfg(feature = "metrics")]
    #[test]
    fn the_held_gauge_counts_held_tenants() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let gauge = || {
            handle
                .render()
                .lines()
                .find_map(|line| line.strip_prefix("fraiseql_tenants_held ").map(str::to_string))
        };
        let registry = registry();
        metrics::with_local_recorder(&recorder, || {
            assert!(registry.hold("acme", unreachable(), None, false));
            assert!(registry.hold("globex", unreachable(), None, false));
        });
        assert_eq!(gauge().as_deref(), Some("2"));
        metrics::with_local_recorder(&recorder, || registry.remove("acme").unwrap());
        assert_eq!(gauge().as_deref(), Some("1"));
        metrics::with_local_recorder(&recorder, || {
            registry.upsert("globex", tenant_executor("globex"));
        });
        assert_eq!(gauge().as_deref(), Some("0"));
        metrics::with_local_recorder(&recorder, || {
            assert!(registry.hold("initech", unreachable(), None, false));
        });
        assert_eq!(gauge().as_deref(), Some("1"));
        metrics::with_local_recorder(&recorder, || {
            registry.upsert_with_quota(
                "initech",
                tenant_executor("initech"),
                TenantQuota::default(),
            );
        });
        assert_eq!(gauge().as_deref(), Some("0"));
    }

    #[test]
    fn removing_a_held_tenant_forgets_it() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        assert!(registry.remove("acme").is_ok());
        assert!(registry.held("acme").is_none());
        assert!(matches!(served(&registry, "acme"), Err(FraiseQLError::Authorization { .. })));
    }

    /// Whether `key` is served by `executor`.
    fn served_by(registry: &TenantExecutorRegistry, key: &str, executor: &Arc<Executor>) -> bool {
        registry
            .executor_for(Some(key))
            .is_ok_and(|guard| Arc::ptr_eq(&*guard, executor))
    }

    fn served_now(label: &'static str) -> Result<ServedAgain, HoldReason> {
        Ok(ServedAgain {
            executor: tenant_executor(label),
            quota:    TenantQuota::default(),
        })
    }

    #[test]
    fn a_retry_serves_a_tenant_still_held_as_it_was_seen() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        let seen = registry.held("acme").unwrap();
        let executor = tenant_executor("acme");
        let quota = TenantQuota {
            max_concurrent: Some(3),
            ..TenantQuota::default()
        };
        let served = ServedAgain {
            executor: executor.clone(),
            quota:    quota.clone(),
        };
        assert!(registry.settle_held("acme", &seen, Ok(served)));
        assert!(served_by(&registry, "acme", &executor));
        assert_eq!(registry.held("acme"), None);
        assert_eq!(registry.held_count(), 0);
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Active));
        assert_eq!(registry.tenant_quota("acme").ok(), Some(quota));
    }

    /// A tenant stored suspended is suspended from its first request, not after it.
    #[test]
    fn a_retry_serves_a_stored_suspension_with_the_tenant() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, true));
        let seen = registry.held("acme").unwrap();
        assert!(registry.settle_held("acme", &seen, served_now("acme")));
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Suspended));
    }

    /// A held tenant registered again is served as it was stored, as a served one
    /// registered again keeps its status.
    #[test]
    fn a_registration_serves_a_stored_suspension_with_the_tenant() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, true));
        assert!(registry.upsert_with_quota(
            "acme",
            tenant_executor("acme"),
            TenantQuota::default()
        ));
        assert_eq!(registry.held("acme"), None);
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Suspended));
    }

    /// A tenant stored active and held is served active.
    #[test]
    fn a_registration_serves_a_tenant_held_active_as_active() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        assert!(registry.upsert_with_quota(
            "acme",
            tenant_executor("acme"),
            TenantQuota::default()
        ));
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Active));
    }

    /// A retry that fails again keeps the stored suspension for the next one.
    #[test]
    fn a_retry_that_fails_again_keeps_the_stored_suspension() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, true));
        let seen = registry.held("acme").unwrap();
        assert!(registry.settle_held("acme", &seen, Err(unreachable())));
        let seen = registry.held("acme").unwrap();
        assert!(seen.suspended, "{seen:?}");
        assert!(registry.settle_held("acme", &seen, served_now("acme")));
        assert_eq!(registry.tenant_status("acme").ok(), Some(TenantStatus::Suspended));
    }

    #[test]
    fn a_retry_that_fails_again_holds_the_tenant_with_the_new_reason() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        let seen = registry.held("acme").unwrap();
        let refused = HoldReason::Refused("schema refused".to_string());
        assert!(registry.settle_held("acme", &seen, Err(refused.clone())));
        assert_eq!(registry.held("acme").map(|held| held.reason), Some(refused));
    }

    /// A tenant registered again while its retry ran keeps the registration.
    #[test]
    fn a_retry_never_displaces_a_tenant_registered_again() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        let seen = registry.held("acme").unwrap();
        let registered = tenant_executor("acme-put");
        registry.upsert("acme", registered.clone());
        assert!(!registry.settle_held("acme", &seen, served_now("acme-retry")));
        assert!(served_by(&registry, "acme", &registered));
        assert!(!registry.settle_held("acme", &seen, Err(HoldReason::Refused("x".to_string()))));
        assert!(served_by(&registry, "acme", &registered));
        assert_eq!(registry.held("acme"), None);
    }

    /// A tenant deleted while its retry ran stays deleted.
    #[test]
    fn a_retry_never_brings_back_a_deleted_tenant() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        let seen = registry.held("acme").unwrap();
        registry.remove("acme").unwrap();
        assert!(!registry.settle_held("acme", &seen, served_now("acme-retry")));
        assert!(!registry.settle_held("acme", &seen, Err(unreachable())));
        assert!(matches!(served(&registry, "acme"), Err(FraiseQLError::Authorization { .. })));
        assert_eq!(registry.held("acme"), None);
    }

    /// A hold placed since the retry read the tenant is not the one the retry settles.
    #[test]
    fn a_retry_settles_only_the_hold_it_read() {
        let registry = registry();
        assert!(registry.hold("acme", unreachable(), None, false));
        let seen = registry.held("acme").unwrap();
        registry.remove("acme").unwrap();
        let newer = HoldReason::Refused("held anew".to_string());
        assert!(registry.hold("acme", newer.clone(), None, false));
        assert!(!registry.settle_held("acme", &seen, served_now("acme-retry")));
        assert_eq!(registry.held("acme").map(|held| held.reason), Some(newer));
    }
}
