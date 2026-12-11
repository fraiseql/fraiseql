//! One cell per case of the global-identity warnings: the two that warn, and each
//! that does not. Every cell asserts the whole report, so a warning that should not
//! be there fails it as surely as one that is missing.

#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable

use serde_json::{Value, json};

use crate::schema::{intermediate::IntermediateSchema, validator::SchemaValidator};

/// W1's text for `function` calling `mutation`.
fn w1(function: &str, mutation: &str) -> String {
    format!(
        "function \"{function}\" runs as a global identity and calls mutation \"{mutation}\", \
         which clients can also call; declare it expose = \"functions\" if only functions \
         should"
    )
}

/// W2's text for `function`.
fn w2(function: &str) -> String {
    format!(
        "function \"{function}\" runs as a global identity and does not declare the operations \
         it calls, so compile cannot check that it calls no client-callable mutation; declare \
         operations = [...]"
    )
}

/// `orders` is a public query and `dueOrders` a function-only one; `placeOrder` is a
/// public mutation and `settleDue` a function-only one. `functions` are added as given.
fn schema(functions: Value) -> Value {
    json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "is_input": false,
            "fields": [{"name": "id", "type": "ID", "nullable": false}]
        }],
        "queries": [
            {"name": "orders", "return_type": "Order", "returns_list": true,
             "sql_source": "v_order"},
            {"name": "dueOrders", "return_type": "Order", "returns_list": true,
             "sql_source": "v_order", "expose": "functions"}
        ],
        "mutations": [
            {"name": "placeOrder", "return_type": "Order", "sql_source": "fn_place_order",
             "operation": "insert", "arguments": []},
            {"name": "settleDue", "return_type": "Order", "sql_source": "fn_settle_due",
             "operation": "update", "arguments": [], "expose": "functions"}
        ],
        "functions": functions
    })
}

/// A function on `trigger` with `run_as` and, when given, `operations`.
fn function(trigger: &str, run_as: Option<Value>, operations: Option<Value>) -> Value {
    let mut function = json!({"name": "nightly", "trigger": trigger, "runtime": "Deno"});
    if let Some(run_as) = run_as {
        function["run_as"] = run_as;
    }
    if let Some(operations) = operations {
        function["operations"] = operations;
    }
    function
}

fn global() -> Option<Value> {
    Some(json!({"roles": ["billing"]}))
}

/// Every message the validator reports for `corpus`, errors and warnings alike.
fn report(corpus: Value) -> Vec<String> {
    let schema: IntermediateSchema = serde_json::from_value(corpus).unwrap();
    SchemaValidator::validate(&schema)
        .unwrap()
        .errors
        .into_iter()
        .map(|e| e.message)
        .collect()
}

/// The triggers a function is dispatched on through the bridge.
const BRIDGE_TRIGGERS: [&str; 4] = [
    "cron:0 3 * * *",
    "after:mutation:Order:insert",
    "after:ingest:email",
    "after:capture:Order:update",
];

#[test]
fn w1_a_global_identity_declaring_a_public_mutation_warns_on_every_bridge_trigger() {
    for trigger in BRIDGE_TRIGGERS {
        let corpus = schema(json!([function(
            trigger,
            global(),
            Some(json!(["orders", "placeOrder"]))
        )]));
        assert_eq!(report(corpus), vec![w1("nightly", "placeOrder")], "{trigger}");
    }
}

#[test]
fn w2_a_global_identity_declaring_nothing_warns_when_a_mutation_is_public() {
    for trigger in BRIDGE_TRIGGERS {
        let corpus = schema(json!([function(trigger, global(), None)]));
        assert_eq!(report(corpus), vec![w2("nightly")], "{trigger}");
    }
}

#[test]
fn w2_does_not_warn_when_no_mutation_is_public() {
    let mut corpus = schema(json!([function("cron:0 3 * * *", global(), None)]));
    corpus["mutations"][0]["expose"] = json!("functions");
    assert_eq!(report(corpus), Vec::<String>::new());
}

#[test]
fn a_global_identity_declaring_only_queries_does_not_warn() {
    let corpus = schema(json!([function(
        "cron:0 3 * * *",
        global(),
        Some(json!(["orders", "dueOrders"]))
    )]));
    assert_eq!(report(corpus), Vec::<String>::new());
}

#[test]
fn a_global_identity_declaring_only_function_only_mutations_does_not_warn() {
    let corpus = schema(json!([function(
        "cron:0 3 * * *",
        global(),
        Some(json!(["dueOrders", "settleDue"]))
    )]));
    assert_eq!(report(corpus), Vec::<String>::new());
}

#[test]
fn a_tenant_pinned_identity_does_not_warn() {
    let pinned = Some(json!({"roles": ["billing"], "tenant": "acme"}));
    for operations in [None, Some(json!(["placeOrder"]))] {
        let corpus = schema(json!([function("cron:0 3 * * *", pinned.clone(), operations)]));
        assert_eq!(report(corpus), Vec::<String>::new());
    }
}

#[test]
fn a_function_without_run_as_does_not_warn() {
    for operations in [None, Some(json!(["placeOrder"]))] {
        let corpus = schema(json!([function("cron:0 3 * * *", None, operations)]));
        assert_eq!(report(corpus), Vec::<String>::new());
    }
}

#[test]
fn a_request_query_function_does_not_warn() {
    // It runs as its caller: a `run_as` does not make it a global identity's work.
    let corpus = schema(json!([function(
        "request:query",
        global(),
        Some(json!(["placeOrder"]))
    )]));
    assert_eq!(report(corpus), Vec::<String>::new());
}

#[test]
fn a_scheduled_source_does_not_warn() {
    let mut corpus = schema(json!([]));
    corpus["sources"] = json!([{"name": "orders", "schedule": "*/5 * * * *", "function": "pollOrders",
                "run_as": {"roles": ["billing"]}}]);
    assert_eq!(report(corpus), Vec::<String>::new());
}

#[test]
fn every_public_mutation_a_function_declares_is_named() {
    let mut corpus = schema(json!([function(
        "cron:0 3 * * *",
        global(),
        Some(json!(["placeOrder", "cancelOrder"]))
    )]));
    corpus["mutations"].as_array_mut().unwrap().push(json!(
        {"name": "cancelOrder", "return_type": "Order", "sql_source": "fn_cancel_order",
         "operation": "update", "arguments": []}
    ));
    assert_eq!(report(corpus), vec![w1("nightly", "placeOrder"), w1("nightly", "cancelOrder")]);
}
