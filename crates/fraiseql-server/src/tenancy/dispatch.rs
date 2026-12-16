//! Per-tenant executor dispatch, shared by every transport that executes GraphQL.
//!
//! Resolving which tenant a request belongs to, refusing an unregistered key,
//! refusing a suspended tenant and charging the tenant's quotas is one policy. It
//! used to be written out inline in the `/graphql` handler and nowhere else, so
//! the MCP transport — mounted from the same [`AppState`] — captured the default
//! executor at session construction and never consulted the registry at all: an
//! authenticated MCP caller read the boot database rather than their own tenant's,
//! and a suspended tenant kept working over MCP while `/graphql` correctly
//! answered 503 (#858).
//!
//! Both steps live here so a control added to one transport is a control on both.
//! They are two functions rather than one because the caller distinguishes their
//! failures: a malformed `X-Tenant-ID` is the client's mistake (400) while an
//! unregistered or suspended tenant is a dispatch decision (403 / 503 / 429).

use std::sync::Arc;

use axum::http::HeaderMap;
use fraiseql_core::{runtime::Executor, security::SecurityContext};

use super::{TenantKeyResolver, registry::TenantExecutorRegistry};
use crate::routes::graphql::AppState;

/// The executor a request must run on, plus the quota permits it holds.
pub struct TenantDispatch {
    /// The tenant's executor, or the default one when no key was resolved.
    pub executor: arc_swap::Guard<Arc<Executor>>,

    /// The per-tenant concurrency permit, released when this value is dropped.
    ///
    /// Bound for the remainder of the request: dropping it early would let a
    /// tenant exceed its configured in-flight quota.
    _concurrency_permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// Resolve the tenant key for a request from its security context and headers.
///
/// Strict cross-source validation is enabled exactly when the compiled schema
/// configures RLS, so a multi-tenant deployment cannot be addressed with
/// conflicting tenant hints.
///
/// # Errors
///
/// Returns `FraiseQLError::Validation` when the `X-Tenant-ID` header is malformed,
/// or when strict validation is on and the available sources disagree.
pub fn resolve_tenant_key(
    state: &AppState,
    security_context: Option<&SecurityContext>,
    headers: &HeaderMap,
) -> fraiseql_error::Result<Option<String>> {
    let strict = state.executor().public_schema().has_rls_configured();
    let runtime = state.tenant_registry().is_some();
    TenantKeyResolver::resolve(
        security_context,
        headers,
        Some(state.domain_registry()),
        strict,
        runtime,
    )
}

/// Dispatch to the resolved tenant's executor and charge its quotas.
///
/// - `None` key → the default executor, unlimited.
/// - registered + active → the tenant's own executor, holding a concurrency permit and having
///   consumed one request from the per-second window.
/// - registered + suspended → `ServiceUnavailable`.
/// - not registered → `Authorization`. Never a silent fallback to the default executor, which would
///   serve another tenant's data.
///
/// # Errors
///
/// Propagates the registry's decision: `Authorization` for an unregistered key,
/// `ServiceUnavailable` for a suspended tenant, `RateLimited` when a quota is
/// exhausted.
pub fn dispatch_to_tenant(
    state: &AppState,
    tenant_key: Option<&str>,
) -> fraiseql_error::Result<TenantDispatch> {
    let executor = state.executor_for_tenant(tenant_key)?;

    // M-quotas: enforce the per-tenant concurrency limit. Only an explicit,
    // registered tenant key carries a limit — the default (`None`) executor is
    // unlimited, and the registry errors on an unregistered key. The acquired
    // permit is bound for the remainder of the request and released on drop, so a
    // tenant can never exceed its configured in-flight quota. An exhausted limit
    // surfaces as `RateLimited` → HTTP 429.
    let concurrency_permit = match (tenant_key, state.tenant_registry()) {
        (Some(key), Some(registry)) => registry.try_acquire_concurrency(key)?,
        _ => None,
    };

    // M-quotas (RPS): enforce the per-tenant per-second request-rate limit at the
    // same chokepoint. Like the concurrency permit, this is meaningful only for an
    // explicitly-keyed, registered tenant.
    #[cfg(feature = "auth")]
    if let (Some(key), Some(registry)) = (tenant_key, state.tenant_registry()) {
        registry.try_acquire_rps(key)?;
    }

    Ok(TenantDispatch {
        executor,
        _concurrency_permit: concurrency_permit,
    })
}

/// Estimate the cost of `document` for budget enforcement and observability
/// (#379).
///
/// Returns `None` for a document that does not parse — rejection is left for
/// the executor's own parse-error path. Computed unconditionally per request
/// (one extra parse of an already-size-limited string) so an operator can
/// observe real traffic costs *before* configuring any budget: the number that
/// sizes `[security.cost_budget]` has to exist prior to enforcement.
#[must_use]
pub fn estimate_request_cost(
    document: &str,
    variables: Option<&serde_json::Value>,
    executor: &Executor,
) -> Option<u64> {
    let doc = fraiseql_core::graphql::parse_graphql_document(document).ok()?;
    Some(fraiseql_core::graphql::estimate_query_cost(
        &doc,
        &executor.public_schema().operation_cost_weights,
        variables,
        &executor.list_shapes(),
    ) as u64)
}

/// Charge the tenant's cost budgets with a precomputed `cost` (#379).
///
/// Only an explicitly-keyed, registered tenant carries budgets. `cost` is
/// `None` for an unparseable document, which is left for the executor to
/// reject.
///
/// Lives beside the other two because it is the fourth per-tenant quota and
/// belongs to the same chokepoint; it is separate only because it needs the
/// document's cost.
///
/// The MCP transport charges here too: a tool call is charged the estimated cost of the
/// document it builds. The caller does not write that
/// document, but chooses the tool, so a budgeted tenant's tool calls are metered by tool;
/// a tool whose cost exceeds the per-request budget is refused every time, as a GraphQL
/// document that exceeds it is. (The schema-wide `[security.cost_budget]
/// per_request_max` is separate: the operator capping their own schema, enforced inside
/// the executor for every transport.)
///
/// # Errors
///
/// Returns `FraiseQLError::CostExceeded` when `cost` exceeds the tenant's
/// per-request budget (no retry hint) or exhausts its per-minute window
/// (`Retry-After` hint).
pub fn charge_cost_budget(
    state: &AppState,
    tenant_key: Option<&str>,
    security_context: Option<&fraiseql_core::security::SecurityContext>,
    cost: Option<u64>,
) -> fraiseql_error::Result<()> {
    let (Some(key), Some(registry)) = (tenant_key, state.tenant_registry()) else {
        return Ok(());
    };
    // The actor class the budget is keyed on (#966). `None` for an
    // unauthenticated request, which then takes the tenant-wide budget — the
    // only safe reading, since `ActorType::default()` is `HumanUser` and
    // defaulting would hand anonymous traffic whatever allowance the humans got.
    let actor = security_context.map(fraiseql_core::security::SecurityContext::actor_type);
    charge_tenant_cost(registry, key, actor, cost)
}

/// Charge `cost`, one operation's, to `key`'s budgets in `registry`, as
/// [`charge_cost_budget`] charges a request: nothing for a tenant with no cost budget or
/// a document that does not parse (`None`). The functions bridge charges each query a
/// dispatched function makes through here.
///
/// # Errors
///
/// `CostExceeded` when the tenant's per-request budget or per-minute window refuses it.
pub fn charge_tenant_cost(
    registry: &TenantExecutorRegistry,
    key: &str,
    actor: Option<fraiseql_core::security::ActorType>,
    cost: Option<u64>,
) -> fraiseql_error::Result<()> {
    match cost {
        Some(cost) if registry.has_cost_budget(key) => {
            charge_registry(registry, key, actor, cost, cost)
        },
        _ => Ok(()),
    }
}

/// Charge `cost` to `key`'s budgets, `request_total` being what the request has been
/// charged so far, this charge included: the per-request ceiling bounds the total, and the
/// window takes the charge.
fn charge_registry(
    registry: &TenantExecutorRegistry,
    key: &str,
    actor: Option<fraiseql_core::security::ActorType>,
    request_total: u64,
    cost: u64,
) -> fraiseql_error::Result<()> {
    #[allow(clippy::cast_possible_truncation)]
    // Reason: cost values are bounded by document size; u64→usize is lossless on 64-bit
    let (request_total, cost) = (request_total as usize, cost as usize);
    // Per-request ceiling first — an operation that can never run must not
    // consume any of the rolling window (#379).
    registry.check_cost_budget(key, actor, request_total)?;
    registry.charge_cost_window(key, actor, cost)?;
    Ok(())
}

/// The meter a request whose cost the engine scores read by read lends with its request
/// budget, charging the tenant's budgets as [`charge_cost_budget`] does: the per-request
/// budget bounds the request's running total, and the per-minute window takes each charge
/// as the read it scores resolves. A request refused partway keeps what its earlier reads
/// were charged.
///
/// `None` when the request names no registered tenant with a cost budget.
#[must_use]
pub fn cost_meter(
    state: &AppState,
    tenant_key: Option<&str>,
    security_context: Option<&fraiseql_core::security::SecurityContext>,
) -> Option<Arc<dyn fraiseql_core::security::CostMeter>> {
    registry_cost_meter(
        state.tenant_registry()?,
        tenant_key?,
        security_context.map(fraiseql_core::security::SecurityContext::actor_type),
    )
}

/// [`cost_meter`] over `registry`, for `key` and `actor`.
#[must_use]
pub fn registry_cost_meter(
    registry: &Arc<TenantExecutorRegistry>,
    key: &str,
    actor: Option<fraiseql_core::security::ActorType>,
) -> Option<Arc<dyn fraiseql_core::security::CostMeter>> {
    tenant_cost_meter(registry, key, actor).map(|meter| meter as _)
}

/// The meter a request's `before:mutation` hooks' reads are charged to: [`cost_meter`]'s,
/// with `admitted`, what the request's admission charged its document, already counted
/// toward its per-request budget, so that budget bounds the document and its hooks' reads
/// together. `Unmetered` when the request names no registered tenant with a cost budget.
#[must_use]
pub fn admitted_request_read_meter(
    state: &AppState,
    tenant_key: Option<&str>,
    security_context: Option<&fraiseql_core::security::SecurityContext>,
    admitted: Option<u64>,
) -> fraiseql_core::security::RequestReadMeter {
    let meter = state.tenant_registry().zip(tenant_key).and_then(|(registry, key)| {
        tenant_cost_meter(
            registry,
            key,
            security_context.map(fraiseql_core::security::SecurityContext::actor_type),
        )
    });
    admitted_meter(meter, admitted)
}

/// [`admitted_request_read_meter`] over `registry`, for `key` and `actor`.
#[cfg(feature = "functions-runtime")]
#[must_use]
pub fn registry_admitted_request_read_meter(
    registry: &Arc<TenantExecutorRegistry>,
    key: &str,
    actor: Option<fraiseql_core::security::ActorType>,
    admitted: Option<u64>,
) -> fraiseql_core::security::RequestReadMeter {
    admitted_meter(tenant_cost_meter(registry, key, actor), admitted)
}

fn admitted_meter(
    meter: Option<Arc<TenantCostMeter>>,
    admitted: Option<u64>,
) -> fraiseql_core::security::RequestReadMeter {
    if let (Some(meter), Some(cost)) = (&meter, admitted) {
        meter.admitted(cost);
    }
    fraiseql_core::security::RequestReadMeter::from_meter(meter.map(|meter| meter as _))
}

/// The meter [`cost_meter`] lends, as itself, for a transport that records what its
/// admission charged after building it ([`TenantCostMeter::admitted`]).
#[must_use]
pub fn tenant_cost_meter(
    registry: &Arc<TenantExecutorRegistry>,
    key: &str,
    actor: Option<fraiseql_core::security::ActorType>,
) -> Option<Arc<TenantCostMeter>> {
    if !registry.has_cost_budget(key) {
        return None;
    }
    Some(Arc::new(TenantCostMeter {
        registry: Arc::clone(registry),
        key: key.to_string(),
        actor,
        charged: std::sync::atomic::AtomicU64::new(0),
    }))
}

/// See [`cost_meter`].
pub struct TenantCostMeter {
    registry: Arc<TenantExecutorRegistry>,
    key:      String,
    actor:    Option<fraiseql_core::security::ActorType>,
    /// What the request has been charged so far.
    charged:  std::sync::atomic::AtomicU64,
}

impl TenantCostMeter {
    /// Count `cost`, which the request's admission already charged to the tenant's
    /// budgets, toward the request's running total, charging nothing.
    pub fn admitted(&self, cost: u64) {
        self.charged.fetch_add(cost, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Debug for TenantCostMeter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantCostMeter")
            .field("key", &self.key)
            .field("actor", &self.actor)
            .field("charged", &self.charged)
            .finish_non_exhaustive()
    }
}

impl fraiseql_core::security::CostMeter for TenantCostMeter {
    fn charge(&self, cost: u64) -> fraiseql_error::Result<()> {
        let total = self
            .charged
            .fetch_add(cost, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(cost);
        charge_registry(&self.registry, &self.key, self.actor, total, cost)
    }
}
