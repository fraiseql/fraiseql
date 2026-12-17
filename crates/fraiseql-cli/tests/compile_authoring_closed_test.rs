#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

//! Every object of a schema document refuses a key it does not read (#1647).
//!
//! Each cell writes one key, `xyzzy`, into one object that took and dropped it: the
//! analytics and fragment objects, a source, the runtime-section blocks, a field's
//! validation rule (the rule and each rule's `value`), an `inject_params` source and a
//! `read_routing` replica. Each is refused as a coded diagnostic at its path.
//!
//! The core types among them are also what a server reads `schema.compiled.json` with, so
//! the last cell compiles a document that fills each of them and loads the output as a
//! server does.

use std::{fs, path::Path, process::Command};

use fraiseql_core::schema::CompiledSchema;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A type, its list query, and an input type, which compile as they are.
fn document() -> Value {
    json!({
        "types": [{"name": "Order", "sql_source": "v_order",
                   "fields": [{"name": "id", "type": "ID", "nullable": false},
                              {"name": "total", "type": "Float", "nullable": false}]}],
        "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                     "sql_source": "v_order"}],
        "input_types": [{"name": "OrderInput",
                         "fields": [{"name": "sku", "type": "String", "nullable": false},
                                    {"name": "quantity", "type": "Int", "nullable": false}]}]
    })
}

/// `fraiseql --json compile <input>` in `dir`.
fn compile(dir: &Path, input: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            input,
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir)
        .output()
        .unwrap()
}

/// `document` compiled: refused with exit 2, and the `[code, path, suggestion]` of each
/// diagnostic, in order.
fn refused(document: &Value) -> Vec<Value> {
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), document.to_string()).unwrap();
    let out = compile(dir.path(), "schema.json");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout:\n{stdout}\nstderr:\n{}",
        stderr.lines().filter(|l| !l.contains(" INFO ")).collect::<Vec<_>>().join("\n")
    );
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}):\n{stdout}"));
    report["error"]["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no diagnostics: {report}"))
        .iter()
        .map(|d| json!([d["code"], d["path"], d["suggestion"]]))
        .collect()
}

/// `document` with `value` at the JSON pointer `pointer`. An object on the way that is not
/// written yet is created.
fn with(mut document: Value, pointer: &str, value: Value) -> Value {
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let mut node = &mut document;
    for step in parent.split('/').skip(1) {
        node = match step.parse::<usize>() {
            Ok(index) => &mut node[index],
            Err(_) => &mut node[step],
        };
    }
    node[key] = value;
    document
}

/// The one diagnostic of `xyzzy` written at `path`: an unknown key, no spelling near it.
fn xyzzy_at(path: &str) -> Vec<Value> {
    vec![json!([
        "E-CONFIG-UNKNOWN-KEY",
        format!("{path}.xyzzy"),
        null
    ])]
}

/// `shape` written at `pointer` with `xyzzy` beside its keys is refused at `path`.
fn assert_refused(pointer: &str, mut shape: Value, path: &str) {
    shape["xyzzy"] = json!(1);
    assert_eq!(refused(&with(document(), pointer, shape)), xyzzy_at(path), "{pointer}");
}

// ── the runtime-section blocks and sources ──────────────────────────────────────────────

#[test]
fn a_source_refuses_a_key_it_does_not_read() {
    let source = json!({"name": "orders", "schedule": "*/5 * * * *", "function": "pollOrders"});
    let mut doc = with(document(), "/sources", json!([source]));
    doc["sources"][0]["xyzzy"] = json!(1);
    assert_eq!(refused(&doc), xyzzy_at("sources[0]"));
}

#[test]
fn a_rest_config_block_refuses_a_key_it_does_not_read() {
    assert_refused("/rest_config", json!({"enabled": false}), "rest_config");
}

#[test]
fn a_debug_config_block_refuses_a_key_it_does_not_read() {
    assert_refused("/debug_config", json!({"enabled": false}), "debug_config");
}

#[test]
fn a_subscriptions_config_block_refuses_a_key_it_does_not_read() {
    assert_refused(
        "/subscriptions_config",
        json!({"max_subscriptions_per_connection": 10}),
        "subscriptions_config",
    );
}

#[test]
fn a_subscription_hooks_block_refuses_a_key_it_does_not_read() {
    let doc = with(
        document(),
        "/subscriptions_config/hooks",
        json!({"timeout_ms": 500, "xyzzy": 1}),
    );
    assert_eq!(refused(&doc), xyzzy_at("subscriptions_config.hooks"));
}

#[test]
fn a_hierarchy_refuses_a_key_it_does_not_read() {
    assert_refused(
        "/hierarchies_config/category",
        json!({"table": "tb_category", "path_column": "category_path"}),
        "hierarchies_config.category",
    );
}

// ── a field's validation rules ──────────────────────────────────────────────────────────

/// `rule` as the one validation rule of the input field `sku`, a `String`.
fn with_rule(rule: &Value) -> Value {
    with(document(), "/input_types/0/fields/0/validation_rules", json!([rule]))
}

const RULE: &str = "input_types[0].fields[0].validation_rules[0]";

#[test]
fn a_validation_rule_refuses_a_key_beside_its_type() {
    let doc = with_rule(&json!({"type": "email", "xyzzy": 1}));
    assert_eq!(refused(&doc), xyzzy_at(RULE));
}

/// A rule of type `kind` whose `value` is `value` with `xyzzy` beside its keys.
fn assert_rule_value_refused(kind: &str, mut value: Value) {
    value["xyzzy"] = json!(1);
    let doc = with_rule(&json!({"type": kind, "value": value}));
    assert_eq!(refused(&doc), xyzzy_at(&format!("{RULE}.value")), "rule `{kind}`");
}

#[test]
fn a_pattern_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("pattern", json!({"pattern": "[A-Z]+"}));
}

#[test]
fn a_length_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("length", json!({"min": 1}));
}

/// On the `Int` field `quantity`, where a `range` rule applies.
#[test]
fn a_range_rule_refuses_a_key_it_does_not_read() {
    let rule = json!({"type": "range", "value": {"min": 1, "xyzzy": 1}});
    let doc = with(document(), "/input_types/0/fields/1/validation_rules", json!([rule]));
    assert_eq!(refused(&doc), xyzzy_at("input_types[0].fields[1].validation_rules[0].value"));
}

#[test]
fn an_enum_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("enum", json!({"values": ["A"]}));
}

#[test]
fn a_checksum_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("checksum", json!({"algorithm": "luhn"}));
}

// A rule that reads several fields is refused on any one field whatever its keys, after the
// document is read. Each of these cells pins that the unknown key is reported instead.

#[test]
fn a_cross_field_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("cross_field", json!({"field": "total", "operator": "lt"}));
}

#[test]
fn a_one_of_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("one_of", json!({"fields": ["sku"]}));
}

#[test]
fn an_any_of_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused("any_of", json!({"fields": ["sku"]}));
}

#[test]
fn a_conditional_required_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused(
        "conditional_required",
        json!({"if_field_present": "sku", "then_required": ["total"]}),
    );
}

#[test]
fn a_required_if_absent_rule_refuses_a_key_it_does_not_read() {
    assert_rule_value_refused(
        "required_if_absent",
        json!({"absent_field": "sku", "then_required": ["total"]}),
    );
}

// ── an operation's inject_params source and read_routing replica ────────────────────────

#[test]
fn an_inject_params_source_refuses_a_key_it_does_not_read() {
    let doc = with(
        document(),
        "/queries/0/inject_params",
        json!({"org": {"source": "jwt", "claim": "org_id", "xyzzy": 1}}),
    );
    assert_eq!(refused(&doc), xyzzy_at("queries[0].inject_params.org"));
}

#[test]
fn a_read_routing_replica_refuses_a_key_it_does_not_read() {
    let doc = with(
        document(),
        "/queries/0/read_routing",
        json!({"replica": {"max_lag_ms": 5000, "xyzzy": 1}}),
    );
    assert_eq!(refused(&doc), xyzzy_at("queries[0].read_routing.replica"));
}

// ── the analytics objects ───────────────────────────────────────────────────────────────

/// A fact table with one measure, one dimension path and one filter.
fn fact_table() -> Value {
    json!({
        "table_name": "tf_sales",
        "measures": [{"name": "revenue", "sql_type": "Decimal", "nullable": false}],
        "dimensions": {"name": "data",
                       "paths": [{"name": "category", "json_path": "data->>'category'",
                                  "data_type": "text"}]},
        "denormalized_filters": [{"name": "customer_id", "sql_type": "Uuid", "indexed": true}]
    })
}

/// The fact table with `xyzzy` written into its object at `pointer` (`""` for its own).
fn assert_fact_table_refused(pointer: &str, path: &str) {
    let mut table = fact_table();
    let object = if pointer.is_empty() {
        &mut table
    } else {
        table.pointer_mut(pointer).unwrap()
    };
    object["xyzzy"] = json!(1);
    let doc = with(document(), "/fact_tables", json!([table]));
    assert_eq!(refused(&doc), xyzzy_at(path), "{pointer}");
}

#[test]
fn a_fact_table_refuses_a_key_it_does_not_read() {
    assert_fact_table_refused("", "fact_tables[0]");
}

#[test]
fn a_measure_refuses_a_key_it_does_not_read() {
    assert_fact_table_refused("/measures/0", "fact_tables[0].measures[0]");
}

#[test]
fn a_dimensions_column_refuses_a_key_it_does_not_read() {
    assert_fact_table_refused("/dimensions", "fact_tables[0].dimensions");
}

#[test]
fn a_dimension_path_refuses_a_key_it_does_not_read() {
    assert_fact_table_refused("/dimensions/paths/0", "fact_tables[0].dimensions.paths[0]");
}

#[test]
fn a_denormalized_filter_refuses_a_key_it_does_not_read() {
    assert_fact_table_refused("/denormalized_filters/0", "fact_tables[0].denormalized_filters[0]");
}

/// The unknown key is reported, rather than the refusal of any aggregate query the
/// converter gives after the document is read.
#[test]
fn an_aggregate_query_refuses_a_key_it_does_not_read() {
    let query = json!({"name": "salesAggregate", "fact_table": "tf_sales",
                       "auto_group_by": true, "auto_aggregates": true, "xyzzy": 1});
    let doc = with(document(), "/aggregate_queries", json!([query]));
    assert_eq!(refused(&doc), xyzzy_at("aggregate_queries[0]"));
}

// ── the fragment and directive objects ──────────────────────────────────────────────────

#[test]
fn a_fragment_refuses_a_key_it_does_not_read() {
    let fragment = json!({"name": "OrderParts", "on": "Order", "fields": ["id"], "xyzzy": 1});
    let doc = with(document(), "/fragments", json!([fragment]));
    assert_eq!(refused(&doc), xyzzy_at("fragments[0]"));
}

#[test]
fn a_fragment_field_refuses_a_key_it_does_not_read() {
    let fragment = json!({"name": "OrderParts", "on": "Order",
                          "fields": [{"name": "total", "alias": "amount", "xyzzy": 1}]});
    let doc = with(document(), "/fragments", json!([fragment]));
    assert_eq!(refused(&doc), xyzzy_at("fragments[0].fields[0]"));
}

#[test]
fn a_directive_definition_refuses_a_key_it_does_not_read() {
    let directive = json!({"name": "audited", "locations": ["FIELD_DEFINITION"], "xyzzy": 1});
    let doc = with(document(), "/directives", json!([directive]));
    assert_eq!(refused(&doc), xyzzy_at("directives[0]"));
}

#[test]
fn an_applied_directive_refuses_a_key_it_does_not_read() {
    let doc = with(
        document(),
        "/types/0/fields/1/directives",
        json!([{"name": "deprecated", "xyzzy": 1}]),
    );
    assert_eq!(refused(&doc), xyzzy_at("types[0].fields[1].directives[0]"));
}

// ── the compiled schema a server reads ──────────────────────────────────────────────────

/// A document that fills each closed core type compiles, and a server loads its output:
/// the compiler writes only keys those types read.
#[test]
fn the_compiled_schema_of_each_closed_type_loads() {
    let mut doc = document();
    doc["sources"] =
        json!([{"name": "orders", "schedule": "*/5 * * * *", "function": "pollOrders"}]);
    doc["rest_config"] = json!({"enabled": false, "max_page_size": 500});
    doc["debug_config"] = json!({"enabled": false});
    doc["subscriptions_config"] = json!({
        "max_subscriptions_per_connection": 10,
        "hooks": {"on_connect": "https://hooks.example.com/connect", "timeout_ms": 500}
    });
    doc["hierarchies_config"] =
        json!({"category": {"table": "tb_category", "path_column": "category_path"}});
    doc["input_types"][0]["fields"][0]["validation_rules"] = json!([
        {"type": "length", "value": {"min": 1, "max": 32}},
        {"type": "pattern", "value": {"pattern": "[A-Z0-9-]+"}}
    ]);
    doc["queries"][0]["read_routing"] = json!({"replica": {"max_lag_ms": 5000}});

    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    let out = compile(dir.path(), "schema.json");
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let compiled = fs::read_to_string(dir.path().join("schema.compiled.json")).unwrap();
    let schema = CompiledSchema::from_json_with_function_operations(&compiled, false)
        .unwrap_or_else(|e| panic!("a server refuses the compiled schema: {e}"));

    assert_eq!(schema.sources.len(), 1);
    assert_eq!(schema.rest_config.as_ref().map(|r| r.max_page_size), Some(500));
    assert!(schema.debug_config.is_some());
    let subscriptions = schema.subscriptions_config.as_ref().unwrap();
    assert_eq!(subscriptions.hooks.as_ref().map(|h| h.timeout_ms), Some(500));
    assert!(schema.hierarchies_config.as_ref().is_some_and(|h| h.contains_key("category")));
    let input = schema.input_types.iter().find(|t| t.name == "OrderInput").unwrap();
    assert_eq!(input.fields[0].validation_rules.len(), 2);
    let query = schema.queries.iter().find(|q| q.name == "orders").unwrap();
    assert_eq!(
        serde_json::to_value(query.read_routing).unwrap(),
        json!({"replica": {"max_lag_ms": 5000}})
    );
}
