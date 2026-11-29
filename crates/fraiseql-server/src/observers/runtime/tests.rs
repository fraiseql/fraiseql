//! Tests for the in-memory DLQ cap (#343), retry-failure lifecycle (#343), and
//! the atomic claim primitive (#344).
#![allow(clippy::unwrap_used)] // Reason: test code; lock/await failures should panic to surface bugs.

use std::{
    collections::HashMap,
    sync::{Arc, Barrier},
};

use fraiseql_observers::{ActionConfig, DeadLetterQueue, DlqItem, EntityEvent, EventKind};
use uuid::Uuid;

use super::InMemoryDlq;

fn test_event() -> EntityEvent {
    EntityEvent::new(
        EventKind::Created,
        "TestEntity".to_string(),
        Uuid::new_v4(),
        serde_json::json!({}),
    )
}

fn test_action() -> ActionConfig {
    ActionConfig::Webhook {
        url:                Some("http://localhost/hook".to_string()),
        url_env:            None,
        method:             None,
        headers:            HashMap::new(),
        body_template:      None,
        signing_secret:     None,
        signing_secret_env: None,
        headers_env:        std::collections::HashMap::new(),
    }
}

async fn push(dlq: &InMemoryDlq) -> Uuid {
    dlq.push(test_event(), test_action(), "boom".to_string()).await.unwrap()
}

// ── cap (drop-newest) ───────────────────────────────────────────────────────

#[tokio::test]
async fn unbounded_dlq_grows_without_limit() {
    let dlq = InMemoryDlq::new_with_max(None);
    for _ in 0..5 {
        push(&dlq).await;
    }
    assert_eq!(dlq.count(), 5);
    assert_eq!(dlq.overflow_count(), 0);
}

#[tokio::test]
async fn capped_dlq_drops_newest_at_capacity() {
    let dlq = InMemoryDlq::new_with_max(Some(2));

    let first = push(&dlq).await;
    let second = push(&dlq).await;
    // Third push is at capacity → dropped (drop-newest): the first two remain.
    push(&dlq).await;

    assert_eq!(dlq.count(), 2, "cap should hold the queue at 2 entries");
    assert_eq!(dlq.overflow_count(), 1, "the dropped entry should bump the overflow counter");

    let ids: Vec<Uuid> = dlq.list_all().into_iter().map(|i| i.id).collect();
    assert!(
        ids.contains(&first) && ids.contains(&second),
        "the first two entries are retained"
    );
}

// ── mark_retry_failed keeps the item ────────────────────────────────────────

#[tokio::test]
async fn mark_retry_failed_keeps_item_and_records_failure() {
    let dlq = InMemoryDlq::new_with_max(None);
    let id = push(&dlq).await;

    dlq.mark_retry_failed(id, "second failure").await.unwrap();

    let item = dlq.get(id).expect("item must still be present after a failed retry");
    assert_eq!(item.attempts, 1, "attempts should be incremented");
    assert_eq!(item.error_message, "second failure", "error_message should be updated");
    assert_eq!(dlq.count(), 1);
}

#[tokio::test]
async fn mark_success_removes_item() {
    let dlq = InMemoryDlq::new_with_max(None);
    let id = push(&dlq).await;

    dlq.mark_success(id).await.unwrap();

    assert!(dlq.get(id).is_none(), "a succeeded item should be removed");
    assert_eq!(dlq.count(), 0);
}

// ── #344: atomic claim ──────────────────────────────────────────────────────

#[tokio::test]
async fn try_claim_removes_and_is_idempotent() {
    let dlq = InMemoryDlq::new_with_max(None);
    let id = push(&dlq).await;

    assert!(dlq.try_claim(id).is_some(), "first claim returns the item");
    assert_eq!(dlq.count(), 0, "claim removes the item");
    assert!(dlq.try_claim(id).is_none(), "second claim finds nothing");
}

#[tokio::test]
async fn try_claim_is_atomic_under_concurrency() {
    // Push one item, then race N claimers: exactly one must win. This is the
    // exactly-once gate the retry handlers rely on (#344) — the old
    // get→process→remove path let every racer dispatch the action.
    let dlq = Arc::new(InMemoryDlq::new_with_max(None));
    let id = push(&dlq).await;

    let n = 8;
    let barrier = Arc::new(Barrier::new(n));
    // Spawn ALL threads before joining any — collecting here is intentional so
    // the claimers actually race rather than run serially.
    #[allow(clippy::needless_collect)] // Reason: must spawn all before joining; see comment above.
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let dlq = Arc::clone(&dlq);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                dlq.try_claim(id).is_some()
            })
        })
        .collect();

    let winners = handles.into_iter().map(|h| h.join().unwrap()).filter(|&won| won).count();
    assert_eq!(winners, 1, "exactly one of {n} concurrent claimers should win");
    assert_eq!(dlq.count(), 0);
}

#[tokio::test]
async fn reinsert_bypasses_the_cap() {
    let dlq = InMemoryDlq::new_with_max(Some(1));
    push(&dlq).await; // fills to cap

    // A claimed item whose retry failed must be restored even when the DLQ
    // refilled to capacity during the claim — never silently dropped (#343/#344).
    let claimed = DlqItem {
        id:            Uuid::new_v4(),
        event:         test_event(),
        action:        test_action(),
        error_message: "retry failed".to_string(),
        attempts:      1,
    };
    dlq.reinsert(claimed);

    assert_eq!(dlq.count(), 2, "reinsert must bypass the cap");
    assert_eq!(dlq.overflow_count(), 0, "reinsert is not an overflow");
}

// ── Function-dispatch DLQ ───────────────────────────────────────────────────

mod function_dlq {
    use fraiseql_observers::{DeadLetterQueue, DispatchSource, FunctionDispatchRecord};

    use super::InMemoryDlq;

    fn record(error: &str) -> FunctionDispatchRecord {
        FunctionDispatchRecord::new(
            DispatchSource::AfterMutation,
            "onUserCreated",
            "after:mutation:onUserCreated",
            "0123456789abcdef0123456789abcdef",
            serde_json::json!({ "event_kind": "insert", "new": { "id": "u1" } }),
            error,
            3,
        )
    }

    #[tokio::test]
    async fn exhausted_dispatch_lands_one_row() {
        // A permanently-failing function dispatch that exhausted its retries
        // lands exactly one inspectable DLQ row.
        let dlq = InMemoryDlq::new_with_max(None);

        let id = dlq.push_function(record("upstream 503")).await.unwrap();

        assert_eq!(dlq.function_count(), 1, "one function DLQ row after exhaustion");
        let pending = dlq.get_pending_functions(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
        assert_eq!(pending[0].function_name, "onUserCreated");
        assert_eq!(pending[0].attempts, 3);
        assert_eq!(pending[0].error_message, "upstream 503");
    }

    #[tokio::test]
    async fn function_and_observer_entries_are_separate() {
        // The two collections share one store but are counted independently, so a
        // function failure never masks an observer failure or vice versa.
        let dlq = InMemoryDlq::new_with_max(None);

        super::push(&dlq).await; // observer-action failure
        dlq.push_function(record("boom")).await.unwrap();

        assert_eq!(dlq.count(), 1, "observer entries counted separately");
        assert_eq!(dlq.function_count(), 1, "function entries counted separately");
    }

    // #598: the *in-memory* function DLQ is non-durable by design — a dead-lettered
    // dispatch does not survive a restart (constructing a fresh store models a
    // process restart; there is no persistence layer to reload from). This remains a
    // true characterization of the memory store and documents *why* the durable
    // option exists. The Postgres-backed store is the durable counterpart, and its
    // survival is proven in
    // `observers::pg_function_dlq::tests::dead_lettered_dispatch_survives_a_restart`
    // (the #598 flip). `[functions] dlq_store = "postgres"` selects it in production.
    #[tokio::test]
    async fn in_memory_dlq_loses_function_entries_on_restart() {
        // Dead-letter one dispatch.
        let dlq = InMemoryDlq::new_with_max(None);
        dlq.push_function(record("upstream 503")).await.unwrap();
        assert_eq!(dlq.function_count(), 1, "entry present before restart");

        // "Restart": the old store is dropped, a new one is constructed. The only
        // store implementation is in-memory, so the entry is gone — there is no
        // durable table to reload from.
        drop(dlq);
        let after_restart = InMemoryDlq::new_with_max(None);
        assert_eq!(
            after_restart.function_count(),
            0,
            "M-598: the in-memory DLQ loses dead-lettered function dispatches on restart — \
             phase 07's Postgres-backed store must make this survive."
        );
    }

    #[tokio::test]
    async fn capped_function_dlq_drops_newest() {
        let dlq = InMemoryDlq::new_with_max(Some(2));

        dlq.push_function(record("e1")).await.unwrap();
        dlq.push_function(record("e2")).await.unwrap();
        // Third is at capacity → dropped (drop-newest), mirroring `push`.
        dlq.push_function(record("e3")).await.unwrap();

        assert_eq!(dlq.function_count(), 2, "cap holds the function queue at 2");
        assert_eq!(dlq.overflow_count(), 1, "the dropped entry bumps the overflow counter");
    }
}

// ── Listener selection seam (#350) ──────────────────────────────────────────

mod listener_selection {
    use fraiseql_observers::config::TransportKind;

    use super::super::{ListenerSelection, listener_selection};

    #[test]
    fn postgres_uses_the_change_log_listener() {
        assert_eq!(
            listener_selection(TransportKind::Postgres),
            ListenerSelection::PostgresChangeLog,
        );
    }

    #[test]
    fn nats_uses_the_transport_stream_not_the_pg_listener() {
        // The whole point of #350: a NATS selection must NOT fall through to the
        // PostgreSQL listener.
        assert_eq!(listener_selection(TransportKind::Nats), ListenerSelection::TransportStream,);
    }

    #[test]
    fn in_memory_uses_the_transport_stream() {
        assert_eq!(listener_selection(TransportKind::InMemory), ListenerSelection::TransportStream,);
    }
}

// ── Transport boot-fatality predicate (#350) ────────────────────────────────

mod transport_requires_broker {
    use fraiseql_observers::config::TransportKind;

    use super::super::{ObserverRuntime, ObserverRuntimeConfig};

    fn runtime_with(kind: TransportKind) -> ObserverRuntime {
        // A lazy pool never connects, so this needs no database.
        let pool = sqlx::PgPool::connect_lazy("postgres://u:u@127.0.0.1:1/db")
            .expect("lazy pool construction does not connect");
        let mut config = ObserverRuntimeConfig::new(pool);
        config.transport.transport = kind;
        ObserverRuntime::new(config)
    }

    #[tokio::test]
    async fn postgres_start_failure_is_not_boot_fatal() {
        // The default transport keeps the resilient log-and-continue behaviour.
        assert!(!runtime_with(TransportKind::Postgres).transport_requires_broker());
    }

    #[tokio::test]
    async fn nats_start_failure_is_boot_fatal() {
        // A broker-backed transport must take the server down in production if it
        // cannot start, never silently come up on PostgreSQL (#350).
        assert!(runtime_with(TransportKind::Nats).transport_requires_broker());
    }
}

// ── NATS-cannot-run boot gate (#350 acceptance) ─────────────────────────────

// `start()` reads the database before it builds a transport (the stranded-tables check),
// so the gate runs over a reachable PostgreSQL:
// `tests/observer_runtime_integration_test.rs`,
// `test_a_nats_transport_that_cannot_run_fails_start_with_no_pg_fallback`.

/// `truncate_log_payload` (#468): small payloads pass through, oversized ones
/// become a bounded marker.
mod log_payload_truncation {
    use super::super::{MAX_LOG_PAYLOAD_BYTES, truncate_log_payload};

    #[test]
    fn small_payload_is_passed_through_unchanged() {
        let data = serde_json::json!({"id": "abc", "status": "new"});
        assert_eq!(truncate_log_payload(&data), data);
    }

    #[test]
    fn oversized_payload_is_replaced_with_a_size_marker() {
        // A string value comfortably larger than the cap.
        let big = "x".repeat(MAX_LOG_PAYLOAD_BYTES + 1_024);
        let data = serde_json::json!({ "blob": big });

        let out = truncate_log_payload(&data);
        assert_eq!(out["_truncated"], serde_json::Value::Bool(true));
        let recorded = out["_original_size_bytes"].as_u64().unwrap();
        assert!(
            recorded > u64::try_from(MAX_LOG_PAYLOAD_BYTES).unwrap(),
            "marker must record the original (oversized) byte length"
        );
        // The original (large) content must not be persisted verbatim.
        assert!(out.get("blob").is_none());
    }
}

/// #773: the subscription forward site must never fabricate subscriber-visible
/// events from non-change rows. `EventKind::Custom` — how a Debezium `'r'`
/// (snapshot/read/no-op) change-log row surfaces here — maps to `None` and is
/// filtered before the `EventBridge`; the three real changes map 1:1. The match
/// inside `subscription_operation_for` is exhaustive over the closed `EventKind`,
/// so an unmapped variant is a compile error, not a runtime default.
mod subscription_forwarding {
    use fraiseql_core::runtime::subscription::SubscriptionOperation;
    use fraiseql_observers::EventKind;

    use super::super::subscription_operation_for;

    #[test]
    fn custom_events_are_not_forwarded_to_subscribers() {
        assert_eq!(
            subscription_operation_for(EventKind::Custom),
            None,
            "a snapshot/read/no-op row must never become a subscriber-visible event (#773)"
        );
    }

    #[test]
    fn real_changes_map_one_to_one() {
        assert_eq!(
            subscription_operation_for(EventKind::Created),
            Some(SubscriptionOperation::Create)
        );
        assert_eq!(
            subscription_operation_for(EventKind::Updated),
            Some(SubscriptionOperation::Update)
        );
        assert_eq!(
            subscription_operation_for(EventKind::Deleted),
            Some(SubscriptionOperation::Delete)
        );
    }
}

/// #772: the change-log → `EventBridge` seam must not silently lose events under
/// backpressure. The forward is a bounded, awaited send: a full channel makes the
/// producer wait (upstream backpressure against the durable change log) instead of
/// dropping the event for every subscriber with only a `warn!`.
mod bridge_backpressure {
    use std::sync::Arc;

    use fraiseql_core::{
        runtime::subscription::{SubscriptionManager, SubscriptionOperation},
        schema::{
            CompiledSchema, FieldDefinition, FieldType, SubscriptionDefinition, TypeDefinition,
        },
    };

    use super::super::forward_to_bridge;
    use crate::subscriptions::{EntityEvent, EventBridge, EventBridgeConfig};

    /// A burst far beyond the bridge channel capacity: every event must reach the
    /// subscriber. On a current-thread runtime the producer loop gets no yield
    /// points unless the send awaits, so the old `try_send` deterministically
    /// dropped everything past the channel capacity.
    #[tokio::test]
    async fn burst_beyond_bridge_capacity_loses_no_events() {
        const BURST: usize = 200;

        let mut schema = CompiledSchema::new();
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields = vec![FieldDefinition::new("id", FieldType::Id)];
        schema.types.push(order);
        schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
        schema.build_indexes();
        let executor = fraiseql_core::runtime::Executor::new(
            schema.clone(),
            Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
        );
        let document = fraiseql_core::graphql::parse_query("subscription { orderChanged { id } }")
            .expect("the subscription parses");
        let plan = executor.plan_subscription(&document, None, None).expect("planned");
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
        manager
            .subscribe_planned(
                Arc::new(plan),
                serde_json::json!({}),
                serde_json::json!({}),
                "conn-1",
                vec![],
            )
            .expect("subscribe");
        let mut rx = manager.receiver();

        let bridge = EventBridge::new(
            Arc::clone(&manager),
            EventBridgeConfig::new().with_channel_capacity(2),
        );
        let sender = bridge.sender();
        let handle = bridge.spawn();

        for i in 0..BURST {
            let event = EntityEvent::new(
                "Order",
                format!("order_{i}"),
                SubscriptionOperation::Create,
                serde_json::json!({"id": format!("order_{i}")}),
            );
            forward_to_bridge(&sender, event, &format!("evt-{i}")).await;
        }

        let mut delivered = 0_usize;
        while delivered < BURST {
            match tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
                Ok(result) => {
                    let _payload = result.expect("broadcast receiver must stay healthy");
                    delivered += 1;
                },
                Err(_) => break, // no more events coming
            }
        }

        assert_eq!(
            delivered, BURST,
            "every event in the burst must reach the subscriber — a full bridge channel \
             must apply backpressure, never silently drop (#772)"
        );

        handle.abort();
    }
}

/// #932: every status this runtime writes into `tb_observer_log` must be one the
/// shipped `ck_observer_log_status` CHECK accepts. It emitted `"error"`, which
/// the constraint has never permitted, so the INSERT was rejected and the audit
/// row disappeared behind a `warn!` — precisely when a delivery is failing and
/// the record is what an operator needs.
#[test]
fn observer_log_statuses_are_accepted_by_the_shipped_check() {
    use fraiseql_observers::migrations::OBSERVER_LOG_STATUSES;

    for status in [
        super::OBSERVER_LOG_STATUS_SUCCESS,
        super::OBSERVER_LOG_STATUS_FAILED,
    ] {
        assert!(
            OBSERVER_LOG_STATUSES.contains(&status),
            "the runtime writes tb_observer_log.status = {status:?}, which migration 06's \
             ck_observer_log_status rejects (accepts: {OBSERVER_LOG_STATUSES:?}) — the row \
             is silently dropped"
        );
    }
}

// ── the retry policy a stored row gives the runtime ─────────────────────────

fn stored_observer(retry_config: serde_json::Value) -> super::Observer {
    super::Observer {
        pk_observer: 1,
        id: Uuid::new_v4(),
        name: "order_created".to_string(),
        description: None,
        entity_type: Some("Order".to_string()),
        event_type: Some("INSERT".to_string()),
        condition_expression: None,
        actions: serde_json::json!([{ "type": "webhook", "url": "https://hooks.test/order" }]),
        enabled: true,
        priority: 100,
        retry_config,
        timeout_ms: 30_000,
        fk_customer_org: None,
        created_at: fraiseql_time::Timestamp::now(),
        updated_at: fraiseql_time::Timestamp::now(),
        created_by: None,
        updated_by: None,
        deleted_at: None,
        managed_by: None,
    }
}

fn retry_of(retry_config: serde_json::Value) -> fraiseql_observers::RetryConfig {
    super::ObserverRuntime::convert_observer(&stored_observer(retry_config))
        .expect("the stored observer converts")
        .retry
}

/// The policy the server stores when none is given, which is the column's default, is
/// one the runtime reads, and reads as its own.
#[test]
fn the_policy_the_server_stores_by_default_is_the_one_the_runtime_runs() {
    let stored = serde_json::to_value(crate::observers::RetryConfig::default()).unwrap();

    let read = super::stored_retry(&stored).expect("the runtime reads the stored default");

    assert_eq!(read, fraiseql_observers::RetryConfig::default());
    assert_eq!(retry_of(stored), read);
}

/// A document the runtime refuses is refused by the reader, and the observer then runs on
/// the runtime's default. The default being the stored policy, the outcome alone would not
/// tell a refused document from a read one: the reader's own answer does.
#[test]
fn a_retry_document_the_runtime_refuses_runs_on_the_runtimes_fallback() {
    let refused = serde_json::json!({
        "max_attempts": 7, "backoff": "fixed", "initial_delay_ms": 250
    });

    assert!(
        super::stored_retry(&refused).is_err(),
        "`backoff` is not a key the runtime reads"
    );
    assert_eq!(retry_of(refused), fraiseql_observers::RetryConfig::default());
}

const RETRY_FIELDS: [&str; 4] = [
    "max_attempts",
    "backoff_strategy",
    "initial_delay_ms",
    "max_delay_ms",
];

/// A policy that leaves a field out means the same to the server that stores it and to the
/// runtime that runs it. Each field is left out in turn: the server fills it in when it
/// stores the document, the runtime when it reads a document stored without it.
#[test]
fn a_field_left_out_of_a_policy_takes_one_value_stored_or_read() {
    let whole = serde_json::json!({
        "max_attempts": 7, "backoff_strategy": "fixed",
        "initial_delay_ms": 250, "max_delay_ms": 9000
    });

    for left_out in RETRY_FIELDS {
        let mut partial = whole.clone();
        partial.as_object_mut().unwrap().remove(left_out);

        let as_the_server_stores_it = serde_json::to_value(
            serde_json::from_value::<crate::observers::RetryConfig>(partial.clone()).unwrap(),
        )
        .unwrap();

        assert_eq!(
            retry_of(partial),
            retry_of(as_the_server_stores_it),
            "`{left_out}` left out of the policy"
        );
    }
}

/// The compiled schema's default policy is the runtime's. `fraiseql-core` cannot name the
/// runtime's values (the observers crate is not one of its dependencies), so it states its
/// own, and this is where the two are held equal.
#[test]
fn the_compiled_schemas_default_policy_is_the_runtimes() {
    let compiled = serde_json::to_value(fraiseql_core::schema::RetryConfig::default()).unwrap();

    let read = super::stored_retry(&compiled).expect("the runtime reads the compiled default");

    assert_eq!(read, fraiseql_observers::RetryConfig::default());
}

/// #2123: the bridge event says whether the change was a captured write, from the marker
/// the capture trigger stamps. A live event and a replayed one both become bridge events
/// here, so the subscriber's plan is told the same of each.
#[test]
fn a_bridge_event_is_captured_exactly_when_the_trigger_marked_the_row() {
    let mut event = test_event();
    assert!(!super::bridge_event_for(&event).unwrap().captured, "an executor-written row");

    event.cdc_source = Some(fraiseql_observers::CAPTURED_WRITE_MARKER.to_string());
    assert!(super::bridge_event_for(&event).unwrap().captured, "the trigger's marker");

    event.cdc_source = Some("debezium".to_string());
    assert!(!super::bridge_event_for(&event).unwrap().captured, "another source's marker");
}

/// The `after:capture` dispatch keys on the marker the server spells out for builds with no
/// observer runtime; it is the one the observer events are read against.
#[test]
fn the_capture_dispatch_reads_the_same_marker_as_the_observer_events() {
    assert_eq!(
        crate::routes::after_mutation::CAPTURED_WRITE_MARKER,
        fraiseql_observers::CAPTURED_WRITE_MARKER
    );
}

mod batch_size_bound {
    use super::super::{ObserverRuntime, ObserverRuntimeConfig};

    /// A runtime built outside the server's config loader is held to the same range.
    #[tokio::test]
    async fn a_batch_size_a_checkpoint_cannot_record_is_refused_at_start() {
        for size in [0, 10_001] {
            // A lazy pool never connects: the refusal comes before any database work.
            let pool = sqlx::PgPool::connect_lazy("postgres://u:u@127.0.0.1:1/db")
                .expect("lazy pool construction does not connect");
            let mut runtime =
                ObserverRuntime::new(ObserverRuntimeConfig::new(pool).with_batch_size(size));

            let err = runtime.start().await.expect_err("out of range");

            assert!(err.to_string().contains("batch_size"), "{size}: {err}");
            assert!(err.to_string().contains(&size.to_string()), "{size}: {err}");
            assert!(!runtime.is_running());
        }
    }
}

// ── A broker URL's credentials never reach a boot refusal or the boot log ─────
mod url_credentials {
    #![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
    #[cfg(feature = "observers-cache")]
    use std::collections::HashMap;

    #[cfg(any(feature = "observers-cache", feature = "observers-nats"))]
    const SECRET: &str = "pw-rt-5d24";

    #[cfg(feature = "observers-cache")]
    fn cache_observers() -> HashMap<String, fraiseql_observers::ObserverDefinition> {
        let observer = serde_json::from_value(serde_json::json!({
            "event_type": "INSERT",
            "entity": "Product",
            "actions": [{ "type": "cache", "key_pattern": "product:*", "action": "invalidate" }],
        }))
        .unwrap();
        HashMap::from([("cache-obs".to_string(), observer)])
    }

    #[cfg(feature = "observers-cache")]
    fn redis(url: String) -> fraiseql_observers::config::RedisConfig {
        fraiseql_observers::config::RedisConfig {
            url,
            connect_timeout_secs: 1,
            ..fraiseql_observers::config::RedisConfig::default()
        }
    }

    #[cfg(feature = "observers-cache")]
    #[tokio::test]
    async fn the_cache_backend_refusal_hides_the_password() {
        let Err(err) = super::super::connect_cache_invalidator(
            &cache_observers(),
            Some(&redis(format!("redis://default:{SECRET}@127.0.0.1:1"))),
        )
        .await
        else {
            panic!("nothing listens on port 1");
        };
        let text = err.to_string();
        assert!(text.contains("could not be reached"), "another refusal fired: {text}");
        assert!(!text.contains(SECRET), "the boot refusal wrote the Redis password: {text}");
    }

    #[cfg(feature = "observers-cache")]
    #[tokio::test]
    #[ignore = "requires Redis (REDIS_URL) — run with --ignored"]
    async fn the_cache_backend_mount_log_hides_the_password() {
        let url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let (captured, _guard) = crate::log_capture::capture();
        super::super::connect_cache_invalidator(
            &cache_observers(),
            Some(&redis(crate::log_capture::with_userinfo(&url, "default", SECRET))),
        )
        .await
        .expect("a nopass Redis accepts any password for `default`");
        let log = captured.text();
        assert!(
            log.contains("Mounted the Redis cache-invalidation transport"),
            "the mount log was not reached:\n{log}"
        );
        assert!(!log.contains(SECRET), "the mount log wrote the Redis password:\n{log}");
    }

    /// A local stand-in for a NATS server on a port the test owns: it accepts each
    /// connection and sends a NATS `INFO` line that asks for TLS, so a client that dials it
    /// gets as far as the TLS handshake a real server would start. Its address is the one
    /// the refusal below is for.
    #[cfg(feature = "observers-nats")]
    async fn nats_stand_in() -> std::net::SocketAddr {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let info = format!(
                    "INFO {{\"server_id\":\"stand-in\",\"version\":\"2.10.0\",\"proto\":1,\
                     \"host\":\"127.0.0.1\",\"port\":{},\"max_payload\":1048576,\
                     \"tls_required\":true}}\r\n",
                    addr.port()
                );
                let _ = socket.write_all(info.as_bytes()).await;
            }
        });
        addr
    }

    /// The transport is refused for its loopback address, before any dial, and the refusal
    /// names the host without the password. The address check reads the observers opt-in,
    /// so the build pins it and the posture markers off, under the lock: a sibling that
    /// sets the opt-in would otherwise let the client dial the stand-in, and a different
    /// refusal would answer. The process crypto provider is installed first, so a dial
    /// that does happen fails on the stand-in, not on a missing provider.
    #[cfg(feature = "observers-nats")]
    #[tokio::test]
    async fn a_loopback_nats_url_is_refused_by_address_and_the_refusal_hides_the_password() {
        use fraiseql_observers::config::TransportKind;

        use super::super::{ObserverRuntime, ObserverRuntimeConfig};

        let _ = async_nats::rustls::crypto::ring::default_provider().install_default();
        let addr = nats_stand_in().await;
        let pool = sqlx::PgPool::connect_lazy("postgres://u:u@127.0.0.1:1/db").unwrap();
        let mut config = ObserverRuntimeConfig::new(pool);
        config.transport.transport = TransportKind::Nats;
        config.transport.nats.url = format!("tls://bus:{SECRET}@{addr}");
        // The transport is built before anything touches the database.
        let err = Box::pin(temp_env::async_with_vars(
            [
                ("FRAISEQL_OBSERVERS_ALLOW_INSECURE", None::<&str>),
                ("FRAISEQL_ENV", None),
                ("FRAISEQL_PROFILE", None),
                ("KUBERNETES_SERVICE_HOST", None),
            ],
            ObserverRuntime::new(config).start_transport_stream(),
        ))
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("observer NATS transport failed")
                && text.contains("URL targets 127.0.0.1"),
            "the address refusal did not answer: {text}"
        );
        assert!(!text.contains(SECRET), "the refusal wrote the NATS password: {text}");
    }
}
