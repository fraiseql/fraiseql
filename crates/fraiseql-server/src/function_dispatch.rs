//! The function-dispatch ledger's server side (#1628): what makes `after:mutation` and
//! `after:capture` dispatch at-least-once.
//!
//! A write that triggers a durable function records one `pending` row per function in its
//! own transaction (see [`DispatchLedger`](fraiseql_core::db::traits::DispatchLedger)); a
//! captured change records its rows before the change-log reader moves past it. When a
//! dispatch ends, `settle` deletes its row, or keeps it `dead_lettered` with its reason. A
//! process that dies first leaves the row `pending`: once its lease runs out, the sweep
//! ([`run_sweeper`]: once at startup, then on an interval)
//! claims it on the executor that recorded it and runs it again, with the token it was recorded
//! with.
//!
//! So a dispatch runs at least once, and can run twice (a lease that expires while the first
//! run is still in flight). Handlers must be idempotent: each run hands them the same token.

use std::{sync::Arc, time::Duration};

use fraiseql_core::{
    db::{DispatchSettlement, DueDispatch},
    runtime::Executor,
};

pub(crate) use crate::stored_caller::{CallerChecks, stored_caller};
use crate::{
    query_bridge::ExecutorSource,
    routes::after_mutation::{
        DispatchOutcome, QueryExecutorFactory, make_query_executor_factory, replay_recorded,
    },
    subsystems::BeforeMutationHooks,
};

/// The ledger's `source` for an `after:mutation` dispatch.
pub const AFTER_MUTATION: &str = "after:mutation";
/// The ledger's `source` for an `after:capture` dispatch.
pub const AFTER_CAPTURE: &str = "after:capture";

/// The reason a dispatch that exhausted its retries is kept under.
const EXHAUSTED: &str = "exhausted its retries; its record is in the dead-letter queue";

/// How the ledger leases, sweeps and batches (`[function_dispatch]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSettings {
    /// How long a dispatch may run before the sweep takes it over. Longer than a
    /// dispatch's own retries normally take, or a slow dispatch runs twice.
    pub lease:          Duration,
    /// How often the sweep looks for dispatches whose lease ran out.
    pub sweep_interval: Duration,
    /// How many due dispatches one sweep claims, per executor.
    pub batch_size:     u32,
}

impl Default for LedgerSettings {
    fn default() -> Self {
        Self {
            lease:          Duration::from_mins(5),
            sweep_interval: Duration::from_secs(30),
            batch_size:     100,
        }
    }
}

/// What a dispatch's row becomes: `None` leaves it `pending` for the sweep.
fn settlement_of(outcome: DispatchOutcome) -> Option<DispatchSettlement> {
    match outcome {
        DispatchOutcome::Dispatched => Some(DispatchSettlement::Dispatched),
        DispatchOutcome::DeadLettered => Some(DispatchSettlement::DeadLettered(EXHAUSTED.into())),
        DispatchOutcome::Unsettled => None,
    }
}

/// Settle the recorded dispatch of `function_name` for `(source, ref_key)` on `executor`,
/// per `outcome`. A failed settle is logged: the row stays `pending` and runs again.
pub(crate) async fn settle(
    executor: &Executor,
    source: &str,
    ref_key: &str,
    function_name: &str,
    outcome: DispatchOutcome,
) {
    if let Some(settlement) = settlement_of(outcome) {
        settle_as(executor, source, ref_key, function_name, &settlement).await;
    }
}

async fn settle_as(
    executor: &Executor,
    source: &str,
    ref_key: &str,
    function_name: &str,
    settlement: &DispatchSettlement,
) {
    if let Err(error) = executor.settle_dispatch(source, ref_key, function_name, settlement).await {
        tracing::warn!(
            %error,
            function = %function_name,
            "function dispatch ran but could not be settled; the sweep will run it again"
        );
    }
}

/// Every executor a dispatch may have been recorded on, with its tenant: the serving one,
/// and each active tenant's. A suspended tenant's dispatches wait for it to resume.
fn sweep_executors(source: &ExecutorSource) -> Vec<(Option<String>, Arc<Executor>)> {
    if let Some(serving) = source.serving() {
        return vec![(None, serving.load_full())];
    }
    let Some(registry) = source.registry() else {
        return Vec::new();
    };
    let mut executors = vec![(None, Arc::clone(&*registry.default_executor()))];
    for key in registry.tenant_keys() {
        if let Ok(executor) = registry.executor_for(Some(&key)) {
            executors.push((Some(key), Arc::clone(&*executor)));
        }
    }
    executors
}

/// Claim `tenant`'s due dispatches on `executor`, run each, and settle it. Returns how many
/// were claimed.
///
/// # Errors
///
/// When the claim fails.
pub(crate) async fn sweep_executor(
    executor: &Executor,
    tenant: Option<&str>,
    replay: &Replay,
    query_executor_factory: Option<&QueryExecutorFactory>,
    settings: LedgerSettings,
) -> fraiseql_error::Result<usize> {
    let due = executor
        .claim_due_dispatches(tenant, settings.batch_size, settings.lease)
        .await?;
    let claimed = due.len();
    futures::future::join_all(due.iter().map(|dispatch| async move {
        replay_one(
            executor,
            tenant,
            replay,
            query_executor_factory.cloned(),
            dispatch,
            settings.lease,
        )
        .await;
    }))
    .await;
    Ok(claimed)
}

/// What a replay needs besides the row: the function hooks, and what the stored caller is
/// admitted again against (D1).
pub struct Replay {
    /// The server's function hooks.
    pub hooks:            Arc<BeforeMutationHooks>,
    /// The request path's revocation manager, when the server checks revocation.
    pub revocation:       Option<Arc<crate::token_revocation::TokenRevocationManager>>,
    /// The service accounts configured now.
    pub service_accounts: Option<Arc<crate::service_account::ServiceAccountAuthenticator>>,
    /// The request path's identity resolution: assigned roles and enrichment.
    #[cfg(feature = "auth")]
    pub identity:         crate::identity::RequestIdentity,
}

impl Replay {
    pub(crate) fn caller_checks(&self) -> CallerChecks<'_> {
        CallerChecks {
            revocation:       self.revocation.as_deref(),
            service_accounts: self.service_accounts.as_deref(),
        }
    }
}

/// The principal a recorded dispatch acts for when it runs again: its stored caller,
/// admitted again as `/graphql` would admit that principal now, or `None` when none was
/// recorded and the dispatch runs as its function's `run_as` identity. The dispatch runs in
/// `tenant`, `None` for the default one.
///
/// # Errors
///
/// Why the caller is not acted for, recorded: the row is dead-lettered with it.
pub(crate) async fn replayed_caller(
    replay: &Replay,
    recorded: Option<&serde_json::Value>,
    tenant: Option<&str>,
) -> Result<Option<fraiseql_core::security::SecurityContext>, String> {
    let Some(recorded) = recorded else {
        return Ok(None);
    };
    crate::stored_caller::readmit_stored_caller(
        recorded,
        replay.caller_checks(),
        #[cfg(feature = "auth")]
        &replay.identity,
        fraiseql_time::Timestamp::now(),
        crate::admission::audit::Work::Function,
        tenant,
    )
    .await
    .map(|caller| Some(caller.into_context()))
    .map_err(|refusal| refusal.to_string())
}

async fn replay_one(
    executor: &Executor,
    tenant: Option<&str>,
    replay: &Replay,
    query_executor_factory: Option<QueryExecutorFactory>,
    dispatch: &DueDispatch,
    lease: std::time::Duration,
) {
    tracing::info!(
        source = %dispatch.source,
        function = %dispatch.function_name,
        attempts = dispatch.attempts,
        "function dispatch replayed: its lease ran out before it settled"
    );
    let (source, ref_key, function) =
        (&dispatch.source, &dispatch.ref_key, &dispatch.function_name);
    match replay_recorded(replay, query_executor_factory, dispatch, tenant, lease).await {
        Ok(outcome) => settle(executor, source, ref_key, function, outcome).await,
        Err(reason) => {
            // Nothing left to run, and sweeping it forever would only repeat this line.
            // Terminal, and said loudly.
            tracing::warn!(
                function = %function,
                %reason,
                "function dispatch replay cannot run; recorded as dead-lettered"
            );
            settle_as(
                executor,
                source,
                ref_key,
                function,
                &DispatchSettlement::DeadLettered(reason),
            )
            .await;
        },
    }
}

/// One sweep over every executor `source` serves. Returns how many dispatches it claimed.
pub(crate) async fn sweep_once(
    source: &ExecutorSource,
    replay: &Replay,
    settings: LedgerSettings,
) -> usize {
    let factory = make_query_executor_factory(source.clone());
    let mut claimed = 0;
    for (tenant, executor) in sweep_executors(source) {
        match sweep_executor(&executor, tenant.as_deref(), replay, Some(&factory), settings).await {
            Ok(n) => claimed += n,
            Err(error) => tracing::warn!(
                %error,
                tenant = tenant.as_deref().unwrap_or(""),
                "function dispatch sweep failed; retrying next interval"
            ),
        }
    }
    claimed
}

/// Sweep once now (the startup scan), then every `settings.sweep_interval`, forever.
///
/// Run on the server's task set, so graceful shutdown stops it; a dispatch it leaves
/// unsettled is swept again after the next start.
pub async fn run_sweeper(source: ExecutorSource, replay: Replay, settings: LedgerSettings) {
    loop {
        sweep_once(&source, &replay, settings).await;
        tokio::time::sleep(settings.sweep_interval).await;
    }
}

// The replayed caller is resolved again, which is built only with `auth`.
#[cfg(all(test, feature = "auth"))]
mod tests;
