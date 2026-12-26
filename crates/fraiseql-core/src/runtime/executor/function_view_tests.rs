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
    match executor
        .execute_with_security(
            document,
            None,
            &crate::security::AdmittedCaller::for_test(caller().clone()),
        )
        .await
    {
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

/// A request-path function cannot read a query only functions call: a `before:mutation`
/// hook or a function-backed query is answered as a client is, from either view.
#[tokio::test]
async fn a_request_path_reader_is_refused_a_function_only_query_from_either_view() {
    let executor = Executor::new(full(true), adapter());
    for ctx in [
        Arc::clone(&executor.ctx),
        Arc::clone(&executor.for_functions().ctx),
    ] {
        let reader = CallerScopedReader::new(ctx, Some(&caller()));
        let answer = reader.query("{ hiddenReport { id } }", None).await;
        assert!(
            answer
                .as_ref()
                .is_err_and(|e| e.to_string().contains("Query 'hiddenReport' not found in schema")),
            "a request-path reader read a function-only query: {answer:?}"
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
        .execute_mutation_with_security(
            "hideItem",
            &json!({}),
            Some(&crate::security::AdmittedCaller::for_test(caller().clone())),
        )
        .await;
    let refused_publicly = executor
        .execute_mutation_with_security(
            "hideItem",
            &json!({}),
            Some(&crate::security::AdmittedCaller::for_test(caller().clone())),
        )
        .await;
    let refused = refused_publicly.unwrap_err().to_string();
    assert!(refused.contains("hideItem"), "{refused}");
    let written = written.unwrap();
    assert_eq!(written["data"]["hideItem"]["id"], json!("h1"), "{written}");
}

/// A function-only write evicts what it changed from the result cache clients read from:
/// a client's cached `items` is read afresh after a function restocks an item.
#[tokio::test]
async fn a_function_only_write_evicts_a_clients_cached_read() {
    use crate::cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache};

    let mut document = document(true);
    document["mutations"].as_array_mut().unwrap().push(json!({
        "name": "restockItem", "return_type": "Item", "sql_source": "fn_restock_item",
        "arguments": [], "expose": "functions"
    }));
    let schema =
        CompiledSchema::from_json_with_function_operations(&document.to_string(), false).unwrap();
    let row = HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({"id": "2"})),
        ("entity_type".to_string(), json!("Item")),
        ("cascade".to_string(), Value::Null),
    ]);
    let inner = fraiseql_test_utils::failing_adapter::FailingAdapter::new()
        .with_response("v_item", vec![JsonbValue::new(json!({"id": "1"}))])
        .with_function_response("fn_restock_item", vec![row]);
    let adapter = Arc::new(CachedDatabaseAdapter::new(
        inner,
        QueryResultCache::new(CacheConfig::enabled()),
        "1".into(),
    ));
    let executor = Executor::new(schema, Arc::clone(&adapter));
    let read = || answer(&executor, "{ items { id } }");

    assert_eq!(read().await, json!({"data": {"items": [{"id": "1"}]}}));
    adapter.inner().set_response(
        "v_item",
        vec![
            JsonbValue::new(json!({"id": "1"})),
            JsonbValue::new(json!({"id": "2"})),
        ],
    );
    assert_eq!(
        read().await,
        json!({"data": {"items": [{"id": "1"}]}}),
        "the second read is the cached one, or this cell proves nothing"
    );
    executor
        .for_functions()
        .execute_mutation_with_security(
            "restockItem",
            &json!({}),
            Some(&crate::security::AdmittedCaller::for_test(caller().clone())),
        )
        .await
        .unwrap();
    assert_eq!(read().await, json!({"data": {"items": [{"id": "1"}, {"id": "2"}]}}));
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
        .execute_mutation_batch(
            "hideItem",
            &[json!({})],
            Some(&crate::security::AdmittedCaller::for_test(caller().clone())),
        )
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
