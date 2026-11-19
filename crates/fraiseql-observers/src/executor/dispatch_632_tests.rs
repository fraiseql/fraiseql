use std::sync::{Arc, Mutex};

use serde_json::json;
use uuid::Uuid;

use super::*;
use crate::event::EventKind;

fn test_event() -> EntityEvent {
    EntityEvent::new(
        EventKind::Updated,
        "Order".to_string(),
        Uuid::new_v4(),
        json!({"id": "order-1", "status": "shipped"}),
    )
}

/// A minimal collecting subscriber: the log line IS the `log` action's
/// effect, so the test must observe the emitted tracing event — asserting
/// only the returned `ActionResult` would re-create the fabricated-success
/// pattern this phase exists to kill.
#[derive(Clone)]
struct Collector {
    events: Arc<Mutex<Vec<(String, String)>>>, // (level, message)
}

impl tracing::Subscriber for Collector {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct MessageVisitor(Option<String>);
        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }
        if event.metadata().target() == "fraiseql_observers::action::log" {
            let mut visitor = MessageVisitor(None);
            event.record(&mut visitor);
            self.events
                .lock()
                .expect("collector lock")
                .push((event.metadata().level().to_string(), visitor.0.unwrap_or_default()));
        }
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn log_action_emits_a_rendered_structured_line() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let collector = Collector {
        events: Arc::clone(&events),
    };

    let result = fraiseql_test_support::tracing_capture::with_default(collector, || {
        dispatch_log("warn", "order {{ id }} is now {{ status }}", &test_event())
    });

    assert!(result.success, "log dispatch reports success");
    assert_eq!(result.action_type, "log");
    assert_eq!(result.message, "order order-1 is now shipped", "template must render");

    let captured = events.lock().expect("collector lock");
    assert_eq!(
        captured.len(),
        1,
        "#632: exactly one tracing event must actually be emitted — the line is the effect"
    );
    let (level, message) = &captured[0];
    assert_eq!(level, "WARN", "configured level must be honoured");
    assert_eq!(message, "order order-1 is now shipped");
}

#[test]
fn log_action_delivers_a_value_holding_a_placeholder_as_written() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let collector = Collector {
        events: Arc::clone(&events),
    };
    let mut event = test_event();
    event.data = serde_json::json!({"name": "{{ secret }}", "secret": "s3cr3t"});

    let result = fraiseql_test_support::tracing_capture::with_default(collector, || {
        dispatch_log("info", "hello {{ name }}", &event)
    });

    assert_eq!(
        result.message, "hello {{ secret }}",
        "a value must not be rendered as a template"
    );
    let captured = events.lock().expect("collector lock");
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].1, "hello {{ secret }}",
        "the logged line must carry the value as written"
    );
}

#[test]
fn log_action_unknown_level_falls_back_to_info_not_dropped() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let collector = Collector {
        events: Arc::clone(&events),
    };

    fraiseql_test_support::tracing_capture::with_default(collector, || {
        dispatch_log("verbose", "m", &test_event());
    });

    let captured = events.lock().expect("collector lock");
    assert_eq!(captured.len(), 1, "an unexpected level must not drop the line");
    assert_eq!(captured[0].0, "INFO");
}

/// #632 fail-loud: a `database` action with no wired pool must error, never
/// fabricate success.
#[tokio::test]
async fn database_action_without_pool_fails_loud() {
    let dispatcher = DefaultActionDispatcher {
        webhook_action: Arc::new(crate::actions::WebhookAction::new()),
        slack_action: Arc::new(crate::actions::SlackAction::new()),
        email_action: Arc::new(crate::actions::EmailAction::new()),
        #[cfg(feature = "caching")]
        cache_invalidator: Arc::new(std::sync::OnceLock::new()),
        database_pool: Arc::new(std::sync::OnceLock::new()),
    };

    let err = dispatcher
        .dispatch_database("fn_notify", None, &test_event())
        .await
        .expect_err("no pool wired must be a loud permanent failure");
    assert!(
        matches!(err, ObserverError::ActionPermanentlyFailed { .. }),
        "must be permanent (no retry can fix a missing pool): {err}"
    );
}

/// #632 injection guard: the function name is interpolated into SQL, so a
/// non-identifier must be rejected at dispatch even if it somehow bypassed
/// config-load validation (operator-edited `tb_observer.actions`).
#[tokio::test]
async fn database_action_rejects_non_identifier_function_names() {
    let dispatcher = DefaultActionDispatcher {
        webhook_action: Arc::new(crate::actions::WebhookAction::new()),
        slack_action: Arc::new(crate::actions::SlackAction::new()),
        email_action: Arc::new(crate::actions::EmailAction::new()),
        #[cfg(feature = "caching")]
        cache_invalidator: Arc::new(std::sync::OnceLock::new()),
        database_pool: Arc::new(std::sync::OnceLock::new()),
    };

    for evil in [
        "fn; DROP TABLE tb_observer; --",
        "pg_sleep(10)",
        "schema.fn.extra",
        "fn name",
        "",
        "1fn",
    ] {
        let err = dispatcher
            .dispatch_database(evil, None, &test_event())
            .await
            .expect_err("non-identifier function name must be rejected");
        assert!(
            matches!(err, ObserverError::InvalidActionConfig { .. }),
            "identifier guard must fire before any pool access for {evil:?}: {err}"
        );
    }
}

/// #632 end-to-end: a `database` action calls the configured PostgreSQL
/// function with the `{"event": ..., "params": ...}` envelope.
#[tokio::test]
#[ignore = "requires PostgreSQL"]
async fn database_action_calls_the_function_for_real() {
    let url = fraiseql_test_support::database_url();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect");

    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS test_632_db_action_calls \
                 (id BIGSERIAL PRIMARY KEY, envelope JSONB NOT NULL);
             CREATE OR REPLACE FUNCTION test_632_record_event(envelope jsonb) RETURNS void \
                 LANGUAGE sql AS \
                 'INSERT INTO test_632_db_action_calls (envelope) VALUES (envelope)';",
    )
    .execute(&pool)
    .await
    .expect("setup function");
    sqlx::query("DELETE FROM test_632_db_action_calls")
        .execute(&pool)
        .await
        .expect("clean table");

    let slot = Arc::new(std::sync::OnceLock::new());
    let _ = slot.set(pool.clone());
    let dispatcher = DefaultActionDispatcher {
        webhook_action: Arc::new(crate::actions::WebhookAction::new()),
        slack_action: Arc::new(crate::actions::SlackAction::new()),
        email_action: Arc::new(crate::actions::EmailAction::new()),
        #[cfg(feature = "caching")]
        cache_invalidator: Arc::new(std::sync::OnceLock::new()),
        database_pool: slot,
    };

    let event = test_event();
    let params = json!({"channel": "ops"});
    let result = dispatcher
        .dispatch_database("test_632_record_event", Some(&params), &event)
        .await
        .expect("dispatch must call the function");
    assert!(result.success);

    let (count, envelope): (i64, serde_json::Value) =
        sqlx::query_as("SELECT COUNT(*) OVER (), envelope FROM test_632_db_action_calls LIMIT 1")
            .fetch_one(&pool)
            .await
            .expect("row must exist");
    assert_eq!(count, 1, "#632: exactly one function call must have landed");
    assert_eq!(envelope["params"]["channel"], "ops", "params must ride the envelope");
    assert_eq!(
        envelope["event"]["entity_type"], "Order",
        "the full event must ride the envelope"
    );

    // Failure path (honest-failure doctrine): a missing function errors.
    let err = dispatcher
        .dispatch_database("test_632_no_such_function", None, &event)
        .await
        .expect_err("a missing function must be a loud error");
    assert!(
        matches!(err, ObserverError::ActionExecutionFailed { .. }),
        "missing function surfaces as an execution failure: {err}"
    );

    sqlx::raw_sql(
        "DROP FUNCTION IF EXISTS test_632_record_event(jsonb);
             DROP TABLE IF EXISTS test_632_db_action_calls;",
    )
    .execute(&pool)
    .await
    .expect("teardown");
}
