use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{runtime::CommittedMutation, schema::MutationOperation};
use fraiseql_functions::{
    FunctionDefinition, FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
};
use serde_json::json;

use super::*;

fn module(name: &str) -> FunctionModule {
    FunctionModule {
        name:        name.to_string(),
        source_hash: "test".to_string(),
        bytecode:    bytes::Bytes::new(),
        runtime:     RuntimeType::Wasm,
        shared:      None,
    }
}

fn hooks(triggers: &[(&str, &str)], modules: &[&str]) -> BeforeMutationHooks {
    let definitions: Vec<FunctionDefinition> = triggers
        .iter()
        .map(|(name, trigger)| FunctionDefinition {
            name:        (*name).to_string(),
            trigger:     (*trigger).to_string(),
            runtime:     RuntimeType::Wasm,
            timeout_ms:  None,
            run_as:      None,
            when:        Vec::new(),
            re_runnable: false,
            retry:       None,
            timezone:    None,
            operations:  None,
            env:         Vec::new(),
        })
        .collect();
    let trigger_registry =
        TriggerRegistry::load_from_definitions(&definitions).expect("valid trigger definitions");
    let module_registry: HashMap<String, FunctionModule> =
        modules.iter().map(|name| ((*name).to_string(), module(name))).collect();
    BeforeMutationHooks::new(trigger_registry, module_registry, Arc::new(FunctionObserver::new()))
}

/// Plan the dispatch for a committed `entity_type` write, as the engine would report it.
fn plan(
    hooks: &BeforeMutationHooks,
    entity_type: &str,
    operation: &MutationOperation,
    entity: &serde_json::Value,
) -> Vec<AfterMutationDispatch> {
    plan_after_mutation_dispatch(hooks, &committed(entity_type, operation, entity, 0))
}

fn committed<'a>(
    entity_type: &'a str,
    operation: &'a MutationOperation,
    entity: &'a serde_json::Value,
    dispatch_depth: u8,
) -> CommittedMutation<'a> {
    CommittedMutation {
        mutation_name: "aMutation",
        entity_type,
        operation,
        entity,
        entity_id: None,
        security_ctx: None,
        dispatch_depth,
    }
}

fn insert(table: &str) -> MutationOperation {
    MutationOperation::Insert {
        table: table.to_string(),
    }
}

#[test]
fn event_kind_maps_dml_verbs_and_skips_custom() {
    assert_eq!(event_kind_for(&insert("t")), Some(EventKind::Insert));
    assert_eq!(
        event_kind_for(&MutationOperation::Update {
            table: "t".to_string(),
        }),
        Some(EventKind::Update)
    );
    assert_eq!(
        event_kind_for(&MutationOperation::Delete {
            table: "t".to_string(),
        }),
        Some(EventKind::Delete)
    );
    assert_eq!(event_kind_for(&MutationOperation::Custom), None);
}

#[test]
fn plans_dispatch_for_matching_insert_trigger() {
    let hooks = hooks(&[("onUserCreated", "after:mutation:User:insert")], &["onUserCreated"]);
    let entity = json!({ "id": "u1", "name": "Ada" });

    let plans = plan(&hooks, "User", &insert("tb_user"), &entity);

    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].module.name, "onUserCreated");
    // The payload carries the new entity under `data.new`.
    let data = &plans[0].payload.data;
    assert_eq!(data["event_kind"], "insert");
    assert_eq!(data["new"]["name"], "Ada");
    assert!(data["old"].is_null());
}

#[test]
fn delete_reports_entity_as_old_not_new() {
    let hooks = hooks(&[("onUserDeleted", "after:mutation:User:delete")], &["onUserDeleted"]);
    let delete = MutationOperation::Delete {
        table: "tb_user".to_string(),
    };

    let plans = plan(&hooks, "User", &delete, &json!({ "id": "u1" }));

    assert_eq!(plans.len(), 1);
    let data = &plans[0].payload.data;
    assert_eq!(data["event_kind"], "delete");
    assert_eq!(data["old"]["id"], "u1");
    assert!(data["new"].is_null());
}

#[test]
fn custom_mutation_emits_no_dispatch() {
    // A trigger keyed on the entity exists, but a Custom op has no event kind.
    let hooks = hooks(&[("onAnything", "after:mutation:Report")], &["onAnything"]);

    let plans = plan(&hooks, "Report", &MutationOperation::Custom, &json!({ "id": "r1" }));

    assert!(plans.is_empty());
}

#[test]
fn non_matching_entity_emits_no_dispatch() {
    // Trigger is for Post, but the write produced a User.
    let hooks = hooks(&[("onPostCreated", "after:mutation:Post:insert")], &["onPostCreated"]);

    let plans = plan(&hooks, "User", &insert("tb_user"), &json!({ "id": "u1" }));

    assert!(plans.is_empty());
}

#[test]
fn wrong_event_kind_filter_emits_no_dispatch() {
    // Trigger only fires on update; the mutation is an insert.
    let hooks = hooks(&[("onUserUpdated", "after:mutation:User:update")], &["onUserUpdated"]);

    let plans = plan(&hooks, "User", &insert("tb_user"), &json!({ "id": "u1" }));

    assert!(plans.is_empty());
}

#[test]
fn all_kinds_trigger_matches_insert() {
    // No operation filter → matches every event kind for the entity.
    let hooks = hooks(&[("onUserChange", "after:mutation:User")], &["onUserChange"]);

    let plans = plan(&hooks, "User", &insert("tb_user"), &json!({ "id": "u1" }));

    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].module.name, "onUserChange");
}

#[test]
fn trigger_without_loaded_module_is_skipped() {
    // Trigger is registered but its module never loaded → dropped, not panicked.
    let hooks = hooks(&[("ghost", "after:mutation:User:insert")], &[]);

    let plans = plan(&hooks, "User", &insert("tb_user"), &json!({ "id": "u1" }));

    assert!(plans.is_empty());
}

#[test]
fn null_entity_yields_empty_new_but_still_dispatches() {
    let hooks = hooks(&[("onUserCreated", "after:mutation:User:insert")], &["onUserCreated"]);

    let plans = plan(&hooks, "User", &insert("tb_user"), &serde_json::Value::Null);

    assert_eq!(plans.len(), 1);
    assert!(plans[0].payload.data["new"].is_null());
}

/// M-bridge: a write a dispatched function or a scheduled source made through its query
/// bridge never dispatches, so a function writing the entity it is triggered by cannot
/// trigger itself. The same write at depth 0 (a request's) does.
#[cfg(feature = "functions-runtime")]
#[test]
fn a_bridge_write_is_not_dispatched() {
    let hooks = Arc::new(hooks(&[("onOrder", "after:mutation:Order")], &["onOrder"]));
    let observer = FunctionDispatchObserver::new(hooks);
    let update = MutationOperation::Update {
        table: "tb_order".to_string(),
    };
    let entity = json!({ "id": "o1" });

    assert_eq!(observer.plans_for(&committed("Order", &update, &entity, 0)).len(), 1);
    assert!(observer.plans_for(&committed("Order", &update, &entity, 1)).is_empty());
}

/// D1 (#1628): a `run_as` job's principal is never stored to act again. Every write a
/// `system_job` makes in this server goes through the query bridge at depth 1 (cron and
/// sources, `query_bridge.rs`, pinned by `a_bridge_write_runs_at_dispatch_depth_one`), and a
/// depth-1 write stages no dispatch, so no row carries one. A future caller that writes as a
/// `system_job` at depth 0 reaches the replay's refusal instead
/// (`a_caller_of_an_authenticator_a_replay_cannot_reverify_is_not_acted_for`).
#[cfg(feature = "functions-runtime")]
#[test]
fn a_system_jobs_bridge_write_stages_no_dispatch() {
    let hooks = Arc::new(hooks(&[("onOrder", "after:mutation:Order")], &["onOrder"]));
    let observer = FunctionDispatchObserver::new(hooks);
    let update = MutationOperation::Update {
        table: "tb_order".to_string(),
    };
    let entity = json!({ "id": "o1" });
    let job = fraiseql_core::security::SecurityContext::system_job(
        "nightly",
        "req-1",
        vec!["writer".into()],
        vec![],
        None,
    );
    let mut write = committed("Order", &update, &entity, 1);
    write.security_ctx = Some(&job);
    let pending = observer.pending(&write);
    assert!(pending.is_empty(), "{pending:?}");

    // The control: the same write at depth 0 stages its dispatch, with the job recorded.
    write.dispatch_depth = 0;
    let staged = observer.pending(&write);
    assert_eq!(staged.len(), 1);
    let caller = staged[0].caller.as_ref().expect("the job is recorded");
    assert_eq!(caller["principal"]["attributes"]["fraiseql.provenance"], json!("system_job"));
}

/// #1628: a `re_runnable` function asks for one attempt and no record, so its dispatch is
/// staged as not durable (the ledger skips it); every other function's is durable.
#[cfg(feature = "functions-runtime")]
#[test]
fn a_re_runnable_functions_dispatch_is_staged_not_durable() {
    let mut hooks = hooks(
        &[
            ("onOrder", "after:mutation:Order"),
            ("scoreOrder", "after:mutation:Order"),
        ],
        &["onOrder", "scoreOrder"],
    );
    hooks.dispatch_settings.insert(
        "scoreOrder".to_owned(),
        FunctionDispatchSetting {
            re_runnable: true,
            ..FunctionDispatchSetting::default()
        },
    );
    let observer = FunctionDispatchObserver::new(Arc::new(hooks));
    let update = MutationOperation::Update {
        table: "tb_order".to_string(),
    };
    let entity = json!({ "id": "o1" });

    let mut staged: Vec<(String, bool)> = observer
        .pending(&committed("Order", &update, &entity, 0))
        .into_iter()
        .map(|dispatch| (dispatch.function_name, dispatch.durable))
        .collect();
    staged.sort();

    assert_eq!(
        staged,
        [
            ("onOrder".to_owned(), true),
            ("scoreOrder".to_owned(), false)
        ]
    );
}

// ── after:ingest planning ───────────────────────────────────────────────────

#[test]
fn plan_after_ingest_matches_source_and_builds_payload() {
    use fraiseql_functions::{InboundMessage, IngestSource};

    let hooks = hooks(
        &[
            ("onStripe", "after:ingest:webhook:stripe"),
            ("onEmail", "after:ingest:email"),
        ],
        &["onStripe", "onEmail"],
    );
    let message = InboundMessage::new(
        IngestSource::Webhook {
            provider: "stripe".to_string(),
        },
        "evt_1",
        fraiseql_time::Timestamp::now(),
    );

    let plans = plan_after_ingest_dispatch(&hooks, &message);

    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].module.name, "onStripe");
    assert_eq!(plans[0].payload.trigger_type, "after:ingest:webhook:stripe");
}

#[test]
fn plan_after_ingest_skips_when_no_trigger_matches() {
    use fraiseql_functions::{InboundMessage, IngestSource};

    let hooks = hooks(&[("onEmail", "after:ingest:email")], &["onEmail"]);
    let message = InboundMessage::new(
        IngestSource::Webhook {
            provider: "stripe".to_string(),
        },
        "evt_1",
        fraiseql_time::Timestamp::now(),
    );

    assert!(plan_after_ingest_dispatch(&hooks, &message).is_empty());
}

// ── Durable dispatch: retry + DLQ + re_runnable opt-out ─────────────────────

#[cfg(feature = "functions-runtime")]
mod durable_dispatch {
    use fraiseql_functions::{EventPayload, FunctionObserver, ResourceLimits};
    use fraiseql_observers::{
        BackoffStrategy, DeadLetterQueue, DispatchPolicy, FailurePolicy, RetryConfig,
    };

    use super::{
        super::{DurableDispatcher, FunctionDispatchSetting, host_context_config},
        module,
    };
    use crate::observers::runtime::InMemoryDlq;

    /// A dispatcher whose observer has no registered runtime, so every
    /// `invoke_with_context` returns a permanent-less `Unsupported` error
    /// (`501` → not a client error → transient), letting durable dispatch retry.
    fn failing_dispatcher(dlq: std::sync::Arc<dyn DeadLetterQueue>) -> DurableDispatcher {
        keyed_failing_dispatcher(dlq, None)
    }

    fn keyed_failing_dispatcher(
        dlq: std::sync::Arc<dyn DeadLetterQueue>,
        idempotency_key: Option<std::sync::Arc<[u8]>>,
    ) -> DurableDispatcher {
        DurableDispatcher {
            observer: std::sync::Arc::new(FunctionObserver::new()),
            host_config: host_context_config(&[]),
            limits: ResourceLimits::default(),
            dlq,
            source: fraiseql_observers::DispatchSource::AfterMutation,
            sender_resolver: None,
            email_transport: None,
            idempotency_key,
            query_executor_factory: None,
            run_as: None,
            operations: fraiseql_functions::host::declared_operations::DeclaredOperations::default(
            ),
            caller: None,
            tenant: None,
            lease: None,
            storage: None,
        }
    }

    fn payload() -> EventPayload {
        EventPayload {
            trigger_type: "after:mutation:onUserCreated".to_string(),
            entity:       "User".to_string(),
            event_kind:   "insert".to_string(),
            data:         serde_json::json!({ "new": { "id": "u1" } }),
            timestamp:    fraiseql_time::Timestamp::now(),
        }
    }

    /// Zero-delay policy so retry tests run without real backoff waits.
    fn zero_delay_policy(max_attempts: u32) -> DispatchPolicy {
        DispatchPolicy::new(
            RetryConfig {
                max_attempts,
                initial_delay_ms: 0,
                max_delay_ms: 0,
                backoff_strategy: BackoffStrategy::Fixed,
            },
            FailurePolicy::Dlq,
        )
    }

    #[tokio::test]
    async fn durable_dispatch_dead_letters_after_exhausting_retries() {
        let dlq = std::sync::Arc::new(InMemoryDlq::new_with_max(None));
        let dispatcher = failing_dispatcher(dlq.clone());
        let setting = FunctionDispatchSetting {
            re_runnable: false,
            policy:      zero_delay_policy(3),
        };

        dispatcher.dispatch(module("onUserCreated"), payload(), &setting).await;

        assert_eq!(dlq.function_count(), 1, "an exhausted durable dispatch lands one DLQ row");
        let pending = dlq.get_pending_functions(10).await.expect("list pending function DLQ");
        assert_eq!(pending[0].function_name, "onUserCreated");
        assert_eq!(pending[0].attempts, 3, "the record captures every attempt made");
        assert_eq!(pending[0].trigger_type, "after:mutation:onUserCreated");
    }

    #[tokio::test]
    async fn dead_letter_carries_the_per_dispatch_idempotency_token() {
        let dlq = std::sync::Arc::new(InMemoryDlq::new_with_max(None));
        let dispatcher = failing_dispatcher(dlq.clone());
        let setting = FunctionDispatchSetting {
            re_runnable: false,
            policy:      zero_delay_policy(2),
        };
        let event = payload();

        dispatcher.dispatch(module("onUserCreated"), event.clone(), &setting).await;

        // The dispatcher derives the token ONCE and passes it to every attempt; it
        // is recorded on the dead-letter, and equals the pure derivation from the
        // dispatch's stable identity (source + function + trigger + payload data).
        // Same-token-every-attempt therefore holds by construction, and the derived
        // value is exactly what the guest's `fraiseql_idempotency_token()` returns.
        let expected = fraiseql_observers::derive_idempotency_token(
            None,
            fraiseql_observers::DispatchSource::AfterMutation,
            "onUserCreated",
            "after:mutation:onUserCreated:User:insert",
            &event.data,
        );
        let pending = dlq.get_pending_functions(10).await.expect("list pending function DLQ");
        assert_eq!(
            pending[0].idempotency_token, expected,
            "the dead-letter carries the derived per-dispatch token"
        );
        assert_eq!(expected.len(), 32, "the token is a 32-char hex send-id");
    }

    #[tokio::test]
    async fn keyed_dispatch_signs_the_idempotency_token() {
        let dlq = std::sync::Arc::new(InMemoryDlq::new_with_max(None));
        let key: std::sync::Arc<[u8]> = std::sync::Arc::from(
            fraiseql_observers::derive_idempotency_subkey(b"root-secret").as_slice(),
        );
        let dispatcher = keyed_failing_dispatcher(dlq.clone(), Some(key.clone()));
        let setting = FunctionDispatchSetting {
            re_runnable: false,
            policy:      zero_delay_policy(2),
        };
        let event = payload();

        dispatcher.dispatch(module("onUserCreated"), event.clone(), &setting).await;

        // With a key configured, the dispatched (and dead-lettered) token is the
        // HMAC-keyed derivation — and differs from the unsigned digest of the same
        // identity, proving the secret is actually applied end-to-end.
        let signed = fraiseql_observers::derive_idempotency_token(
            Some(&key[..]),
            fraiseql_observers::DispatchSource::AfterMutation,
            "onUserCreated",
            "after:mutation:onUserCreated:User:insert",
            &event.data,
        );
        let unsigned = fraiseql_observers::derive_idempotency_token(
            None,
            fraiseql_observers::DispatchSource::AfterMutation,
            "onUserCreated",
            "after:mutation:onUserCreated:User:insert",
            &event.data,
        );
        let pending = dlq.get_pending_functions(10).await.expect("list pending function DLQ");
        assert_eq!(pending[0].idempotency_token, signed, "the dispatch signs the token");
        assert_ne!(pending[0].idempotency_token, unsigned, "signed ≠ unsigned digest");
    }

    #[tokio::test]
    async fn re_runnable_dispatch_does_not_dead_letter() {
        let dlq = std::sync::Arc::new(InMemoryDlq::new_with_max(None));
        let dispatcher = failing_dispatcher(dlq.clone());
        let setting = FunctionDispatchSetting {
            re_runnable: true,
            policy:      zero_delay_policy(3),
        };

        dispatcher.dispatch(module("scoreDeal"), payload(), &setting).await;

        assert_eq!(
            dlq.function_count(),
            0,
            "a re-runnable dispatch is fire-and-forget: no retry, no DLQ"
        );
    }

    #[test]
    fn default_setting_is_durable() {
        // ADR 0015: dispatch is durable by default; re_runnable is the opt-out.
        assert!(!FunctionDispatchSetting::default().re_runnable);
    }
}

// ── Config surface: env overrides + per-function resolution ─────────────────

#[cfg(feature = "functions-runtime")]
mod dispatch_config {
    use std::collections::HashMap;

    use fraiseql_functions::{FunctionDefinition, RuntimeType};
    use fraiseql_observers::RetryConfig;

    use super::super::{DispatchDefaults, DlqStoreKind, resolve_dispatch_settings};

    #[test]
    fn dlq_store_resolves_from_compiled_value_and_env_override() {
        let no_env = |_: &str| None;

        // Compiled value, no env: honoured (case/space-insensitive).
        assert_eq!(
            DlqStoreKind::resolve(Some("postgres"), no_env).expect("a known store"),
            DlqStoreKind::Postgres
        );
        assert_eq!(
            DlqStoreKind::resolve(Some("  Postgres "), no_env).expect("a known store"),
            DlqStoreKind::Postgres
        );
        assert_eq!(
            DlqStoreKind::resolve(Some("memory"), no_env).expect("a known store"),
            DlqStoreKind::Memory
        );

        // Absent everywhere → the in-memory default.
        assert_eq!(
            DlqStoreKind::resolve(None, no_env).expect("a known store"),
            DlqStoreKind::Memory
        );

        // Env overrides the compiled value (production tuning without recompiling).
        let env_pg =
            |key: &str| (key == "FRAISEQL_FUNCTIONS_DLQ_STORE").then(|| "postgres".to_string());
        assert_eq!(
            DlqStoreKind::resolve(Some("memory"), env_pg).expect("a known store"),
            DlqStoreKind::Postgres
        );
        let env_mem =
            |key: &str| (key == "FRAISEQL_FUNCTIONS_DLQ_STORE").then(|| "memory".to_string());
        assert_eq!(
            DlqStoreKind::resolve(Some("postgres"), env_mem).expect("a known store"),
            DlqStoreKind::Memory
        );
    }

    fn definition(name: &str, re_runnable: bool, retry: Option<RetryConfig>) -> FunctionDefinition {
        FunctionDefinition {
            name: name.to_string(),
            trigger: "after:mutation:Entity:insert".to_string(),
            runtime: RuntimeType::Wasm,
            timeout_ms: None,
            run_as: None,
            when: Vec::new(),
            re_runnable,
            retry,
            timezone: None,
            operations: None,
            env: Vec::new(),
        }
    }

    #[test]
    fn env_overrides_layer_over_retry_defaults() {
        let env: HashMap<&str, &str> = [
            ("FRAISEQL_FUNCTIONS_RETRY_MAX_ATTEMPTS", "9"),
            ("FRAISEQL_FUNCTIONS_DLQ_MAX_SIZE", "500"),
        ]
        .into_iter()
        .collect();

        let defaults =
            DispatchDefaults::from_getter(|key| env.get(key).map(|value| (*value).to_string()));

        assert_eq!(defaults.retry.max_attempts, 9, "env overrides the default attempts");
        assert_eq!(defaults.dlq_max_size, Some(500), "env sets the DLQ cap");
        // An untouched knob keeps the library default.
        assert_eq!(defaults.retry.initial_delay_ms, RetryConfig::default().initial_delay_ms);
    }

    #[test]
    fn unset_env_uses_library_defaults() {
        let defaults = DispatchDefaults::from_getter(|_| None);
        assert_eq!(defaults.retry, RetryConfig::default());
        assert_eq!(defaults.dlq_max_size, None, "unbounded DLQ when unset");
    }

    #[test]
    fn resolution_maps_re_runnable_and_per_function_retry() {
        let defaults = DispatchDefaults::from_getter(|_| None); // library defaults
        let per_function = RetryConfig {
            max_attempts: 5,
            ..RetryConfig::default()
        };
        let definitions = vec![
            definition("scoreDeal", true, None),
            definition("chargeCard", false, Some(per_function)),
            definition("sendEmail", false, None),
        ];

        let settings = resolve_dispatch_settings(&definitions, &defaults);

        assert!(settings["scoreDeal"].re_runnable, "re_runnable carried through");
        assert!(!settings["chargeCard"].re_runnable);
        assert_eq!(
            settings["chargeCard"].policy.retry.max_attempts, 5,
            "explicit per-function retry is used"
        );
        assert_eq!(
            settings["sendEmail"].policy.retry.max_attempts, defaults.retry.max_attempts,
            "a function with no retry inherits the default"
        );
    }
}

// ── #594: the fraiseql_query bridge wiring on the dispatched host ────────────

#[cfg(feature = "functions-runtime")]
mod query_bridge_wiring {
    #![allow(clippy::unwrap_used)] // Reason: test module — mutex locks are infallible here

    use std::sync::{Arc, Mutex};

    use fraiseql_core::security::SecurityContext;
    use fraiseql_functions::{
        EventPayload, FunctionObserver, HostContext, ResourceLimits, RunAs,
        host::live::QueryExecutor,
    };

    use super::super::{DurableDispatcher, QueryExecutorFactory, host_context_config};
    use crate::observers::runtime::InMemoryDlq;

    /// A mock executor returning a canned result. The identity it runs under is
    /// captured by the factory closure below (that is where the `run_as` identity is
    /// resolved), so this executor itself is stateless.
    struct RecordingExecutor;

    impl QueryExecutor for RecordingExecutor {
        fn execute_query(
            &self,
            _query: &str,
            _variables: Option<&serde_json::Value>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = fraiseql_error::Result<serde_json::Value>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async { Ok(serde_json::json!({ "data": { "ok": true } })) })
        }
    }

    /// Build a factory that records the identity each dispatched host's queries run under:
    /// the declared one, in the tenant the scope names when the declaration pins none.
    fn recording_factory() -> (QueryExecutorFactory, Arc<Mutex<Option<SecurityContext>>>) {
        let captured: Arc<Mutex<Option<SecurityContext>>> = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&captured);
        let factory: QueryExecutorFactory =
            Arc::new(move |scope: crate::query_bridge::BridgeScope| {
                let tenant = scope.tenant.as_ref().map(fraiseql_core::types::TenantId::as_str);
                *sink.lock().unwrap() = Some(scope.identity.for_message(tenant).into_context());
                Arc::new(RecordingExecutor) as Arc<dyn QueryExecutor>
            });
        (factory, captured)
    }

    fn dispatcher(
        query_executor_factory: Option<QueryExecutorFactory>,
        run_as: Option<RunAs>,
    ) -> DurableDispatcher {
        DurableDispatcher {
            observer: Arc::new(FunctionObserver::new()),
            host_config: host_context_config(&[]),
            limits: ResourceLimits::default(),
            dlq: Arc::new(InMemoryDlq::new_with_max(None)),
            source: fraiseql_observers::DispatchSource::AfterMutation,
            sender_resolver: None,
            email_transport: None,
            idempotency_key: None,
            query_executor_factory,
            run_as,
            operations: fraiseql_functions::host::declared_operations::DeclaredOperations::default(
            ),
            caller: None,
            tenant: None,
            lease: None,
            storage: None,
        }
    }

    fn payload() -> EventPayload {
        EventPayload {
            trigger_type: "after:mutation:recordApproval".to_string(),
            entity:       "Order".to_string(),
            event_kind:   "update".to_string(),
            data:         serde_json::json!({ "new": { "id": 1 } }),
            timestamp:    fraiseql_time::Timestamp::now(),
        }
    }

    #[tokio::test]
    async fn without_a_factory_the_bridge_is_unconfigured() {
        // No factory ⇒ the dispatched host has no query executor, so a function's
        // `fraiseql_query` fails "query executor not configured" — the pre-#594
        // behavior, preserved for a server with no request-path executor.
        let host = dispatcher(None, None).build_host("notify", payload(), "tok-1");
        let err = host
            .query("mutation { x }", serde_json::json!({}))
            .await
            .expect_err("no executor");
        assert!(err.to_string().contains("query executor not configured"));
    }

    #[tokio::test]
    async fn a_factory_wires_the_bridge_under_the_run_as_ceiling() {
        // #594: with a factory, the dispatched host CAN issue `fraiseql_query`, and
        // it runs under this function's `run_as` identity (audited as
        // `system_job:<function-name>`).
        let (factory, captured) = recording_factory();
        let run_as = RunAs {
            roles:           vec!["order_writer".to_string()],
            scopes:          vec!["write:order".to_string()],
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };
        let host = dispatcher(Some(factory), Some(run_as)).build_host(
            "recordApproval",
            payload(),
            "tok-2",
        );

        let value = host
            .query("mutation { recordApproval(id: 1) { id } }", serde_json::json!({}))
            .await
            .expect("the bridge is wired");
        assert_eq!(value, serde_json::json!({ "data": { "ok": true } }));

        // The write ran under the function's ceiling, audited as its system job.
        let identity = captured.lock().unwrap().clone().expect("identity captured");
        assert_eq!(identity.user_id.0, "system_job:recordApproval");
        assert!(identity.has_role("order_writer"));
        assert!(identity.has_scope("write:order"));
        assert_eq!(identity.request_id, "tok-2", "identity correlates the dispatch token");
    }

    /// #840: the after:mutation host config has an env-var allowlist producer:
    /// `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS`.
    #[test]
    fn host_context_config_reads_the_env_var_allowlist() {
        use super::super::host_context_config_from;

        // No producer key set → deny-by-default (empty).
        let config = host_context_config_from(&[], |_| None);
        assert!(config.allowed_env_vars.is_empty());

        // Comma-split and trimmed.
        let config = host_context_config_from(&[], |key| {
            (key == "FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS")
                .then(|| " LLM_API_KEY, QONTO_API_KEY ".to_string())
        });
        assert!(config.allowed_env_vars.contains("LLM_API_KEY"));
        assert!(config.allowed_env_vars.contains("QONTO_API_KEY"));
        assert_eq!(config.allowed_env_vars.len(), 2);
    }

    /// A function refused a variable is told what is missing: the function's own `env`
    /// when it does not declare the variable, the operator's grant when it declares it and
    /// the grant does not name it. Neither names the sources allowlist, which does not
    /// grant a function.
    #[test]
    fn a_refused_variable_names_what_the_function_is_missing() {
        use fraiseql_functions::host::live::LiveHostContext;

        use super::super::host_context_config_from;

        let payload = || EventPayload {
            trigger_type: "after:mutation:createOrder".to_string(),
            entity:       "Order".to_string(),
            event_kind:   "insert".to_string(),
            data:         serde_json::json!({}),
            timestamp:    fraiseql_time::Timestamp::now(),
        };
        let grant = |key: &str| {
            (key == "FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS").then(|| "GRANTED_VARIABLE".to_string())
        };

        // Granted by the operator, not declared by the function.
        let host = LiveHostContext::new(payload(), host_context_config_from(&[], grant));
        let undeclared = host
            .env_var("GRANTED_VARIABLE")
            .expect_err("a variable the function does not declare is refused")
            .to_string();
        assert!(
            undeclared.contains("`env`")
                && undeclared.contains("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS"),
            "the refusal names the function's `env`, and the grant it also needs: {undeclared}"
        );

        // Declared by the function, not granted by the operator.
        let mut config = host_context_config_from(&[], |_| None);
        config.declared_env_vars.insert("UNGRANTED_VARIABLE".to_string());
        let host = LiveHostContext::new(payload(), config);
        let ungranted = host
            .env_var("UNGRANTED_VARIABLE")
            .expect_err("a variable the operator does not grant is refused")
            .to_string();
        assert!(
            ungranted.contains("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS")
                && !ungranted.contains("`env`"),
            "the refusal names the operator's grant, which is what is missing: {ungranted}"
        );

        for refusal in [&undeclared, &ungranted] {
            assert!(
                !refusal.contains("allowed_env_vars`"),
                "the refusal names no configuration key for the grant: {refusal}"
            );
            assert!(
                !refusal.contains("[sources]") && !refusal.contains("FRAISEQL_SOURCES"),
                "the refusal names no sources setting: {refusal}"
            );
        }
    }

    // ── #803: the dispatched host's identity ─────────────────────────────────

    /// #803: with no triggering caller, the dispatched host's `auth_context`
    /// reflects the function's own `run_as` identity — never the pre-fix
    /// hard-coded `anonymous` placeholder.
    #[tokio::test]
    async fn dispatched_host_auth_context_reflects_the_run_as_identity() {
        let run_as = RunAs {
            roles:           vec!["order_writer".to_string()],
            scopes:          vec!["write:order".to_string()],
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };
        let host = dispatcher(None, Some(run_as)).build_host("recordApproval", payload(), "tok-3");
        let auth = host.auth_context().expect("auth context");
        assert_eq!(auth["sub"], "system_job:recordApproval");
        assert_eq!(auth["tenant_id"], "acme");
        assert_eq!(auth["roles"][0], "order_writer");
    }

    /// The 2.17.0 review (#1550): a function with no `run_as` tenant writes within the
    /// tenant whose write triggered it, so its writes reach that tenant's executor (its
    /// schema, its quota) rather than the default one. A function pinned to a tenant keeps
    /// its own: the caller's tenant narrows an unscoped ceiling, never replaces a scoped one.
    #[tokio::test]
    async fn the_bridge_writes_within_the_triggering_callers_tenant() {
        let caller = || {
            SecurityContext::system_job(
                "caller",
                "req",
                Vec::new(),
                Vec::new(),
                Some("tenant-7".into()),
            )
        };
        let tenant_of = |run_as: Option<RunAs>| async move {
            let (factory, captured) = recording_factory();
            let mut dispatcher = dispatcher(Some(factory), run_as);
            dispatcher.caller = Some(caller());
            let host = dispatcher.build_host("recordApproval", payload(), "tok-6");
            let _ = host.query("mutation { x }", serde_json::json!({})).await;
            let identity = captured.lock().unwrap().clone().expect("identity captured");
            identity.tenant_id.map(|t| t.0)
        };

        assert_eq!(tenant_of(None).await.as_deref(), Some("tenant-7"), "unscoped: the caller's");
        let pinned = RunAs {
            roles:           Vec::new(),
            scopes:          Vec::new(),
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };
        assert_eq!(tenant_of(Some(pinned)).await.as_deref(), Some("acme"), "pinned: its own");
    }

    /// A write committed by a tenant's executor dispatches within that tenant, whoever made
    /// it: an unauthenticated write addressed to the tenant by its host or `X-Tenant-ID` has
    /// no caller to read a tenant off, and must not reach the default executor. The
    /// executor's tenant is the write's, so it wins over a caller's; a pinned ceiling still
    /// keeps its own.
    #[tokio::test]
    async fn the_bridge_writes_within_the_tenant_whose_executor_committed_the_write() {
        let tenant_of = |run_as: Option<RunAs>, caller_tenant: Option<&'static str>| async move {
            let (factory, captured) = recording_factory();
            let mut dispatcher = dispatcher(Some(factory), run_as);
            dispatcher.tenant = Some("tenant-9".to_string());
            dispatcher.caller = caller_tenant.map(|tenant| {
                SecurityContext::system_job(
                    "caller",
                    "req",
                    Vec::new(),
                    Vec::new(),
                    Some(tenant.into()),
                )
            });
            let host = dispatcher.build_host("recordApproval", payload(), "tok-7");
            let _ = host.query("mutation { x }", serde_json::json!({})).await;
            let identity = captured.lock().unwrap().clone().expect("identity captured");
            identity.tenant_id.map(|t| t.0)
        };

        assert_eq!(
            tenant_of(None, None).await.as_deref(),
            Some("tenant-9"),
            "anonymous: the write's"
        );
        assert_eq!(
            tenant_of(None, Some("tenant-7")).await.as_deref(),
            Some("tenant-9"),
            "a caller's tenant does not override the write's"
        );
        let pinned = RunAs {
            roles:           Vec::new(),
            scopes:          Vec::new(),
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };
        assert_eq!(tenant_of(Some(pinned), None).await.as_deref(), Some("acme"), "pinned: its own");
    }

    /// #803: an after:mutation dispatch triggered by an authenticated request
    /// surfaces THAT caller in `auth_context` (docs/architecture/functions.md:
    /// "the caller's authenticated context") — while the query bridge keeps the
    /// function's `run_as` ceiling.
    #[tokio::test]
    async fn dispatched_host_auth_context_prefers_the_triggering_caller() {
        let caller = SecurityContext {
            user_id:          fraiseql_core::types::UserId("user-42".to_string()),
            roles:            vec!["sales_rep".to_string()],
            scopes:           vec![],
            tenant_id:        Some(fraiseql_core::types::TenantId::new("tenant-7")),
            expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            request_id:       "req-42".to_string(),
            ip_address:       None,
            attributes:       std::collections::HashMap::from([
                ("tenant_id".to_string(), serde_json::json!("tenant-7")),
                ("org_id".to_string(), serde_json::json!("tenant-7")),
            ]),
            issuer:           None,
            audience:         None,
            email:            Some("rep@outreach.example".to_string()),
            display_name:     Some("Sales Rep".to_string()),
        };
        let (factory, captured) = recording_factory();
        let run_as = RunAs {
            roles:           vec!["order_writer".to_string()],
            scopes:          vec![],
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };
        let mut dispatcher = dispatcher(Some(factory), Some(run_as));
        dispatcher.caller = Some(caller);
        let host = dispatcher.build_host("recordApproval", payload(), "tok-4");

        // The host identity is the triggering caller…
        let auth = host.auth_context().expect("auth context");
        assert_eq!(auth["sub"], "user-42");
        assert_eq!(auth["email"], "rep@outreach.example");
        assert_eq!(auth["tenant_id"], "tenant-7");

        // …while the query bridge stays under the function's run_as ceiling.
        let _ = host.query("mutation { x }", serde_json::json!({})).await;
        let identity = captured.lock().unwrap().clone().expect("identity captured");
        assert_eq!(identity.user_id.0, "system_job:recordApproval");
        assert!(identity.has_role("order_writer"));
    }

    /// #803: `send_email` succeeds on the dispatch path once the host carries
    /// the triggering caller's verified identity — pre-fix it refused
    /// unconditionally (the anonymous placeholder has no sending address), so
    /// the whole `build_send_email_wiring` was dead on arrival.
    #[tokio::test]
    async fn dispatched_host_send_email_succeeds_for_an_authenticated_caller() {
        use fraiseql_functions::{
            LoginEmailSender, SendContext, SendEmailRequest, SendEmailResponse, SenderIdentity,
        };

        /// Records the sender + tenant the host resolved, returns success.
        struct RecordingTransport {
            seen: Arc<Mutex<Option<(SenderIdentity, Option<String>)>>>,
        }
        impl fraiseql_functions::EmailTransport for RecordingTransport {
            fn send<'a>(
                &'a self,
                sender: &'a SenderIdentity,
                _request: &'a SendEmailRequest,
                context: SendContext<'a>,
            ) -> fraiseql_functions::outbound::BoxFuture<
                'a,
                fraiseql_error::Result<SendEmailResponse>,
            > {
                let seen = Arc::clone(&self.seen);
                let sender = sender.clone();
                let tenant = context.tenant.map(ToString::to_string);
                Box::pin(async move {
                    *seen.lock().unwrap() = Some((sender, tenant));
                    Ok(SendEmailResponse {
                        accepted:   true,
                        message_id: Some("msg-1".to_string()),
                    })
                })
            }
        }

        let caller = SecurityContext {
            user_id:          fraiseql_core::types::UserId("user-42".to_string()),
            roles:            vec![],
            scopes:           vec![],
            tenant_id:        Some(fraiseql_core::types::TenantId::new("tenant-7")),
            expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            request_id:       "req-42".to_string(),
            ip_address:       None,
            attributes:       std::collections::HashMap::from([
                ("tenant_id".to_string(), serde_json::json!("tenant-7")),
                ("org_id".to_string(), serde_json::json!("tenant-7")),
            ]),
            issuer:           None,
            audience:         None,
            email:            Some("rep@outreach.example".to_string()),
            display_name:     Some("Sales Rep".to_string()),
        };

        let seen = Arc::new(Mutex::new(None));
        let mut dispatcher = dispatcher(None, None);
        dispatcher.sender_resolver = Some(Arc::new(LoginEmailSender));
        dispatcher.email_transport = Some(Arc::new(RecordingTransport {
            seen: Arc::clone(&seen),
        }));
        dispatcher.caller = Some(caller);
        let host = dispatcher.build_host("followUp", payload(), "tok-5");

        let response = host
            .send_email(&SendEmailRequest {
                to:       "prospect@example.com".to_string(),
                subject:  "hello".to_string(),
                text:     Some("world".to_string()),
                html:     None,
                reply_to: None,
            })
            .await
            .expect("send_email succeeds for an authenticated caller with a verified address");
        assert!(response.accepted);

        let (sender, tenant) = seen.lock().unwrap().clone().expect("transport reached");
        assert_eq!(sender.address, "rep@outreach.example", "the from is the caller's address");
        assert_eq!(
            tenant.as_deref(),
            Some("tenant-7"),
            "the send-status/suppression rows are scoped to the caller's tenant, not NULL"
        );
    }

    #[tokio::test]
    async fn after_ingest_bridge_runs_under_the_run_as_ceiling() {
        // #594 (ingest half): the same `run_as`→bridge wiring proven above for
        // after:mutation, but driven by an inbound-message-shaped payload — the
        // normalized `InboundMessage` a Source adapter puts on the durable spine and
        // that `spawn_after_ingest` hands to the dispatcher. This bypasses the
        // Postgres spine (`inbound::spine`, tested separately) and drives `build_host`
        // directly, exactly as the after:mutation case bypasses the HTTP route: the
        // dispatched host's `fraiseql_query` write must run under the after:ingest
        // function's `run_as` ceiling, audited as `system_job:<function-name>`.
        use fraiseql_functions::{InboundMessage, IngestSource, IngestTrigger};

        let (factory, captured) = recording_factory();
        let run_as = RunAs {
            roles:           vec!["ticket_writer".to_string()],
            scopes:          vec!["write:ticket".to_string()],
            tenant:          Some("acme".to_string()),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        };

        // The event payload an after:ingest function receives: the whole normalized
        // message rendered by the real `IngestTrigger::build_payload`, so its shape
        // (`after:ingest:<source>` trigger type, `event_kind = "ingest"`) matches what
        // the spine dispatches — not a hand-built mutation payload.
        let message = InboundMessage::new(
            IngestSource::Webhook {
                provider: "stripe".to_string(),
            },
            "evt_9f8",
            fraiseql_time::Timestamp::now(),
        );
        let payload = IngestTrigger {
            function_name: "ingestPayment".to_string(),
            source:        None,
        }
        .build_payload(&message);
        assert_eq!(payload.trigger_type, "after:ingest:webhook:stripe");
        assert_eq!(payload.event_kind, "ingest");

        // Tag the dispatcher AfterIngest (its DLQ/metrics identity) and drive it.
        let mut dispatcher = dispatcher(Some(factory), Some(run_as));
        dispatcher.source = fraiseql_observers::DispatchSource::AfterIngest;
        let host = dispatcher.build_host("ingestPayment", payload, "ingest-tok-1");

        let value = host
            .query("mutation { recordPayment(event: \"evt_9f8\") { id } }", serde_json::json!({}))
            .await
            .expect("the after:ingest bridge is wired");
        assert_eq!(value, serde_json::json!({ "data": { "ok": true } }));

        // The write ran under the after:ingest function's ceiling, audited as its
        // system job — identity carries the granted roles/scopes and the tenant.
        let identity = captured.lock().unwrap().clone().expect("identity captured");
        assert_eq!(identity.user_id.0, "system_job:ingestPayment");
        assert!(identity.has_role("ticket_writer"));
        assert!(identity.has_scope("write:ticket"));
        assert_eq!(
            identity.tenant_id.as_ref().map(|tenant| tenant.0.as_str()),
            Some("acme"),
            "the ceiling's tenant scopes the ingest write"
        );
        assert_eq!(identity.request_id, "ingest-tok-1", "identity correlates the dispatch token");
    }

    #[tokio::test]
    async fn a_function_without_run_as_is_fail_closed() {
        // A factory but no `run_as` ⇒ the bridge is wired but runs under an anonymous
        // system_job with no authority: RLS/field-authz deny writes.
        let (factory, captured) = recording_factory();
        let host = dispatcher(Some(factory), None).build_host("purge", payload(), "tok-3");
        let _ = host.query("query { me { id } }", serde_json::json!({})).await;

        let identity = captured.lock().unwrap().clone().expect("identity captured");
        assert_eq!(identity.user_id.0, "system_job:purge");
        assert!(identity.roles.is_empty(), "fail-closed: no roles");
        assert!(identity.scopes.is_empty(), "fail-closed: no scopes");
        assert!(identity.tenant_id.is_none(), "fail-closed: no tenant");
    }
}

// ── #597: `when` predicates gate the planner (no dispatch on non-match) ──────

#[test]
fn when_predicate_produces_no_dispatch_on_non_matching_update() {
    use fraiseql_functions::{RuntimeType, triggers::TriggerPredicate};

    // A function that only fires when `status` transitions to "approved".
    let mut def = FunctionDefinition::new(
        "notify_approved",
        "after:mutation:Order:update",
        RuntimeType::Wasm,
    );
    def.when = vec![TriggerPredicate {
        field:      "status".to_string(),
        eq:         None,
        changed_to: Some(json!("approved")),
    }];

    let registry = TriggerRegistry::load_from_definitions(&[def]).expect("valid when");
    let module_registry: HashMap<String, FunctionModule> =
        HashMap::from([("notify_approved".to_string(), module("notify_approved"))]);
    let hooks =
        BeforeMutationHooks::new(registry, module_registry, Arc::new(FunctionObserver::new()));

    let update = MutationOperation::Update {
        table: "tb_order".to_string(),
    };

    // The after:mutation path carries only the after-image (no pre-image), so
    // `changed_to` gates on `new.status == v`. An update whose result is NOT the
    // target value produces no dispatch record at all (predicate false).
    let other_value = json!({ "id": "o1", "status": "rejected" });
    assert!(
        plan_after_mutation_dispatch(&hooks, &committed("Order", &update, &other_value, 0))
            .is_empty(),
        "a predicate-false update produces no dispatch (no record, not a skipped dispatch)"
    );

    // An update to the target value fires. (The pre-image is absent here, so
    // `changed_to` cannot distinguish a transition from a re-save — full transition
    // detection needs the pre-image, i.e. the after:capture path with
    // `pre_image=True`. Documented in functions.md.) The row is the function's whole
    // entity, so the predicate reads `status` whether or not a client selected it.
    let to_target = json!({ "id": "o1", "status": "approved" });
    assert_eq!(
        plan_after_mutation_dispatch(&hooks, &committed("Order", &update, &to_target, 0)).len(),
        1,
        "an update to the target value fires the predicate function"
    );
}

// ── #366: after:capture dispatch (loop-safe, predicate-aware) ───────────────

#[cfg(feature = "functions-runtime")]
mod after_capture {
    #![allow(clippy::unwrap_used)] // Reason: test module

    use fraiseql_functions::RuntimeType;
    use fraiseql_observers::{
        DispatchSource, EntityEvent as ObserverEntityEvent, EventKind as ObserverEventKind,
    };

    use super::{
        super::{
            CAPTURED_WRITE_MARKER, dispatch_idempotency_token, observer_event_to_capture,
            plan_after_capture_dispatch,
        },
        *,
    };

    fn capture_hooks(name: &str, trigger: &str) -> BeforeMutationHooks {
        let def = FunctionDefinition::new(name, trigger, RuntimeType::Wasm);
        let registry =
            TriggerRegistry::load_from_definitions(&[def]).expect("valid capture trigger");
        let modules: HashMap<String, FunctionModule> =
            HashMap::from([(name.to_string(), module(name))]);
        BeforeMutationHooks::new(registry, modules, Arc::new(FunctionObserver::new()))
    }

    fn captured_insert(
        entity: &str,
        data: serde_json::Value,
        cdc: Option<&str>,
    ) -> ObserverEntityEvent {
        let mut e = ObserverEntityEvent::new(
            ObserverEventKind::Created,
            entity.to_string(),
            uuid::Uuid::new_v4(),
            data,
        );
        e.cdc_source = cdc.map(String::from);
        e
    }

    #[test]
    fn dispatches_only_genuinely_captured_writes() {
        let hooks = capture_hooks("onCapture", "after:capture:Order:insert");
        let data = json!({ "id": "o1", "status": "new" });

        // A captured write (cdc_source = fallback_trigger) → one after:capture plan.
        let captured = captured_insert("Order", data.clone(), Some(CAPTURED_WRITE_MARKER));
        let (event, cdc) = observer_event_to_capture(&captured).expect("insert converts");
        let plans = plan_after_capture_dispatch(&hooks, &event, cdc.as_deref());
        assert_eq!(plans.len(), 1, "a captured write drives after:capture");
        assert_eq!(plans[0].payload.trigger_type, "after:capture:onCapture");
        assert_eq!(plans[0].payload.data["new"]["id"], "o1");

        // An executor/mediated write (no marker) → NO dispatch (loop safety).
        let executor_write = captured_insert("Order", data, None);
        let (event, cdc) = observer_event_to_capture(&executor_write).expect("insert converts");
        assert!(
            plan_after_capture_dispatch(&hooks, &event, cdc.as_deref()).is_empty(),
            "a non-captured (executor) write never dispatches after:capture — loop safety"
        );
    }

    #[test]
    fn delete_reports_removed_row_as_old() {
        let hooks = capture_hooks("onDelete", "after:capture:Order:delete");
        let mut ev = ObserverEntityEvent::new(
            ObserverEventKind::Deleted,
            "Order".to_string(),
            uuid::Uuid::new_v4(),
            json!({ "id": "o9" }),
        );
        ev.cdc_source = Some(CAPTURED_WRITE_MARKER.to_string());

        let (event, cdc) = observer_event_to_capture(&ev).expect("delete converts");
        let plans = plan_after_capture_dispatch(&hooks, &event, cdc.as_deref());
        assert_eq!(plans.len(), 1);
        assert_eq!(
            plans[0].payload.data["old"]["id"], "o9",
            "delete reports the removed row as old"
        );
        assert!(plans[0].payload.data["new"].is_null());
    }

    #[test]
    fn predicates_compose_on_capture_payloads() {
        use fraiseql_functions::triggers::TriggerPredicate;
        // A capture function that only fires when status == "shipped".
        let mut def =
            FunctionDefinition::new("onShipped", "after:capture:Order:insert", RuntimeType::Wasm);
        def.when = vec![TriggerPredicate {
            field:      "status".to_string(),
            eq:         Some(json!("shipped")),
            changed_to: None,
        }];
        let registry = TriggerRegistry::load_from_definitions(&[def]).expect("valid");
        let modules: HashMap<String, FunctionModule> =
            HashMap::from([("onShipped".to_string(), module("onShipped"))]);
        let hooks = BeforeMutationHooks::new(registry, modules, Arc::new(FunctionObserver::new()));

        // status=new → predicate false → no dispatch.
        let e = captured_insert("Order", json!({ "status": "new" }), Some(CAPTURED_WRITE_MARKER));
        let (ev, cdc) = observer_event_to_capture(&e).unwrap();
        assert!(plan_after_capture_dispatch(&hooks, &ev, cdc.as_deref()).is_empty());

        // status=shipped → predicate true → dispatch.
        let e =
            captured_insert("Order", json!({ "status": "shipped" }), Some(CAPTURED_WRITE_MARKER));
        let (ev, cdc) = observer_event_to_capture(&e).unwrap();
        assert_eq!(plan_after_capture_dispatch(&hooks, &ev, cdc.as_deref()).len(), 1);
    }

    // #366: a capture dispatch's idempotency token is stable per change-log row, so a
    // redelivery after a crash (the reader re-processing the same row) re-derives the
    // same token — the at-most-once guarantee for a money/mail after:capture side
    // effect. The token keys on the row image (entity + event kind + old/new), never
    // the processing timestamp or the event id.
    #[test]
    fn capture_dispatch_token_is_stable_per_change_log_row() {
        let hooks = capture_hooks("reconcile", "after:capture:Order:insert");

        // Derive the dispatch token for a captured row via the real capture path.
        // Each call mints a fresh event id + timestamp (as a redelivery would), so an
        // equal token proves the derivation ignores them.
        let token = |data: serde_json::Value| -> String {
            let event = captured_insert("Order", data, Some(CAPTURED_WRITE_MARKER));
            let (fn_event, cdc) = observer_event_to_capture(&event).expect("capture event");
            let plans = plan_after_capture_dispatch(&hooks, &fn_event, cdc.as_deref());
            let plan = plans.first().expect("one capture plan");
            dispatch_idempotency_token(
                None,
                DispatchSource::AfterCapture,
                "reconcile",
                &plan.payload,
            )
        };

        let row = json!({ "id": "o-1", "status": "approved" });
        let first = token(row.clone());
        let redelivery = token(row); // same row image, fresh event id + timestamp
        assert_eq!(
            first, redelivery,
            "redelivery of the same captured row re-derives the same token (at-most-once)"
        );

        // A genuinely different row image derives a different token.
        let other = token(json!({ "id": "o-2", "status": "approved" }));
        assert_ne!(first, other, "a different captured row derives a different token");
    }
}

// ── #1627: a function's declared `timeout_ms` bounds its after-trigger dispatch ──

#[cfg(feature = "functions-runtime")]
mod declared_limits {
    use std::time::Duration;

    use super::{
        super::{base_dispatcher, plan_dispatcher},
        *,
    };
    use crate::{schema::loader::FunctionsConfig, subsystems::FunctionsSubsystem};

    /// Hooks resolved from `definitions` through the boot seam the server uses, so the
    /// declared limits travel the same path they do in production.
    fn hooks_from(definitions: Vec<FunctionDefinition>) -> BeforeMutationHooks {
        let trigger_registry =
            TriggerRegistry::load_from_definitions(&definitions).expect("valid triggers");
        let module_registry =
            definitions.iter().map(|def| (def.name.clone(), module(&def.name))).collect();
        FunctionsSubsystem {
            observer: Arc::new(FunctionObserver::new()),
            trigger_registry,
            module_registry,
            config: FunctionsConfig {
                module_dir: "/functions".into(),
                shared_dir: None,
                dlq_store: None,
                definitions,
            },
        }
        .into_before_mutation_hooks()
    }

    /// The `max_duration` the after:mutation dispatcher gives `createOrder`'s function.
    fn dispatched_max_duration(def: FunctionDefinition) -> Duration {
        let hooks = hooks_from(vec![def]);
        let plans = plan(&hooks, "Order", &insert("tb_order"), &json!({ "id": 1 }));
        assert_eq!(plans.len(), 1, "the trigger matches the committed insert");
        let base = base_dispatcher(
            &hooks,
            fraiseql_observers::DispatchSource::AfterMutation,
            None,
            None,
            None,
            None,
        );
        let (dispatcher, _setting) = plan_dispatcher(&base, &hooks, &plans[0]);
        dispatcher.limits.max_duration
    }

    #[test]
    fn a_declared_timeout_bounds_the_after_mutation_dispatch() {
        let def =
            FunctionDefinition::new("onOrder", "after:mutation:Order:insert", RuntimeType::Wasm)
                .with_timeout(100);
        assert_eq!(dispatched_max_duration(def), Duration::from_millis(100));
    }

    #[test]
    fn an_undeclared_timeout_keeps_the_default() {
        let def =
            FunctionDefinition::new("onOrder", "after:mutation:Order:insert", RuntimeType::Wasm);
        assert_eq!(dispatched_max_duration(def), Duration::from_secs(5));
    }

    /// The host a dispatch builds admits only the operations its function declares: any
    /// other root field gets the unknown-field answer, and a declared one goes on to the
    /// bridge (unwired here, so it answers that no executor is configured).
    #[tokio::test]
    async fn the_dispatched_host_admits_only_the_declared_operations() {
        use fraiseql_functions::HostContext;

        let def =
            FunctionDefinition::new("onOrder", "after:mutation:Order:insert", RuntimeType::Wasm)
                .with_operations(vec!["orders".to_string()]);
        let hooks = hooks_from(vec![def]);
        let plans = plan(&hooks, "Order", &insert("tb_order"), &json!({ "id": 1 }));
        let base = base_dispatcher(
            &hooks,
            fraiseql_observers::DispatchSource::AfterMutation,
            None,
            None,
            None,
            None,
        );
        let (dispatcher, _setting) = plan_dispatcher(&base, &hooks, &plans[0]);
        let host = dispatcher.build_host("onOrder", plans[0].payload.clone(), "token");

        let refused = host.query("{ hidden { id } }", serde_json::Value::Null).await;
        assert!(
            matches!(&refused, Err(fraiseql_error::FraiseQLError::Validation { message, path: None })
                if message == "Query 'hidden' not found in schema"),
            "{refused:?}"
        );
        let declared = host.query("{ orders { id } }", serde_json::Value::Null).await;
        assert!(
            matches!(declared, Err(fraiseql_error::FraiseQLError::Unsupported { .. })),
            "the declared operation must reach the bridge: {declared:?}"
        );
    }
}

// ── The bridge charges a tenant's cost budgets ───────────────────────────────

/// A dispatched function's queries are charged to the tenant whose write triggered it,
/// whatever tenant its `run_as` ceiling is pinned to; to its `run_as` tenant when nothing
/// triggering carried one. The charge is the job's: the `run_as` principal's actor class.
///
/// Every tenant here refuses any query by its cost (a budget of 0), so the refusal names
/// the tenant charged.
#[cfg(feature = "functions-runtime")]
mod bridge_cost_budget {
    #![allow(clippy::unwrap_used, clippy::panic)] // Reason: test module, a wrong outcome fails loudly

    use std::{collections::HashMap, sync::Arc};

    use arc_swap::ArcSwap;
    use fraiseql_core::{
        runtime::Executor,
        schema::{CompiledSchema, QueryDefinition},
        security::{ActorType, SecurityContext},
        types::TenantId,
    };
    use fraiseql_error::FraiseQLError;
    use fraiseql_functions::{EventPayload, FunctionObserver, HostContext, ResourceLimits, RunAs};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use super::super::{DurableDispatcher, host_context_config, make_query_executor_factory};
    use crate::{
        observers::runtime::InMemoryDlq,
        query_bridge::ExecutorSource,
        tenancy::registry::{ActorCostBudget, TenantExecutorRegistry, TenantQuota},
    };

    const QUERY: &str = "{ users { id } }";

    fn executor() -> Arc<Executor> {
        let mut schema = CompiledSchema::default();
        schema.queries.push(QueryDefinition::new("users", "User"));
        Arc::new(Executor::read_only(schema, Arc::new(FailingAdapter::new())))
    }

    /// A budget no query fits.
    fn refusing() -> TenantQuota {
        TenantQuota {
            cost_budget: Some(0),
            ..TenantQuota::default()
        }
    }

    /// `acme` and `corp`, each with `quota`.
    fn registry(quota: &TenantQuota) -> Arc<TenantExecutorRegistry> {
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(ArcSwap::from(executor()))));
        for key in ["acme", "corp"] {
            registry.upsert_with_quota(key, executor(), quota.clone());
        }
        registry
    }

    fn run_as(tenant: Option<&str>) -> RunAs {
        RunAs {
            roles:           vec!["reader".to_string()],
            scopes:          Vec::new(),
            tenant:          tenant.map(str::to_string),
            user_id:         None,
            static_enriched: std::collections::BTreeMap::new(),
        }
    }

    /// The result of one bridge query by a function dispatched with the given trigger
    /// tenant, caller and `run_as`.
    async fn bridge_query(
        registry: Arc<TenantExecutorRegistry>,
        tenant: Option<&str>,
        caller: Option<SecurityContext>,
        run_as: RunAs,
    ) -> fraiseql_error::Result<serde_json::Value> {
        let dispatcher = DurableDispatcher {
            observer: Arc::new(FunctionObserver::new()),
            host_config: host_context_config(&[]),
            limits: ResourceLimits::default(),
            dlq: Arc::new(InMemoryDlq::new_with_max(None)),
            source: fraiseql_observers::DispatchSource::AfterMutation,
            sender_resolver: None,
            email_transport: None,
            idempotency_key: None,
            query_executor_factory: Some(make_query_executor_factory(ExecutorSource::tenants(
                registry,
            ))),
            run_as: Some(run_as),
            operations: fraiseql_functions::host::declared_operations::DeclaredOperations::default(
            ),
            caller,
            tenant: tenant.map(str::to_string),
            lease: None,
            storage: None,
        };
        let payload = EventPayload {
            trigger_type: "after:mutation:createOrder".to_string(),
            entity:       "Order".to_string(),
            event_kind:   "insert".to_string(),
            data:         serde_json::json!({ "new": { "id": 1 } }),
            timestamp:    fraiseql_time::Timestamp::now(),
        };
        dispatcher
            .build_host("onOrder", payload, "tok-cost")
            .query(QUERY, serde_json::json!({}))
            .await
    }

    /// Refused by `tenant`'s cost budget.
    fn assert_charged_to(result: fraiseql_error::Result<serde_json::Value>, tenant: &str) {
        match result {
            Err(FraiseQLError::CostExceeded { message, .. }) => assert!(
                message.contains(&format!("Tenant '{tenant}'")),
                "charged to another tenant: {message}"
            ),
            other => panic!("the bridge query was not charged to {tenant}: {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_triggering_tenant_is_charged_not_a_pinned_run_as() {
        let result =
            bridge_query(registry(&refusing()), Some("acme"), None, run_as(Some("corp"))).await;
        assert_charged_to(result, "acme");
    }

    #[tokio::test]
    async fn the_callers_tenant_is_charged_when_no_write_tenant_was_recorded() {
        let caller = SecurityContext::system_job(
            "caller",
            "req-1",
            Vec::new(),
            Vec::new(),
            Some(TenantId::from("acme")),
        );
        let result =
            bridge_query(registry(&refusing()), None, Some(caller), run_as(Some("corp"))).await;
        assert_charged_to(result, "acme");
    }

    #[tokio::test]
    async fn with_no_trigger_tenant_the_run_as_tenant_is_charged() {
        let result = bridge_query(registry(&refusing()), None, None, run_as(Some("corp"))).await;
        assert_charged_to(result, "corp");
    }

    /// The job's budget, not the tenant-wide one: only the `SystemJob` class is budgeted.
    #[tokio::test]
    async fn the_charge_is_keyed_on_the_system_job_actor() {
        let quota = TenantQuota {
            cost_budget_per_actor: HashMap::from([(
                ActorType::SystemJob,
                ActorCostBudget {
                    per_request: Some(0),
                    per_minute:  None,
                },
            )]),
            ..TenantQuota::default()
        };
        let result = bridge_query(registry(&quota), Some("acme"), None, run_as(None)).await;
        assert_charged_to(result, "acme");
    }

    /// No trigger tenant and an unscoped `run_as`: the default executor runs the query, and
    /// it has no budget to charge.
    #[tokio::test]
    async fn an_unscoped_run_as_with_no_trigger_tenant_is_charged_nothing() {
        let result = bridge_query(registry(&refusing()), None, None, run_as(None)).await;
        assert!(
            !matches!(result, Err(FraiseQLError::CostExceeded { .. })),
            "a query on the default executor was charged: {result:?}"
        );
    }
}

// ── A spent cost window is retried after its wait, within the run's lease ────

/// A dispatched function whose query a spent per-minute cost window refuses is retried
/// after the window's wait, within its retry policy, and never past the lease the dispatch
/// ledger holds it under. A per-request ceiling stays permanent, and a `re_runnable`
/// function still makes one attempt.
///
/// The guest is a real `TypeScript` function; the bridge is a scripted executor that refuses
/// its first queries as a spent window does, then answers. Time is paused, so every wait
/// is virtual.
#[cfg(feature = "functions-runtime-deno")]
mod window_retry {
    #![allow(clippy::unwrap_used)] // Reason: test module, a wrong outcome fails loudly

    use std::{
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        },
        time::Duration,
    };

    use fraiseql_error::FraiseQLError;
    use fraiseql_functions::{
        EventPayload, FunctionModule, FunctionObserver, ResourceLimits, RuntimeType,
        host::live::QueryExecutor,
        runtime::deno::{DenoConfig, DenoRuntime},
    };
    use fraiseql_observers::{
        BackoffStrategy, DeadLetterQueue, DispatchPolicy, FailurePolicy, RetryConfig,
    };

    use super::super::{
        DispatchOutcome, DurableDispatcher, FunctionDispatchSetting, QueryExecutorFactory,
        host_context_config,
    };
    use crate::observers::runtime::InMemoryDlq;

    /// A guest whose one write's error, if any, fails the run.
    const GUEST: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_query('mutation { recordOrder { id } }', '{}');
    return {};
};
";

    /// What the bridge answers: `refusals` refusals, each naming `wait` (a spent window)
    /// or none (a per-request ceiling), then answers.
    #[derive(Clone)]
    struct Script {
        refusals: u32,
        wait:     Option<u64>,
        calls:    Arc<AtomicU32>,
        writes:   Arc<AtomicU32>,
    }

    impl Script {
        fn new(refusals: u32, wait: Option<u64>) -> Self {
            Self {
                refusals,
                wait,
                calls: Arc::new(AtomicU32::new(0)),
                writes: Arc::new(AtomicU32::new(0)),
            }
        }

        fn calls(&self) -> u32 {
            self.calls.load(Ordering::SeqCst)
        }

        fn writes(&self) -> u32 {
            self.writes.load(Ordering::SeqCst)
        }

        fn factory(&self) -> QueryExecutorFactory {
            let script = self.clone();
            Arc::new(move |_scope| Arc::new(script.clone()) as Arc<dyn QueryExecutor>)
        }
    }

    impl QueryExecutor for Script {
        fn execute_query(
            &self,
            _query: &str,
            _variables: Option<&serde_json::Value>,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = fraiseql_error::Result<serde_json::Value>>
                    + Send
                    + '_,
            >,
        > {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let answer = if call <= self.refusals {
                Err(FraiseQLError::CostExceeded {
                    message:          self.wait.map_or_else(
                        || "the operation's cost of 40 exceeds per_request_max 10".to_string(),
                        |wait| {
                            format!(
                                "Tenant 'acme' per-minute cost budget of 10 is exhausted; \
                                 retry in {wait}s"
                            )
                        },
                    ),
                    cost:             4,
                    limit:            10,
                    retry_after_secs: self.wait,
                })
            } else {
                self.writes.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({ "data": { "recordOrder": { "id": 1 } } }))
            };
            Box::pin(async move { answer })
        }
    }

    fn deno_observer() -> Arc<FunctionObserver> {
        let mut observer = FunctionObserver::new();
        observer
            .register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default()).unwrap());
        Arc::new(observer)
    }

    fn guest(name: &str) -> FunctionModule {
        FunctionModule::from_source(name.to_string(), GUEST.to_string(), RuntimeType::Deno)
    }

    fn dispatcher(
        script: &Script,
        dlq: Arc<dyn DeadLetterQueue>,
        lease: Option<Duration>,
    ) -> DurableDispatcher {
        DurableDispatcher {
            observer: deno_observer(),
            host_config: host_context_config(&[]),
            limits: ResourceLimits::default(),
            dlq,
            source: fraiseql_observers::DispatchSource::AfterMutation,
            sender_resolver: None,
            email_transport: None,
            idempotency_key: None,
            query_executor_factory: Some(script.factory()),
            run_as: None,
            operations: fraiseql_functions::host::declared_operations::DeclaredOperations::default(
            ),
            caller: None,
            tenant: None,
            lease,
            storage: None,
        }
    }

    fn payload() -> EventPayload {
        EventPayload {
            trigger_type: "after:mutation:createOrder".to_string(),
            entity:       "Order".to_string(),
            event_kind:   "insert".to_string(),
            data:         serde_json::json!({ "new": { "id": 1 } }),
            timestamp:    fraiseql_time::Timestamp::now(),
        }
    }

    /// Durable, `max_attempts` attempts, no backoff of its own: every wait is the window's.
    fn durable(max_attempts: u32) -> FunctionDispatchSetting {
        FunctionDispatchSetting {
            re_runnable: false,
            policy:      DispatchPolicy::new(
                RetryConfig {
                    max_attempts,
                    initial_delay_ms: 0,
                    max_delay_ms: 0,
                    backoff_strategy: BackoffStrategy::Fixed,
                },
                FailurePolicy::Dlq,
            ),
        }
    }

    const LEASE: Option<Duration> = Some(Duration::from_mins(5));

    /// R5: the refused run is retried once the window's wait has passed, not before; the
    /// retry writes, once, and the dispatch ends dispatched.
    #[tokio::test(start_paused = true)]
    async fn a_window_refusal_is_retried_after_its_wait() {
        let script = Script::new(1, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let start = tokio::time::Instant::now();

        let outcome = dispatcher(&script, dlq.clone(), LEASE)
            .dispatch(guest("onOrder"), payload(), &durable(3))
            .await;

        assert_eq!(outcome, DispatchOutcome::Dispatched);
        assert_eq!(script.calls(), 2, "one refused attempt, one retry");
        assert_eq!(script.writes(), 1, "written once");
        assert!(start.elapsed() >= Duration::from_secs(7), "the retry waited the window out");
        assert_eq!(dlq.function_count(), 0);
    }

    /// R6: a window that never resets is dead-lettered after the policy's attempts, every
    /// one recorded, with the window's wait named.
    #[tokio::test(start_paused = true)]
    async fn a_window_that_never_resets_is_dead_lettered_after_the_policys_attempts() {
        let script = Script::new(u32::MAX, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));

        let outcome = dispatcher(&script, dlq.clone(), LEASE)
            .dispatch(guest("onOrder"), payload(), &durable(3))
            .await;

        assert_eq!(outcome, DispatchOutcome::DeadLettered);
        assert_eq!(script.calls(), 3);
        assert_eq!(script.writes(), 0);
        let rows = dlq.get_pending_functions(10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].attempts, 3, "every attempt recorded");
        assert!(rows[0].error_message.contains("retry in 7s"), "{}", rows[0].error_message);
    }

    /// R3 at dispatch: a per-request ceiling cannot succeed on retry, so its first attempt
    /// is its last.
    #[tokio::test(start_paused = true)]
    async fn a_ceiling_refusal_is_dead_lettered_on_its_first_attempt() {
        let script = Script::new(u32::MAX, None);
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));

        let outcome = dispatcher(&script, dlq.clone(), LEASE)
            .dispatch(guest("onOrder"), payload(), &durable(3))
            .await;

        assert_eq!(outcome, DispatchOutcome::DeadLettered);
        assert_eq!(script.calls(), 1);
        assert_eq!(dlq.get_pending_functions(10).await.unwrap()[0].attempts, 1);
    }

    /// R7: a `re_runnable` function asks for one attempt, and gets one.
    #[tokio::test(start_paused = true)]
    async fn a_re_runnable_function_makes_one_attempt() {
        let script = Script::new(1, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let setting = FunctionDispatchSetting {
            re_runnable: true,
            ..durable(3)
        };

        dispatcher(&script, dlq.clone(), LEASE)
            .dispatch(guest("onOrder"), payload(), &setting)
            .await;

        assert_eq!(script.calls(), 1);
        assert_eq!(script.writes(), 0);
        assert_eq!(dlq.function_count(), 0);
    }

    /// R10: a wait that would end past the lease is not slept: the run is dead-lettered at
    /// once, naming the wait and the lease, before the sweep would run it again.
    #[tokio::test(start_paused = true)]
    async fn a_wait_past_the_lease_is_dead_lettered_at_once() {
        let script = Script::new(1, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let start = tokio::time::Instant::now();

        let outcome = dispatcher(&script, dlq.clone(), Some(Duration::from_secs(5)))
            .dispatch(guest("onOrder"), payload(), &durable(3))
            .await;

        assert_eq!(outcome, DispatchOutcome::DeadLettered);
        assert_eq!(script.calls(), 1, "no attempt past the lease");
        assert_eq!(start.elapsed(), Duration::ZERO, "the wait was not slept");
        let rows = dlq.get_pending_functions(10).await.unwrap();
        assert_eq!(rows[0].attempts, 1);
        let reason = &rows[0].error_message;
        assert!(reason.contains("wait 7s") && reason.contains("5s lease"), "{reason}");
    }

    /// With no ledger there is no lease, so no wait is cut short.
    #[tokio::test(start_paused = true)]
    async fn with_no_ledger_a_wait_is_not_bounded() {
        let script = Script::new(1, Some(60));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));

        let outcome = dispatcher(&script, dlq.clone(), None)
            .dispatch(guest("onOrder"), payload(), &durable(3))
            .await;

        assert_eq!(outcome, DispatchOutcome::Dispatched);
        assert_eq!(script.writes(), 1);
    }

    /// An in-memory dead-letter queue that says when a function's record lands.
    pub(super) struct Signalled {
        pub(super) inner:  Arc<InMemoryDlq>,
        pub(super) landed: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl DeadLetterQueue for Signalled {
        async fn push(
            &self,
            event: fraiseql_observers::EntityEvent,
            action: fraiseql_observers::ActionConfig,
            error: String,
        ) -> fraiseql_observers::Result<uuid::Uuid> {
            self.inner.push(event, action, error).await
        }

        async fn get_pending(
            &self,
            limit: i64,
        ) -> fraiseql_observers::Result<Vec<fraiseql_observers::DlqItem>> {
            self.inner.get_pending(limit).await
        }

        async fn mark_success(&self, id: uuid::Uuid) -> fraiseql_observers::Result<()> {
            self.inner.mark_success(id).await
        }

        async fn mark_retry_failed(
            &self,
            id: uuid::Uuid,
            error: &str,
        ) -> fraiseql_observers::Result<()> {
            self.inner.mark_retry_failed(id, error).await
        }

        async fn push_function(
            &self,
            record: fraiseql_observers::FunctionDispatchRecord,
        ) -> fraiseql_observers::Result<uuid::Uuid> {
            let id = self.inner.push_function(record).await?;
            self.landed.notify_one();
            Ok(id)
        }
    }

    /// A committed `after:mutation` write recorded in the ledger runs under the ledger's
    /// lease, and the window refusing it is the tenant registry's own. With a lease of
    /// zero, no wait fits, so the first refusal dead-letters the run, naming the lease.
    ///
    /// Real time: the guest runs on its own thread, so the test awaits the dead-letter, and
    /// nothing in the run is slept.
    #[tokio::test]
    async fn a_recorded_mutation_dispatch_is_bounded_by_the_ledgers_lease() {
        use arc_swap::ArcSwap;
        use fraiseql_core::{
            runtime::{AfterMutationObserver, Executor},
            schema::{CompiledSchema, QueryDefinition},
        };
        use fraiseql_test_utils::failing_adapter::FailingAdapter;

        use crate::tenancy::registry::{TenantExecutorRegistry, TenantQuota};

        const READ: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    return {};
};
";
        let mut schema = CompiledSchema::default();
        schema.queries.push(QueryDefinition::new("users", "User"));
        let executor = Arc::new(Executor::read_only(schema, Arc::new(FailingAdapter::new())));
        let registry =
            Arc::new(TenantExecutorRegistry::new(Arc::new(ArcSwap::from(executor.clone()))));
        // A per-minute window no query fits: every query is refused until it resets.
        registry.upsert_with_quota(
            "acme",
            executor,
            TenantQuota {
                cost_budget_per_minute: Some(0),
                ..TenantQuota::default()
            },
        );

        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let landed = Arc::new(tokio::sync::Notify::new());
        let mut hooks = super::hooks(&[("onOrder", "after:mutation:Order:insert")], &["onOrder"]);
        hooks.observer = deno_observer();
        hooks.module_registry.insert(
            "onOrder".to_string(),
            FunctionModule::from_source("onOrder".to_string(), READ.to_string(), RuntimeType::Deno),
        );
        hooks.dlq = Arc::new(Signalled {
            inner:  dlq.clone(),
            landed: Arc::clone(&landed),
        });
        let observer = super::super::FunctionDispatchObserver::new(Arc::new(hooks));
        // Held for the whole test: the observer holds its source weakly.
        let source = crate::query_bridge::ExecutorSource::tenants(registry);
        observer.bind_executor(&source);
        observer.bind_ledger(
            crate::function_dispatch::LedgerSettings {
                lease: Duration::ZERO,
                ..crate::function_dispatch::LedgerSettings::default()
            },
            None,
        );
        let observer = observer.for_tenant("acme");

        let operation = super::insert("tb_order");
        let entity = serde_json::json!({ "id": 1 });
        let mutation = super::committed("Order", &operation, &entity, 0);
        let staged = observer.pending(&mutation);
        assert_eq!(staged.len(), 1, "the write records one dispatch");
        observer.on_recorded(&mutation, staged);

        tokio::time::timeout(Duration::from_secs(20), landed.notified())
            .await
            .expect("the run was dead-lettered within the bound, not after a slept wait");
        let rows = dlq.get_pending_functions(10).await.unwrap();
        assert_eq!(rows.len(), 1, "the run was dead-lettered");
        assert_eq!(rows[0].attempts, 1, "no attempt past the lease");
        let reason = &rows[0].error_message;
        assert!(reason.contains("Tenant 'acme' per-minute"), "the window's refusal: {reason}");
        assert!(reason.contains("0s lease"), "{reason}");
        drop(source);
    }

    /// The `after:ingest` hooks: `onStripe` on Stripe webhooks, a Deno guest, and `dlq`.
    #[cfg(feature = "inbound")]
    fn ingest_hooks(
        dlq: Arc<dyn DeadLetterQueue>,
    ) -> (crate::subsystems::BeforeMutationHooks, fraiseql_functions::InboundMessage) {
        let mut hooks = super::hooks(&[("onStripe", "after:ingest:webhook:stripe")], &["onStripe"]);
        hooks.observer = deno_observer();
        hooks.module_registry.insert("onStripe".to_string(), guest("onStripe"));
        hooks.dlq = dlq;
        let message = fraiseql_functions::InboundMessage::new(
            fraiseql_functions::IngestSource::Webhook {
                provider: "stripe".to_string(),
            },
            "evt_1",
            fraiseql_time::Timestamp::now(),
        );
        (hooks, message)
    }

    /// The `after:ingest` sweep bounds a claimed run's retries by the inbound ledger's
    /// lease, the one it claimed the run under.
    #[cfg(feature = "inbound")]
    #[tokio::test(start_paused = true)]
    async fn the_ingest_sweep_bounds_a_run_by_the_inbound_lease() {
        use crate::inbound::dispatch_ledger::IngestDispatcher;

        let script = Script::new(1, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let (hooks, message) = ingest_hooks(dlq.clone());
        let sweep = super::super::HooksIngestDispatcher::new(
            Arc::new(hooks),
            Some(script.factory()),
            Duration::from_secs(5),
        );

        let outcome = sweep.dispatch(&message, "onStripe").await;

        assert_eq!(outcome, DispatchOutcome::DeadLettered);
        assert_eq!(script.calls(), 1, "no attempt past the inbound lease");
        let reason = &dlq.get_pending_functions(10).await.unwrap()[0].error_message;
        assert!(reason.contains("wait 7s") && reason.contains("5s lease"), "{reason}");
    }

    /// The post-commit `after:ingest` dispatch is bounded by the lease its row was
    /// recorded with.
    #[cfg(feature = "inbound")]
    #[tokio::test(start_paused = true)]
    async fn the_post_commit_ingest_dispatch_is_bounded_by_its_lease() {
        let script = Script::new(1, Some(7));
        let dlq = Arc::new(InMemoryDlq::new_with_max(None));
        let (hooks, message) = ingest_hooks(dlq.clone());
        let plans = super::super::plan_after_ingest_dispatch(&hooks, &message);
        // No database: the run's settlement fails and is logged, which this test does not
        // read.
        let pool = sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/none").unwrap();

        let handles = super::super::spawn_after_ingest(
            &hooks,
            uuid::Uuid::new_v4(),
            plans,
            Some(&script.factory()),
            &pool,
            Duration::from_secs(5),
        );
        for handle in handles {
            handle.await.unwrap();
        }

        assert_eq!(script.calls(), 1, "no attempt past the lease");
        let reason = &dlq.get_pending_functions(10).await.unwrap()[0].error_message;
        assert!(reason.contains("wait 7s") && reason.contains("5s lease"), "{reason}");
    }
}

// ── The ledger's lease bounds the capture and sweep paths ─────────────────────

/// A run the capture reader records, and one the ledger's sweep claims, is bounded by the
/// ledger's lease, as a recorded `after:mutation` run is. Both need the ledger in
/// PostgreSQL.
///
/// The function's query is refused by its `run_as` tenant's per-minute cost window, which
/// no query fits, so the refusal is the tenant registry's own and names a wait of up to a
/// minute. With a lease of zero no wait fits, and the first refusal dead-letters the run,
/// naming the lease. The test awaits that dead-letter; nothing is slept, and a run that
/// does sleep out the window fails the test at its bound.
#[cfg(all(
    feature = "functions-runtime-deno",
    feature = "observers",
    feature = "auth"
))]
mod ledger_lease_pg {
    #![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test module, a wrong outcome fails loudly and a skip says so

    use std::{sync::Arc, time::Duration};

    use arc_swap::ArcSwap;
    use fraiseql_core::{
        db::postgres::PostgresAdapter,
        runtime::Executor,
        schema::{CompiledSchema, QueryDefinition},
    };
    use fraiseql_functions::{
        EventPayload, FunctionModule, FunctionObserver, RunAs, RuntimeType,
        runtime::deno::{DenoConfig, DenoRuntime},
    };
    use fraiseql_observers::{DeadLetterQueue, FunctionDispatchRecord};
    use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use tokio::sync::Notify;

    use super::{super::AfterMutationDispatch, window_retry::Signalled};
    use crate::{
        observers::runtime::InMemoryDlq,
        query_bridge::ExecutorSource,
        subsystems::BeforeMutationHooks,
        tenancy::registry::{TenantExecutorRegistry, TenantQuota},
    };

    const READ: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    return {};
};
";

    /// The longest a dead-letter is awaited: far below the minute a run that slept out the
    /// window would take.
    const BOUND: Duration = Duration::from_secs(30);

    struct Rig {
        db:      FreshDatabase,
        ledger:  Arc<Executor>,
        source:  ExecutorSource,
        hooks:   Arc<BeforeMutationHooks>,
        records: Arc<InMemoryDlq>,
        landed:  Arc<Notify>,
    }

    impl Rig {
        /// The one dead-letter the run lands, awaited within [`BOUND`].
        async fn dead_letter(&self) -> FunctionDispatchRecord {
            tokio::time::timeout(BOUND, self.landed.notified())
                .await
                .expect("the run was dead-lettered within the bound, not after a slept wait");
            let mut rows = self.records.get_pending_functions(10).await.unwrap();
            assert_eq!(rows.len(), 1);
            rows.remove(0)
        }
    }

    /// The ledger on a database of its own, serving the default executor; tenant `acme`,
    /// whose minute window no query fits; and `onOrder`, an `after:capture` function that
    /// runs as `acme` and makes one query.
    async fn rig(tag: &str) -> Option<Rig> {
        let db = fresh_database(tag).await?;
        let adapter = PostgresAdapter::new(&db.url()).await.unwrap();
        let ledger = Arc::new(Executor::new(CompiledSchema::default(), Arc::new(adapter)));
        ledger.provision_dispatch_ledger().await.unwrap();

        let mut schema = CompiledSchema::default();
        schema.queries.push(QueryDefinition::new("users", "User"));
        let refused = Arc::new(Executor::read_only(schema, Arc::new(FailingAdapter::new())));
        let registry =
            Arc::new(TenantExecutorRegistry::new(Arc::new(ArcSwap::from(Arc::clone(&ledger)))));
        registry.upsert_with_quota(
            "acme",
            refused,
            TenantQuota {
                cost_budget_per_minute: Some(0),
                ..TenantQuota::default()
            },
        );

        let records = Arc::new(InMemoryDlq::new_with_max(None));
        let landed = Arc::new(Notify::new());
        let mut hooks = super::hooks(&[("onOrder", "after:capture:Order:insert")], &["onOrder"]);
        let mut observer = FunctionObserver::new();
        observer
            .register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default()).unwrap());
        hooks.observer = Arc::new(observer);
        hooks.module_registry.insert(
            "onOrder".to_string(),
            FunctionModule::from_source("onOrder".to_string(), READ.to_string(), RuntimeType::Deno),
        );
        hooks.run_as.insert(
            "onOrder".to_string(),
            RunAs {
                roles:           vec!["reader".to_string()],
                scopes:          Vec::new(),
                tenant:          Some("acme".to_string()),
                user_id:         None,
                static_enriched: std::collections::BTreeMap::new(),
            },
        );
        hooks.dlq = Arc::new(Signalled {
            inner:  Arc::clone(&records),
            landed: Arc::clone(&landed),
        });
        Some(Rig {
            db,
            ledger,
            source: ExecutorSource::tenants(registry),
            hooks: Arc::new(hooks),
            records,
            landed,
        })
    }

    fn payload() -> EventPayload {
        EventPayload {
            trigger_type: "after:capture:Order:insert".to_string(),
            entity:       "Order".to_string(),
            event_kind:   "insert".to_string(),
            data:         serde_json::json!({ "new": { "id": 1 } }),
            timestamp:    fraiseql_time::Timestamp::now(),
        }
    }

    fn zero_lease() -> crate::function_dispatch::LedgerSettings {
        crate::function_dispatch::LedgerSettings {
            lease: Duration::ZERO,
            ..crate::function_dispatch::LedgerSettings::default()
        }
    }

    /// A captured write's run is recorded and bounded by the ledger's lease.
    #[tokio::test]
    async fn a_captured_writes_run_is_bounded_by_the_ledgers_lease() {
        let Some(rig) = rig("capture_lease_pin").await else {
            eprintln!("SKIP: no PostgreSQL");
            return;
        };
        let plan = AfterMutationDispatch {
            module:  rig.hooks.module_registry["onOrder"].clone(),
            payload: payload(),
        };

        super::super::record_and_run_capture(
            Arc::clone(&rig.hooks),
            rig.source.clone(),
            Some(zero_lease().lease),
            "capture-1".to_string(),
            vec![plan],
        )
        .await
        .unwrap();

        let record = rig.dead_letter().await;
        assert_eq!(record.attempts, 1, "no attempt past the lease");
        let reason = &record.error_message;
        assert!(reason.contains("Tenant 'acme' per-minute"), "the window's refusal: {reason}");
        assert!(reason.contains("0s lease"), "{reason}");
        rig.db.drop().await;
    }

    /// A run the sweep claims is bounded by the lease it claimed the run under.
    #[tokio::test]
    async fn a_swept_run_is_bounded_by_the_lease_it_was_claimed_under() {
        let Some(rig) = rig("sweep_lease_pin").await else {
            eprintln!("SKIP: no PostgreSQL");
            return;
        };
        // A dispatch recorded and never run, its lease already out: due for the sweep.
        let payload = payload();
        rig.ledger
            .record_dispatches(
                &[fraiseql_core::db::PendingDispatch {
                    source:            crate::function_dispatch::AFTER_CAPTURE.to_owned(),
                    ref_key:           "capture-2".to_string(),
                    function_name:     "onOrder".to_string(),
                    payload:           serde_json::to_value(&payload).unwrap(),
                    idempotency_token: "tok-swept".to_string(),
                    caller:            None,
                    tenant:            None,
                    durable:           true,
                }],
                Duration::ZERO,
            )
            .await
            .unwrap();
        let replay = crate::function_dispatch::Replay {
            hooks:            Arc::clone(&rig.hooks),
            revocation:       None,
            service_accounts: None,
            identity:         crate::identity::RequestIdentity::default(),
        };

        tokio::time::timeout(
            BOUND,
            crate::function_dispatch::sweep_once(&rig.source, &replay, zero_lease()),
        )
        .await
        .expect("the sweep ended within the bound, not after a slept wait");

        let record = rig.dead_letter().await;
        assert_eq!(record.attempts, 1, "no attempt past the lease");
        let reason = &record.error_message;
        assert!(reason.contains("Tenant 'acme' per-minute"), "the window's refusal: {reason}");
        assert!(reason.contains("0s lease"), "{reason}");
        rig.db.drop().await;
    }
}
