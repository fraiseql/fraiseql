//! The shared `fraiseql_query` bridge for background dispatch paths (#573, #594).
//!
//! A dispatched function's Deno/WASM guest issues mutations via `fraiseql_query`,
//! which reaches the host as
//! [`HostContext::query`](fraiseql_functions::HostContext::query) and delegates to a
//! [`QueryExecutor`](fraiseql_functions::host::live::QueryExecutor). Production
//! dispatch originally wired one only for scheduled sources; every other dispatch
//! path (after:mutation, after:ingest, cron, after:capture) failed with "query
//! executor not configured".
//!
//! [`RunAsQueryExecutor`](crate::query_bridge::RunAsQueryExecutor) is that bridge,
//! shared across all of them: it wraps the server's
//! [`Executor`](fraiseql_core::runtime::Executor) and runs each query/mutation under a
//! **`run_as` identity** (a `SystemJob`
//! [`SecurityContext`](fraiseql_core::security::SecurityContext) built from the source's or
//! function's `run_as` ceiling — fail-closed when absent). It was extracted from the
//! sources-only `SourceQueryExecutor` (#573) so after:mutation / after:ingest
//! dispatch reuses the exact same authority + hot-reload seam (#594): one authority
//! model, every dispatch path.
//!
//! Three properties matter:
//!
//! - **Hot-reload-safe and tenant-scoped.** It resolves its executor per call from the server's
//!   [`ExecutorSource`](crate::query_bridge::ExecutorSource): the serving executor's current
//!   snapshot, or, under the tenancy runtime, the executor of the tenant the write's identity
//!   carries (#1550). A schema reload or a tenant registration is picked up by the next firing.
//! - **Per-message tenant seam.** The identity is not a frozen field. A single `execute_query`
//!   re-scopes to a per-message tenant carried in the reserved
//!   [`SOURCE_TENANT_VAR`](crate::query_bridge::SOURCE_TENANT_VAR) variable — the runtime half of
//!   the multi-tenant source path (only the connector knows which tenant a fetched record belongs
//!   to). An identity already pinned to a tenant by `run_as` ignores the override and cannot forge
//!   writes for another tenant. Only a scheduled source's bridge
//!   ([`RunAsQueryExecutor::for_source`](crate::query_bridge::RunAsQueryExecutor::for_source))
//!   honours it; an event-dispatched function's variable is stripped and ignored, so it cannot
//!   steer its writes to another tenant.
//! - **Charged to the triggering tenant.** Under the tenancy runtime each query is charged to a
//!   tenant's cost budgets before it runs, as a request is, under the job's actor class
//!   (`SystemJob`): the tenant whose write triggered the function, whatever tenant its `run_as`
//!   ceiling is pinned to; when nothing triggering carried one, the tenant the query runs in. A
//!   trigger with no tenant and a ceiling scoped to none runs on the default executor, which has no
//!   budget, and is charged nothing. A query the budget refuses fails with `CostExceeded` inside
//!   the function and is not retried: a function's queries can be refused by its tenant's window.

use std::{future::Future, pin::Pin, sync::Arc};

use arc_swap::ArcSwap;
use fraiseql_core::{
    runtime::Executor,
    security::{DeclaredCaller, RequestReadMeter, with_request_read_meter},
};
use fraiseql_error::Result;
use fraiseql_functions::host::live::QueryExecutor;
use serde_json::Value;

/// Reserved GraphQL variable a multi-tenant source sets to scope one write to a
/// tenant (#573).
///
/// It is stripped from the variables before the query runs, so it never reaches the
/// mutation itself. The SDK surfaces it ergonomically (e.g.
/// `ctx.query(mutation, vars, { tenant })`); this constant is the wire contract both
/// sides agree on. Event-dispatched functions do not set it.
pub const SOURCE_TENANT_VAR: &str = "__source_tenant";

/// Where a bridged write finds its executor (#1550): the tenant's, when the tenancy
/// runtime is on.
///
/// Built only from the server's state ([`ExecutorSource::of`]), so no dispatch path can
/// bridge to the default executor while tenants are registered. With the runtime off,
/// every write runs on the hot-reloadable serving executor; with it on, a write whose
/// identity carries a tenant runs on that tenant's executor (its pool and
/// `search_path`), and an unregistered or suspended tenant is refused exactly as
/// `/graphql` refuses it.
#[derive(Clone)]
pub struct ExecutorSource(Source);

#[derive(Clone)]
enum Source {
    /// No tenancy runtime: the one serving executor.
    Single(Arc<ArcSwap<Executor>>),
    /// The tenancy runtime: the registry, whose default is the serving executor.
    Tenants(Arc<TenantExecutorRegistry>),
}

use crate::{
    admission::{Origin, Refusal, audit},
    tenancy::registry::TenantExecutorRegistry,
};

impl ExecutorSource {
    /// The source the server's request path uses.
    #[must_use]
    pub fn of(state: &crate::routes::graphql::AppState) -> Self {
        Self(match state.tenant_registry() {
            Some(registry) => Source::Tenants(Arc::clone(registry)),
            None => Source::Single(state.executor.clone()),
        })
    }

    /// The executor a write by a principal of `tenant` runs on.
    ///
    /// # Errors
    ///
    /// Under the tenancy runtime, `Authorization` for an unregistered tenant and
    /// `ServiceUnavailable` for a suspended one.
    pub fn executor_for(&self, tenant: Option<&str>) -> Result<Arc<Executor>> {
        match &self.0 {
            Source::Single(executor) => Ok(executor.load_full()),
            Source::Tenants(registry) => Ok(Arc::clone(&*registry.executor_for(tenant)?)),
        }
    }

    /// The tenant registry this source dispatches through, under the tenancy runtime.
    #[must_use]
    pub const fn registry(&self) -> Option<&Arc<TenantExecutorRegistry>> {
        match &self.0 {
            Source::Tenants(registry) => Some(registry),
            Source::Single(_) => None,
        }
    }

    /// The serving executor handle, when there is no tenancy runtime.
    #[must_use]
    pub const fn serving(&self) -> Option<&Arc<ArcSwap<Executor>>> {
        match &self.0 {
            Source::Single(executor) => Some(executor),
            Source::Tenants(_) => None,
        }
    }

    /// A source over one executor, for tests of the bridge itself.
    #[cfg(test)]
    pub(crate) const fn single(executor: Arc<ArcSwap<Executor>>) -> Self {
        Self(Source::Single(executor))
    }

    /// A source over a tenant registry, for tests of the bridge itself.
    #[cfg(test)]
    pub(crate) const fn tenants(registry: Arc<TenantExecutorRegistry>) -> Self {
        Self(Source::Tenants(registry))
    }

    /// A handle that does not keep the executors alive, for a holder the executor itself
    /// owns (the after-mutation observer), so the two do not form a cycle.
    #[must_use]
    pub fn downgrade(&self) -> WeakExecutorSource {
        WeakExecutorSource(match &self.0 {
            Source::Single(executor) => WeakSource::Single(Arc::downgrade(executor)),
            Source::Tenants(registry) => WeakSource::Tenants(Arc::downgrade(registry)),
        })
    }
}

/// [`ExecutorSource`] without ownership; see [`ExecutorSource::downgrade`].
#[derive(Clone)]
pub struct WeakExecutorSource(WeakSource);

#[derive(Clone)]
enum WeakSource {
    Single(std::sync::Weak<ArcSwap<Executor>>),
    Tenants(std::sync::Weak<TenantExecutorRegistry>),
}

impl WeakExecutorSource {
    /// The source, while the server that owns it is alive.
    #[must_use]
    pub fn upgrade(&self) -> Option<ExecutorSource> {
        Some(ExecutorSource(match &self.0 {
            WeakSource::Single(executor) => Source::Single(executor.upgrade()?),
            WeakSource::Tenants(registry) => Source::Tenants(registry.upgrade()?),
        }))
    }
}

/// Adapts the server's [`Executor`] to the functions [`QueryExecutor`] so a background
/// dispatch's mutations run under a `run_as` identity (#573, #594).
///
/// Shared by scheduled sources and event-dispatched functions (after:mutation /
/// after:ingest / cron / after:capture) — the identity distinguishes them.
pub struct RunAsQueryExecutor {
    /// Where each write finds its executor: the hot-reloadable serving executor, or the
    /// tenant's (#1550). Resolved per call, so a schema swap or a tenant's registration
    /// is reflected on the next firing.
    source:             ExecutorSource,
    /// The declared `run_as` identity (a `SystemJob` context). A tenant may scope it when
    /// the declaration pins none, but never widen its roles/scopes.
    identity:           DeclaredCaller,
    /// The tenant each query runs in when the declaration pins none and no message names
    /// one: a dispatched function's triggering write's. `None`: the declaration's own.
    tenant:             Option<String>,
    /// Whether [`SOURCE_TENANT_VAR`] re-scopes a write: a scheduled source's only, where the
    /// connector knows each record's tenant. An event-dispatched function's variable is
    /// stripped and ignored, so it cannot steer its writes to another tenant (#1550 review).
    per_message_tenant: bool,
    /// The tenant whose cost budgets each query is charged to: the triggering tenant's,
    /// set by the dispatcher ([`charging`](Self::charging)). `None`: the tenant the query's
    /// identity runs in.
    charged_tenant:     Option<String>,
}

/// What a dispatched function's bridge is built for: the identity its queries run under,
/// and the tenant whose cost budgets they are charged to.
///
/// The two differ when the function's `run_as` ceiling is pinned to a tenant and another
/// tenant's write triggered it: its queries run in the pinned tenant and are charged to
/// the triggering one.
#[derive(Debug, Clone)]
pub struct BridgeScope {
    /// The declared `run_as` identity the bridge's queries run under.
    pub identity:       DeclaredCaller,
    /// The tenant they run in when the declaration pins none: the triggering write's.
    pub tenant:         Option<fraiseql_core::types::TenantId>,
    /// The tenant charged for them; `None`: the tenant they run in.
    pub charged_tenant: Option<fraiseql_core::types::TenantId>,
}

/// The identity `run_as` declares for the background job `job_id`, for the firing
/// `request_id` correlates: what each of the job's queries runs as, through
/// [`RunAsQueryExecutor`].
///
/// The one place a declared identity is built: from the declaration itself, never from a
/// context another step produced.
#[allow(clippy::disallowed_methods)] // Reason: the bridge is the one producer of a declared identity
#[must_use]
pub fn declared(
    run_as: &fraiseql_core::schema::RunAs,
    job_id: impl Into<String>,
    request_id: impl Into<String>,
) -> DeclaredCaller {
    DeclaredCaller::from_run_as(run_as, job_id, request_id)
}

impl RunAsQueryExecutor {
    /// Bridge `executor` to a background job running under `identity`, the identity its
    /// `run_as` declares ([`declared`]).
    #[must_use]
    pub const fn new(source: ExecutorSource, identity: DeclaredCaller) -> Self {
        Self {
            source,
            identity,
            tenant: None,
            per_message_tenant: false,
            charged_tenant: None,
        }
    }

    /// Run each query in `tenant` when the declaration pins no tenant.
    #[must_use]
    pub fn in_tenant(mut self, tenant: Option<fraiseql_core::types::TenantId>) -> Self {
        self.tenant = tenant.map(|t| t.0);
        self
    }

    /// Charge each query to `tenant`'s cost budgets instead of the tenant it runs in.
    #[must_use]
    pub fn charging(mut self, tenant: Option<fraiseql_core::types::TenantId>) -> Self {
        self.charged_tenant = tenant.map(|t| t.0);
        self
    }

    /// [`new`](Self::new) for a scheduled source: its connector scopes each write to a
    /// record's tenant through [`SOURCE_TENANT_VAR`].
    #[must_use]
    pub const fn for_source(source: ExecutorSource, identity: DeclaredCaller) -> Self {
        Self {
            source,
            identity,
            tenant: None,
            per_message_tenant: true,
            charged_tenant: None,
        }
    }
}

/// Split the reserved [`SOURCE_TENANT_VAR`] out of a connector's query variables.
///
/// Returns the variables with the reserved key **always removed** (so it never
/// reaches the mutation) plus the tenant when the key held a non-blank string. A
/// blank or non-string value is stripped but yields no tenant.
fn split_tenant_override(variables: Option<&Value>) -> (Option<Value>, Option<String>) {
    let Some(Value::Object(map)) = variables else {
        return (variables.cloned(), None);
    };
    if !map.contains_key(SOURCE_TENANT_VAR) {
        return (Some(Value::Object(map.clone())), None);
    }
    let mut map = map.clone();
    let tenant = match map.remove(SOURCE_TENANT_VAR) {
        Some(Value::String(tenant)) if !tenant.trim().is_empty() => Some(tenant),
        _ => None,
    };
    (Some(Value::Object(map)), tenant)
}

/// Record `refusal` of a function's query, made at admission step `step` for tenant
/// `requested` (`None`, the default tenant), and return the error the query fails with.
fn refused(
    refusal: Refusal,
    origin: &Origin,
    step: &'static str,
    requested: Option<&str>,
) -> fraiseql_error::FraiseQLError {
    audit::refused(&refusal, origin, step, Some(requested.unwrap_or(audit::DEFAULT_TENANT_NAME)));
    match refusal {
        Refusal::Dispatch(error) | Refusal::Cost(error) | Refusal::Tenant(error) => error,
        other => fraiseql_error::FraiseQLError::internal(format!("{other:?}")),
    }
}

impl QueryExecutor for RunAsQueryExecutor {
    fn execute_query(
        &self,
        query: &str,
        variables: Option<&Value>,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + '_>> {
        // Snapshot the current executor (hot-reload-safe) and resolve the identity
        // for this call, then own everything so the future borrows nothing.
        let (variables, tenant) = split_tenant_override(variables);
        let tenant = tenant.filter(|_| self.per_message_tenant).or_else(|| self.tenant.clone());
        let identity = self.identity.for_message(tenant.as_deref());
        // A refusal is recorded as admission records a request's, from the function.
        let origin = Origin::new(audit::FUNCTION.to_string(), Some(&identity));
        let runs_in = identity.tenant_id.as_ref().map(|t| t.0.as_str());
        let serving = self
            .source
            .executor_for(runs_in)
            .map_err(|error| refused(Refusal::Dispatch(error), &origin, "dispatch", runs_in));
        // A function names the whole schema, the operations only functions may call
        // included: the serving executor's functions view. The one call of it.
        let executor = serving.map(|serving| serving.for_functions());
        // The tenant's cost budgets are charged before the query runs, as a request's are:
        // the triggering tenant's, else the tenant the query runs in, under the job's actor
        // class. A refusal is the query's error, and is not retried.
        // The reads the query's `before:mutation` hooks make are charged to the same
        // tenant, as they run, with the query's charge counted toward the per-request
        // budget.
        let (charged, request_reads) = match (&executor, self.source.registry()) {
            (Ok(executor), Some(registry)) => {
                let key = self
                    .charged_tenant
                    .as_deref()
                    .or_else(|| identity.tenant_id.as_ref().map(|t| t.0.as_str()));
                let cost = crate::tenancy::dispatch::estimate_request_cost(
                    query,
                    variables.as_ref(),
                    executor,
                );
                key.map_or((Ok(()), RequestReadMeter::Unmetered), |key| {
                    (
                        crate::tenancy::dispatch::charge_tenant_cost(
                            registry,
                            key,
                            Some(identity.actor_type()),
                            cost,
                        )
                        .map_err(|error| {
                            refused(Refusal::Cost(error), &origin, "charge", Some(key))
                        }),
                        crate::tenancy::dispatch::registry_admitted_request_read_meter(
                            registry,
                            key,
                            Some(identity.actor_type()),
                            cost,
                        ),
                    )
                })
            },
            _ => (Ok(()), RequestReadMeter::Unmetered),
        };
        let query = query.to_owned();
        // Every write a bridge makes is a dispatched function's or a scheduled source's,
        // never a request's, so it runs at dispatch depth 1: the after-mutation observer
        // does not dispatch on it (M-bridge), and a function writing the entity it is
        // triggered by cannot trigger itself (#1340, #1440).
        Box::pin(fraiseql_core::runtime::dispatched_at(1, async move {
            charged?;
            let executor = executor?;
            with_request_read_meter(
                request_reads,
                executor.execute_with_security(&query, variables.as_ref(), &identity),
            )
            .await
        }))
    }
}

#[cfg(test)]
mod tests;
