//! An executor serves clients its schema's public view, and functions the whole schema.
//!
//! `S` has a public query `items`, and a query `hiddenReport` and a mutation `hideItem`
//! only functions call, returning `HiddenResult`, which nothing else reaches. `S′` is `S`
//! with those three deleted. A client of an executor built on `S` is answered as one of an
//! executor built on `S′`, to the byte; the executor's functions view runs them.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, sync::Arc};

use serde_json::{Value, json};

use super::{
    Executor, support::hook_reader::CallerScopedReader, test_support::CapturingMockAdapter,
};
use crate::{
    db::types::JsonbValue,
    runtime::RuntimeConfig,
    schema::CompiledSchema,
    security::{GuestQueryBridge, SecurityContext},
};

/// `S` when `hidden`, else `S′`.
fn document(hidden: bool) -> Value {
    let mut types = vec![json!({"name": "Item", "sql_source": "v_item", "fields": [
        {"name": "id", "field_type": "ID", "nullable": false}
    ]})];
    let mut queries = vec![
        json!({"name": "items", "return_type": "Item", "returns_list": true,
        "nullable": false, "sql_source": "v_item", "arguments": []}),
    ];
    let mut mutations = vec![json!({"name": "saveItem", "return_type": "Item",
        "sql_source": "fn_save_item", "arguments": []})];
    if hidden {
        types.push(json!({"name": "HiddenResult", "sql_source": "v_hidden", "fields": [
            {"name": "id", "field_type": "ID", "nullable": false}
        ]}));
        queries.push(json!({"name": "hiddenReport", "return_type": "HiddenResult",
            "returns_list": true, "nullable": false, "sql_source": "v_hidden",
            "arguments": [], "expose": "functions"}));
        mutations.push(json!({"name": "hideItem", "return_type": "HiddenResult",
            "sql_source": "fn_hide_item", "arguments": [], "expose": "functions"}));
    }
    json!({"types": types, "queries": queries, "mutations": mutations})
}

fn full(hidden: bool) -> CompiledSchema {
    CompiledSchema::from_json_with_function_operations(&document(hidden).to_string(), false)
        .unwrap()
}

fn adapter() -> Arc<CapturingMockAdapter> {
    Arc::new(CapturingMockAdapter::new(vec![JsonbValue::new(json!({"id": "1"}))]))
}

fn caller() -> SecurityContext {
    SecurityContext {
        user_id:          "user-1".into(),
        roles:            vec!["admin".to_string()],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       HashMap::default(),
        request_id:       "req-1".to_string(),
        ip_address:       None,
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        authenticated_at: fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// What `executor` answers `document` with: the response, or the error's message.
async fn answer(executor: &Executor, document: &str) -> Value {
    match executor.execute_with_security(document, None, &caller()).await {
        Ok(response) => response,
        Err(error) => json!({"error": error.to_string()}),
    }
}

const CLIENT_DOCUMENTS: &[&str] = &[
    "{ hiddenReport { id } }",
    "{ hiddenRepor { id } }",
    "mutation { hideItem { id } }",
    "{ items { id } }",
    "{ __type(name: \"HiddenResult\") { name } }",
    "{ __schema { types { name fields { name } } } }",
];

/// Each document is first run through the functions view, so a client asking after a
/// function is not answered from anything that run left behind.
#[tokio::test]
async fn a_client_is_answered_as_if_the_function_only_operations_did_not_exist() {
    let on_s = Executor::new(full(true), adapter());
    let on_s_prime = Executor::new(full(false), adapter());
    for document in CLIENT_DOCUMENTS {
        let _ = answer(&on_s.for_functions(), document).await;
        assert_eq!(
            answer(&on_s, document).await,
            answer(&on_s_prime, document).await,
            "{document}"
        );
    }
}

/// The documents above are answered, not refused wholesale: the public query is served,
/// the function-only one is refused by name, and introspection lists the public types.
#[tokio::test]
async fn the_answers_compared_are_the_ones_a_client_reads() {
    let on_s = Executor::new(full(true), adapter());
    assert_eq!(answer(&on_s, "{ items { id } }").await["data"]["items"], json!([{"id": "1"}]));
    let refused = answer(&on_s, "{ hiddenReport { id } }").await.to_string();
    assert!(refused.contains("hiddenReport"), "{refused}");
    let listed = answer(&on_s, CLIENT_DOCUMENTS[5]).await.to_string();
    assert!(listed.contains("\"Item\"") && listed.contains("saveItem"), "{listed}");
}

#[tokio::test]
async fn the_functions_view_runs_a_function_only_query() {
    let adapter = adapter();
    let executor = Executor::new(full(true), Arc::clone(&adapter));
    let response = answer(&executor.for_functions(), "{ hiddenReport { id } }").await;
    assert_eq!(response["data"]["hiddenReport"], json!([{"id": "1"}]), "{response}");
    assert_eq!(adapter.captured_source().unwrap().view, "v_hidden");
}

#[tokio::test]
async fn the_functions_view_of_a_rebuilt_executor_runs_a_function_only_query() {
    let executor = Executor::new(full(false), adapter());
    let rebuilt = executor.rebuild_with(full(true), RuntimeConfig::default());
    let response = answer(&rebuilt.for_functions(), "{ hiddenReport { id } }").await;
    assert_eq!(response["data"]["hiddenReport"], json!([{"id": "1"}]), "{response}");
}

/// The functions view reads through the same adapter, so one pool and one result cache.
#[test]
fn the_functions_view_shares_the_adapter() {
    let executor = Executor::new(full(true), adapter());
    let functions = executor.for_functions();
    assert!(!Arc::ptr_eq(&executor.ctx, &functions.ctx));
    assert!(Arc::ptr_eq(&executor.ctx.adapter, &functions.ctx.adapter));
}

/// Both views stamp the whole schema's version, so a change-log row or a cached read is
/// keyed the same whichever view wrote it.
#[test]
fn both_views_carry_the_whole_schemas_version() {
    let schema = full(true);
    let version = schema.content_hash();
    let executor = Executor::new(schema, adapter());
    assert_eq!(&*executor.ctx.schema_version, version.as_str());
    assert_eq!(&*executor.for_functions().ctx.schema_version, version.as_str());
}

/// Reconfiguring an executor rebuilds both views from the whole schema: a rebuild from
/// [`Executor::public_schema`] would lose the functions view.
#[tokio::test]
async fn a_reconfigured_executor_keeps_its_functions_view() {
    let executor = Executor::new(full(true), adapter());
    let reconfigured = executor.reconfigured(RuntimeConfig::default());
    let response = answer(&reconfigured.for_functions(), "{ hiddenReport { id } }").await;
    assert_eq!(response["data"]["hiddenReport"], json!([{"id": "1"}]), "{response}");
}

/// The version an executor reports is the whole schema's, the one its compiled file
/// carries, not its public view's.
#[test]
fn an_executor_reports_the_whole_schemas_version() {
    let schema = full(true);
    let version = schema.content_hash();
    assert_ne!(version, schema.public_view().content_hash());
    assert_eq!(Executor::new(schema, adapter()).schema_version(), version.as_str());
}

/// A schema without function-only operations builds one context, as before.
#[test]
fn a_schema_without_function_only_operations_builds_one_context() {
    let executor = Executor::new(full(false), adapter());
    assert!(executor.functions.is_none());
    assert!(Arc::ptr_eq(&executor.ctx, &executor.for_functions().ctx));
}

/// A request-path function reads as its caller could: a `before:mutation` hook of a write a
/// function made, or a function-backed query it ran, reads the public view.
#[tokio::test]
async fn a_request_path_reader_built_on_the_functions_view_reads_the_public_view() {
    let executor = Executor::new(full(true), adapter());
    let public = CallerScopedReader::new(Arc::clone(&executor.ctx), Some(&caller()));
    let functions =
        CallerScopedReader::new(Arc::clone(&executor.for_functions().ctx), Some(&caller()));
    let document = "{ hiddenReport { id } }";
    let refused = |result: crate::error::Result<Value>| result.unwrap_err().to_string();
    assert_eq!(
        refused(functions.query(document, None).await),
        refused(public.query(document, None).await)
    );
}

/// Whether `path` is test code: a `tests` directory, a `*tests.rs` file or the test support.
fn is_test_source(path: &std::path::Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    path.components()
        .any(|c| matches!(c.as_os_str().to_str(), Some("tests" | "benches")))
        || name.ends_with("tests.rs")
        || name == "test_support.rs"
}

/// Every `(file, line number, line)` of a production source under `dir` that calls the
/// functions view.
fn production_calls(dir: &std::path::Path, method: &str, found: &mut Vec<(String, usize, String)>) {
    let call = format!("{method}(");
    let declaration = format!("fn {method}(");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                production_calls(&path, method, found);
            }
        } else if path.extension().is_some_and(|e| e == "rs") && !is_test_source(&path) {
            let text = std::fs::read_to_string(&path).unwrap();
            for (index, line) in text.lines().enumerate() {
                let code = line.trim_start();
                let calls = code.match_indices(&call).any(|(at, _)| {
                    !code.get(..at).is_some_and(|before| {
                        before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    })
                });
                if !code.starts_with("//") && calls && !code.contains(&declaration) {
                    found.push((path.display().to_string(), index + 1, line.to_string()));
                }
            }
        }
    }
}

/// The functions view serves the operations a client is told do not exist, so exactly one
/// production line reaches it: the function query bridge, inside
/// `<RunAsQueryExecutor as QueryExecutor>::execute_query`. A second caller (a request handler,
/// a transport, another bridge) reddens this test, named with its line.
#[test]
fn the_functions_view_has_one_caller_the_function_query_bridge() {
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    production_calls(&crates, "for_functions", &mut found);
    assert_eq!(found.len(), 1, "callers of the functions view: {found:#?}");
    let (file, line, _) = &found[0];
    assert!(file.ends_with("fraiseql-server/src/query_bridge.rs"), "{found:#?}");

    // Positional: inside `fn execute_query` of `impl QueryExecutor for RunAsQueryExecutor`,
    // with no other item opened between that `fn` and the call.
    let text = std::fs::read_to_string(file).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let before = &lines[..line - 1];
    let impl_at = before
        .iter()
        .rposition(|l| l.starts_with("impl "))
        .expect("the call is inside an impl block");
    assert_eq!(before[impl_at], "impl QueryExecutor for RunAsQueryExecutor {");
    let fn_at = before
        .iter()
        .rposition(|l| l.starts_with("    fn ") || l.starts_with("    pub fn "))
        .expect("the call is inside a method");
    assert!(fn_at > impl_at, "the call is not inside a method of that impl");
    assert_eq!(before[fn_at], "    fn execute_query(");
}

/// The function a call at 1-based `line` of `text` is written in: the name of the nearest
/// `fn` above it.
fn enclosing_fn(text: &str, line: usize) -> String {
    text.lines()
        .take(line - 1)
        .filter_map(|l| {
            let code = l.trim_start();
            let code = code.strip_prefix("pub ").or_else(|| {
                code.strip_prefix("pub(crate) ").or_else(|| code.strip_prefix("pub(super) "))
            });
            let code = code.unwrap_or_else(|| l.trim_start());
            let code = code.strip_prefix("const ").unwrap_or(code);
            let code = code.strip_prefix("async ").unwrap_or(code);
            code.strip_prefix("fn ")
        })
        .last()
        .map_or_else(String::new, |rest| {
            rest.split(['(', '<']).next().unwrap_or_default().to_string()
        })
}

/// The whole schema holds what clients are told does not exist, so each production reader
/// of it is listed here by file and function: the internal checks that compare or administer
/// the deployment as a whole. A new reader reddens this test, named with its line, until it
/// is added here as a decision; a transport or request handler belongs on `public_schema`.
#[test]
fn the_whole_schema_is_read_only_by_the_listed_internal_readers() {
    const READERS: &[(&str, &str)] = &[
        ("fraiseql-core/src/runtime/executor/core.rs", "reconfigured"),
        ("fraiseql-server/src/observers/handlers.rs", "create_observer"),
        ("fraiseql-server/src/observers/handlers.rs", "update_observer"),
        ("fraiseql-server/src/observers/handlers.rs", "check_updated_observer"),
        ("fraiseql-server/src/routes/api/admin.rs", "view_of_entity_type"),
        ("fraiseql-server/src/routes/graphql/app_state.rs", "swap_in_schema"),
        ("fraiseql-server/src/server/functions_setup.rs", "prepare_functions_runtime"),
        (
            "fraiseql-server/src/tenancy/pool_factory.rs",
            "create_tenant_executor_with_adapter",
        ),
    ];
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = Vec::new();
    production_calls(&crates, "whole_schema", &mut found);
    assert!(!found.is_empty(), "the scan found no reader at all");
    for (file, line, code) in &found {
        let text = std::fs::read_to_string(file).unwrap();
        let function = enclosing_fn(&text, *line);
        assert!(
            READERS.iter().any(|(path, name)| file.ends_with(path) && function == *name),
            "an unlisted reader of the whole schema: {file}:{line} in `fn {function}`: {code}"
        );
    }
}

/// Each view names the same two schemas: the public one, which every client is served,
/// and the whole one, which internal readers (reload checks, admin tools) compare against.
#[test]
fn both_views_answer_the_same_public_and_whole_schema() {
    let executor = Executor::new(full(true), adapter());
    for view in [&executor, &executor.for_functions()] {
        assert!(view.public_schema().find_query("hiddenReport").is_none());
        assert!(view.whole_schema().find_query("hiddenReport").is_some());
    }
}

/// A typed write through the functions view completes against the whole schema: its
/// selections and its contract are the function-only mutation's.
#[tokio::test]
async fn the_functions_view_runs_a_typed_function_only_write() {
    let row = HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({"id": "h1"})),
        ("entity_type".to_string(), json!("HiddenResult")),
        ("cascade".to_string(), Value::Null),
    ]);
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_function_response("fn_hide_item", vec![row]);
    let executor = Executor::new(full(true), Arc::new(adapter));
    let written = executor
        .for_functions()
        .execute_mutation_with_security("hideItem", &json!({}), Some(&caller()))
        .await;
    let refused_publicly = executor
        .execute_mutation_with_security("hideItem", &json!({}), Some(&caller()))
        .await;
    let refused = refused_publicly.unwrap_err().to_string();
    assert!(refused.contains("hideItem"), "{refused}");
    let written = written.unwrap();
    assert_eq!(written["data"]["hideItem"]["id"], json!("h1"), "{written}");
}

/// A batch of a function-only write through the functions view selects the mutation's
/// return fields from the whole schema, as one write does.
#[tokio::test]
async fn the_functions_view_runs_a_batch_of_a_function_only_write() {
    let row = HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({"id": "h1"})),
        ("entity_type".to_string(), json!("HiddenResult")),
        ("cascade".to_string(), Value::Null),
    ]);
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_function_response("fn_hide_item", vec![row]);
    let executor = Executor::new(full(true), Arc::new(adapter));
    let written = executor
        .for_functions()
        .execute_mutation_batch("hideItem", &[json!({})], Some(&caller()))
        .await
        .unwrap();
    assert_eq!(written.affected_rows, 1);
}

/// The failure side: a function-only write refused as an error type it can answer as is
/// completed as that type, not as its declared success type.
#[tokio::test]
async fn the_functions_view_serves_a_function_only_writes_error_member() {
    let mut document = document(true);
    document["types"].as_array_mut().unwrap().push(json!({
        "name": "HideRefused", "sql_source": "", "is_error": true,
        "fields": [{"name": "message", "field_type": "String"}]
    }));
    document["unions"] =
        json!([{"name": "HideOutcome", "member_types": ["HiddenResult", "HideRefused"]}]);
    document["mutations"].as_array_mut().unwrap().push(json!({
        "name": "hideOutcome", "return_type": "HiddenResult", "sql_source": "fn_hide_outcome",
        "arguments": [], "expose": "functions"
    }));
    let schema =
        CompiledSchema::from_json_with_function_operations(&document.to_string(), false).unwrap();
    let row = HashMap::from([
        ("succeeded".to_string(), json!(false)),
        ("state_changed".to_string(), json!(false)),
        ("message".to_string(), json!("already hidden")),
        ("error_class".to_string(), json!("conflict")),
        ("entity".to_string(), json!({"message": "already hidden"})),
        ("entity_type".to_string(), json!("HideRefused")),
        ("cascade".to_string(), Value::Null),
    ]);
    let adapter = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_function_response("fn_hide_outcome", vec![row]);
    let executor = Executor::new(schema, Arc::new(adapter));
    let response = answer(
        &executor.for_functions(),
        "mutation { hideOutcome { ... on HiddenResult { id } ... on HideRefused { message } } }",
    )
    .await;
    assert!(response.get("errors").is_none(), "{response}");
    assert_eq!(
        response["data"]["hideOutcome"]["message"],
        json!("already hidden"),
        "{response}"
    );
}

/// A function-only write's document selections are validated against its return type, as
/// a public write's are: a composite field written without a selection set is refused,
/// naming it, before the write runs.
#[tokio::test]
async fn the_functions_view_validates_a_function_only_writes_selections() {
    let mut document = document(true);
    document["types"][1]["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name": "item", "field_type": {"Object": "Item"}}));
    let schema =
        CompiledSchema::from_json_with_function_operations(&document.to_string(), false).unwrap();
    let executor = Executor::new(schema, adapter());
    let response = answer(&executor.for_functions(), "mutation { hideItem { item } }").await;
    let message = response.to_string();
    assert!(message.contains("`item`") || message.contains("'item'"), "{response}");
    assert!(!message.contains("returned no rows"), "the write ran: {response}");
}
