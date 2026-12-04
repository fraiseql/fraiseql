//! The email [`IngestSink`] — the durable, transactional half of email ingress.
//!
//! The generic source envelope ([`fraiseql_functions::run_source_once`]) hands each
//! polled batch here. In one transaction this emits every message onto the durable
//! spine (dedup by `Message-ID`) and advances the cursor — atomically, so a crash
//! leaves writes and watermark consistent. Once committed, it runs
//! the email-specific post-ingest work for each *genuinely new* message: delivery
//! correlation (bounces / challenges → send-status / suppression) first — it is not
//! idempotent, so a redelivery must not re-run it — then the `after:ingest:email`
//! function dispatch.

use std::sync::Arc;

use fraiseql_error::{FraiseQLError, Result};
use fraiseql_functions::{InboundMessage, IngestSink, PullBatch};
use fraiseql_observers::{CursorSnapshot, PostgresSourceCursorStore};
use sqlx::PgPool;
use tracing::warn;

use super::tracking::SendCorrelator;
use crate::{
    inbound::{
        dispatch_ledger::record_pending_in_tx,
        spine::{Emitted, emit_in_tx},
    },
    routes::after_mutation::{plan_after_ingest_dispatch, spawn_after_ingest},
    subsystems::BeforeMutationHooks,
};

mod dispatched;
#[cfg(test)]
mod tests;

/// The durable email ingest sink for one mailbox.
pub struct EmailIngestSink {
    /// Stable mailbox identity — for log context.
    mailbox_key:              String,
    /// Pool the ingest transaction is opened on.
    pool:                     PgPool,
    /// The generic cursor store (advanced in the ingest transaction).
    cursor_store:             PostgresSourceCursorStore,
    /// Function-dispatch hooks; `None` ingests without firing `after:ingest`.
    hooks:                    Option<Arc<BeforeMutationHooks>>,
    /// The `fraiseql_query` bridge builder (#594) for `after:ingest` functions —
    /// the request-path executor factory. `None` → an after:ingest function's
    /// `fraiseql_query` fails loud (pre-#594 behavior).
    query_executor_factory:   Option<crate::routes::after_mutation::QueryExecutorFactory>,
    /// Delivery-feedback correlator; `None` ingests without correlating inbound
    /// bounces / challenges / replies to their send.
    correlator:               Option<Arc<dyn SendCorrelator>>,
    /// The recipient address-hash key for suppression writes (needs the server HMAC
    /// secret); `None` transitions status without writing suppressions.
    address_hash_key:         Option<Arc<[u8]>>,
    /// The per-recipient unanswered-challenge suppression threshold (`N`).
    challenge_suppress_after: u32,
    /// The lease a recorded `after:ingest` dispatch takes before the sweep may run it again
    /// (#1175).
    dispatch_lease:           std::time::Duration,
    /// The post-commit dispatch tasks spawned so far: detached outside tests, kept for a
    /// test to await in one.
    dispatched:               dispatched::DispatchedTasks,
}

impl EmailIngestSink {
    /// Assemble a sink from a pool and its resolved collaborators.
    #[must_use]
    // Reason: a sink's fixed collaborators; a params struct would relocate them without
    // reducing coupling (mirrors the poller/cron constructors).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mailbox_key: impl Into<String>,
        pool: PgPool,
        hooks: Option<Arc<BeforeMutationHooks>>,
        query_executor_factory: Option<crate::routes::after_mutation::QueryExecutorFactory>,
        correlator: Option<Arc<dyn SendCorrelator>>,
        address_hash_key: Option<Arc<[u8]>>,
        challenge_suppress_after: u32,
    ) -> Self {
        Self {
            mailbox_key: mailbox_key.into(),
            cursor_store: PostgresSourceCursorStore::new(pool.clone()),
            pool,
            hooks,
            query_executor_factory,
            correlator,
            address_hash_key,
            challenge_suppress_after,
            dispatch_lease: crate::inbound::dispatch_ledger::LedgerSettings::default().lease,
            dispatched: dispatched::DispatchedTasks::new(),
        }
    }

    /// Take the post-commit dispatch tasks spawned since the last call, so a test can wait
    /// for them to settle rather than poll for it.
    #[cfg(test)]
    pub(crate) fn take_dispatched(&self) -> Vec<tokio::task::JoinHandle<()>> {
        self.dispatched.take()
    }

    /// The lease a recorded `after:ingest` dispatch takes before the sweep may run it again
    /// (#1175).
    #[must_use]
    pub const fn with_dispatch_lease(mut self, lease: std::time::Duration) -> Self {
        self.dispatch_lease = lease;
        self
    }

    /// The `after:ingest:email` functions `message` triggers.
    fn functions_for(&self, message: &InboundMessage) -> Vec<String> {
        self.hooks.as_ref().map_or_else(Vec::new, |hooks| {
            plan_after_ingest_dispatch(hooks, message)
                .into_iter()
                .map(|plan| plan.module.name)
                .collect()
        })
    }

    /// The attached `fraiseql_query` bridge factory, if any (test observability for
    /// the #594 after:ingest wiring; the dispatch path reads the field directly).
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn query_executor_factory(
        &self,
    ) -> Option<&crate::routes::after_mutation::QueryExecutorFactory> {
        self.query_executor_factory.as_ref()
    }

    /// Correlate an inbound bounce / challenge / reply back to its send.
    ///
    /// Best-effort: a correlation failure is logged, not propagated — the message
    /// is already ingested, and a redelivery would be deduplicated by the spine, so
    /// it would never re-correlate. A no-op when no correlator is wired.
    async fn correlate(&self, message: &InboundMessage) {
        let Some(correlator) = self.correlator.as_ref() else {
            return;
        };
        let result = super::correlation::correlate(
            correlator.as_ref(),
            self.address_hash_key.as_deref(),
            self.challenge_suppress_after,
            fraiseql_time::Timestamp::now(),
            message,
        )
        .await;
        if let Err(error) = result {
            warn!(
                mailbox = %self.mailbox_key,
                %error,
                "delivery correlation failed; send-status left unchanged"
            );
        }
    }

    /// Fire the `after:ingest:email` functions for the persisted message `id`, settling
    /// each one's ledger row when it ends (#1175). Returns the spawned tasks.
    fn dispatch(
        &self,
        id: uuid::Uuid,
        message: &InboundMessage,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let Some(ref hooks) = self.hooks else {
            return Vec::new();
        };
        let plans = plan_after_ingest_dispatch(hooks, message);
        if plans.is_empty() {
            return Vec::new();
        }
        // #594: after:ingest functions write back under their `run_as` ceiling via
        // the request-path executor factory threaded onto the sink at mount time.
        spawn_after_ingest(
            hooks,
            id,
            plans,
            self.query_executor_factory.as_ref(),
            &self.pool,
            self.dispatch_lease,
        )
    }
}

impl IngestSink for EmailIngestSink {
    async fn ingest(
        &self,
        source_name: &str,
        batch: PullBatch,
        from: &CursorSnapshot,
    ) -> Result<bool> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| FraiseQLError::database(format!("email ingest begin: {error}")))?;

        // Emit every message onto the spine; collect the genuinely-new ones for
        // post-commit correlation + dispatch (a redelivery is deduped and skipped). Each new
        // one's `after:ingest` dispatches are recorded in the ledger in this transaction, so
        // a crash after the commit leaves them for the sweep (#1175).
        let mut fresh: Vec<(uuid::Uuid, InboundMessage)> = Vec::new();
        for message in &batch.messages {
            if let Emitted::New(id) = emit_in_tx(&mut tx, message, None).await? {
                record_pending_in_tx(
                    &mut tx,
                    id,
                    &self.functions_for(message),
                    self.dispatch_lease,
                )
                .await?;
                fresh.push((id, message.clone()));
            }
        }

        // Advance the cursor in the same transaction (atomic with the emits).
        let advanced = self
            .cursor_store
            .advance_in_tx(&mut tx, source_name, from, batch.next_cursor)
            .await
            .map_err(|error| FraiseQLError::database(format!("email cursor advance: {error}")))?;

        if !advanced {
            // Another replica moved the cursor on across a lease-boundary race:
            // roll back rather than double-ingest.
            if let Err(error) = tx.rollback().await {
                warn!(mailbox = %self.mailbox_key, %error, "email ingest cursor-race rollback failed");
            }
            return Ok(false);
        }

        tx.commit()
            .await
            .map_err(|error| FraiseQLError::database(format!("email ingest commit: {error}")))?;

        // Post-commit, per genuinely-new message: correlate first (not idempotent),
        // then dispatch the app `after:ingest:email` functions.
        for (id, message) in &fresh {
            self.correlate(message).await;
            self.dispatched.keep(self.dispatch(*id, message));
        }
        Ok(true)
    }
}
