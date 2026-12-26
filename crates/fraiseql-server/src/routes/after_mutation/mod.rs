//! After-mutation function-trigger dispatch (#460).
//!
//! When a mutation commits, over any transport, the engine tells the
//! [`FunctionDispatchObserver`], which looks up any matching `after:mutation` function
//! triggers and dispatches each as a fire-and-forget task. Failures are logged; they never
//! affect the mutation response.
//!
//! The work is split in two:
//!
//! - `plan_after_mutation_dispatch` — pure, always-compiled, and unit-tested. It maps a completed
//!   mutation to `(entity, event_kind)`, finds matching triggers, resolves their modules, and
//!   builds the event payloads. It has no side effects and needs no function runtime.
//! - `spawn_after_mutation` — gated behind `functions-runtime`. It runs each plan on a live,
//!   I/O-capable host context (`LiveHostContext`) via `FunctionObserver::invoke_with_context`, so
//!   side-effecting functions (webhooks, external provisioning) can reach the network.
//!
//! A stock server binary compiles only the planner; the runtime + live host
//! context are opt-in (see the crate's `functions-runtime` feature).

#[cfg(feature = "functions-runtime")]
use fraiseql_core::runtime::AfterMutationObserver;
use fraiseql_core::{runtime::CommittedMutation, schema::MutationOperation};
use fraiseql_functions::{EntityEvent, EventKind, EventPayload, FunctionModule};

use crate::subsystems::BeforeMutationHooks;

/// A single resolved after:mutation invocation: the module to run and the event
/// payload to run it with.
pub struct AfterMutationDispatch {
    /// The function module to execute.
    pub module:  FunctionModule,
    /// The event payload (`after:mutation:<fn>` with `{event_kind, old, new}`).
    pub payload: EventPayload,
}

/// Map a mutation's SQL operation to the after:mutation [`EventKind`] it emits.
///
/// `Custom` mutations have no insert/update/delete semantics, so they produce no
/// after:mutation event and return `None`.
pub const fn event_kind_for(operation: &MutationOperation) -> Option<EventKind> {
    match operation {
        MutationOperation::Insert { .. } => Some(EventKind::Insert),
        MutationOperation::Update { .. } => Some(EventKind::Update),
        MutationOperation::Delete { .. } => Some(EventKind::Delete),
        // Custom (and any future non-DML variant) emits no entity event.
        _ => None,
    }
}

/// Plan the after:mutation dispatch for a committed mutation.
///
/// Builds the [`EntityEvent`] from what the engine reported: the type the write produced
/// (never a synthesized error union's name), the DML verb, and the function's full entity
/// (never the client's selection, so a `when` predicate can read any field). Finds the
/// matching `after:mutation` triggers and pairs each with its function module. Returns an
/// empty vector for a custom (non-DML) operation, or when no trigger matches: the common,
/// allocation-cheap fast path.
pub fn plan_after_mutation_dispatch(
    hooks: &BeforeMutationHooks,
    mutation: &CommittedMutation<'_>,
) -> Vec<AfterMutationDispatch> {
    let Some(event_kind) = event_kind_for(mutation.operation) else {
        return Vec::new();
    };

    // A null entity (e.g. a no-op delete) carries no row image.
    let entity_value = Some(mutation.entity).filter(|value| !value.is_null()).cloned();

    // A delete reports the removed row as the *old* state; insert/update report
    // the resulting row as the *new* state. The complementary pre-image is not
    // available on this path, so it stays `None`.
    let (old, new) = match event_kind {
        EventKind::Delete => (entity_value, None),
        _ => (None, entity_value),
    };

    let event = EntityEvent {
        entity: mutation.entity_type.to_string(),
        event_kind,
        old,
        new,
        timestamp: fraiseql_time::Timestamp::now(),
    };

    hooks
        .observer
        .find_after_mutation_triggers(&hooks.trigger_registry, &event)
        .into_iter()
        // #597: evaluate the trigger's `when` predicates on the row images BEFORE
        // resolving the module or building a payload — a false predicate produces no
        // dispatch record at all (not a skipped/failed dispatch), and no runtime spins.
        // A false predicate is metered (#598) so the zero-cost-skip is observable.
        .filter(|trigger| {
            let held = trigger.predicates_hold(&event);
            if !held {
                crate::function_metrics::record_predicate_skip(&trigger.function_name);
            }
            held
        })
        .filter_map(|trigger| {
            // A trigger whose module never loaded is silently skipped: dispatch
            // is best-effort and must not block the response.
            let module = hooks.module_registry.get(&trigger.function_name)?.clone();
            let payload = trigger.build_payload(&event);
            Some(AfterMutationDispatch { module, payload })
        })
        .collect()
}

/// The engine's [`AfterMutationObserver`]: plans and spawns the `after:mutation`
/// functions for every committed write, whichever transport made it (#1340, #1440).
///
/// Installed on the executor with the other function seams, so GraphQL, REST, MCP and
/// gRPC writes all dispatch from one place, and a failed write, served as union data or
/// not, never does.
///
/// **A bridge write never dispatches (M-bridge).** Writes a dispatched function or a
/// scheduled source makes through its query bridge run inside
/// [`dispatched_at`](fraiseql_core::runtime::dispatched_at), at depth `1`. An
/// `after:mutation` function that writes the entity it is triggered by would otherwise
/// trigger itself without end. This used to hold only because dispatch sat in the route
/// handlers, which a bridge write bypasses; it is now a rule the observer checks.
///
/// **A tenant's write dispatches within that tenant.** Each tenant executor carries a copy
/// of this observer [bound](AfterMutationObserver::bind_tenant) to its tenant, and the
/// functions it dispatches write back through that tenant's executor, whoever made the
/// write: an unauthenticated request addressed to the tenant by its host or `X-Tenant-ID`
/// carries no principal, so no tenant to read off it.
#[cfg(feature = "functions-runtime")]
pub struct FunctionDispatchObserver {
    shared: std::sync::Arc<DispatchShared>,
    /// The tenant whose executor this copy is installed on; `None` on the default executor.
    tenant: Option<String>,
}

/// What every tenant's copy of a [`FunctionDispatchObserver`] shares.
#[cfg(feature = "functions-runtime")]
struct DispatchShared {
    hooks:            std::sync::Arc<BeforeMutationHooks>,
    /// Where the dispatched functions' `fraiseql_query` bridge finds its executor: the
    /// serving one, or the tenant's under the tenancy runtime (#1550). Bound once the
    /// `AppState` owning it exists, and held weakly: the executor holds this observer, so a
    /// strong handle would be a reference cycle.
    executor:         std::sync::OnceLock<crate::query_bridge::WeakExecutorSource>,
    /// The dispatch ledger's settings (#1628), bound once its table is provisioned. Unbound,
    /// dispatch runs from memory only, as it did before the ledger.
    ledger:           std::sync::OnceLock<crate::function_dispatch::LedgerSettings>,
    /// The service accounts a recorded caller's credential is fingerprinted against (D1).
    service_accounts: std::sync::OnceLock<
        Option<std::sync::Arc<crate::service_account::ServiceAccountAuthenticator>>,
    >,
}

#[cfg(feature = "functions-runtime")]
impl FunctionDispatchObserver {
    /// An observer dispatching into `hooks`; [`bind_executor`](Self::bind_executor) gives
    /// its functions a query bridge.
    #[must_use]
    pub fn new(hooks: std::sync::Arc<BeforeMutationHooks>) -> Self {
        Self {
            shared: std::sync::Arc::new(DispatchShared {
                hooks,
                executor: std::sync::OnceLock::new(),
                ledger: std::sync::OnceLock::new(),
                service_accounts: std::sync::OnceLock::new(),
            }),
            tenant: None,
        }
    }

    /// Give dispatched functions a `fraiseql_query` bridge over `source`. The first
    /// binding wins: there is one serving state per server.
    pub fn bind_executor(&self, source: &crate::query_bridge::ExecutorSource) {
        let _ = self.shared.executor.set(source.downgrade());
    }

    /// Record every durable dispatch in the ledger `settings` describe (#1628). The first
    /// binding wins.
    pub fn bind_ledger(
        &self,
        settings: crate::function_dispatch::LedgerSettings,
        service_accounts: Option<
            std::sync::Arc<crate::service_account::ServiceAccountAuthenticator>,
        >,
    ) {
        let _ = self.shared.service_accounts.set(service_accounts);
        let _ = self.shared.ledger.set(settings);
    }

    /// The source this observer is bound to, if it is still alive.
    #[cfg(test)]
    pub(crate) fn bound_executor(&self) -> Option<crate::query_bridge::ExecutorSource> {
        self.shared
            .executor
            .get()
            .and_then(crate::query_bridge::WeakExecutorSource::upgrade)
    }

    /// The copy installed on `tenant`'s executor: the same hooks and executor binding,
    /// dispatching within `tenant`.
    pub(crate) fn for_tenant(&self, tenant: &str) -> Self {
        Self {
            shared: std::sync::Arc::clone(&self.shared),
            tenant: Some(tenant.to_owned()),
        }
    }

    /// The tenant this copy dispatches within, if it is bound to one.
    #[cfg(test)]
    pub(crate) fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// The dispatches a committed write calls for: none for a bridge write (M-bridge, see
    /// the type docs), else the matching triggers' plans.
    fn plans_for(&self, mutation: &CommittedMutation<'_>) -> Vec<AfterMutationDispatch> {
        if mutation.dispatch_depth > 0 {
            return Vec::new();
        }
        plan_after_mutation_dispatch(&self.shared.hooks, mutation)
    }
}

#[cfg(feature = "functions-runtime")]
impl AfterMutationObserver for FunctionDispatchObserver {
    fn on_committed(&self, mutation: &CommittedMutation<'_>) {
        let plans = self.plans_for(mutation);
        if plans.is_empty() {
            return;
        }
        // #594: each dispatched function gets the `fraiseql_query` bridge, run under its
        // own `run_as` ceiling.
        let query_executor_factory = self
            .shared
            .executor
            .get()
            .and_then(crate::query_bridge::WeakExecutorSource::upgrade)
            .map(make_query_executor_factory);
        spawn_after_mutation(
            &self.shared.hooks,
            plans,
            query_executor_factory,
            // #803: the dispatched host reflects the caller whose write triggered it.
            mutation.security_ctx.cloned(),
            self.tenant.clone(),
        );
    }

    fn bind_tenant(&self, tenant: &str) -> Option<std::sync::Arc<dyn AfterMutationObserver>> {
        Some(std::sync::Arc::new(self.for_tenant(tenant)))
    }

    fn ledger_lease(&self) -> Option<std::time::Duration> {
        self.shared.ledger.get().map(|settings| settings.lease)
    }

    /// One dispatch per plan, all keyed by one reference minted for this write, each with the
    /// token every run of it hands the function. A `re_runnable` function's is not durable:
    /// it asks for one attempt and no record.
    fn pending(&self, mutation: &CommittedMutation<'_>) -> Vec<fraiseql_core::db::PendingDispatch> {
        let plans = self.plans_for(mutation);
        if plans.is_empty() {
            return Vec::new();
        }
        let hooks = &self.shared.hooks;
        let ref_key = uuid::Uuid::new_v4().to_string();
        // The caller is stored with the dispatch, for a run after a restart.
        let caller = mutation.security_ctx.and_then(|caller| {
            crate::function_dispatch::stored_caller(
                caller,
                self.shared.service_accounts.get().and_then(Option::as_deref),
            )
        });
        plans
            .iter()
            .map(|plan| {
                let durable = is_durable(hooks, &plan.module.name);
                fraiseql_core::db::PendingDispatch {
                    source: crate::function_dispatch::AFTER_MUTATION.to_owned(),
                    ref_key: ref_key.clone(),
                    function_name: plan.module.name.clone(),
                    payload: serde_json::to_value(&plan.payload).unwrap_or(serde_json::Value::Null),
                    idempotency_token: dispatch_idempotency_token(
                        hooks.idempotency_key.as_deref(),
                        fraiseql_observers::DispatchSource::AfterMutation,
                        &plan.module.name,
                        &plan.payload,
                    ),
                    caller: caller.clone(),
                    tenant: self.tenant.clone(),
                    durable,
                }
            })
            .collect()
    }

    fn on_recorded(
        &self,
        mutation: &CommittedMutation<'_>,
        staged: Vec<fraiseql_core::db::PendingDispatch>,
    ) {
        if staged.is_empty() {
            return;
        }
        let source = self
            .shared
            .executor
            .get()
            .and_then(crate::query_bridge::WeakExecutorSource::upgrade);
        let query_executor_factory = source.clone().map(make_query_executor_factory);
        run_recorded(
            &self.shared.hooks,
            staged,
            fraiseql_observers::DispatchSource::AfterMutation,
            query_executor_factory,
            // The dispatched host reflects the caller whose write triggered it.
            mutation.security_ctx.cloned(),
            self.tenant.as_deref(),
            source.as_ref(),
            self.ledger_lease(),
        );
    }
}

/// Run each staged dispatch as a background task with the token it was recorded with, and
/// settle the durable ones' rows when they end (#1628). A dispatch that does not settle is
/// left `pending`, and the sweep runs it again once its lease runs out.
#[cfg(feature = "functions-runtime")]
#[allow(clippy::too_many_arguments)] // Reason: each is what one recorded write hands its runs, resolved by the caller
pub fn run_recorded(
    hooks: &std::sync::Arc<BeforeMutationHooks>,
    staged: Vec<fraiseql_core::db::PendingDispatch>,
    source: fraiseql_observers::DispatchSource,
    query_executor_factory: Option<QueryExecutorFactory>,
    caller: Option<fraiseql_core::security::SecurityContext>,
    tenant: Option<&str>,
    executors: Option<&crate::query_bridge::ExecutorSource>,
    lease: Option<std::time::Duration>,
) {
    let base = base_dispatcher(
        hooks,
        source,
        query_executor_factory,
        caller,
        tenant.map(str::to_owned),
        lease,
    );
    for dispatch in staged {
        let Some(plan) = recorded_plan(hooks, &dispatch) else {
            continue;
        };
        let (dispatcher, setting) = plan_dispatcher(&base, hooks, &plan);
        let executors = executors.cloned();
        let tenant = tenant.map(str::to_owned);
        tokio::spawn(async move {
            let outcome = dispatcher
                .dispatch_with_token(
                    plan.module,
                    plan.payload,
                    &setting,
                    dispatch.idempotency_token,
                )
                .await;
            if !dispatch.durable {
                return;
            }
            let executor = executors.as_ref().map(|source| source.executor_for(tenant.as_deref()));
            if let Some(Ok(executor)) = executor {
                crate::function_dispatch::settle(
                    &executor,
                    &dispatch.source,
                    &dispatch.ref_key,
                    &dispatch.function_name,
                    outcome,
                )
                .await;
            } else {
                tracing::warn!(
                    function = %dispatch.function_name,
                    "function dispatch ran, but its executor is gone, so its ledger row stays \
                     pending and the sweep will run it again"
                );
            }
        });
    }
}

/// Whether `function`'s dispatch is recorded in the ledger (#1628): every function's is, but a
/// `re_runnable` one's, which asks for one attempt and no record.
#[cfg(feature = "functions-runtime")]
fn is_durable(hooks: &BeforeMutationHooks, function: &str) -> bool {
    !hooks.dispatch_settings.get(function).is_some_and(|setting| setting.re_runnable)
}

/// The plan a recorded dispatch runs: its function's module, and the payload it was
/// recorded with. `None` when the function is no longer loaded or the payload cannot be
/// read back.
#[cfg(feature = "functions-runtime")]
fn recorded_plan(
    hooks: &BeforeMutationHooks,
    dispatch: &fraiseql_core::db::PendingDispatch,
) -> Option<AfterMutationDispatch> {
    let module = hooks.module_registry.get(&dispatch.function_name)?.clone();
    let payload = serde_json::from_value(dispatch.payload.clone()).ok()?;
    Some(AfterMutationDispatch { module, payload })
}

/// Run a dispatch the sweep claimed (#1628) to completion, on the dispatcher its trigger
/// kind runs on, with the token it was recorded with, within `tenant`: the tenant whose
/// executor claimed it, which the claim scoped it to. `Err` carries why it cannot run, for a
/// dead-lettered row's reason.
#[cfg(feature = "functions-runtime")]
pub async fn replay_recorded(
    replay: &crate::function_dispatch::Replay,
    query_executor_factory: Option<QueryExecutorFactory>,
    due: &fraiseql_core::db::DueDispatch,
    tenant: Option<&str>,
    lease: std::time::Duration,
) -> Result<DispatchOutcome, String> {
    let hooks = &replay.hooks;
    let source = match due.source.as_str() {
        crate::function_dispatch::AFTER_MUTATION => {
            fraiseql_observers::DispatchSource::AfterMutation
        },
        crate::function_dispatch::AFTER_CAPTURE => fraiseql_observers::DispatchSource::AfterCapture,
        other => return Err(format!("unknown trigger kind `{other}`")),
    };
    let module = hooks
        .module_registry
        .get(&due.function_name)
        .cloned()
        .ok_or_else(|| format!("function `{}` is no longer loaded", due.function_name))?;
    let payload: EventPayload = serde_json::from_value(due.payload.clone())
        .map_err(|e| format!("the recorded payload cannot be read: {e}"))?;
    let caller =
        crate::function_dispatch::replayed_caller(replay, due.caller.as_ref(), tenant).await?;
    let base = base_dispatcher(
        hooks,
        source,
        query_executor_factory,
        caller,
        tenant.map(str::to_owned),
        Some(lease),
    );
    let plan = AfterMutationDispatch { module, payload };
    let (dispatcher, setting) = plan_dispatcher(&base, hooks, &plan);
    Ok(dispatcher
        .dispatch_with_token(plan.module, plan.payload, &setting, due.idempotency_token.clone())
        .await)
}

/// Plan the `after:ingest` dispatch for a persisted inbound message.
///
/// Finds the `after:ingest[:<source>]` triggers matching the message, pairs each
/// with its function module, and builds the event payload (the normalized
/// message as JSON). Like [`plan_after_mutation_dispatch`] this is pure,
/// always-compiled, and unit-tested: it needs no function runtime and returns an
/// empty vector when no trigger matches (the common fast path).
// Reason: the after:ingest planner is inbound-only (its callers live behind
// `inbound`/`inbound-email`), yet stays always-compiled so its pure logic is
// unit-tested without the runtime. A functions-runtime build without `inbound`
// (e.g. `sources`) therefore legitimately has no caller.
#[cfg_attr(not(feature = "inbound"), allow(dead_code))]
pub fn plan_after_ingest_dispatch(
    hooks: &BeforeMutationHooks,
    message: &fraiseql_functions::InboundMessage,
) -> Vec<AfterMutationDispatch> {
    hooks
        .trigger_registry
        .find_ingest_triggers(message)
        .into_iter()
        .filter_map(|trigger| {
            // A trigger whose module never loaded is silently skipped.
            let module = hooks.module_registry.get(&trigger.function_name)?.clone();
            let payload = trigger.build_payload(message);
            Some(AfterMutationDispatch { module, payload })
        })
        .collect()
}

/// The captured-write discriminator (#366): a row written by the shipped
/// external-write capture trigger carries this `cdc_source` marker; FraiseQL's own
/// executor-written rows do not. `after:capture` dispatch keys on it so a
/// mediated/executor write never re-enters the capture path (loop safety).
pub const CAPTURED_WRITE_MARKER: &str = "fallback_trigger";

/// Plan the `after:capture` dispatch for an externally-captured change (#366).
///
/// Mirrors [`plan_after_mutation_dispatch`] but resolves `after:capture` triggers
/// (from the change-log reader, not the mutation route) and builds an
/// `after:capture:<fn>` payload. **Loop safety:** returns an empty plan unless the
/// event is a genuinely-captured write (`cdc_source == "fallback_trigger"`) — an
/// executor/mediated write (no marker) never dispatches, so a Phase-02 bridge write
/// from a capture-dispatched function cannot re-enter the capture path.
///
/// The [`when`](fraiseql_functions::FunctionDefinition::when) predicates (Phase 04)
/// are evaluated identically to the mutation path. Payload contract: `new` = the
/// after-image, `old` = the pre-image when the event carried one (else `None` —
/// "degraded but valid"); no mutation name, no input echo.
#[must_use]
pub fn plan_after_capture_dispatch(
    hooks: &BeforeMutationHooks,
    event: &EntityEvent,
    cdc_source: Option<&str>,
) -> Vec<AfterMutationDispatch> {
    // Only genuinely-captured writes drive after:capture — the loop-safety gate.
    if cdc_source != Some(CAPTURED_WRITE_MARKER) {
        return Vec::new();
    }

    hooks
        .observer
        .find_after_capture_triggers(&hooks.trigger_registry, event)
        .into_iter()
        // Phase 04 predicates evaluate identically on the capture payload; a false
        // predicate is metered (#598) so the zero-cost-skip is observable.
        .filter(|trigger| {
            let held = trigger.predicates_hold(event);
            if !held {
                crate::function_metrics::record_predicate_skip(&trigger.function_name);
            }
            held
        })
        .filter_map(|trigger| {
            let module = hooks.module_registry.get(&trigger.function_name)?.clone();
            // Capture payload: `after:capture:<fn>` with {event_kind, old, new}.
            let payload = EventPayload {
                trigger_type: format!("after:capture:{}", trigger.function_name),
                entity:       event.entity.clone(),
                event_kind:   event.event_kind.to_string(),
                data:         serde_json::json!({
                    "event_kind": event.event_kind.as_str(),
                    "old": event.old,
                    "new": event.new,
                }),
                timestamp:    event.timestamp,
            };
            Some(AfterMutationDispatch { module, payload })
        })
        .collect()
}

/// Convert a change-log reader [`EntityEvent`](fraiseql_observers::EntityEvent) to
/// the functions [`EntityEvent`] used by after:capture dispatch, plus its
/// `cdc_source` (#366).
///
/// `new` = the after-image (`data`) for INSERT/UPDATE; a DELETE reports the removed
/// row as `old`. A `Custom` event has no entity-event semantics and yields `None`.
/// The full pre-image for an UPDATE is not carried on this path, so `old` stays
/// `None` there (the same pre-image limitation the after:mutation route path has —
/// see `functions.md`); `changed_to` on capture-updates therefore gates on the
/// after-value.
#[cfg(feature = "functions-runtime")]
#[must_use]
pub fn observer_event_to_capture(
    event: &fraiseql_observers::EntityEvent,
) -> Option<(EntityEvent, Option<String>)> {
    use fraiseql_observers::EventKind as ObserverEventKind;
    let event_kind = match event.event_type {
        ObserverEventKind::Created => EventKind::Insert,
        ObserverEventKind::Updated => EventKind::Update,
        ObserverEventKind::Deleted => EventKind::Delete,
        // A non-DML custom event has no insert/update/delete semantics — no
        // after:capture entity event. `EventKind` is a closed enum (#773), so a
        // future variant is a compile error here, never a silent fall-through.
        ObserverEventKind::Custom => return None,
    };
    let (old, new) = match event_kind {
        EventKind::Delete => (Some(event.data.clone()), None),
        _ => (None, Some(event.data.clone())),
    };
    let fn_event = EntityEvent {
        entity: event.entity_type.clone(),
        event_kind,
        old,
        new,
        timestamp: event.timestamp,
    };
    Some((fn_event, event.cdc_source.clone()))
}

/// Per-function dispatch settings resolved from the compiled schema.
///
/// Durable dispatch is the default (see ADR 0015): a transient failure is
/// retried per [`policy`](Self::policy) and, on exhaustion, dead-lettered.
/// Setting [`re_runnable`](Self::re_runnable) opts a function out into
/// fire-and-forget dispatch with no retry or dead-letter overhead.
#[cfg(feature = "functions-runtime")]
#[derive(Debug, Clone)]
pub struct FunctionDispatchSetting {
    /// Fire-and-forget (no retry, no DLQ) when `true`.
    pub re_runnable: bool,
    /// Retry + failure policy applied to durable dispatch.
    pub policy:      fraiseql_observers::DispatchPolicy,
}

#[cfg(feature = "functions-runtime")]
impl Default for FunctionDispatchSetting {
    /// Durable-by-default: retry per the default [`RetryConfig`] and dead-letter
    /// on exhaustion.
    ///
    /// [`RetryConfig`]: fraiseql_observers::RetryConfig
    fn default() -> Self {
        Self {
            re_runnable: false,
            policy:      fraiseql_observers::DispatchPolicy::new(
                fraiseql_observers::RetryConfig::default(),
                fraiseql_observers::FailurePolicy::Dlq,
            ),
        }
    }
}

/// Server-level defaults for durable dispatch, layered under per-function
/// settings from the compiled schema.
///
/// Built from the environment so production can tune durability without
/// recompiling the schema:
///
/// - `FRAISEQL_FUNCTIONS_RETRY_MAX_ATTEMPTS` — default retry attempts.
/// - `FRAISEQL_FUNCTIONS_RETRY_INITIAL_DELAY_MS` — default initial backoff.
/// - `FRAISEQL_FUNCTIONS_RETRY_MAX_DELAY_MS` — default backoff cap.
/// - `FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE` — dead-letter queue retention cap (unset = unbounded).
#[cfg(feature = "functions-runtime")]
#[derive(Debug, Clone)]
pub struct DispatchDefaults {
    /// Default retry policy for functions without an explicit `retry`.
    pub retry:        fraiseql_observers::RetryConfig,
    /// Dead-letter queue retention cap (`None` = unbounded).
    pub dlq_max_size: Option<usize>,
}

#[cfg(feature = "functions-runtime")]
impl DispatchDefaults {
    /// Read the defaults from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_getter(|key| std::env::var(key).ok())
    }

    /// Read the defaults from an arbitrary key→value getter.
    ///
    /// Factored out from [`from_env`](Self::from_env) so the env layering is unit
    /// testable without mutating global process state. An unset or unparseable
    /// variable leaves the corresponding default untouched.
    #[must_use]
    pub fn from_getter(get: impl Fn(&str) -> Option<String>) -> Self {
        let mut retry = fraiseql_observers::RetryConfig::default();
        if let Some(value) =
            get("FRAISEQL_FUNCTIONS_RETRY_MAX_ATTEMPTS").and_then(|s| s.parse().ok())
        {
            retry.max_attempts = value;
        }
        if let Some(value) =
            get("FRAISEQL_FUNCTIONS_RETRY_INITIAL_DELAY_MS").and_then(|s| s.parse().ok())
        {
            retry.initial_delay_ms = value;
        }
        if let Some(value) =
            get("FRAISEQL_FUNCTIONS_RETRY_MAX_DELAY_MS").and_then(|s| s.parse().ok())
        {
            retry.max_delay_ms = value;
        }
        let dlq_max_size = get("FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE").and_then(|s| s.parse().ok());
        Self {
            retry,
            dlq_max_size,
        }
    }
}

/// Which dead-letter store backs function dispatch (#598).
///
/// Selected via `[functions] dlq_store` in the compiled schema, overridable by
/// `FRAISEQL_FUNCTIONS_DLQ_STORE` for production (env wins, per the config-flow
/// principle). Memory is the dev default; Postgres is the durable option that
/// survives a restart.
#[cfg(feature = "functions-runtime")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DlqStoreKind {
    /// In-memory store — fast, dependency-free, but dead-lettered dispatches vanish
    /// when the process restarts. The zero-config development default.
    #[default]
    Memory,
    /// Postgres-backed store (`_fraiseql_function_dlq`) — a dead-lettered dispatch
    /// survives a restart and stays listable/replayable. Requires a database pool.
    Postgres,
}

#[cfg(feature = "functions-runtime")]
impl DlqStoreKind {
    /// Resolve the store from the compiled `[functions] dlq_store` value, with the
    /// `FRAISEQL_FUNCTIONS_DLQ_STORE` env var overriding it (env wins). Case- and
    /// whitespace-insensitive; absent from both, the in-memory store.
    ///
    /// # Errors
    ///
    /// When the value is not `memory`, `postgres` or `pg`, naming where it came from:
    /// a durability setting with a typo refuses boot rather than running on the
    /// in-memory store.
    pub fn resolve(
        compiled: Option<&str>,
        get_env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, String> {
        let (source, raw) = match get_env("FRAISEQL_FUNCTIONS_DLQ_STORE") {
            Some(raw) => ("FRAISEQL_FUNCTIONS_DLQ_STORE", raw),
            None => match compiled {
                Some(raw) => ("[functions] dlq_store", raw.to_owned()),
                None => return Ok(Self::Memory),
            },
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "postgres" | "pg" => Ok(Self::Postgres),
            "memory" => Ok(Self::Memory),
            _ => Err(format!(
                "{source} = {raw:?} is not a dead-letter store. Use \"memory\" or \"postgres\"."
            )),
        }
    }
}

/// Resolve per-function [`FunctionDispatchSetting`]s from the compiled schema.
///
/// Each function's `re_runnable` flag and optional `retry` policy come from its
/// [`FunctionDefinition`](fraiseql_functions::FunctionDefinition); a function
/// with no explicit `retry` inherits `defaults.retry`. The result keys settings
/// by function name for [`spawn_after_mutation`] to look up.
#[cfg(feature = "functions-runtime")]
#[must_use]
pub fn resolve_dispatch_settings(
    definitions: &[fraiseql_functions::FunctionDefinition],
    defaults: &DispatchDefaults,
) -> std::collections::HashMap<String, FunctionDispatchSetting> {
    definitions
        .iter()
        .map(|definition| {
            let retry = definition.retry.clone().unwrap_or_else(|| defaults.retry.clone());
            let setting = FunctionDispatchSetting {
                re_runnable: definition.re_runnable,
                policy:      fraiseql_observers::DispatchPolicy::new(
                    retry,
                    fraiseql_observers::FailurePolicy::Dlq,
                ),
            };
            (definition.name.clone(), setting)
        })
        .collect()
}

/// A `run_as`-parameterized `fraiseql_query` executor builder (#594).
///
/// Given a per-dispatch [`BridgeScope`](crate::query_bridge::BridgeScope) (the function's
/// `run_as` identity, and the tenant its queries are charged to), produces the
/// [`QueryExecutor`](fraiseql_functions::host::live::QueryExecutor) the dispatched
/// host's `fraiseql_query` runs through. Type-erased over the database adapter so the
/// non-generic dispatcher can hold it; built at the route layer where the adapter is
/// known via [`make_query_executor_factory`].
#[cfg(feature = "functions-runtime")]
pub type QueryExecutorFactory = std::sync::Arc<
    dyn Fn(
            crate::query_bridge::BridgeScope,
        ) -> std::sync::Arc<dyn fraiseql_functions::host::live::QueryExecutor>
        + Send
        + Sync,
>;

/// Build a [`QueryExecutorFactory`] over the server's executor source (#594, #1550).
///
/// Each dispatched function's `fraiseql_query` runs against the current schema snapshot,
/// on its tenant's executor under the tenancy runtime, under its own `run_as` identity — the same
/// [`RunAsQueryExecutor`](crate::query_bridge::RunAsQueryExecutor) scheduled sources use. Called
/// from the route handlers (which know the adapter `A`) and passed into [`spawn_after_mutation`] /
/// [`spawn_after_ingest`].
#[cfg(feature = "functions-runtime")]
#[must_use]
pub fn make_query_executor_factory(
    source: crate::query_bridge::ExecutorSource,
) -> QueryExecutorFactory {
    std::sync::Arc::new(move |scope: crate::query_bridge::BridgeScope| {
        std::sync::Arc::new(
            crate::query_bridge::RunAsQueryExecutor::new(source.clone(), scope.identity)
                .in_tenant(scope.tenant)
                .charging(scope.charged_tenant),
        ) as std::sync::Arc<dyn fraiseql_functions::host::live::QueryExecutor>
    })
}

/// Derive a dispatch's idempotency token from its **stable identity** — never
/// wall-clock or random.
///
/// The token is `derive_idempotency_token(source, function, trigger_identity,
/// payload.data)` where `trigger_identity = "<trigger_type>:<entity>:<event_kind>"`.
/// It deliberately excludes the event *timestamp*, so:
///
/// - every retry of one dispatch shares the token (at-most-once across retries), and
/// - for **after:capture** it is the **crash-redelivery key**: the same change-log row, re-read
///   after a crash, carries the same entity + event kind + row image (`payload.data = {event_kind,
///   old, new}`) and so re-derives the **same** token — a money/mail side effect behind an
///   after:capture function stays at-most-once even though the reader may re-process the row with a
///   fresh processing timestamp.
#[cfg(feature = "functions-runtime")]
#[must_use]
pub fn dispatch_idempotency_token(
    key: Option<&[u8]>,
    source: fraiseql_observers::DispatchSource,
    function_name: &str,
    payload: &EventPayload,
) -> String {
    let trigger_identity =
        format!("{}:{}:{}", payload.trigger_type, payload.entity, payload.event_kind);
    fraiseql_observers::derive_idempotency_token(
        key,
        source,
        function_name,
        &trigger_identity,
        &payload.data,
    )
}

/// How one durable dispatch ended (#1175): what the inbound dispatch ledger records.
#[cfg(feature = "functions-runtime")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The function ran (or, re-runnable, made its one attempt, which is all it asks for).
    Dispatched,
    /// It failed permanently or exhausted its retries, and is in the dead-letter queue.
    DeadLettered,
    /// It failed and could not be dead-lettered either: nothing records it but the caller.
    Unsettled,
}

/// Runs after:mutation function plans durably: retry transient failures with
/// backoff and dead-letter what exhausts its retries, unless the function is
/// marked re-runnable (then a single fire-and-forget attempt).
#[cfg(feature = "functions-runtime")]
#[derive(Clone)]
struct DurableDispatcher {
    observer:               std::sync::Arc<fraiseql_functions::FunctionObserver>,
    host_config:            fraiseql_functions::host::live::HostContextConfig,
    limits:                 fraiseql_functions::ResourceLimits,
    dlq:                    std::sync::Arc<dyn fraiseql_observers::DeadLetterQueue>,
    /// Which trigger subsystem this dispatcher serves — tags dead-letter records
    /// so `after:mutation` and `after:ingest` failures are distinguishable.
    source:                 fraiseql_observers::DispatchSource,
    /// Host-owned sender-identity resolver + email transport for the `send_email`
    /// op. `None` → the op fails loud on the built host. Threaded from the hooks so
    /// every dispatched function's fresh host can send from the connected user's
    /// verified address.
    sender_resolver:        Option<std::sync::Arc<dyn fraiseql_functions::SenderIdentityResolver>>,
    email_transport:        Option<std::sync::Arc<dyn fraiseql_functions::EmailTransport>>,
    /// HMAC subkey for the per-dispatch idempotency token. `Some` → the token is
    /// signed (unforgeable, required before it is exposed in a VERP Return-Path);
    /// `None` → an unsigned digest (the zero-config default). Derived once from the
    /// server HMAC secret and shared across every dispatch.
    idempotency_key:        Option<std::sync::Arc<[u8]>>,
    /// The `fraiseql_query` bridge builder (#594). `Some` → the dispatched host can
    /// issue queries/mutations under this function's `run_as` ceiling; `None` → no
    /// executor is wired (`fraiseql_query` fails "query executor not configured", the
    /// pre-#594 behavior for a server with no request-path executor).
    query_executor_factory: Option<QueryExecutorFactory>,
    /// This function's `run_as` ceiling (#594). Absent ⇒ fail-closed: the bridge runs
    /// under an anonymous `system_job` identity and RLS/field-authz deny writes.
    /// Resolved per-plan from the function definition at spawn time.
    run_as:                 Option<fraiseql_functions::RunAs>,
    /// The operations this function declares it calls: the dispatched host admits
    /// those only. Resolved per-plan from the function definition at spawn time.
    operations:             fraiseql_functions::host::declared_operations::DeclaredOperations,
    /// The authenticated caller whose request triggered this dispatch (#803).
    /// `Some` on the request-driven after:mutation path; `None` on background
    /// paths (after:ingest, after:capture). The dispatched host's
    /// `auth_context` reflects this caller where present, else the function's
    /// `run_as` identity — never a fabricated anonymous placeholder.
    caller:                 Option<fraiseql_core::security::SecurityContext>,
    /// The tenant whose executor committed the triggering write: `Some` on the
    /// after:mutation path of a tenant's executor, whoever made the write. The
    /// bridge writes within it ([`build_host`](Self::build_host)).
    tenant:                 Option<String>,
    /// The lease the dispatch ledger holds this run under, counted from when it starts.
    /// Past it the ledger's sweep runs the dispatch again, so no retry is slept past it.
    /// `None` when no ledger records the run.
    lease:                  Option<std::time::Duration>,
    /// The object store the dispatched host reaches, under its identity. `None` → the
    /// server has no `[storage]`.
    storage:                Option<std::sync::Arc<crate::function_storage::FunctionStorageService>>,
}

#[cfg(feature = "functions-runtime")]
impl DurableDispatcher {
    /// Run one function on a fresh live host context.
    ///
    /// `idempotency_token` is derived once per dispatch and passed to every retry
    /// attempt, so the fresh host each attempt builds carries the *same* token —
    /// the guest observes a stable, per-dispatch idempotency key across retries.
    async fn invoke_once(
        &self,
        module: &FunctionModule,
        payload: EventPayload,
        idempotency_token: &str,
    ) -> fraiseql_error::Result<fraiseql_functions::FunctionResult> {
        // Shared, runtime-agnostic host bridge: the observer dispatches the plan
        // to the WASM or Deno backend by the module's runtime, so the host type
        // must not be tied to either.
        let live = self.build_host(&module.name, payload.clone(), idempotency_token);
        let host: std::sync::Arc<dyn fraiseql_functions::host::dyn_context::DynHostContext> =
            std::sync::Arc::new(live);
        self.observer
            .invoke_with_context(module, payload, host, self.limits.clone())
            .await
    }

    /// Build the fresh live host for one dispatch of `function_name`.
    ///
    /// Wires the per-dispatch idempotency token, the `send_email` op (when
    /// configured), and — the #594 change — the `fraiseql_query` bridge under the
    /// function's `run_as` ceiling when a [`QueryExecutorFactory`] is present. The
    /// identity is built from [`run_as`](Self::run_as) via
    /// [`RunAs::identity`](fraiseql_functions::RunAs::identity), so an absent ceiling
    /// yields a fail-closed anonymous `system_job` identity (reads/writes denied by
    /// RLS/field-authz) and the write is audited as `system_job:<function_name>`.
    ///
    /// Extracted from [`invoke_once`](Self::invoke_once) so the host-wiring is unit
    /// testable without spinning a V8/WASM isolate (mirrors the sources poller's
    /// `build_host`).
    fn build_host(
        &self,
        function_name: &str,
        payload: EventPayload,
        idempotency_token: &str,
    ) -> fraiseql_functions::host::live::LiveHostContext {
        // The function's own background identity: its `run_as` ceiling, minted
        // as `system_job:<function>` (fail-closed when no ceiling is declared).
        let run_as_identity = self
            .run_as
            .clone()
            .unwrap_or_default()
            .identity(function_name, idempotency_token);
        // The host identity (#803): the triggering caller where one exists —
        // `auth_context()` is documented as "the caller's authenticated
        // context", and the per-user send policy binds `from` to it — else the
        // function's run_as identity. Never an anonymous placeholder.
        let host_identity = self.caller.clone().unwrap_or_else(|| run_as_identity.clone());
        let mut live =
            fraiseql_functions::host::live::LiveHostContext::new(payload, self.host_config.clone())
                .with_idempotency_token(idempotency_token)
                .with_declared_operations(self.operations.clone());
        // The object store acts as the host identity, within the tenant whose write
        // triggered the function when that identity is pinned to none, as the bridge below
        // writes within it.
        if let Some(storage) = self.storage.as_ref() {
            live = live.with_storage(storage.for_invocation(
                function_name,
                Some(&host_identity),
                self.tenant.as_deref(),
            ));
        }
        let mut live = live.with_security_context(host_identity);
        // Enable `send_email` (host-owned `from` + transport) when both are wired.
        if let (Some(resolver), Some(transport)) =
            (self.sender_resolver.as_ref(), self.email_transport.as_ref())
        {
            live =
                live.with_email(std::sync::Arc::clone(resolver), std::sync::Arc::clone(transport));
        }
        // #594: wire the `fraiseql_query` bridge under this function's `run_as`
        // ceiling — NOT the caller. Function writes stay audited as
        // `system_job:<function>` and can never exceed the declared ceiling.
        // A ceiling scoped to no tenant writes within the tenant whose write triggered the
        // function (#1550 review), so the write reaches that tenant's executor (its schema,
        // its storage quota). This narrows the ceiling, never widens it: a ceiling pinned to
        // a tenant keeps its own. The tenant is the executor's that committed the write,
        // which an unauthenticated write has too; the caller's where none was recorded.
        if let Some(factory) = self.query_executor_factory.as_ref() {
            let write_tenant = self
                .tenant
                .clone()
                .map(fraiseql_core::types::TenantId::from)
                .or_else(|| self.caller.as_ref().and_then(|c| c.tenant_id.clone()));
            // The queries are charged to the triggering tenant whether or not the ceiling is
            // pinned; when nothing triggering carried one, to the tenant they run in, the
            // ceiling's own.
            let charged_tenant = write_tenant.clone();
            let run_as = self.run_as.as_ref().map(fraiseql_core::schema::RunAs::from);
            live = live.with_executor(factory(crate::query_bridge::BridgeScope {
                identity: crate::query_bridge::declared(
                    &run_as.unwrap_or_default(),
                    function_name,
                    idempotency_token,
                ),
                tenant: write_tenant,
                charged_tenant,
            }));
        }
        live
    }

    /// Dispatch a single plan under its [`FunctionDispatchSetting`], and say how it ended.
    ///
    /// Re-runnable → one attempt, errors logged and dropped. Durable → retry
    /// transient failures per the policy; on a permanent error or exhausted
    /// retries, dead-letter the invocation so it is inspectable and replayable.
    async fn dispatch(
        &self,
        module: FunctionModule,
        payload: EventPayload,
        setting: &FunctionDispatchSetting,
    ) -> DispatchOutcome {
        // Derive the per-dispatch idempotency token ONCE, from the dispatch's
        // stable identity (never wall-clock/random), so every retry attempt
        // sees the same token and a durable retry of a money/mail call stays
        // at-most-once. For after:capture this is also the *crash-redelivery* key:
        // the same change-log row re-derives the same token (see
        // [`dispatch_idempotency_token`]).
        let idempotency_token = dispatch_idempotency_token(
            self.idempotency_key.as_deref(),
            self.source,
            &module.name,
            &payload,
        );
        self.dispatch_with_token(module, payload, setting, idempotency_token).await
    }

    /// [`dispatch`](Self::dispatch), with the token already fixed: the one a recorded
    /// dispatch (#1628) carries, so a run after a restart hands the function the token the
    /// first run did, even if the server's idempotency key has changed since.
    async fn dispatch_with_token(
        &self,
        module: FunctionModule,
        payload: EventPayload,
        setting: &FunctionDispatchSetting,
        idempotency_token: String,
    ) -> DispatchOutcome {
        let function_name = module.name.clone();
        // Wall-clock for the dispatch (all retry attempts included), reported on the
        // run-duration histogram under whichever outcome branch is taken below.
        let started = std::time::Instant::now();
        // Coarse trigger-kind label for `/metrics` — the facade owns the mapping.
        let trigger_kind = crate::function_metrics::trigger_kind(self.source);

        if setting.re_runnable {
            // Fire-and-forget: a single attempt; a failure is re-runnable later
            // by design, so it is logged but never retried or dead-lettered.
            let (result, elapsed) = match self
                .invoke_once(&module, payload, &idempotency_token)
                .await
            {
                Ok(_) => {
                    tracing::debug!(function = %function_name, "re-runnable function dispatched");
                    (crate::function_metrics::RESULT_OK, started.elapsed().as_secs_f64())
                },
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        function = %function_name,
                        "re-runnable function failed (not retried)"
                    );
                    (crate::function_metrics::RESULT_ERROR, started.elapsed().as_secs_f64())
                },
            };
            crate::function_metrics::record_dispatch(&function_name, trigger_kind, result, elapsed);
            return DispatchOutcome::Dispatched;
        }

        // Durable dispatch: retry transient failures with backoff.
        let trigger_type = payload.trigger_type.clone();
        let attempts = std::sync::atomic::AtomicU32::new(0);
        let deadline = self.lease.map(|lease| tokio::time::Instant::now() + lease);
        let result =
            fraiseql_observers::run_with_retry_until(
                &setting.policy,
                deadline,
                // A 4xx client error (e.g. a malformed payload) will not succeed on
                // retry, but a spent cost window's refusal will once the window resets;
                // everything else (5xx, timeouts, execution failures) is treated as
                // transient and retried.
                |error: &fraiseql_error::FraiseQLError| {
                    !error.is_client_error() || is_window_refusal(error)
                },
                // A transient error may request a minimum backoff (greylisting: an
                // SMTP tempfail clears in minutes, not the policy's seconds; a spent
                // cost window names when it resets).
                |error: &fraiseql_error::FraiseQLError| match error {
                    fraiseql_error::FraiseQLError::ServiceUnavailable {
                        retry_after: Some(secs),
                        ..
                    }
                    | fraiseql_error::FraiseQLError::CostExceeded {
                        retry_after_secs: Some(secs),
                        ..
                    } => Some(std::time::Duration::from_secs(*secs)),
                    _ => None,
                },
                |n| {
                    attempts.store(n, std::sync::atomic::Ordering::Relaxed);
                    // Clone per attempt so the retry closure stays `FnMut`; the
                    // bytecode is `bytes::Bytes` (ref-counted), so this is cheap. The
                    // token is derived once above, so every attempt shares it.
                    let attempt_module = module.clone();
                    let attempt_payload = payload.clone();
                    let attempt_token = idempotency_token.clone();
                    async move {
                        self.invoke_once(&attempt_module, attempt_payload, &attempt_token).await
                    }
                },
            )
            .await;

        let Err(stop) = result else {
            tracing::debug!(function = %function_name, "function dispatched");
            crate::function_metrics::record_dispatch(
                &function_name,
                trigger_kind,
                crate::function_metrics::RESULT_OK,
                started.elapsed().as_secs_f64(),
            );
            return DispatchOutcome::Dispatched;
        };

        // Exhausted, permanently failed, or out of lease: dead-letter for inspection/replay.
        let (error, reason) = match stop {
            fraiseql_observers::RetryStop::Failed(error) => {
                let reason = error.to_string();
                (error, reason)
            },
            fraiseql_observers::RetryStop::Deadline { error, wait } => {
                let reason = format!(
                    "{error}; not retried: the next attempt would wait {}s, past the {}s lease \
                     the dispatch ledger holds the run under",
                    wait.as_secs(),
                    self.lease.unwrap_or_default().as_secs()
                );
                (error, reason)
            },
        };
        let attempts = attempts.load(std::sync::atomic::Ordering::Relaxed);
        crate::function_metrics::record_dispatch(
            &function_name,
            trigger_kind,
            crate::function_metrics::RESULT_DEAD_LETTERED,
            started.elapsed().as_secs_f64(),
        );
        // Kept for the structured error log so an alert traces to the exact dispatch
        // (the token is moved into the record below).
        let dead_letter_token = idempotency_token.clone();
        let record = fraiseql_observers::FunctionDispatchRecord::new(
            self.source,
            function_name.clone(),
            trigger_type,
            idempotency_token,
            serde_json::to_value(&payload).unwrap_or(serde_json::Value::Null),
            reason.clone(),
            attempts,
        );
        match self.dlq.push_function(record).await {
            Ok(_) => {
                tracing::error!(
                    error = %reason,
                    function = %function_name,
                    idempotency_token = %dead_letter_token,
                    attempts,
                    "function dead-lettered: failed permanently, exhausted its retries, or ran \
                     out of lease"
                );
                DispatchOutcome::DeadLettered
            },
            Err(dlq_error) => {
                tracing::error!(
                    error = %error,
                    dlq_error = %dlq_error,
                    function = %function_name,
                    idempotency_token = %dead_letter_token,
                    "function failed and could not be dead-lettered"
                );
                DispatchOutcome::Unsettled
            },
        }
    }
}

/// Whether `error` is a spent cost window's refusal: a client error that can succeed once
/// the window resets, so durable dispatch retries it after the wait it names.
#[cfg(feature = "functions-runtime")]
const fn is_window_refusal(error: &fraiseql_error::FraiseQLError) -> bool {
    matches!(
        error,
        fraiseql_error::FraiseQLError::CostExceeded {
            retry_after_secs: Some(_),
            ..
        }
    )
}

/// Spawn each planned after:mutation invocation as a background task.
///
/// Each task runs its module on a [`LiveHostContext`] so the function can perform
/// outbound I/O (HTTP, to the hosts `[egress] allowed_domains` permits). Dispatch is
/// durable by default —
/// transient failures are retried and exhausted ones are dead-lettered
/// (`hooks.dlq`) — unless the function is marked `re_runnable`, in which case it
/// stays fire-and-forget. Either way the mutation response has already been sent,
/// so nothing here propagates back to the client.
///
/// Per-function settings come from `hooks.dispatch_settings`; a function absent
/// from that map uses the durable [`FunctionDispatchSetting::default`].
///
/// [`LiveHostContext`]: fraiseql_functions::host::live::LiveHostContext
#[cfg(feature = "functions-runtime")]
pub fn spawn_after_mutation(
    hooks: &BeforeMutationHooks,
    plans: Vec<AfterMutationDispatch>,
    query_executor_factory: Option<QueryExecutorFactory>,
    caller: Option<fraiseql_core::security::SecurityContext>,
    tenant: Option<String>,
) {
    spawn_dispatch(
        hooks,
        plans,
        fraiseql_observers::DispatchSource::AfterMutation,
        query_executor_factory,
        caller,
        tenant,
    );
}

/// Spawn each planned `after:ingest` invocation of the spine message `message_id` as a
/// background task, and settle its dispatch-ledger row when it ends (#1175).
///
/// The inbound-ingestion analogue of [`spawn_after_mutation`]: it runs each
/// function on the same I/O-capable [`LiveHostContext`] with the same durability
/// (retry + dead-letter, or fire-and-forget for `re_runnable` functions), so an
/// `after:ingest` handler can classify a message and issue a mutation with the
/// same reliability guarantees. Dead-letter records are tagged
/// [`DispatchSource::AfterIngest`](fraiseql_observers::DispatchSource::AfterIngest).
/// A dispatch that never settles (the process dies first) is run again by the ledger's
/// sweep once its lease runs out.
///
/// Returns one handle per spawned task. Dropping them leaves the tasks running; a caller
/// that must know a dispatch has settled awaits its handle.
///
/// [`LiveHostContext`]: fraiseql_functions::host::live::LiveHostContext
// Gated on `inbound` (not merely `functions-runtime`): the after:ingest dispatcher
// is only ever called from the inbound path (webhook + poll-IMAP email sinks), so a
// functions-runtime build without `inbound` (e.g. `sources`) must not compile it
// uncalled.
#[cfg(feature = "inbound")]
pub fn spawn_after_ingest(
    hooks: &BeforeMutationHooks,
    message_id: uuid::Uuid,
    plans: Vec<AfterMutationDispatch>,
    query_executor_factory: Option<&QueryExecutorFactory>,
    pool: &sqlx::PgPool,
    lease: std::time::Duration,
) -> Vec<tokio::task::JoinHandle<()>> {
    let base = base_dispatcher(
        hooks,
        fraiseql_observers::DispatchSource::AfterIngest,
        query_executor_factory.cloned(),
        None,
        None,
        Some(lease),
    );
    plans
        .into_iter()
        .map(|plan| {
            let (dispatcher, setting) = plan_dispatcher(&base, hooks, &plan);
            let pool = pool.clone();
            tokio::spawn(async move {
                let function = plan.module.name.clone();
                let outcome = dispatcher.dispatch(plan.module, plan.payload, &setting).await;
                if let Err(error) =
                    crate::inbound::dispatch_ledger::settle(&pool, message_id, &function, outcome)
                        .await
                {
                    tracing::warn!(
                        %error,
                        function = %function,
                        "after:ingest dispatch ran but could not be settled; the sweep will run it \
                         again"
                    );
                }
            })
        })
        .collect()
}

/// The ledger sweep's dispatcher (#1175): runs an `after:ingest` function on a persisted
/// message exactly as the post-commit dispatch does, to completion.
#[cfg(feature = "inbound")]
pub struct HooksIngestDispatcher {
    hooks:                  std::sync::Arc<BeforeMutationHooks>,
    query_executor_factory: Option<QueryExecutorFactory>,
    /// The `after:ingest` ledger's lease, which bounds a claimed run's retries.
    lease:                  std::time::Duration,
}

#[cfg(feature = "inbound")]
impl HooksIngestDispatcher {
    /// A dispatcher over the server's function hooks and its `fraiseql_query` bridge, for
    /// runs the `after:ingest` ledger claims under `lease`.
    #[must_use]
    pub const fn new(
        hooks: std::sync::Arc<BeforeMutationHooks>,
        query_executor_factory: Option<QueryExecutorFactory>,
        lease: std::time::Duration,
    ) -> Self {
        Self {
            hooks,
            query_executor_factory,
            lease,
        }
    }

    async fn run(
        &self,
        message: &fraiseql_functions::InboundMessage,
        function_name: &str,
    ) -> DispatchOutcome {
        let Some(plan) = plan_after_ingest_dispatch(&self.hooks, message)
            .into_iter()
            .find(|plan| plan.module.name == function_name)
        else {
            // The function was removed, or no longer triggers on this message, since the
            // dispatch was recorded: there is nothing left to run, and sweeping it forever
            // would only repeat this line. Terminal, and said loudly.
            tracing::warn!(
                function = %function_name,
                idempotency_key = %message.idempotency_key,
                "after:ingest dispatch replay found no such function for its message; recorded \
                 as dead-lettered without running"
            );
            return DispatchOutcome::DeadLettered;
        };
        let base = base_dispatcher(
            &self.hooks,
            fraiseql_observers::DispatchSource::AfterIngest,
            self.query_executor_factory.clone(),
            None,
            None,
            Some(self.lease),
        );
        let (dispatcher, setting) = plan_dispatcher(&base, &self.hooks, &plan);
        dispatcher.dispatch(plan.module, plan.payload, &setting).await
    }
}

#[cfg(feature = "inbound")]
impl crate::inbound::dispatch_ledger::IngestDispatcher for HooksIngestDispatcher {
    fn dispatch<'a>(
        &'a self,
        message: &'a fraiseql_functions::InboundMessage,
        function_name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = DispatchOutcome> + Send + 'a>> {
        Box::pin(self.run(message, function_name))
    }
}

/// Spawn each planned `after:capture` invocation as a background task (#366).
///
/// The externally-captured-write analogue of [`spawn_after_mutation`]: same durable
/// dispatcher and host, but tagged
/// [`DispatchSource::AfterCapture`](fraiseql_observers::DispatchSource::AfterCapture)
/// so a capture-driven dispatch is separable from a mutation-driven one in the DLQ
/// and on `/metrics` (`trigger_kind="after:capture"`). Driven from the change-log
/// reader via the lifecycle capture-dispatch hook.
#[cfg(feature = "functions-runtime")]
pub fn spawn_after_capture(
    hooks: &BeforeMutationHooks,
    plans: Vec<AfterMutationDispatch>,
    query_executor_factory: Option<QueryExecutorFactory>,
) {
    // Background path — an externally-captured write has no request caller; the
    // host runs as the function's `run_as` identity (#803).
    spawn_dispatch(
        hooks,
        plans,
        fraiseql_observers::DispatchSource::AfterCapture,
        query_executor_factory,
        None,
        None,
    );
}

/// The `after:capture` dispatches one change-log event calls for (#366): none for a row
/// FraiseQL wrote itself, or one no function triggers on.
#[cfg(all(feature = "functions-runtime", feature = "observers"))]
pub fn plan_capture_event(
    hooks: &BeforeMutationHooks,
    event: &fraiseql_observers::EntityEvent,
) -> Vec<AfterMutationDispatch> {
    observer_event_to_capture(event).map_or_else(Vec::new, |(fn_event, cdc)| {
        plan_after_capture_dispatch(hooks, &fn_event, cdc.as_deref())
    })
}

/// Record `plans`, the `after:capture` dispatches of the change-log row `ref_key`, in the
/// serving executor's ledger, then run them (#1628).
///
/// Resolves once they are recorded, before any runs, so the reader moves past the row only
/// when a crash can no longer lose them; a row read twice records them once. With no `lease`
/// the server keeps no ledger, and they run from memory only.
///
/// # Errors
///
/// When the dispatches could not be recorded: none was run, and the reader re-reads the
/// row.
#[cfg(all(feature = "functions-runtime", feature = "observers"))]
pub async fn record_and_run_capture(
    hooks: std::sync::Arc<BeforeMutationHooks>,
    executors: crate::query_bridge::ExecutorSource,
    lease: Option<std::time::Duration>,
    ref_key: String,
    plans: Vec<AfterMutationDispatch>,
) -> Result<(), String> {
    let factory = make_query_executor_factory(executors.clone());
    let Some(lease) = lease else {
        spawn_after_capture(&hooks, plans, Some(factory));
        return Ok(());
    };
    let staged: Vec<fraiseql_core::db::PendingDispatch> = plans
        .iter()
        .map(|plan| fraiseql_core::db::PendingDispatch {
            source:            crate::function_dispatch::AFTER_CAPTURE.to_owned(),
            ref_key:           ref_key.clone(),
            function_name:     plan.module.name.clone(),
            payload:           serde_json::to_value(&plan.payload)
                .unwrap_or(serde_json::Value::Null),
            idempotency_token: dispatch_idempotency_token(
                hooks.idempotency_key.as_deref(),
                fraiseql_observers::DispatchSource::AfterCapture,
                &plan.module.name,
                &plan.payload,
            ),
            // An externally-captured write has no request caller and no tenant: the host
            // runs as the function's `run_as` identity.
            caller:            None,
            tenant:            None,
            durable:           is_durable(&hooks, &plan.module.name),
        })
        .collect();
    let executor = executors.executor_for(None).map_err(|e| e.to_string())?;
    executor.record_dispatches(&staged, lease).await.map_err(|e| e.to_string())?;
    run_recorded(
        &hooks,
        staged,
        fraiseql_observers::DispatchSource::AfterCapture,
        Some(factory),
        None,
        None,
        Some(&executors),
        Some(lease),
    );
    Ok(())
}

/// Spawn each plan on a durable dispatcher tagged with `source`.
#[cfg(feature = "functions-runtime")]
fn spawn_dispatch(
    hooks: &BeforeMutationHooks,
    plans: Vec<AfterMutationDispatch>,
    source: fraiseql_observers::DispatchSource,
    query_executor_factory: Option<QueryExecutorFactory>,
    caller: Option<fraiseql_core::security::SecurityContext>,
    tenant: Option<String>,
) {
    // No ledger records these runs, so no lease bounds their retries.
    let base = base_dispatcher(hooks, source, query_executor_factory, caller, tenant, None);
    for plan in plans {
        let (dispatcher, setting) = plan_dispatcher(&base, hooks, &plan);
        tokio::spawn(async move {
            // `after:mutation` and `after:capture` keep no ledger: the outcome is in the
            // log, the metrics and the dead-letter queue.
            let _outcome = dispatcher.dispatch(plan.module, plan.payload, &setting).await;
        });
    }
}

/// The durable dispatcher the plans of one trigger share, tagged with `source`, before each
/// plan's own `run_as` ceiling and limits are set ([`plan_dispatcher`]).
#[cfg(feature = "functions-runtime")]
fn base_dispatcher(
    hooks: &BeforeMutationHooks,
    source: fraiseql_observers::DispatchSource,
    query_executor_factory: Option<QueryExecutorFactory>,
    caller: Option<fraiseql_core::security::SecurityContext>,
    tenant: Option<String>,
    lease: Option<std::time::Duration>,
) -> DurableDispatcher {
    DurableDispatcher {
        observer: std::sync::Arc::clone(&hooks.observer),
        host_config: host_context_config(&hooks.egress),
        // Set per-plan by `plan_dispatcher`, from the function's definition (#1627).
        limits: fraiseql_functions::ResourceLimits::default(),
        dlq: std::sync::Arc::clone(&hooks.dlq),
        source,
        sender_resolver: hooks.sender_resolver.clone(),
        email_transport: hooks.email_transport.clone(),
        idempotency_key: hooks.idempotency_key.clone(),
        query_executor_factory,
        // Set per-plan by `plan_dispatcher`, from the function's definition.
        run_as: None,
        operations: fraiseql_functions::host::declared_operations::DeclaredOperations::default(),
        caller,
        tenant,
        lease,
        storage: hooks.storage.clone(),
    }
}

/// The dispatcher one plan runs on, and its settings.
///
/// The dispatcher is resolved with the function's own `run_as` ceiling from
/// `hooks.run_as` (#594), so its `fraiseql_query` bridge — built via the factory —
/// writes under that function's identity (or fail-closed anonymous when the function
/// declares none).
///
/// It also runs under the function's own resource limits (#1627): a declared
/// `timeout_ms` bounds the invocation, as it does on every other trigger kind. It reads
/// the variables it declares in its `env` that the operator grants.
#[cfg(feature = "functions-runtime")]
fn plan_dispatcher(
    base: &DurableDispatcher,
    hooks: &BeforeMutationHooks,
    plan: &AfterMutationDispatch,
) -> (DurableDispatcher, FunctionDispatchSetting) {
    let mut dispatcher = base.clone();
    dispatcher.run_as = hooks.run_as.get(&plan.module.name).cloned();
    dispatcher.operations = hooks.declared_operations(&plan.module.name);
    dispatcher.host_config.declared_env_vars = hooks.declared_env(&plan.module.name);
    dispatcher.limits = hooks.limits_for(&plan.module.name);
    let setting = hooks.dispatch_settings.get(&plan.module.name).cloned().unwrap_or_default();
    (dispatcher, setting)
}

/// The host config a function runs on.
///
/// It may call `allowed_domains` (the `[egress]` list the server resolved at boot,
/// deny-all when empty). `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS` (comma-separated) is the
/// operator's grant, the ceiling over the variables any function reads; a function reads
/// only those it also declares in its `env`, which
/// [`BeforeMutationHooks::host_config_for`] sets. This configuration declares none.
#[cfg(feature = "functions-runtime")]
pub fn host_context_config(
    allowed_domains: &[String],
) -> fraiseql_functions::host::live::HostContextConfig {
    host_context_config_from(allowed_domains, |key| std::env::var(key).ok())
}

/// [`host_context_config`] with an injected env getter (testable without
/// touching process-global environment state).
#[cfg(feature = "functions-runtime")]
fn host_context_config_from(
    allowed_domains: &[String],
    get: impl Fn(&str) -> Option<String>,
) -> fraiseql_functions::host::live::HostContextConfig {
    let mut config = fraiseql_functions::host::live::HostContextConfig {
        allowed_domains: allowed_domains.to_vec(),
        env_var_grant: fraiseql_functions::host::live::EnvVarGrant::Functions,
        ..fraiseql_functions::host::live::HostContextConfig::default()
    };
    if let Some(names) = get("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS") {
        config.allowed_env_vars = names
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(String::from)
            .collect();
    }
    config
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "functions-runtime"))]
#[path = "dlq_store_tests.rs"]
mod dlq_store_tests;
