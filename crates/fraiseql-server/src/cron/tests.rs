//! Tests for server-side cron scheduling (#595).
//!
//! The DB-backed tests self-skip without `DATABASE_URL`; they pin the durable
//! `_fraiseql_cron_state` record and the advisory-lease single-firing that make cron
//! fire exactly once across replicas.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)] // Reason: test module

use fraiseql_observers::{LeaseGuardedRunner, RunOutcome};

use super::PgCronState;

async fn pool() -> Option<sqlx::PgPool> {
    let url = fraiseql_test_support::try_database_url()?;
    sqlx::PgPool::connect(&url).await.ok()
}

#[tokio::test]
async fn pg_cron_state_records_and_increments_fire_count() {
    let Some(pool) = pool().await else {
        eprintln!("skipping #595 cron-state test: no DATABASE_URL");
        return;
    };
    let state = PgCronState::new(pool.clone());
    state.init().await.expect("cron state DDL");

    // A unique function name so parallel runs / prior runs do not collide.
    let function = format!("purge_test_{}", std::process::id());
    let now = fraiseql_time::Timestamp::now();

    state.record_fire(&function, "0 2 * * *", now).await.expect("first fire");
    state.record_fire(&function, "0 2 * * *", now).await.expect("second fire");

    let count: i64 = sqlx::query_scalar(
        "SELECT fire_count FROM _fraiseql_cron_state WHERE function_name = $1 AND cron_expr = $2",
    )
    .bind(&function)
    .bind("0 2 * * *")
    .fetch_one(&pool)
    .await
    .expect("row present");

    assert_eq!(count, 2, "two fires upsert to fire_count = 2");

    // Cleanup this test's row.
    let _ = sqlx::query("DELETE FROM _fraiseql_cron_state WHERE function_name = $1")
        .bind(&function)
        .execute(&pool)
        .await;
}

#[tokio::test]
async fn cron_state_read_back_after_restart_suppresses_refire_in_same_window() {
    use fraiseql_functions::triggers::{CronDecision, CronSchedule};

    let Some(pool) = pool().await else {
        eprintln!("skipping #796 cron-state loader test: no DATABASE_URL");
        return;
    };
    let state = PgCronState::new(pool.clone());
    state.init().await.expect("cron state DDL");

    let function = format!("resume_test_{}", std::process::id());
    let expr = "0 2 * * *";
    let schedule = CronSchedule::parse(expr).expect("parse cron");

    // The process fired at 02:00:07.312 and recorded it durably.
    let fired_at =
        fraiseql_time::Timestamp::parse_rfc3339("2026-03-01T02:00:07.312+00:00").expect("parse");
    state.record_fire(&function, expr, fired_at).await.expect("record fire");

    // A restart rebuilds its in-memory window state from `_fraiseql_cron_state`
    // (pre-fix: `PgCronState` had `record_fire` and no loader, so the documented
    // cross-restart guard read nothing back).
    let resumed = state.resume_state(&function, expr).await.expect("resume state");

    // A tick later in the SAME window must be suppressed by the window guard…
    let same_window: fraiseql_time::Timestamp =
        "2026-03-01T02:00:41.900+00:00".parse().expect("parse");
    assert!(
        matches!(resumed.decide(&schedule, &same_window), CronDecision::AlreadyFired { .. }),
        "restart inside an already-fired window must not re-fire it"
    );

    // …and the NEXT window must fire.
    let next_window: fraiseql_time::Timestamp =
        "2026-03-02T02:00:11.500+00:00".parse().expect("parse");
    assert!(
        matches!(resumed.decide(&schedule, &next_window), CronDecision::Fire),
        "the next day's window fires normally after a restart"
    );

    // A function with no persisted row resumes with a clean state.
    let fresh = state
        .resume_state(&format!("{function}_never_fired"), expr)
        .await
        .expect("resume state for unfired function");
    assert!(
        matches!(fresh.decide(&schedule, &next_window), CronDecision::Fire),
        "no persisted firing ⇒ the first matching window fires"
    );

    let _ = sqlx::query("DELETE FROM _fraiseql_cron_state WHERE function_name = $1")
        .bind(&function)
        .execute(&pool)
        .await;
}

#[tokio::test]
async fn two_replicas_single_fire_under_the_advisory_lease() {
    let Some(pool) = pool().await else {
        eprintln!("skipping #595 cron-lease test: no DATABASE_URL");
        return;
    };
    // Two runners keyed on the same cron function name model two replicas. One
    // acquires the session advisory lock; the other must skip (not-leader).
    let key = format!("cron:lease_test_{}", std::process::id());
    let a = LeaseGuardedRunner::postgres(pool.clone(), key.clone());
    let b = LeaseGuardedRunner::postgres(pool.clone(), key.clone());

    // Replica A holds the lease for the whole closure; while it runs, replica B's
    // attempt must be skipped. We coordinate with a barrier so B runs mid-A-closure.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let a_task = tokio::spawn(async move {
        a.run(|| async move {
            // Signal B to attempt now, then hold the lease until B has finished.
            let _ = tx.send(());
            let _ = done_rx.await;
        })
        .await
    });

    rx.await.expect("A signalled");
    let b_outcome = b.run(|| async {}).await.expect("B lease attempt");
    let _ = done_tx.send(());
    let a_outcome = a_task.await.expect("A joined").expect("A lease attempt");

    assert!(matches!(a_outcome, RunOutcome::Ran(())), "replica A ran");
    assert!(
        matches!(b_outcome, RunOutcome::SkippedNotLeader),
        "replica B skipped while A held the lease — single-firing"
    );
}

/// #1627: a cron function runs under its declared `timeout_ms`, not the 5 s default
/// every poller used to get.
#[test]
fn a_cron_function_runs_under_its_declared_timeout() {
    use std::{sync::Arc, time::Duration};

    use fraiseql_functions::{
        FunctionDefinition, FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
    };

    use crate::{schema::loader::FunctionsConfig, subsystems::FunctionsSubsystem};

    let definitions = vec![
        FunctionDefinition::new("purge", "cron:0 2 * * *", RuntimeType::Wasm).with_timeout(30_000),
    ];
    let hooks = FunctionsSubsystem {
        observer:         Arc::new(FunctionObserver::new()),
        trigger_registry: TriggerRegistry::load_from_definitions(&definitions).unwrap(),
        module_registry:  std::collections::HashMap::from([(
            "purge".to_string(),
            FunctionModule::from_source("purge".to_string(), String::new(), RuntimeType::Wasm),
        )]),
        config:           FunctionsConfig {
            module_dir: "/functions".into(),
            shared_dir: None,
            dlq_store: None,
            definitions,
        },
    }
    .into_before_mutation_hooks();

    let kept = super::schedulable(&hooks);
    assert_eq!(kept.len(), 1, "the cron function is schedulable");
    assert_eq!(kept[0].limits.max_duration, Duration::from_secs(30));
}

/// A replica's poller for the every-minute cron function `function`, with its own lease and
/// its own window state read from the durable record at its boot, as `build_cron_pollers`
/// builds one. No runtime is registered: a firing invokes the module and fails, which still
/// spends the window, as on one replica.
async fn replica(pool: &sqlx::PgPool, function: &str) -> super::ScheduledPoller {
    use std::sync::Arc;

    use fraiseql_functions::{
        FunctionModule, FunctionObserver, ResourceLimits, RuntimeType,
        host::live::HostContextConfig,
        triggers::{CronTrigger, Schedule},
    };

    let expression = "* * * * *";
    let state = PgCronState::new(pool.clone());
    let initial_state = state.resume_state(function, expression).await.unwrap();
    super::ScheduledPoller::cron(
        &CronTrigger {
            function_name: function.to_string(),
            schedule:      expression.to_string(),
            timezone:      "UTC".to_string(),
        },
        Schedule::parse(expression, None).unwrap(),
        FunctionModule::from_source(function.to_string(), String::new(), RuntimeType::Wasm),
        Arc::new(FunctionObserver::new()),
        Arc::new(NoQueries),
        fraiseql_core::security::SecurityContext::system_job(
            function,
            function,
            vec![],
            vec![],
            None,
        ),
        LeaseGuardedRunner::postgres(pool.clone(), format!("cron:{function}")),
        state,
        HostContextConfig::default(),
        ResourceLimits::default(),
        None,
        initial_state,
    )
}

/// A query bridge the counting runtime never calls.
struct NoQueries;

impl fraiseql_functions::host::live::QueryExecutor for NoQueries {
    fn execute_query(
        &self,
        _query: &str,
        _variables: Option<&serde_json::Value>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = fraiseql_error::Result<serde_json::Value>> + Send + '_,
        >,
    > {
        Box::pin(std::future::ready(Ok(serde_json::Value::Null)))
    }
}

/// Two replicas booted before a window, ticking in it one after the other (each ticks once
/// a minute from its own start, so their ticks rarely overlap): the window fires once. The
/// second replica's lease is free by then, so only the durable record, read under the
/// lease, can tell it the window already fired.
#[tokio::test]
async fn two_replicas_ticking_one_after_the_other_fire_a_window_once() {
    let Some(pool) = pool().await else {
        eprintln!("skipping cron window test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.unwrap();
    let function = format!("window_once_{}", uuid::Uuid::new_v4().simple());
    let mut a = replica(&pool, &function).await;
    let mut b = replica(&pool, &function).await;

    let at = fraiseql_time::Timestamp::now();
    assert!(matches!(a.tick(at).await, super::Tick::Ran { .. }));
    assert_eq!(
        b.tick(at).await,
        super::Tick::AlreadyFired,
        "the window fires once across both replicas"
    );
    let _ = sqlx::query("DELETE FROM _fraiseql_cron_state WHERE function_name = $1")
        .bind(&function)
        .execute(&pool)
        .await;
}

/// A replica resumed from a stored firing at 02:00:07.312 treats the rest of that minute as
/// fired and fires again at the next one, wherever in it the tick lands: the stored
/// instant crosses from the state table into the schedule with its fraction.
#[tokio::test]
async fn a_replica_resumed_from_a_stored_firing_fires_at_the_next_minute() {
    let Some(pool) = pool().await else {
        eprintln!("skipping cron resume test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.unwrap();
    let function = format!("resume_next_{}", uuid::Uuid::new_v4().simple());
    let at = |text: &str| text.parse::<fraiseql_time::Timestamp>().unwrap();
    PgCronState::new(pool.clone())
        .record_fire(&function, "* * * * *", at("2026-03-01T02:00:07.312Z"))
        .await
        .unwrap();
    for (tick, expected) in [
        ("2026-03-01T02:00:07.312Z", super::Tick::AlreadyFired),
        ("2026-03-01T02:00:59.999Z", super::Tick::AlreadyFired),
    ] {
        assert_eq!(replica(&pool, &function).await.tick(at(tick)).await, expected, "{tick}");
    }
    let next = replica(&pool, &function).await.tick(at("2026-03-01T02:01:00.500Z")).await;
    assert!(matches!(next, super::Tick::Ran { .. }), "{next:?}");
    let _ = sqlx::query("DELETE FROM _fraiseql_cron_state WHERE function_name = $1")
        .bind(&function)
        .execute(&pool)
        .await;
}

/// Two replicas firing one window tick at different seconds of its minute, and both carry
/// the window's scheduled instant, so the same idempotency token: a window fired again
/// after a replica died before recording it is one the module can recognise.
#[tokio::test]
async fn ticks_in_one_window_carry_the_same_idempotency_token() {
    use std::sync::Arc;

    use fraiseql_functions::{
        FunctionModule, FunctionObserver, ResourceLimits, RuntimeType,
        host::live::HostContextConfig,
        triggers::{CronTrigger, Schedule},
    };

    // A lazy pool never connects: this derives tokens, it does not query.
    let pool = sqlx::PgPool::connect_lazy("postgres://unused/unused").unwrap();
    let expression = "* * * * *";
    let poller = super::ScheduledPoller::cron(
        &CronTrigger {
            function_name: "tokens".to_string(),
            schedule:      expression.to_string(),
            timezone:      "UTC".to_string(),
        },
        Schedule::parse(expression, None).unwrap(),
        FunctionModule::from_source("tokens".to_string(), String::new(), RuntimeType::Wasm),
        Arc::new(FunctionObserver::new()),
        Arc::new(NoQueries),
        fraiseql_core::security::SecurityContext::system_job(
            "tokens",
            "tokens",
            vec![],
            vec![],
            None,
        ),
        LeaseGuardedRunner::in_process("cron:tokens"),
        PgCronState::new(pool),
        HostContextConfig::default(),
        ResourceLimits::default(),
        None,
        fraiseql_functions::triggers::CronExecutionState::new(),
    );
    let token = |second: i64| {
        poller.idempotency_token(
            &poller.payload(fraiseql_time::Timestamp::from_second(second).unwrap()),
        )
    };

    // The start of a minute: 1_800_000_000 is a multiple of 60.
    let minute = 1_800_000_000;
    assert_eq!(token(minute + 7), token(minute + 43), "one window, one token");
    assert_ne!(token(minute + 7), token(minute + 67), "the next window has its own");
}

/// A replica killed mid-firing, after its module ran and before its window is recorded, hands
/// the window to the next replica that ticks in it (#2000): the lock goes with the killed
/// session, the record it was writing on that session fails with it, and that replica fires
/// the window, with the idempotency token the killed one derived. Delivery is at least once.
///
/// The kill is the session ending, which is what `PostgreSQL` sees of a killed process. A row
/// lock the test holds on the window record stalls the killed replica's write, so it is killed
/// at that point and nowhere else.
#[tokio::test]
async fn a_replica_killed_before_recording_hands_its_window_to_the_next() {
    use std::time::{Duration, Instant};

    let Some(pool) = pool().await else {
        eprintln!("skipping cron handover test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.unwrap();
    let function = format!("handover_{}", uuid::Uuid::new_v4().simple());
    let minute = 1_800_000_000;
    let at_a = fraiseql_time::Timestamp::from_second(minute + 10).unwrap();
    let at_b = fraiseql_time::Timestamp::from_second(minute + 40).unwrap();
    // An earlier window fired, so the record exists for the test to lock.
    let earlier = fraiseql_time::Timestamp::from_second(minute - 86_400).unwrap();
    PgCronState::new(pool.clone())
        .record_fire(&function, "* * * * *", earlier)
        .await
        .unwrap();
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM _fraiseql_cron_state WHERE function_name = $1 FOR UPDATE")
        .bind(&function)
        .execute(&mut *held)
        .await
        .unwrap();

    let mut a = replica(&pool, &function).await;
    let token_a = a.idempotency_token(&a.payload(at_a));
    let firing = tokio::spawn(async move { a.tick(at_a).await });
    // A ran its module and waits on the record, on the session holding its lease.
    let pid = loop {
        let waiting: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity \
             WHERE wait_event_type = 'Lock' AND query LIKE 'INSERT INTO _fraiseql_cron_state%'",
        )
        .fetch_optional(&pool)
        .await
        .unwrap();
        if let Some(pid) = waiting {
            break pid;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let mut b = replica(&pool, &function).await;
    assert_eq!(
        b.tick(at_b).await,
        super::Tick::SkippedNotLeader,
        "while A holds the lease, B does not fire"
    );

    let killed_at = Instant::now();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    // A write that outlived the session would wait on the test's row lock, so A never ends.
    let a_ended = tokio::time::timeout(Duration::from_secs(5), firing)
        .await
        .expect("A ends once its session is gone: its record is not retried on another")
        .unwrap();
    assert!(
        matches!(a_ended, super::Tick::Ran { .. }),
        "A's module ran before it was killed"
    );
    held.rollback().await.unwrap();

    // C ticks later in the same window: A's record died with its session, so C fires it. B
    // does not tick again in this window (it ticks once a minute), so a window whose leader
    // dies after every other replica ticked in it is not fired again.
    let mut c = replica(&pool, &function).await;
    assert!(matches!(c.tick(at_b).await, super::Tick::Ran { .. }), "the window is not lost");
    let handed_over_in = killed_at.elapsed();
    assert_eq!(
        c.idempotency_token(&c.payload(at_b)),
        token_a,
        "C fires the window with the token A derived for it"
    );
    assert!(handed_over_in < Duration::from_secs(1), "handed over in {handed_over_in:?}");
    let _ = sqlx::query("DELETE FROM _fraiseql_cron_state WHERE function_name = $1")
        .bind(&function)
        .execute(&pool)
        .await;
}

/// The host a firing of the every-minute cron function `function` builds, as
/// `build_cron_pollers` builds it, on an executor whose schema holds `users` and, when
/// `with_hidden`, `hidden`.
async fn cron_host(
    pool: &sqlx::PgPool,
    function: &str,
    operations: Option<Vec<String>>,
    with_hidden: bool,
) -> std::sync::Arc<dyn fraiseql_functions::host::dyn_context::DynHostContext> {
    use fraiseql_core::{
        runtime::Executor,
        schema::{CompiledSchema, QueryDefinition},
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    let mut schema = CompiledSchema::default();
    schema.queries.push(QueryDefinition::new("users", "User"));
    if with_hidden {
        schema.queries.push(QueryDefinition::new("hidden", "User"));
    }
    let executor = Executor::read_only(schema, std::sync::Arc::new(FailingAdapter::new()));
    cron_host_over(pool, function, executor, |definition| definition.operations = operations).await
}

/// The host a firing of the every-minute cron function `function`, its definition shaped by
/// `with`, builds over `executor`, as `build_cron_pollers` builds it.
async fn cron_host_over(
    pool: &sqlx::PgPool,
    function: &str,
    executor: fraiseql_core::runtime::Executor,
    with: impl FnOnce(&mut fraiseql_functions::FunctionDefinition),
) -> std::sync::Arc<dyn fraiseql_functions::host::dyn_context::DynHostContext> {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use fraiseql_functions::{
        FunctionDefinition, FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
        host::live::HostContextConfig,
    };

    use crate::{
        query_bridge::ExecutorSource, schema::loader::FunctionsConfig,
        subsystems::FunctionsSubsystem,
    };

    let mut definition = FunctionDefinition::new(function, "cron:* * * * *", RuntimeType::Wasm);
    with(&mut definition);
    let definitions = vec![definition];
    let hooks = FunctionsSubsystem {
        observer:         Arc::new(FunctionObserver::new()),
        trigger_registry: TriggerRegistry::load_from_definitions(&definitions).unwrap(),
        module_registry:  std::collections::HashMap::from([(
            function.to_string(),
            FunctionModule::from_source(function.to_string(), String::new(), RuntimeType::Wasm),
        )]),
        config:           FunctionsConfig {
            module_dir: "/functions".into(),
            shared_dir: None,
            dlq_store: None,
            definitions,
        },
    }
    .into_before_mutation_hooks();
    let source = ExecutorSource::single(Arc::new(ArcSwap::from(Arc::new(executor))));

    // The operator grants `PATH`, which is set in every process the suite runs in.
    let grant = HostContextConfig {
        allowed_env_vars: std::iter::once("PATH".to_string()).collect(),
        ..HostContextConfig::default()
    };
    let pollers = super::build_cron_pollers(pool, &source, &hooks, &grant).await.unwrap();
    let poller = pollers.first().expect("one poller was built");
    poller.build_host(poller.payload(fraiseql_time::Timestamp::now()), "token")
}

/// A cron function reads a variable the operator grants only when it declares it in `env`.
#[tokio::test]
async fn a_cron_function_reads_the_variables_it_declares() {
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    let Some(pool) = pool().await else {
        eprintln!("skipping cron env test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.expect("cron state DDL");
    let executor = || {
        fraiseql_core::runtime::Executor::read_only(
            fraiseql_core::schema::CompiledSchema::default(),
            std::sync::Arc::new(FailingAdapter::new()),
        )
    };

    let declaring = cron_host_over(&pool, "p1653_declares", executor(), |definition| {
        definition.env = vec!["PATH".to_string()];
    })
    .await;
    let read = declaring.env_var("PATH").expect("a declared, granted variable is read");
    assert!(read.is_some_and(|path| !path.is_empty()));

    let silent = cron_host_over(&pool, "p1653_declares_none", executor(), |_| {}).await;
    let refusal = silent.env_var("PATH").expect_err("an undeclared variable is refused");
    assert!(refusal.to_string().contains("`env`"), "the refusal names `env`: {refusal}");
}

/// Issue acceptance: a cron function under a global `run_as` (no tenant) writes through a
/// mutation only functions call, which a request under the same identity is refused as
/// one the schema does not have.
#[tokio::test]
async fn a_cron_function_under_a_global_identity_writes_through_a_function_only_mutation() {
    use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
    use fraiseql_functions::types::RunAs;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use serde_json::json;

    let Some(pool) = pool().await else {
        eprintln!("skipping cron function-only write test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.expect("cron state DDL");
    let document = json!({
        "types": [{ "name": "Report", "sql_source": "v_report",
                    "fields": [{ "name": "id", "field_type": "ID" }] }],
        "mutations": [{ "name": "closeDay", "return_type": "Report",
                        "sql_source": "fn_close_day", "arguments": [], "expose": "functions" }]
    })
    .to_string();
    let schema = CompiledSchema::from_json_with_function_operations(&document, false).unwrap();
    let row = std::collections::HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({ "id": "day-1" })),
        ("entity_type".to_string(), json!("Report")),
        ("cascade".to_string(), serde_json::Value::Null),
    ]);
    let adapter = FailingAdapter::new().with_function_response("fn_close_day", vec![row]);
    let executor = Executor::new(schema, std::sync::Arc::new(adapter));
    let run_as = RunAs {
        roles: vec!["closer".to_string()],
        user_id: Some("svc-closer".to_string()),
        ..RunAs::default()
    };
    let identity = run_as.identity("nightly_close", "nightly_close");
    let mutation = "mutation { closeDay { id } }";
    let refused = executor
        .execute_with_security(
            mutation,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(identity.clone()),
        )
        .await;

    let function = format!("nightly_close_{}", std::process::id());
    let host = cron_host_over(&pool, &function, executor, |definition| {
        definition.run_as = Some(run_as);
    })
    .await;
    let written = host.query(mutation, serde_json::Value::Null).await;
    assert_eq!(
        written.map_err(|e| e.to_string()),
        Ok(json!({ "data": { "closeDay": { "id": "day-1" } } }))
    );
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.to_string().contains("Mutation 'closeDay' not found in schema")),
        "a request reached a mutation only functions call: {refused:?}"
    );
}

/// The host a cron firing builds admits only the operations its function declares:
/// `hidden` is in the schema but not declared, so it gets the unknown-field answer,
/// while the declared `users` reaches the executor.
#[tokio::test]
async fn a_cron_functions_host_admits_only_the_declared_operations() {
    let Some(pool) = pool().await else {
        eprintln!("skipping cron declared-operations test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.expect("cron state DDL");
    let function = format!("nightly_ops_{}", std::process::id());
    let host = cron_host(&pool, &function, Some(vec!["users".to_string()]), true).await;

    let refused = host.query("{ hidden { id } }", serde_json::Value::Null).await;
    assert!(
        matches!(&refused, Err(fraiseql_error::FraiseQLError::Validation { message, path: None })
            if message == "Query 'hidden' not found in schema"),
        "{refused:?}"
    );
    let declared = host.query("{ users { id } }", serde_json::Value::Null).await;
    assert!(
        !matches!(&declared, Err(fraiseql_error::FraiseQLError::Validation { message, .. })
            if message.contains("not found in schema")),
        "the declared operation must reach the executor: {declared:?}"
    );
}

/// An undeclared operation is answered exactly as one the schema does not have: the
/// refusal a function declaring `users` gets for `hidden` equals the answer a function
/// declaring nothing gets for it from a schema with `hidden` deleted.
#[tokio::test]
async fn an_undeclared_operation_is_answered_as_one_that_does_not_exist() {
    let Some(pool) = pool().await else {
        eprintln!("skipping cron declared-operations test: no DATABASE_URL");
        return;
    };
    PgCronState::new(pool.clone()).init().await.expect("cron state DDL");
    let pid = std::process::id();
    let declaring =
        cron_host(&pool, &format!("declaring_{pid}"), Some(vec!["users".to_string()]), true).await;
    let without = cron_host(&pool, &format!("without_{pid}"), None, false).await;

    let refused = declaring.query("{ hidden { id } }", serde_json::Value::Null).await;
    let missing = without.query("{ hidden { id } }", serde_json::Value::Null).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(format!("{refused:?}"), format!("{missing:?}"));
}
