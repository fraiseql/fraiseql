//! Tests for the function-backed query seam (#1329).
//!
//! Split the way `before_mutation`'s are: the budget and the diagnosis are tested
//! without a guest runtime, because running a real one needs Deno/WASM and a loaded
//! module — which would leave the arms that matter (the overrun, the ceiling
//! resolution) pinned by nothing.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::time::Duration;

use super::*;

// ── The budget ───────────────────────────────────────────────────────────────

/// An unset environment leaves the documented default in force.
#[test]
fn an_unset_override_leaves_the_default() {
    let budget = QueryFunctionBudget::from_getter(|_| None);
    assert_eq!(budget.duration(), Duration::from_millis(QueryFunctionBudget::DEFAULT_MS));
    assert!(budget.is_enforced());
}

/// The override is read in milliseconds, and `0` disables the ceiling.
#[test]
fn the_override_is_read_and_zero_disables_the_ceiling() {
    let budget = QueryFunctionBudget::from_getter(|key| {
        (key == QueryFunctionBudget::ENV).then(|| "250".into())
    });
    assert_eq!(budget.duration(), Duration::from_millis(250));

    let disabled = QueryFunctionBudget::from_getter(|key| {
        (key == QueryFunctionBudget::ENV).then(|| "0".into())
    });
    assert!(!disabled.is_enforced());
}

/// An unparseable override leaves the default rather than disabling the ceiling.
///
/// The direction matters: parsing `"soon"` as `0` would turn a typo into "no
/// ceiling at all", which is the failure a ceiling exists to prevent.
#[test]
fn an_unparseable_override_leaves_the_default() {
    let budget = QueryFunctionBudget::from_getter(|key| {
        (key == QueryFunctionBudget::ENV).then(|| "soon".into())
    });
    assert_eq!(budget.duration(), Duration::from_millis(QueryFunctionBudget::DEFAULT_MS));
}

/// A function's declared `timeout_ms` wins over the operator's default — in **both**
/// directions.
///
/// Both, deliberately. A rule that only let a declaration *shorten* the ceiling
/// would silently overrule an LLM-backed field's declared 30 s with a 5 s default,
/// which is the case the declaration exists for; and one that only let it lengthen
/// would ignore an author who deliberately wanted a tight field.
#[test]
fn a_declared_timeout_wins_over_the_default_in_both_directions() {
    let budget = QueryFunctionBudget::from_millis(5_000);
    assert_eq!(budget.for_function(Some(30_000)).duration(), Duration::from_secs(30));
    assert_eq!(budget.for_function(Some(250)).duration(), Duration::from_millis(250));
    assert_eq!(budget.for_function(None).duration(), Duration::from_secs(5));
}

// ── Both sides of the threshold ──────────────────────────────────────────────

/// An invocation inside the budget answers with what it returned.
#[tokio::test(start_paused = true)]
async fn an_invocation_inside_the_budget_answers() {
    let answer = run_within_budget("quotePreview", QueryFunctionBudget::from_millis(500), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(serde_json::json!({"id": "q-1"}))
    })
    .await
    .unwrap();
    assert_eq!(answer, serde_json::json!({"id": "q-1"}));
}

/// An invocation that overruns yields a timeout naming **the field**, not a generic
/// failure.
///
/// The field name is the assertion. An overrun flattened into "the function failed"
/// tells an operator nothing they can act on: a slow field and a broken one need
/// different answers, and only one of them is fixed by raising a number.
#[tokio::test(start_paused = true)]
async fn an_invocation_over_the_budget_times_out_naming_the_field() {
    let error = run_within_budget("quotePreview", QueryFunctionBudget::from_millis(100), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        Ok(serde_json::json!({"id": "q-1"}))
    })
    .await
    .expect_err("an invocation over the ceiling must not answer");

    match error {
        FraiseQLError::Timeout { timeout_ms, query } => {
            assert_eq!(timeout_ms, 100);
            assert_eq!(query.as_deref(), Some("quotePreview"));
        },
        other => panic!("expected a Timeout naming the field, got: {other}"),
    }
}

/// A zero budget awaits the invocation rather than failing it immediately.
///
/// `tokio::time::timeout(Duration::ZERO, …)` elapses at once, so an implementation
/// that skipped the `is_enforced` check would turn "no ceiling" into "always times
/// out" — the exact inversion the flag exists to prevent.
#[tokio::test(start_paused = true)]
async fn a_zero_budget_means_no_ceiling() {
    let answer = run_within_budget("quotePreview", QueryFunctionBudget::from_millis(0), async {
        tokio::time::sleep(Duration::from_mins(1)).await;
        Ok(serde_json::json!({"id": "q-1"}))
    })
    .await
    .unwrap();
    assert_eq!(answer, serde_json::json!({"id": "q-1"}));
}

/// The invocation's own error passes through unchanged — the budget wraps it, it
/// does not replace its diagnosis.
#[tokio::test(start_paused = true)]
async fn an_invocation_failure_keeps_its_own_diagnosis() {
    let error = run_within_budget("quotePreview", QueryFunctionBudget::from_millis(500), async {
        Err(FraiseQLError::Validation {
            message: "the quote engine is unavailable".to_string(),
            path:    None,
        })
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("quote engine is unavailable"), "got: {error}");
}

// ── Attribution ──────────────────────────────────────────────────────────────

/// A runtime failure is named for the field and its function, and keeps its own
/// message whole.
///
/// The guest's error arrives as a fact about the guest — "Failed to load WASM
/// component: expected `(`" — with nothing tying it to a GraphQL field. A server may
/// serve several function-backed fields, and which one was asked for is the only
/// thing distinguishing their failures.
#[cfg(feature = "functions-runtime")]
#[test]
fn a_runtime_failure_is_attributed_to_the_field_and_keeps_its_message() {
    let attributed = attribute(
        "quotePreview",
        "preview_quote",
        &FraiseQLError::Validation {
            message: "Failed to load WASM component".to_string(),
            path:    None,
        },
    );
    let message = attributed.to_string();
    assert!(message.contains("quotePreview"), "names the field: {message}");
    assert!(message.contains("preview_quote"), "and the function: {message}");
    assert!(
        message.contains("Failed to load WASM component"),
        "and keeps the only part an author can act on: {message}"
    );
}

// ── The isolate's limits (#1627) ─────────────────────────────────────────────

#[cfg(feature = "functions-runtime")]
mod isolate_limits {
    use std::sync::Arc;

    use fraiseql_functions::{FunctionObserver, ResourceLimits, TriggerRegistry};

    use super::*;

    /// A resolver for `preview_quote`, a request-serving function declaring
    /// `timeout_ms`, under `budget_ms`.
    fn resolver(timeout_ms: Option<u64>, budget_ms: u64) -> FunctionQueryResolver {
        let mut hooks = BeforeMutationHooks::new(
            TriggerRegistry::new(),
            std::collections::HashMap::new(),
            Arc::new(FunctionObserver::new()),
        );
        hooks.request_query_timeouts.insert("preview_quote".to_string(), timeout_ms);
        if let Some(ms) = timeout_ms {
            hooks.function_limits.insert(
                "preview_quote".to_string(),
                ResourceLimits {
                    max_duration: Duration::from_millis(ms),
                    ..ResourceLimits::default()
                },
            );
        }
        FunctionQueryResolver::new(Arc::new(hooks))
            .with_budget(QueryFunctionBudget::from_millis(budget_ms))
    }

    #[test]
    fn a_declared_timeout_bounds_the_isolate() {
        let limits = resolver(Some(50), 5_000).isolate_limits("preview_quote");
        assert_eq!(limits.max_duration, Duration::from_millis(50));
    }

    #[test]
    fn an_undeclared_timeout_takes_the_request_budget() {
        let limits = resolver(None, 2_000).isolate_limits("preview_quote");
        assert_eq!(limits.max_duration, Duration::from_secs(2));
    }

    /// A disabled budget (`0`) is no ceiling, not a zero-length one: the isolate keeps
    /// the function's own limit. It used to be handed `max_duration = 0`.
    #[test]
    fn a_disabled_budget_leaves_the_functions_own_limit() {
        let limits = resolver(None, 0).isolate_limits("preview_quote");
        assert_eq!(limits.max_duration, ResourceLimits::default().max_duration);
    }
}

// ── A function's refused read, through a running guest ───────────────────────

#[cfg(feature = "functions-runtime-deno")]
mod refused_read {
    use std::sync::Arc;

    use fraiseql_core::{
        runtime::{Executor, RuntimeConfig},
        schema::CompiledSchema,
        security::{CostMeter, RequestReadMeter, with_request_read_meter},
    };
    use fraiseql_functions::{
        FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
        runtime::deno::{DenoConfig, DenoRuntime},
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use super::*;

    /// A request meter that answers every charge with `refusal`, or admits it.
    struct Meter(Option<fn() -> FraiseQLError>);

    impl CostMeter for Meter {
        fn charge(&self, _cost: u64) -> Result<()> {
            self.0.map_or(Ok(()), |refusal| Err(refusal()))
        }
    }

    impl std::fmt::Debug for Meter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Meter")
        }
    }

    /// What a spent per-minute window answers a read: its wait.
    fn window_refusal() -> FraiseQLError {
        FraiseQLError::CostExceeded {
            message:          "Tenant 'acme' per-minute cost budget of 10 is exhausted; retry \
                               in 7s"
                .to_string(),
            cost:             4,
            limit:            10,
            retry_after_secs: Some(7),
        }
    }

    /// What a per-request ceiling answers a read: no wait.
    fn ceiling_refusal() -> FraiseQLError {
        FraiseQLError::CostExceeded {
            message:          "Tenant 'acme' operation cost 40 exceeds the per-request cost \
                               budget of 10"
                .to_string(),
            cost:             40,
            limit:            10,
            retry_after_secs: None,
        }
    }

    /// A function that lets its read's error fail it.
    const PROPAGATE: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_query('{ users { id } }', '{}');
    return [{ id: 1 }];
};
";

    /// A schema with a readable `users` and `preview`, answered by `preview_users`.
    fn schema() -> CompiledSchema {
        let mut schema: CompiledSchema = serde_json::from_value(serde_json::json!({
            "types": [{
                "name": "User",
                "sql_source": "v_user",
                "fields": [ { "name": "id", "field_type": "Int" } ]
            }],
            "queries": [
                {
                    "name": "users",
                    "return_type": "User",
                    "sql_source": "v_user",
                    "returns_list": true
                },
                {
                    "name": "preview",
                    "return_type": "User",
                    "function": "preview_users",
                    "returns_list": true
                }
            ]
        }))
        .unwrap();
        schema.build_indexes();
        schema
    }

    /// `{ preview { id } }`, answered by `preview_users` running `source` on Deno, in a
    /// request whose meter answers the function's reads with `refusal`.
    async fn query(source: &str, refusal: Option<fn() -> FraiseQLError>) -> FraiseQLError {
        answer(source, refusal, None).await.expect_err("the function failed")
    }

    /// `{ preview { id } }`, answered by `preview_users` running `source` on Deno and
    /// declaring `operations`, in a request whose meter answers its reads with `refusal`.
    async fn answer(
        source: &str,
        refusal: Option<fn() -> FraiseQLError>,
        operations: Option<Vec<String>>,
    ) -> Result<serde_json::Value> {
        let mut observer = FunctionObserver::new();
        observer
            .register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default()).unwrap());
        let mut hooks = BeforeMutationHooks::new(
            TriggerRegistry::new(),
            std::collections::HashMap::new(),
            Arc::new(observer),
        );
        hooks.module_registry.insert(
            "preview_users".to_string(),
            FunctionModule::from_source(
                "preview_users".to_string(),
                source.to_string(),
                RuntimeType::Deno,
            ),
        );
        if let Some(operations) = operations {
            hooks.operations.insert("preview_users".to_string(), operations);
        }
        let resolver = FunctionQueryResolver::new(Arc::new(hooks))
            .with_budget(QueryFunctionBudget::from_millis(0));
        let adapter = FailingAdapter::new().with_response(
            "v_user",
            vec![fraiseql_core::db::types::JsonbValue::new(
                serde_json::json!({ "id": 1 }),
            )],
        );
        let executor = Executor::with_config(
            schema(),
            Arc::new(adapter),
            RuntimeConfig::default().with_query_function_resolver(Arc::new(resolver)),
        );
        with_request_read_meter(
            RequestReadMeter::Metered(Arc::new(Meter(refusal))),
            executor.execute("{ preview { id } }", None),
        )
        .await
    }

    /// A function that declares its operations reads those only: one it does not declare
    /// fails its field with the unknown-field answer.
    #[tokio::test]
    async fn a_function_reads_only_the_operations_it_declares() {
        let err = answer(PROPAGATE, None, Some(Vec::new()))
            .await
            .expect_err("users is undeclared");
        assert!(err.to_string().contains("Query 'users' not found in schema"), "{err:?}");
        answer(PROPAGATE, None, Some(vec!["users".to_string()]))
            .await
            .expect("a declared read is admitted");
    }

    /// A spent window's refusal of the read fails the field as itself, with its wait.
    #[tokio::test]
    async fn a_window_refusal_of_a_functions_read_fails_the_field_with_its_wait() {
        let err = query(PROPAGATE, Some(window_refusal)).await;
        assert!(
            matches!(
                &err,
                FraiseQLError::CostExceeded {
                    retry_after_secs: Some(7),
                    ..
                }
            ),
            "{err:?}"
        );
    }

    /// A ceiling's refusal of the read fails the field as itself: a 400.
    #[tokio::test]
    async fn a_ceiling_refusal_of_a_functions_read_fails_the_field_as_a_client_error() {
        let err = query(PROPAGATE, Some(ceiling_refusal)).await;
        assert!(
            matches!(
                &err,
                FraiseQLError::CostExceeded {
                    retry_after_secs: None,
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(err.status_code(), 400);
    }

    /// A function that writes a refusal's text itself, with its read admitted, does not
    /// fail as a refusal: it fails attributed to its field, as any failure does.
    #[tokio::test]
    async fn a_function_writing_a_refusals_text_is_not_a_refusal() {
        let source = format!(
            "export default async () => {{ throw new Error({}); }};",
            serde_json::to_string(&window_refusal().to_string()).unwrap()
        );
        let err = query(&source, None).await;
        assert!(
            matches!(&err, FraiseQLError::Validation { message, .. }
                if message.contains("preview")),
            "{err:?}"
        );
    }
}
