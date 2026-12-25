//! `TenantExecutorRegistry` — per-tenant executor dispatch with lock-free reads.
//!
//! Maps tenant keys to individual `Executor` instances, each holding its own
//! compiled schema and database adapter. Reads are lock-free via `ArcSwap`;
//! writes are serialized per-key via `DashMap`.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
};

use arc_swap::ArcSwap;
use dashmap::{
    DashMap,
    mapref::entry::{Entry, VacantEntry},
};
use fraiseql_core::{runtime::Executor, security::ActorType};
use fraiseql_error::FraiseQLError;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

#[cfg(feature = "auth")]
use crate::auth::rate_limiting::{AuthRateLimitConfig, Clock, KeyedRateLimiter};

/// Tenant lifecycle status.
///
/// Stored as an `AtomicU8` in the registry for lock-free reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TenantStatus {
    /// Tenant is operational — requests are served normally.
    Active    = 0,
    /// Tenant is suspended — data requests return 503 with `Retry-After: 60`.
    Suspended = 1,
    /// Tenant is stored but could not be restored at boot: data requests return 503 with
    /// `Retry-After` until it is restored, registered again or deleted. Reported, never
    /// stored on an entry: a held tenant has no executor.
    Held      = 2,
    /// Tenant's purge began and is not finished: it is never served again, and its next
    /// `DELETE ?purge=true` or the next boot finishes it.
    Purging   = 3,
}

impl TenantStatus {
    const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Suspended,
            2 => Self::Held,
            3 => Self::Purging,
            _ => Self::Active,
        }
    }

    /// Returns the string label for this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Held => "held",
            Self::Purging => "purging",
        }
    }
}

/// Type-erased view of tenant suspension status.
///
/// The subscription `WebSocket` path
/// ([`SubscriptionState`](crate::routes::subscriptions::SubscriptionState)) is not generic over the
/// database adapter, so it cannot hold a [`TenantExecutorRegistry`] directly. This trait lets it
/// consult tenant suspension status through a trait object (M-tenant-ws-suspended).
pub trait TenantStatusSource: Send + Sync {
    /// Returns `true` if the named tenant is currently **suspended**, its purge began, or it
    /// is unsettled: none of them is served.
    ///
    /// An unknown / unregistered tenant is reported as not suspended (active):
    /// unknown-tenant rejection is governed separately by the registry's
    /// `executor_for` authorization path, not by this status check.
    fn is_suspended(&self, tenant_key: &str) -> bool;
}

impl TenantStatusSource for TenantExecutorRegistry {
    fn is_suspended(&self, tenant_key: &str) -> bool {
        self.is_unsettled(tenant_key)
            || matches!(
                self.tenant_status(tenant_key),
                Ok(TenantStatus::Suspended | TenantStatus::Purging)
            )
    }
}

/// Per-tenant quota configuration.
///
/// All fields are optional — `None` means unlimited (no enforcement).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantQuota {
    /// Maximum requests per second (token bucket rate).
    #[serde(default)]
    pub max_requests_per_sec:         Option<u32>,
    /// Maximum concurrent in-flight requests (semaphore capacity).
    #[serde(default)]
    pub max_concurrent:               Option<u32>,
    /// Maximum storage in bytes, enforced (#633). Schema-mode tenancy only: the tenant's
    /// schema is measured every `[tenancy.storage_quota] interval_secs`, and while it is
    /// over this a tenant's writes are refused (`507`); its reads are not. `None` means
    /// no quota.
    #[serde(default)]
    pub max_storage_bytes:            Option<u64>,
    /// Maximum estimated cost of a single GraphQL operation (#379). `None` means
    /// no cost budget. A request whose `estimate_query_cost` exceeds this is
    /// rejected at the same chokepoint as the rate/concurrency quotas with
    /// `OPERATION_COST_EXCEEDED` — permanent for the operation, not retryable.
    #[serde(default)]
    pub cost_budget:                  Option<usize>,
    /// Rolling per-minute cost budget (#379): the sum of estimated operation
    /// costs a tenant may spend per fixed 60-second window. `None` means no
    /// window budget. An exhausted window rejects with `COST_BUDGET_EXHAUSTED`
    /// (429 + `Retry-After` until the window resets).
    #[serde(default)]
    pub cost_budget_per_minute:       Option<usize>,
    /// Per-actor-class overrides of the two budgets above (#966).
    ///
    /// A service account draining a report and a human clicking through a UI are
    /// the same tenant and should not share one allowance: the batch job's spend
    /// would exhaust the window the humans need, and sizing the window for the
    /// batch job removes the ceiling from everyone. Keying the budget on
    /// `(tenant, actor_type)` gives each class its own.
    ///
    /// A class present here uses **its** numbers and **its own** rolling window,
    /// entirely independent of the tenant-wide one — not a second charge against
    /// it. Two budgets charged for one request would make the tenant-wide window
    /// a function of the traffic mix, which is exactly the coupling this exists
    /// to remove. A class absent here falls back to the tenant-wide budget.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub cost_budget_per_actor:        HashMap<ActorType, ActorCostBudget>,
    /// Open `WebSocket` subscription connections this tenant's authenticated principals
    /// may hold at once: a positive number or `"unlimited"`. `None` is the server's
    /// `[subscriptions] max_connections_per_tenant`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_subscription_connections: Option<fraiseql_core::schema::ConnectionCap>,
}

/// One actor class's override of a tenant's cost budgets (#966).
///
/// Both fields are independent: setting only `per_request` leaves the class on
/// the tenant-wide rolling window, and setting only `per_minute` leaves it on
/// the tenant-wide per-request ceiling. Neither set is a configuration that says
/// nothing — it is refused at boot rather than accepted as an empty override
/// (see [`TenantQuota::validate`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActorCostBudget {
    /// This class's per-request cost ceiling. `None` → the tenant-wide one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_request: Option<usize>,
    /// This class's rolling per-minute budget, in its **own** window. `None` →
    /// the tenant-wide window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_minute:  Option<usize>,
}

impl ActorCostBudget {
    /// `true` when this override sets nothing at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.per_request.is_none() && self.per_minute.is_none()
    }
}

impl TenantQuota {
    /// Refuse a quota whose cost configuration cannot do anything (#966).
    ///
    /// Rule 2 of the program: anything the binary accepts must have a consumer.
    /// A per-actor override that sets neither number is accepted by serde, stored,
    /// reported by the admin API and consulted on every request — and changes no
    /// decision. An operator reading it back sees a budget where there is none.
    ///
    /// # Errors
    ///
    /// Returns a message naming the actor class whose override is empty.
    pub fn validate(&self) -> Result<(), String> {
        for (actor, budget) in &self.cost_budget_per_actor {
            if budget.is_empty() {
                return Err(format!(
                    "cost_budget_per_actor['{}'] sets neither per_request nor per_minute, so it \
                     is a budget that can never refuse anything. Give it a number or remove it.",
                    actor.as_str()
                ));
            }
        }
        Ok(())
    }
}

/// Fixed-window per-minute cost accumulator (#379).
///
/// The same window model as the per-second RPS gate one field up: a fixed
/// 60-second window keyed from the first charge, reset lazily on the first
/// charge after it elapses. Time is passed in as unix seconds so tests drive
/// rollover deterministically without a clock trait.
struct CostWindow {
    /// The per-window budget, in cost units.
    budget: u64,
    /// `(window_start_unix_secs, spent)` under one mutex so a charge is atomic.
    state:  std::sync::Mutex<(u64, u64)>,
}

/// Window length for [`CostWindow`], in seconds.
const COST_WINDOW_SECS: u64 = 60;

impl CostWindow {
    const fn new(budget: u64) -> Self {
        Self {
            budget,
            state: std::sync::Mutex::new((0, 0)),
        }
    }

    /// Charge `cost` against the window at time `now_secs`.
    ///
    /// # Errors
    ///
    /// Returns the seconds until the window resets when the charge would
    /// overspend the budget. The charge is not applied on rejection, so a
    /// cheaper follow-up operation can still fit in the remainder.
    fn try_charge(&self, now_secs: u64, cost: u64) -> Result<(), u64> {
        // Reason: a poisoned mutex means a panic mid-charge; failing closed by
        // propagating the panic is preferable to unbounded spend.
        #[allow(clippy::unwrap_used)]
        let mut state = self.state.lock().unwrap();
        if now_secs >= state.0 + COST_WINDOW_SECS {
            *state = (now_secs, 0);
        }
        if state.1.saturating_add(cost) > self.budget {
            return Err((state.0 + COST_WINDOW_SECS).saturating_sub(now_secs));
        }
        state.1 = state.1.saturating_add(cost);
        Ok(())
    }
}

/// A single tenant entry in the registry: executor + lifecycle status + quotas.
struct TenantEntry {
    executor:              Arc<ArcSwap<Executor>>,
    status:                AtomicU8,
    /// Concurrency semaphore — `None` when `max_concurrent` is unset.
    concurrency:           Option<Arc<Semaphore>>,
    /// Per-second request-rate limiter — `None` when `max_requests_per_sec` is
    /// unset. Built from `max_requests_per_sec` as a fixed one-second window.
    ///
    /// Gated on the `auth` feature because it reuses the audited
    /// [`KeyedRateLimiter`](crate::auth::rate_limiting::KeyedRateLimiter) from
    /// `fraiseql-auth`. In `--no-default-features` builds the limit is parsed
    /// but not enforced; [`with_quota`](TenantEntry::with_quota) logs a warning
    /// in that case so the gap is never silent.
    #[cfg(feature = "auth")]
    rps:                   Option<Arc<KeyedRateLimiter>>,
    /// Rolling per-minute cost window — `None` when `cost_budget_per_minute`
    /// is unset (#379).
    cost_window:           Option<CostWindow>,
    /// One rolling window per actor class that overrides `per_minute` (#966).
    ///
    /// Separate windows rather than one shared counter, because that separation
    /// *is* the feature: a batch job's spend must not shorten the window humans
    /// are drawing on. Built at registration, so the set of windows is fixed for
    /// a tenant's lifetime and a charge is a lookup, not an insert.
    cost_windows_by_actor: HashMap<ActorType, CostWindow>,
    /// Quota configuration (cloned from registration request).
    quota:                 TenantQuota,
    /// The storage quota (#633), installed on the executor as its write gate. `None` when
    /// the tenant has no `max_storage_bytes`.
    storage:               Option<Arc<StorageQuota>>,
}

/// A tenant's storage quota (#633): its limit, the last measured usage, and whether the
/// tenant is over it.
///
/// It is the tenant executor's [`WriteGate`](fraiseql_core::runtime::WriteGate): while
/// over, every write the executor runs is refused at the write chokepoint. The registry's
/// sweep records each measurement; a measurement back under the limit lifts the refusal.
pub struct StorageQuota {
    limit: u64,
    usage: std::sync::atomic::AtomicU64,
    over:  std::sync::atomic::AtomicBool,
}

impl StorageQuota {
    const fn new(limit: u64) -> Self {
        Self {
            limit,
            usage: std::sync::atomic::AtomicU64::new(0),
            over: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Record a measurement of `tenant`'s usage, logging a change of state.
    pub(crate) fn record(&self, tenant: &str, usage: u64) {
        self.usage.store(usage, Ordering::Release);
        let over = usage > self.limit;
        if self.over.swap(over, Ordering::AcqRel) != over {
            if over {
                tracing::warn!(
                    tenant,
                    usage,
                    limit = self.limit,
                    "tenant storage is over its quota; its writes are refused"
                );
            } else {
                tracing::info!(
                    tenant,
                    usage,
                    limit = self.limit,
                    "tenant storage is back under its quota; its writes are admitted"
                );
            }
        }
        #[allow(clippy::cast_precision_loss)] // Reason: a gauge of bytes; f64 is the facade's type
        {
            metrics::gauge!("fraiseql_tenant_storage_bytes", "tenant" => tenant.to_string())
                .set(usage as f64);
            metrics::gauge!("fraiseql_tenant_storage_quota_bytes", "tenant" => tenant.to_string())
                .set(self.limit as f64);
        }
    }
}

impl fraiseql_core::runtime::WriteGate for StorageQuota {
    fn admit(&self, _mutation: &str) -> fraiseql_error::Result<()> {
        if self.over.load(Ordering::Acquire) {
            return Err(FraiseQLError::StorageQuotaExceeded {
                usage_bytes: self.usage.load(Ordering::Acquire),
                limit_bytes: self.limit,
            });
        }
        Ok(())
    }
}

/// `executor`, with `storage` as its write gate when there is one.
fn gated(executor: Arc<Executor>, storage: Option<&Arc<StorageQuota>>) -> Arc<Executor> {
    let Some(storage) = storage else {
        return executor;
    };
    let gate: Arc<dyn fraiseql_core::runtime::WriteGate> = Arc::clone(storage) as _;
    Arc::new(executor.reconfigured(executor.config().clone().with_write_gate(gate)))
}

impl TenantEntry {
    fn new(executor: Arc<Executor>) -> Self {
        Self {
            executor: Arc::new(ArcSwap::from(executor)),
            status: AtomicU8::new(TenantStatus::Active as u8),
            concurrency: None,
            #[cfg(feature = "auth")]
            rps: None,
            cost_window: None,
            cost_windows_by_actor: HashMap::new(),
            quota: TenantQuota::default(),
            storage: None,
        }
    }

    fn with_quota(mut self, quota: TenantQuota) -> Self {
        self.concurrency = quota.max_concurrent.map(|n| Arc::new(Semaphore::new(n as usize)));
        #[cfg(feature = "auth")]
        {
            // Reuse the audited sliding-window limiter from `fraiseql-auth`,
            // configured as a fixed one-second window: at most
            // `max_requests_per_sec` requests are admitted per wall-clock second.
            self.rps = quota.max_requests_per_sec.map(|n| {
                Arc::new(KeyedRateLimiter::new(AuthRateLimitConfig {
                    enabled:      true,
                    max_requests: n,
                    window_secs:  1,
                }))
            });
        }
        #[cfg(not(feature = "auth"))]
        if quota.max_requests_per_sec.is_some() {
            tracing::warn!(
                "Tenant quota sets `max_requests_per_sec`, but per-second rate limiting requires \
                 the `auth` feature; the limit will NOT be enforced in this build."
            );
        }
        self.cost_window =
            quota.cost_budget_per_minute.map(|budget| CostWindow::new(budget as u64));
        self.cost_windows_by_actor = quota
            .cost_budget_per_actor
            .iter()
            .filter_map(|(actor, budget)| {
                budget.per_minute.map(|b| (*actor, CostWindow::new(b as u64)))
            })
            .collect();
        if let Some(limit) = quota.max_storage_bytes {
            let storage = Arc::new(StorageQuota::new(limit));
            self.executor.store(gated(self.executor.load_full(), Some(&storage)));
            self.storage = Some(storage);
        }
        self.quota = quota;
        self
    }

    /// Seed the per-minute cost window from the schema-wide default (#379) when
    /// the tenant did not set its own `cost_budget_per_minute`. An explicit
    /// per-tenant budget always wins.
    fn with_default_minute_budget(mut self, default: Option<u64>) -> Self {
        if self.cost_window.is_none() {
            self.cost_window = default.map(CostWindow::new);
        }
        self
    }

    fn status(&self) -> TenantStatus {
        TenantStatus::from_u8(self.status.load(Ordering::Relaxed))
    }

    fn set_status(&self, status: TenantStatus) {
        self.status.store(status as u8, Ordering::Relaxed);
    }
}

/// Default retry hint (seconds) when a suspended tenant is accessed.
const SUSPENDED_RETRY_AFTER_SECS: u64 = 60;

/// How long one tenant's storage measurement may take before it is abandoned, keeping the
/// tenant's last state (#633).
pub const STORAGE_MEASURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Measure `key`'s schema on `executor` and record the result on `storage`.
async fn measure_storage(key: &str, executor: &Executor, storage: &StorageQuota) {
    let measured = match crate::tenancy::schema_isolation::tenant_schema_name(key) {
        Ok(schema) => {
            tokio::time::timeout(STORAGE_MEASURE_TIMEOUT, executor.schema_storage_bytes(&schema))
                .await
        },
        Err(e) => Ok(Err(e)),
    };
    match measured {
        Ok(Ok(Some(usage))) => storage.record(key, usage),
        Ok(Ok(None)) => tracing::warn!(tenant = %key,
            "tenant storage cannot be measured on this backend; its quota keeps its last state"),
        Ok(Err(e)) => tracing::warn!(tenant = %key, error = %e,
            "tenant storage measurement failed; its quota keeps its last state"),
        Err(_) => tracing::warn!(tenant = %key, timeout_secs = STORAGE_MEASURE_TIMEOUT.as_secs(),
            "tenant storage measurement timed out; its quota keeps its last state"),
    }
}

/// Why a stored tenant is held instead of served.
///
/// The detail is shown to the read-only admin token (`GET …/tenants/{key}`, `…/health`),
/// so whoever builds one names what failed, never a connection URL or a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldReason {
    /// Its own pool could not reach its database, or the secrets backend did not return a
    /// secret its `connection_ref` names. Retried in the background.
    Unreachable(String),
    /// The registration checks refuse it under the current configuration, or its stored
    /// record does not verify. Held until it is registered again or deleted.
    Refused(String),
}

impl HoldReason {
    /// Whether the background retry tries this tenant again.
    #[must_use]
    pub const fn retried(&self) -> bool {
        matches!(self, Self::Unreachable(_))
    }

    /// What failed, for the operator: logs, health and the admin API, never a data
    /// response.
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Unreachable(detail) | Self::Refused(detail) => detail,
        }
    }
}

/// What a retried held tenant is served with.
pub struct ServedAgain {
    /// Its executor, built as its registration was.
    pub executor: Arc<Executor>,
    /// Its quotas.
    pub quota:    TenantQuota,
}

/// A stored tenant that is held, and since when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldTenant {
    /// Why it is held.
    pub reason:    HoldReason,
    /// When it was held.
    pub since:     std::time::SystemTime,
    /// The schema its stored registration isolates it in, when it has one: what deleting
    /// it leaves behind.
    pub schema:    Option<String>,
    /// Whether its stored registration is suspended. Served again, by the retry or by a
    /// registration, it is served suspended.
    pub suspended: bool,
    /// Whether its purge began: it is never served again, and the retry finishes its purge
    /// instead of serving it.
    pub purging:   bool,
}

/// Retry hint (seconds) for an unsettled tenant's data requests.
const UNSETTLED_RETRY_AFTER_SECS: u64 = 5;

/// Retry hint (seconds) for a held tenant's data requests.
const HELD_RETRY_AFTER_SECS: u64 = 30;

/// Registry mapping tenant keys to executors.
///
/// Each tenant gets its own `TenantEntry` holding an `ArcSwap<Executor>` and
/// an `AtomicU8` status flag. Reads (`executor_for`) are wait-free; writes
/// (`upsert`, `remove`, `suspend`, `resume`) are serialized per-key by `DashMap`.
///
/// # Security invariant
///
/// When a tenant key is explicitly provided but not found in the registry,
/// `executor_for` returns `Err(FraiseQLError::Authorization)` — it does **not**
/// fall back to the default executor. Silent fallback on an explicit key would
/// serve the wrong tenant's data.
pub struct TenantExecutorRegistry {
    /// Default executor used when no tenant key is provided (single-tenant compat).
    default: Arc<ArcSwap<Executor>>,
    /// Per-tenant entries keyed by tenant identifier.
    tenants: DashMap<String, TenantEntry>,
    /// Stored tenants that could not be restored, keyed like `tenants` and never in it. A
    /// key enters or leaves it only under its `tenants` entry's lock.
    held: DashMap<String, HeldTenant>,
    /// Tenants whose stored state this server does not know: a change to them answered no
    /// outcome and the store could not be read back. Refused until the store is read.
    unsettled: DashMap<String, ()>,
    /// Compiled `[security.cost_budget] per_tenant_per_minute_default` (#379),
    /// read once from the default executor's schema at construction. Seeds a
    /// cost window for every registered tenant that does not set its own
    /// `cost_budget_per_minute`.
    default_minute_budget: Option<u64>,
    /// Whether a server's requests dispatch tenants through this registry: set when it is
    /// installed with `AppState::with_tenant_registry`, and never cleared.
    serves_tenants: AtomicBool,
    /// Runs where an update has read the entry it replaces and not yet replaced it.
    #[cfg(test)]
    pause_before_replacing_an_entry: std::sync::OnceLock<PauseHook>,
}

/// What [`TenantExecutorRegistry`] runs at its test-only pause: the registry and the key.
#[cfg(test)]
type PauseHook = Box<dyn Fn(&TenantExecutorRegistry, &str) + Send + Sync>;

impl TenantExecutorRegistry {
    /// Create a new registry with the given default executor.
    ///
    /// Reads the compiled schema's `[security.cost_budget]
    /// per_tenant_per_minute_default` here, in the constructor, so a second
    /// construction site cannot forget it.
    #[must_use]
    pub fn new(default: Arc<ArcSwap<Executor>>) -> Self {
        let default_minute_budget = default
            .load()
            .public_schema()
            .security
            .as_ref()
            .and_then(|s| s.cost_budget.as_ref())
            .and_then(|c| c.per_tenant_per_minute_default);
        Self {
            default,
            tenants: DashMap::new(),
            held: DashMap::new(),
            unsettled: DashMap::new(),
            default_minute_budget,
            serves_tenants: AtomicBool::new(false),
            #[cfg(test)]
            pause_before_replacing_an_entry: std::sync::OnceLock::new(),
        }
    }

    /// Whether a server's requests dispatch tenants through this registry: it was installed
    /// with `AppState::with_tenant_registry`, which is what runs the tenancy runtime. A
    /// registry built only to charge a transport's cost budgets reports `false`.
    #[must_use]
    pub fn serves_tenants(&self) -> bool {
        self.serves_tenants.load(Ordering::Acquire)
    }

    /// Record that a server's requests dispatch tenants through this registry. Called by
    /// `AppState::with_tenant_registry` alone; nothing clears it.
    pub(crate) fn mark_serving_tenants(&self) {
        self.serves_tenants.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn paused_before_replacing_an_entry(&self, key: &str) {
        if let Some(hook) = self.pause_before_replacing_an_entry.get() {
            hook(self, key);
        }
    }

    /// Run `hook` wherever an update has read the entry it replaces and not yet replaced it.
    #[cfg(test)]
    pub(super) fn pause_before_replacing_an_entry(
        &self,
        hook: impl Fn(&Self, &str) + Send + Sync + 'static,
    ) {
        assert!(self.pause_before_replacing_an_entry.set(Box::new(hook)).is_ok(), "set once");
    }

    /// Whether `key`'s entry is held by an update now: a read of it would wait.
    #[cfg(test)]
    pub(super) fn entry_is_held(&self, key: &str) -> bool {
        self.tenants.try_get(key).is_locked()
    }

    /// Returns the executor for the given tenant key.
    ///
    /// - `None` → default executor (single-tenant compatibility)
    /// - `Some(key)` found + `Active` → tenant executor
    /// - `Some(key)` found + `Suspended` → `Err(ServiceUnavailable)`
    /// - `Some(key)` not found → `Err(Authorization)`
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Authorization` if the tenant key is explicit but
    /// not registered in the registry.
    /// Returns `FraiseQLError::ServiceUnavailable` if the tenant is suspended.
    pub fn executor_for(
        &self,
        tenant_key: Option<&str>,
    ) -> fraiseql_error::Result<arc_swap::Guard<Arc<Executor>>> {
        match tenant_key {
            None => Ok(self.default.load()),
            Some(key) => {
                if self.is_unsettled(key) {
                    return Err(FraiseQLError::ServiceUnavailable {
                        message:     format!("Tenant '{key}' is unavailable"),
                        retry_after: Some(UNSETTLED_RETRY_AFTER_SECS),
                    });
                }
                let Some(entry) = self.tenants.get(key) else {
                    if self.held.contains_key(key) {
                        return Err(FraiseQLError::ServiceUnavailable {
                            message:     format!("Tenant '{key}' is unavailable"),
                            retry_after: Some(HELD_RETRY_AFTER_SECS),
                        });
                    }
                    return Err(FraiseQLError::unauthorized(format!(
                        "Tenant '{key}' is not registered"
                    )));
                };
                self.require_active(key, entry.value())?;
                Ok(entry.value().executor.load())
            },
        }
    }

    /// Returns `Ok(())` if the tenant is active, `Err(ServiceUnavailable)` if suspended.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::ServiceUnavailable` with a 60-second retry hint
    /// if the tenant status is `Suspended`.
    fn require_active(&self, key: &str, entry: &TenantEntry) -> fraiseql_error::Result<()> {
        match entry.status() {
            TenantStatus::Suspended => Err(FraiseQLError::ServiceUnavailable {
                message:     format!("Tenant '{key}' is suspended"),
                retry_after: Some(SUSPENDED_RETRY_AFTER_SECS),
            }),
            TenantStatus::Purging => {
                Err(FraiseQLError::unauthorized(format!("Tenant '{key}' is being deleted")))
            },
            TenantStatus::Active | TenantStatus::Held => Ok(()),
        }
    }

    /// Returns the executor for a tenant regardless of its status.
    ///
    /// Used by admin endpoints that need to inspect tenant metadata even when
    /// the tenant is suspended. Does **not** check the status flag.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::Authorization` if the tenant key is not registered.
    pub fn executor_for_admin(
        &self,
        key: &str,
    ) -> fraiseql_error::Result<arc_swap::Guard<Arc<Executor>>> {
        let entry = self.tenants.get(key).ok_or_else(|| {
            FraiseQLError::unauthorized(format!("Tenant '{key}' is not registered"))
        })?;
        Ok(entry.value().executor.load())
    }

    /// Register or update a tenant executor.
    ///
    /// Returns `true` if this was an insert (new tenant), `false` if it was an
    /// update (existing tenant). On update, the old executor is atomically swapped
    /// via `ArcSwap::store` — in-flight requests holding a guard to the previous
    /// executor continue undisturbed. Status is preserved on update.
    ///
    /// The entry is read and written under its lock: a registration, suspension or
    /// removal of the same key lands before or after, never in between.
    pub fn upsert(&self, key: impl Into<String>, executor: Arc<Executor>) -> bool {
        match self.tenants.entry(key.into()) {
            Entry::Occupied(existing) => {
                #[cfg(test)]
                self.paused_before_replacing_an_entry(existing.key());
                // A storage quota stays the new executor's write gate (#633).
                let executor = gated(executor, existing.get().storage.as_ref());
                existing.get().executor.store(executor);
                false
            },
            Entry::Vacant(vacant) => {
                #[cfg(test)]
                self.paused_before_replacing_an_entry(vacant.key());
                if self.held.remove(vacant.key()).is_some() {
                    self.publish_held();
                }
                vacant.insert(
                    TenantEntry::new(executor)
                        .with_default_minute_budget(self.default_minute_budget),
                );
                true
            },
        }
    }

    /// Register or update a tenant executor with quota configuration.
    ///
    /// Like [`upsert`](Self::upsert), but also sets per-tenant quota limits.
    /// On insert, quotas are applied immediately. On update, the entry is replaced by
    /// one built with the new quota, keeping the old one's status and last storage
    /// measurement. The old entry is read and replaced under its lock, so a suspension,
    /// resumption or removal of the tenant lands before the read or after the
    /// replacement, and is kept.
    pub fn upsert_with_quota(
        &self,
        key: impl Into<String>,
        executor: Arc<Executor>,
        quota: TenantQuota,
    ) -> bool {
        let entry = TenantEntry::new(executor)
            .with_quota(quota)
            .with_default_minute_budget(self.default_minute_budget);
        match self.tenants.entry(key.into()) {
            Entry::Occupied(mut existing) => {
                // Preserve status across quota update, and the last storage measurement, so
                // a re-registered tenant over its quota stays refused until the next sweep
                // (#633).
                let previous = existing.get();
                entry.set_status(previous.status());
                if let (Some(previous), Some(storage)) =
                    (previous.storage.as_ref(), entry.storage.as_ref())
                {
                    storage.record(existing.key(), previous.usage.load(Ordering::Acquire));
                }
                #[cfg(test)]
                self.paused_before_replacing_an_entry(existing.key());
                existing.insert(entry);
                false
            },
            Entry::Vacant(vacant) => {
                #[cfg(test)]
                self.paused_before_replacing_an_entry(vacant.key());
                self.serve_in_place_of_hold(vacant, entry);
                true
            },
        }
    }

    /// The storage quota of `key`, if it has one (test access to its measurement).
    #[cfg(test)]
    pub(crate) fn storage_quota(&self, key: &str) -> Option<Arc<StorageQuota>> {
        self.tenants.get(key).and_then(|entry| entry.value().storage.clone())
    }

    /// Measure every tenant that has a storage quota, and refuse or admit its writes by the
    /// result (#633).
    ///
    /// Each tenant is measured on its own executor (its pool, so its own database), in the
    /// schema its `search_path` names: `tenant_schema_name`, the function that builds that
    /// path. A tenant that cannot be measured keeps its last state, with a warning; one
    /// whose measurement outlasts [`STORAGE_MEASURE_TIMEOUT`] too, so a hung database
    /// never stalls the others.
    pub async fn sweep_storage(&self) {
        let targets: Vec<(String, Arc<Executor>, Arc<StorageQuota>)> = self
            .tenants
            .iter()
            .filter_map(|entry| {
                entry.value().storage.as_ref().map(|storage| {
                    (entry.key().clone(), entry.value().executor.load_full(), Arc::clone(storage))
                })
            })
            .collect();
        for (key, executor, storage) in targets {
            measure_storage(&key, &executor, &storage).await;
        }
    }

    /// Measure `key` now, if it has a storage quota: what registration runs, so a tenant
    /// registered over its quota is refused its first write rather than served until the
    /// next sweep.
    pub async fn measure_storage(&self, key: &str) {
        let target = self.tenants.get(key).and_then(|entry| {
            entry
                .value()
                .storage
                .as_ref()
                .map(|storage| (entry.value().executor.load_full(), Arc::clone(storage)))
        });
        if let Some((executor, storage)) = target {
            measure_storage(key, &executor, &storage).await;
        }
    }

    /// Try to acquire a concurrency permit for a tenant.
    ///
    /// Returns `Ok(Some(permit))` if a permit was acquired, `Ok(None)` if no
    /// concurrency limit is configured, or `Err(RateLimited)` if the limit is
    /// reached.
    ///
    /// The caller must hold the permit for the duration of the request.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::RateLimited` if all concurrency permits are in use.
    pub fn try_acquire_concurrency(
        &self,
        key: &str,
    ) -> fraiseql_error::Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        if let Some(ref sem) = entry.value().concurrency {
            match sem.clone().try_acquire_owned() {
                Ok(permit) => Ok(Some(permit)),
                Err(_) => Err(FraiseQLError::RateLimited {
                    message:          format!(
                        "Tenant '{key}' concurrency limit reached (max {})",
                        entry.value().quota.max_concurrent.unwrap_or(0)
                    ),
                    retry_after_secs: 1,
                }),
            }
        } else {
            Ok(None)
        }
    }

    /// Try to admit a request under the tenant's per-second rate limit.
    ///
    /// Returns `Ok(())` when the request is within the configured
    /// `max_requests_per_sec` for the current one-second window, or when no
    /// per-second limit is configured. Like
    /// [`try_acquire_concurrency`](Self::try_acquire_concurrency), this is only
    /// meaningful for an explicitly-keyed, registered tenant — the default
    /// (`None`-key) executor is unlimited and its key must not be passed here.
    ///
    /// Unlike the concurrency permit, nothing is returned to hold: the limiter
    /// is a counter, so admission is recorded immediately and there is no guard
    /// to release.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::NotFound`] if the tenant key is not registered,
    /// or [`FraiseQLError::RateLimited`] if the current one-second window is
    /// exhausted.
    #[cfg(feature = "auth")]
    pub fn try_acquire_rps(&self, key: &str) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        match entry.value().rps {
            Some(ref limiter) => rps_gate_check(
                limiter.as_ref(),
                key,
                entry.value().quota.max_requests_per_sec.unwrap_or(0),
            ),
            None => Ok(()),
        }
    }

    /// Returns `true` if the tenant has any cost budget configured — the
    /// per-request ceiling or the rolling per-minute window (#379).
    ///
    /// Lets the caller skip the (otherwise wasted) cost estimation + query re-parse
    /// for tenants with no budget of either kind.
    #[must_use]
    pub fn has_cost_budget(&self, key: &str) -> bool {
        self.tenants.get(key).is_some_and(|e| {
            // The window covers both the explicit per-tenant budget and the
            // schema-default-seeded one. A per-actor override counts too (#966):
            // a tenant may budget *only* its agents, and answering `false` there
            // would skip the estimation and never charge the one budget it has.
            e.value().quota.cost_budget.is_some()
                || e.value().cost_window.is_some()
                || !e.value().quota.cost_budget_per_actor.is_empty()
        })
    }

    /// Reject a request whose estimated `cost` exceeds the tenant's per-operation
    /// cost budget (#379).
    ///
    /// Returns `Ok(())` when within budget or when no budget is configured. Like
    /// the rate/concurrency quotas, this is only meaningful for an explicitly-keyed,
    /// registered tenant.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::NotFound`] if the tenant key is not registered, or
    /// [`FraiseQLError::CostExceeded`] when `cost` exceeds the configured budget
    /// (`retry_after_secs: None` — a per-request ceiling is permanent for the
    /// operation, so it must not surface as a retryable rate limit).
    pub fn check_cost_budget(
        &self,
        key: &str,
        actor: Option<ActorType>,
        cost: usize,
    ) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        // The class's own ceiling replaces the tenant-wide one rather than
        // stacking with it (#966): a class configured with a *larger* allowance
        // than the tenant default is a legitimate configuration, and stacking
        // would silently make it unreachable.
        let quota = &entry.value().quota;
        let (budget, scope) = actor
            .and_then(|a| {
                quota.cost_budget_per_actor.get(&a).and_then(|b| b.per_request).map(|b| (b, a))
            })
            .map_or((quota.cost_budget, "per-request"), |(b, a)| (Some(b), a.as_str()));
        match budget {
            Some(budget) if cost > budget => Err(FraiseQLError::CostExceeded {
                message:          format!(
                    "Tenant '{key}' operation cost {cost} exceeds the {scope} cost budget of \
                     {budget}"
                ),
                cost:             cost as u64,
                limit:            budget as u64,
                retry_after_secs: None,
            }),
            _ => Ok(()),
        }
    }

    /// Charge `cost` against the tenant's rolling per-minute budget (#379).
    ///
    /// A no-op for a tenant with no `cost_budget_per_minute`. The window is a
    /// fixed 60 seconds from its first charge, reset lazily; a rejected charge
    /// is not applied, so a cheaper follow-up can still fit the remainder.
    ///
    /// # Errors
    ///
    /// Returns [`FraiseQLError::NotFound`] if the tenant key is not registered,
    /// or [`FraiseQLError::CostExceeded`] with `retry_after_secs: Some(_)` when
    /// the window budget is spent — retryable once the window resets.
    pub fn charge_cost_window(
        &self,
        key: &str,
        actor: Option<ActorType>,
        cost: usize,
    ) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        // The class's own window, when it has one — charged *instead of* the
        // tenant-wide window, never in addition. Charging both would make the
        // tenant-wide budget a function of the traffic mix, which is the coupling
        // per-actor budgets exist to remove (#966).
        let value = entry.value();
        let window = actor
            .and_then(|a| value.cost_windows_by_actor.get(&a))
            .or(value.cost_window.as_ref());
        let Some(window) = window else {
            return Ok(());
        };
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        window.try_charge(now_secs, cost as u64).map_err(|retry_after_secs| {
            FraiseQLError::CostExceeded {
                message:          format!(
                    "Tenant '{key}' per-minute cost budget of {budget} is exhausted; retry in \
                     {retry_after_secs}s",
                    budget = window.budget
                ),
                cost:             cost as u64,
                limit:            window.budget,
                retry_after_secs: Some(retry_after_secs),
            }
        })
    }

    // `is_quota_exceeded` / `set_quota_exceeded` are gone. They were a public pair
    // with no production caller on either side: nothing measured storage, so nothing
    // ever set the flag, and reading it always answered `false`. A quota API that is
    // permanently off is worse than no quota API — it reads as an enforced boundary
    // to anyone who greps for one. The metering subsystem that would drive it is
    // tracked at <https://github.com/fraiseql/fraiseql/issues/633> and re-adds the
    // seam when it lands.

    /// Returns the quota configuration for a tenant.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    pub fn tenant_quota(&self, key: &str) -> fraiseql_error::Result<TenantQuota> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        Ok(entry.value().quota.clone())
    }

    /// Remove a tenant from the registry, served or held.
    ///
    /// In-flight requests that already hold a guard to this tenant's executor
    /// continue using it until the guard is dropped (Arc semantics).
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the key is neither registered nor held.
    pub fn remove(&self, key: &str) -> fraiseql_error::Result<()> {
        match self.tenants.entry(key.to_string()) {
            Entry::Occupied(served) => {
                served.remove();
            },
            Entry::Vacant(vacant) => {
                self.held
                    .remove(vacant.key())
                    .ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
                self.publish_held();
            },
        }
        Ok(())
    }

    /// Suspend a tenant — data requests will return 503 until resumed.
    ///
    /// No executor teardown occurs; the tenant's database connections remain open.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    pub fn suspend(&self, key: &str) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        entry.value().set_status(TenantStatus::Suspended);
        Ok(())
    }

    /// Mark a tenant whose purge began: it is never served again, whatever is asked of it
    /// next, until it is removed.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    pub fn mark_purging(&self, key: &str) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        entry.value().set_status(TenantStatus::Purging);
        Ok(())
    }

    /// Resume a suspended tenant — data requests are served normally again.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    pub fn resume(&self, key: &str) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        entry.value().set_status(TenantStatus::Active);
        Ok(())
    }

    /// Returns the status of a tenant.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    pub fn tenant_status(&self, key: &str) -> fraiseql_error::Result<TenantStatus> {
        if let Some(entry) = self.tenants.get(key) {
            return Ok(entry.value().status());
        }
        if self.held.contains_key(key) {
            return Ok(TenantStatus::Held);
        }
        Err(FraiseQLError::not_found("tenant", key))
    }

    /// List all registered tenant keys.
    #[must_use]
    pub fn tenant_keys(&self) -> Vec<String> {
        self.tenants.iter().map(|e| e.key().clone()).collect()
    }

    /// Serve `entry` at `vacant`'s key in place of the key's hold, if it has one, in the
    /// status the hold was stored in. The retry and a registration both serve a held tenant
    /// through here, so a tenant stored suspended is served suspended either way.
    fn serve_in_place_of_hold(
        &self,
        vacant: VacantEntry<'_, String, TenantEntry>,
        entry: TenantEntry,
    ) {
        if let Some((_, held)) = self.held.remove(vacant.key()) {
            if held.suspended {
                entry.set_status(TenantStatus::Suspended);
            }
            self.publish_held();
        }
        vacant.insert(entry);
    }

    /// Hold `key`: its data requests answer 503 with `Retry-After` until it is registered
    /// again or removed. `suspended` is whether its stored registration is suspended: the
    /// status it is served in again. Returns `false`, holding nothing, when `key` is
    /// registered and served.
    #[must_use = "a hold on a served tenant is refused"]
    pub fn hold(
        &self,
        key: &str,
        reason: HoldReason,
        schema: Option<String>,
        suspended: bool,
    ) -> bool {
        match self.tenants.entry(key.to_string()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(vacant) => {
                self.held.insert(
                    vacant.key().clone(),
                    HeldTenant {
                        reason,
                        since: std::time::SystemTime::now(),
                        schema,
                        suspended,
                        purging: false,
                    },
                );
                self.publish_held();
                true
            },
        }
    }

    /// Settle a retry of `key`: when it is still held exactly as `seen`, serve it as
    /// `outcome` says, suspended from its first request if it was stored suspended, or
    /// hold it again with the reason `outcome` carries.
    /// Returns `false`, changing nothing, when the tenant was registered again, deleted or
    /// held anew since `seen` was read.
    #[must_use = "a retry settles only a tenant still held as it was seen"]
    pub fn settle_held(
        &self,
        key: &str,
        seen: &HeldTenant,
        outcome: Result<ServedAgain, HoldReason>,
    ) -> bool {
        match self.tenants.entry(key.to_string()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(vacant) => {
                // Read and released before the map is written: a held shard is not locked twice.
                let still_held = self.held.get(vacant.key()).is_some_and(|held| *held == *seen);
                if !still_held {
                    return false;
                }
                match outcome {
                    Ok(served) => {
                        let entry = TenantEntry::new(served.executor)
                            .with_quota(served.quota)
                            .with_default_minute_budget(self.default_minute_budget);
                        self.serve_in_place_of_hold(vacant, entry);
                    },
                    Err(reason) => {
                        self.held.insert(
                            vacant.key().clone(),
                            HeldTenant {
                                reason,
                                since: std::time::SystemTime::now(),
                                schema: seen.schema.clone(),
                                suspended: seen.suspended,
                                purging: seen.purging,
                            },
                        );
                    },
                }
                self.publish_held();
                true
            },
        }
    }

    /// Hold `key`, whose purge began, until the retry finishes the purge: its database did
    /// not answer at boot. Returns `false`, holding nothing, when `key` is served.
    #[must_use = "a hold on a served tenant is refused"]
    pub fn hold_purging(&self, key: &str, reason: HoldReason, schema: Option<String>) -> bool {
        match self.tenants.entry(key.to_string()) {
            Entry::Occupied(_) => false,
            Entry::Vacant(vacant) => {
                self.held.insert(
                    vacant.key().clone(),
                    HeldTenant {
                        reason,
                        since: std::time::SystemTime::now(),
                        schema,
                        suspended: false,
                        purging: true,
                    },
                );
                self.publish_held();
                true
            },
        }
    }

    /// Refuse `key` until [`settle`](Self::settle): its stored state is not known here.
    pub fn unsettle(&self, key: &str) {
        self.unsettled.insert(key.to_string(), ());
        self.publish_unsettled();
    }

    /// Serve `key` as its entry says again: memory was brought to what the store holds.
    pub fn settle(&self, key: &str) {
        if self.unsettled.remove(key).is_some() {
            self.publish_unsettled();
        }
    }

    /// Every unsettled tenant, sorted.
    #[must_use]
    pub fn unsettled_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.unsettled.iter().map(|e| e.key().clone()).collect();
        keys.sort_unstable();
        keys
    }

    /// Set `fraiseql_tenants_unsettled` to the number of unsettled tenants.
    fn publish_unsettled(&self) {
        #[allow(clippy::cast_precision_loss)] // Reason: a gauge; f64 is the facade's type
        metrics::gauge!("fraiseql_tenants_unsettled").set(self.unsettled.len() as f64);
    }

    /// Whether `key` is refused until its stored state is read.
    #[must_use]
    pub fn is_unsettled(&self, key: &str) -> bool {
        self.unsettled.contains_key(key)
    }

    /// `key`'s hold, if it is held.
    #[must_use]
    pub fn held(&self, key: &str) -> Option<HeldTenant> {
        self.held.get(key).map(|held| held.value().clone())
    }

    /// How many tenants are held.
    #[must_use]
    pub fn held_count(&self) -> usize {
        self.held.len()
    }

    /// Set `fraiseql_tenants_held` to the number of held tenants.
    fn publish_held(&self) {
        #[allow(clippy::cast_precision_loss)] // Reason: a gauge; f64 is the facade's type
        metrics::gauge!("fraiseql_tenants_held").set(self.held.len() as f64);
    }

    /// Every held tenant, sorted by key: what the admin API and `doctor` report.
    #[must_use]
    pub fn held_tenants(&self) -> Vec<(String, HeldTenant)> {
        let mut held: Vec<(String, HeldTenant)> =
            self.held.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        held.sort_by(|a, b| a.0.cmp(&b.0));
        held
    }

    /// Number of registered tenants (excludes default).
    #[must_use]
    pub fn len(&self) -> usize {
        self.tenants.len()
    }

    /// Whether the registry has no tenants (excludes default).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tenants.is_empty()
    }

    /// Get a reference to the default executor.
    #[must_use]
    pub fn default_executor(&self) -> arc_swap::Guard<Arc<Executor>> {
        self.default.load()
    }

    /// Run a health check against a specific tenant's database adapter.
    ///
    /// # Errors
    ///
    /// Returns `FraiseQLError::NotFound` if the tenant key is not registered.
    /// Returns `FraiseQLError::Database` if the health check fails.
    pub async fn health_check(&self, key: &str) -> fraiseql_error::Result<()> {
        let entry = self.tenants.get(key).ok_or_else(|| FraiseQLError::not_found("tenant", key))?;
        let executor = entry.value().executor.load();
        executor.health_check().await
    }
}

/// Map an exhausted per-tenant request-rate window onto a
/// [`FraiseQLError::RateLimited`] carrying a one-second retry hint.
///
/// Generic over the limiter's [`Clock`](crate::auth::rate_limiting::Clock) so
/// unit tests can drive window rollover deterministically with a mock clock,
/// while production uses the default system clock.
#[cfg(feature = "auth")]
fn rps_gate_check<C: Clock>(
    limiter: &KeyedRateLimiter<C>,
    key: &str,
    max_per_sec: u32,
) -> fraiseql_error::Result<()> {
    limiter.check(key).map_err(|_| FraiseQLError::RateLimited {
        message:          format!(
            "Tenant '{key}' request-rate limit reached (max {max_per_sec} req/s)"
        ),
        retry_after_secs: 1,
    })
}

#[cfg(test)]
#[path = "registry_cost_window_tests.rs"]
mod cost_window_tests;

#[cfg(all(test, feature = "auth"))]
#[path = "registry_rps_tests.rs"]
mod rps_tests;

#[cfg(test)]
#[path = "registry_function_view_tests.rs"]
mod function_view_tests;
