#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![warn(clippy::all)]
#![warn(clippy::pedantic)]

//! FraiseQL Observer System - Post-Mutation Side Effects
//!
//! This crate implements the observer pattern for FraiseQL, allowing applications
//! to define side effects that execute after database mutations (INSERT, UPDATE, DELETE).
//!
//! # Architecture
//!
//! The observer system is built on PostgreSQL LISTEN/NOTIFY:
//!
//! ```text
//! Database mutation (INSERT/UPDATE/DELETE)
//!     ↓
//! Row appended to core.tb_entity_change_log (the outbox)
//!     ↓
//! ChangeLogListener polls it, anti-joining the dispatch ledger
//!     ↓
//! Each dispatched batch recorded, so nothing is replayed or skipped
//!     ↓
//! ObserverExecutor processes in parallel worker pool
//!     ├─ Condition evaluation (skip if condition false)
//!     ├─ Action execution (webhook, email, Slack, etc.)
//!     ├─ Retry logic (exponential/linear/fixed backoff)
//!     └─ Dead Letter Queue (failed actions for manual retry)
//! ```
//!
//! # Key Features
//!
//! - **Actions**: webhook, email, Slack and cache invalidation; SMS, push and search are rejected
//!   at config load as unsupported (H24), their real transports being #428.
//! - **Conditions**: DSL for conditional action execution (e.g., `field_changed_to('status',
//!   'shipped') && total > 100`; `field_changed*` requires the producing mutation to set
//!   `changelog_pre_image = true`)
//! - **Reliability**: Retry logic with exponential/linear/fixed backoff
//! - **Dead Letter Queue**: Failed actions stored for manual retry
//! - **Backpressure**: Configurable overflow policies (drop, block, drop-oldest)
//! - **Observable**: `tracing` events, Prometheus metrics
//! - **Testable**: All external dependencies abstracted as traits with mock implementations

#![allow(clippy::panic)] // Reason: test code, panics acceptable
pub mod actions;
pub mod cache;
#[cfg(feature = "checkpoint")]
pub mod checkpoint;
pub mod condition;
pub mod config;
pub mod dispatch;
pub mod insecure_guard;

pub mod error;
pub mod event;
pub mod executor;
pub mod listener;
pub mod matcher;
#[cfg(feature = "metrics")]
pub mod metrics;
pub mod migrations;
pub mod resilience;
pub mod source;
pub(crate) mod ssrf;
pub mod traits;
pub mod transport;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

#[cfg(test)]
mod ssrf_test_env;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod url_credentials_tests;

// Re-export common types at crate level
pub use actions::{
    ActionExecutionResult, EmailAction, SlackAction, WebhookAction, body_template_placeholders,
    is_secret_header_name,
};
#[cfg(feature = "caching")]
pub use cache::redis::{RedisCacheBackend, RedisCacheInvalidator};
pub use cache::{CacheBackend, CacheStats, CachedActionResult};
#[cfg(feature = "checkpoint")]
pub use checkpoint::{
    CheckpointState, CheckpointStore, InMemoryCheckpointStore, PostgresCheckpointStore,
};
pub use condition::{ConditionAst, ConditionParser, FieldRead};
pub use config::{
    ActionConfig, BackoffStrategy, EmailSmtpConfig, FailurePolicy, ObserverDefinition, RedisConfig,
    RetryConfig, SmtpTlsMode,
};
pub use dispatch::{
    DispatchPolicy, DispatchSource, FunctionDispatchRecord, RetryDecision, RetryStop,
    derive_address_hash_key, derive_idempotency_subkey, derive_idempotency_token, hash_address,
    run_with_retry, run_with_retry_until,
};
pub use error::{ObserverError, ObserverErrorCode, Result};
pub use event::{CAPTURED_WRITE_MARKER, EntityEvent, EventKind, FieldChanges};
pub use executor::{ActionExecutionDetail, ExecutionSummary, ObserverExecutor};
/// The `futures` this crate's public API is built against (#1198).
pub use futures;
pub use listener::{ChangeLogEntry, ChangeLogListener, ChangeLogListenerConfig, CheckpointLease};
pub use matcher::EventMatcher;
#[cfg(feature = "metrics")]
pub use metrics::MetricsRegistry;
#[cfg(feature = "metrics")]
pub use metrics::handler::metrics_handler;
/// The `parking_lot` this crate's public API is built against (#1198).
pub use parking_lot;
/// The `prometheus` this crate's public API is built against (#1198).
#[cfg(feature = "metrics")]
pub use prometheus;
/// The `redis` this crate's public API is built against (#1198).
#[cfg(any(feature = "caching", feature = "redis-lease"))]
pub use redis;
pub use resilience::{
    CircuitBreaker, CircuitBreakerConfig, CircuitState, DegradationLevel, GracefulDegradation,
    PerEndpointCircuitBreaker, ResilienceStrategy, ResilientExecutor,
};
/// The `serde_json` this crate's public API is built against (#1198).
pub use serde_json;
pub use source::{
    CursorSnapshot, LeaseGuardedRunner, PostgresSourceCursorStore, RunOutcome, SourceCursorStore,
    lock_id,
};
/// The `sqlx` this crate's public API is built against (#1198).
pub use sqlx;
pub use traits::{
    ActionExecutor, ActionResult, ConditionEvaluator, DeadLetterQueue, DlqItem, EventSource,
    TemplateRenderer,
};
pub use transport::{
    AckedEventStream, Acker, EventFilter, EventStream, EventTransport, HealthStatus,
    InMemoryTransport, PostgresNotifyTransport, TenantScope, TransportHealth, TransportType,
    progress_ack_failures,
};
/// The `uuid` this crate's public API is built against (#1198).
pub use uuid;

#[cfg(test)]
mod integration_tests;

#[cfg(test)]
mod e2e_tests;
