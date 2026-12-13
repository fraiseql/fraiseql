//! Baseline pins for the functions-platform-maturity train (phase 00).
//!
//! Each test *characterizes today's behavior* for one reported gap so a later
//! phase can flip it — "fixed by accident, regressed silently" drift is caught
//! because the assertion is written against the wrong-but-current state and a
//! phase that fixes the gap must update the assertion here.
//!
//! Placement note: these are structural (source-inspection) and behavioral
//! characterizations that need no Cargo feature — they document dispatch-wiring
//! facts, not runtime execution. The #594 host-context pin (which needs
//! `LiveHostContext`) lives in `functions_query_bridge_pin_test.rs` behind the
//! `functions-runtime` feature; the #596 delivery pin lives in
//! `subscription_row_visibility_pin_test.rs`.
//!
//! Flipped by:
//! - #595 cron pin           → phase 03 (cron wiring)
//! - capture→functions pin   → phase 05 (after:capture dispatch)
//! - bridge-write pin        → phase 02 (settled: option (a) keeps it as an invariant)
//! - #598 metrics pin        → phase 07 (dispatch metrics)
//! - #597 predicate pin      → phase 04 (trigger predicates)

#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)] // Reason: test code — fail-loud helpers

use std::path::{Path, PathBuf};

/// Workspace root, derived from this crate's manifest dir (`crates/fraiseql-server`).
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("crate is two levels below the workspace root")
        .to_path_buf()
}

/// Read a workspace-relative source file as a string.
fn read_ws(rel: &str) -> String {
    let path = workspace_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Count non-doc, non-line-comment occurrences of `needle` in `src`.
///
/// A line whose first non-whitespace is `//` (`//`, `///`, `//!`) is treated as a
/// comment and skipped, so a doc-comment *mention* of a symbol does not count as a
/// *use* of it. This is what lets the #595 pin distinguish the doc reference at
/// `sources/poller.rs` from an actual scheduler construction.
fn code_occurrences(src: &str, needle: &str) -> usize {
    src.lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with("//")
        })
        .map(|line| line.matches(needle).count())
        .sum()
}

// ── #595: `cron:` functions are wired into server startup (phase 03) ─────────
//
// Phase 03 wired a leased poller (`ScheduledPoller`) per cron function into the server lifecycle
// (a cron function is "a scheduled source without a cursor"). The functional
// single-firing + `_fraiseql_cron_state` persistence are verified in-crate at
// `cron::tests`; this pin guards the *wiring* — that server startup builds the cron
// pollers — so a refactor that drops the lifecycle block is caught.

#[test]
fn cron_pollers_are_built_at_server_startup() {
    // The function runtime's `Capability::start` owns the scheduler since #1644.
    let start = read_ws("crates/fraiseql-server/src/server/capabilities/functions.rs");
    assert!(
        code_occurrences(&start, "build_cron_pollers") > 0,
        "expected server startup to construct cron pollers at startup (#595). If the \
         wiring moved, update this invariant to the new construction site."
    );
    // And the pollers must be spawned (fired), not merely built.
    assert!(
        code_occurrences(&start, "run_forever") > 0,
        "expected each cron poller to be spawned (run_forever) on the server JoinSet."
    );
}

// ── #366: externally-captured writes drive after:capture functions (phase 05) ─
//
// The change-log reader (server observer runtime) now dispatches `after:capture`
// functions for genuinely-captured writes. The loop-safe planner + conversion are
// unit-tested in `routes::after_mutation::tests::after_capture`; this pin guards
// that the reader is *wired* to the dispatch hook.

#[test]
fn after_capture_dispatch_is_wired_into_the_change_log_reader() {
    let runtime = read_ws("crates/fraiseql-server/src/observers/runtime.rs");
    assert!(
        code_occurrences(&runtime, "capture_dispatch") > 0,
        "expected the observer runtime to call the after:capture dispatch hook per event (#366)."
    );
    let dispatch = read_ws("crates/fraiseql-server/src/routes/after_mutation/mod.rs");
    assert!(
        code_occurrences(&dispatch, "plan_after_capture_dispatch") > 0,
        "expected the after:capture planner to exist (#366)."
    );
}

#[test]
fn capture_dispatch_keys_on_the_documented_discriminator() {
    // after:capture dispatch fires only for captured rows (executor-written rows
    // never carry the marker) — the loop-safety gate. The marker must stay
    // documented and match the planner's constant.
    let doc = read_ws("docs/architecture/external-write-capture.md");
    assert!(
        doc.contains("fallback_trigger"),
        "the captured-row discriminator `cdc_source = \"fallback_trigger\"` must stay documented."
    );
    let dispatch = read_ws("crates/fraiseql-server/src/routes/after_mutation/mod.rs");
    assert!(
        dispatch.contains("fallback_trigger"),
        "the after:capture planner must key on the documented `fallback_trigger` marker."
    );
}

// ── bridge-write dispatch: a bridge write never dispatches after:mutation ────
//
// after:mutation dispatch is the engine's (#1340, #1440): `execute_mutation_impl` tells
// the server's `FunctionDispatchObserver` about every committed write, from every
// transport. A write made through the query bridge (`RunAsQueryExecutor`, which scheduled
// sources and dispatched functions use) runs at dispatch depth 1, and the observer does
// not dispatch on it — so a function writing the entity it is triggered by cannot
// trigger itself (M-bridge). Behaviour is pinned by `query_bridge::tests` and
// `routes::after_mutation::tests::a_bridge_write_is_not_dispatched`; these pin the shape.

#[test]
fn pin_bridge_write_executor_does_not_dispatch_after_mutation() {
    let bridge = read_ws("crates/fraiseql-server/src/sources/executor.rs");
    for marker in ["plan_after_mutation_dispatch", "spawn_after_mutation"] {
        assert_eq!(
            code_occurrences(&bridge, marker),
            0,
            "M-bridge: the sources query bridge must not invoke after:mutation dispatch \
             (`{marker}`)."
        );
    }
}

#[test]
fn pin_after_mutation_dispatch_is_the_engines_not_a_routes() {
    // One dispatch site: the observer the engine calls. A route that dispatched as well
    // would fire every function twice, and a route is exactly where a failure served as
    // union data looks like a success.
    for route in [
        "crates/fraiseql-server/src/routes/graphql/handler.rs",
        "crates/fraiseql-server/src/routes/rest/handler/mutation.rs",
    ] {
        let source = read_ws(route);
        for marker in ["plan_after_mutation_dispatch", "spawn_after_mutation"] {
            assert_eq!(
                code_occurrences(&source, marker),
                0,
                "{route} must not dispatch after:mutation (`{marker}`): the engine does"
            );
        }
    }
    let setup = read_ws("crates/fraiseql-server/src/server/functions_setup.rs");
    assert!(
        code_occurrences(&setup, "with_after_mutation_observer") > 0,
        "the functions setup must install the after-mutation observer on the executor"
    );
}

// ── #598: function dispatch is observable — metrics on every dispatch path ────
//
// Flipped by phase 07. Sources got a full metric set (`sources/metrics.rs`);
// function dispatch now has its sibling (`function_metrics.rs`), and every
// background dispatch path records through it. The facade owns the `counter!`/
// `histogram!`/`gauge!` macros; the dispatch paths call the facade — so this pin
// guards the *wiring* (each path records) rather than macro placement.

#[test]
fn function_dispatch_paths_are_instrumented_with_function_metrics() {
    // The facade module owns the metric macros (sibling of `sources::metrics`).
    let facade = read_ws("crates/fraiseql-server/src/function_metrics.rs");
    for macro_name in ["counter!", "histogram!", "gauge!"] {
        assert!(
            code_occurrences(&facade, macro_name) > 0,
            "M-598: the function-metrics facade must emit `{macro_name}` — it is the \
             sibling of sources::metrics."
        );
    }

    // The after:mutation / after:ingest / after:capture dispatcher records an
    // outcome per dispatch, and a predicate skip per false `when`.
    let dispatch = read_ws("crates/fraiseql-server/src/routes/after_mutation/mod.rs");
    assert!(
        code_occurrences(&dispatch, "function_metrics::record_dispatch") > 0,
        "M-598: the durable dispatcher must record a dispatch outcome (#598)."
    );
    assert!(
        code_occurrences(&dispatch, "function_metrics::record_predicate_skip") > 0,
        "M-598: a false `when` predicate must be metered (#598)."
    );

    // Cron firings are metered too (the scheduled poller, not the durable dispatcher).
    let cron = read_ws("crates/fraiseql-server/src/cron/scheduled.rs");
    assert!(
        code_occurrences(&cron, "function_metrics::record_dispatch") > 0,
        "M-598: cron firings must record a dispatch outcome (#598)."
    );

    // The DLQ store meters eviction + current depth (no Prometheus-invisible drop).
    let runtime = read_ws("crates/fraiseql-server/src/observers/runtime.rs");
    assert!(
        code_occurrences(&runtime, "function_metrics::record_dlq_eviction") > 0
            && code_occurrences(&runtime, "function_metrics::set_dlq_size") > 0,
        "M-598: the function DLQ must meter evictions and current depth (#598)."
    );
}

// ── #597: declarative `when` predicates gate after:mutation firing (phase 04) ─
//
// A trigger with a `when` conjunction no longer fires on *every* update: the
// dispatcher evaluates the predicates on the row images before spawning any
// runtime. `matches` still keys on entity + event kind; `predicates_hold` is the
// new gate. The pure-predicate table is exercised in
// `fraiseql-functions::triggers::mutation::tests::trigger_predicates`; this pin
// guards that a schema-declared `when` is honored end to end through the trigger.

#[test]
fn after_mutation_when_predicates_gate_firing() {
    use fraiseql_functions::triggers::mutation::{
        AfterMutationTrigger, EntityEvent, EventKind, TriggerPredicate,
    };

    let trigger = AfterMutationTrigger {
        function_name: "notify_approved".to_string(),
        entity_type:   "Order".to_string(),
        event_filter:  Some(EventKind::Update),
        predicates:    vec![TriggerPredicate {
            field:      "status".to_string(),
            eq:         None,
            changed_to: Some(serde_json::json!("approved")),
        }],
    };

    let now = fraiseql_time::Timestamp::now();
    let event = |old: serde_json::Value, new: serde_json::Value| EntityEvent {
        entity:     "Order".to_string(),
        event_kind: EventKind::Update,
        old:        Some(old),
        new:        Some(new),
        timestamp:  now,
    };

    // The entity+operation still matches every Order update...
    assert!(trigger.matches("Order", EventKind::Update));

    // ...but the `when` predicate fires ONLY on the pending→approved transition.
    assert!(
        trigger.predicates_hold(&event(
            serde_json::json!({ "status": "pending" }),
            serde_json::json!({ "status": "approved" }),
        )),
        "fires on the approving transition"
    );
    assert!(
        !trigger.predicates_hold(&event(
            serde_json::json!({ "status": "approved" }),
            serde_json::json!({ "status": "approved" }),
        )),
        "does NOT fire on an unrelated re-save (approved→approved) — the #597 fix"
    );
}

// ── `[egress]`: one list for every guest host ────────────────────────────────
//
// A function's or a source connector's outbound call is checked against the
// `HostContextConfig` its host was built with. The server builds those in two
// constructors, from the `[egress]` list it resolved at boot into the functions hooks.
// A host built anywhere else, or a constructor handed some other list, is how a host
// came to be allowed for one guest and refused for another.

/// Every non-test source file of this crate, workspace-relative, with its contents.
fn server_sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = workspace_root();
    let mut files = Vec::new();
    walk(&root.join("crates/fraiseql-server/src"), &mut files);
    files
        .into_iter()
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name != "tests.rs" && !name.ends_with("_tests.rs")
        })
        .map(|path| {
            let rel = path.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
            (rel, std::fs::read_to_string(&path).unwrap())
        })
        .collect()
}

/// `src` without comment lines or whitespace, so a call rustfmt wraps reads as one token.
fn compact(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Whether `at`, in the compacted `code` of the file `rel`, lies inside `impl
/// BeforeMutationHooks`: the hooks the `[egress]` list is resolved into, where that list is
/// `self.egress`. The `egress` of any other type is not that list.
fn in_the_hooks_own_impl(rel: &str, code: &str, at: usize) -> bool {
    const HOOKS_FILE: &str = "crates/fraiseql-server/src/subsystems/mod.rs";
    const HOOKS_IMPL: &str = "implBeforeMutationHooks{";
    if rel != HOOKS_FILE {
        return false;
    }
    let Some(start) = code.find(HOOKS_IMPL) else {
        return false;
    };
    // The block ends where the next item at the file's top level begins: the next `impl`.
    let body = start + HOOKS_IMPL.len();
    let end = code[body..].find("impl").map_or(code.len(), |next| body + next);
    (body..end).contains(&at)
}

#[test]
fn every_guest_host_is_built_from_the_egress_list() {
    let mut built = std::collections::BTreeMap::new();
    let mut misfed = Vec::new();
    for (rel, src) in server_sources() {
        let code = compact(&src);
        // A struct literal, not a return type: `-> HostContextConfig {` compacts the same.
        let literals = code
            .match_indices("HostContextConfig{")
            .filter(|(at, _)| {
                !code[..*at]
                    .trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':')
                    .ends_with("->")
            })
            .count();
        let constructions = literals + code.matches("HostContextConfig::default()").count();
        if constructions > 0 {
            built.insert(rel.clone(), constructions);
        }
        // Each call (or the definition itself) of the two constructors.
        for (constructor, accepted) in [
            (
                "host_context_config(",
                &[
                    "&hooks.egress)",
                    "&self.hooks.egress)",
                    "allowed_domains:&[String]",
                ][..],
            ),
            (
                "host_context_config_from(",
                &["allowed_domains,|key|", "allowed_domains:&[String]"][..],
            ),
            (
                "source_host_config(",
                &["&sources_config,&hooks.egress)", "config:&SourcesConfig"][..],
            ),
            (
                "source_host_config_from(",
                &["config,allowed_domains,|key|", "config:&SourcesConfig"][..],
            ),
        ] {
            for (at, _) in code.match_indices(constructor) {
                // `host_context_config(` is also the tail of `..._from(`'s name prefix; skip it.
                if code[..at].ends_with('_')
                    || code[at..].starts_with("host_context_config_from")
                        && constructor == "host_context_config("
                {
                    continue;
                }
                let args = &code[at + constructor.len()..];
                // Inside the hooks' own impl, the `[egress]` list is `self.egress`.
                let the_hooks_own_list = constructor == "host_context_config("
                    && args.starts_with("&self.egress)")
                    && in_the_hooks_own_impl(&rel, &code, at);
                if !the_hooks_own_list && !accepted.iter().any(|ok| args.starts_with(ok)) {
                    misfed.push(format!("{rel}: {constructor}{}", &args[..args.len().min(40)]));
                }
            }
        }
    }
    assert_eq!(
        built,
        std::collections::BTreeMap::from([
            ("crates/fraiseql-server/src/routes/after_mutation/mod.rs".to_owned(), 2),
            ("crates/fraiseql-server/src/sources/scheduler.rs".to_owned(), 2),
        ]),
        "a guest host built outside the two `[egress]` constructors"
    );
    assert!(
        misfed.is_empty(),
        "a guest host built from a list other than `[egress]`: {misfed:#?}"
    );
}
