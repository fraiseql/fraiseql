#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

//! A schema the compiler refuses while converting it is refused for every independent
//! problem in one run (#1647): each a coded diagnostic, pathed to where it is declared.
//!
//! A refusal stops only what reads the thing it refuses: the next type, field, query or
//! section is still converted and still reported. Each cell below holds two or more
//! problems that do not depend on each other, inside one of the converter's loops, so a
//! loop that stopped at its first refusal would fail it.

use std::{fs, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A type and its list query, which compile as they are.
fn document() -> Value {
    json!({
        "types": [{"name": "Order", "sql_source": "v_order",
                   "fields": [{"name": "id", "type": "ID", "nullable": false},
                              {"name": "total", "type": "Float", "nullable": false}]}],
        "queries": [{"name": "orders", "return_type": "Order", "returns_list": true,
                     "sql_source": "v_order"}]
    })
}

/// `fraiseql --json compile schema.json` on `document`: exit 2, stdout one JSON document,
/// and the `[code, path]` of each of its diagnostics, in order.
fn refused(document: &Value) -> Vec<Value> {
    refused_beside(document, &[])
}

/// [`refused`], in a project that also holds each directory of `dirs`.
fn refused_beside(document: &Value, dirs: &[&str]) -> Vec<Value> {
    let dir = TempDir::new().unwrap();
    for name in dirs {
        fs::create_dir(dir.path().join(name)).unwrap();
    }
    fs::write(dir.path().join("schema.json"), document.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "schema.json",
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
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
        .map(|d| json!([d["code"], d["path"]]))
        .collect()
}

/// `value` appended to `doc`'s `section` array.
fn push(doc: &mut Value, section: &str, value: Value) {
    doc[section].as_array_mut().unwrap().push(value);
}

/// `[code, path]` pairs, as [`refused`] returns them.
fn expected(pairs: &[(&str, &str)]) -> Vec<Value> {
    pairs.iter().map(|(code, path)| json!([code, path])).collect()
}

// ── A: the preconditions ───────────────────────────────────────────────────────────────

/// A retired section, and each input object that declares periods.
#[test]
fn every_precondition_is_reported_in_one_run() {
    let mut doc = document();
    doc["aggregate_queries"] = json!([{"name": "sales_by_day", "fact_table": "tf_sales", "auto_group_by": true, "auto_aggregates": true}]);
    doc["types"] = json!([
        doc["types"][0],
        {"name": "BookingInput", "is_input": true,
         "fields": [{"name": "start_date", "type": "Date", "nullable": false}],
         "periods": [{"name": "stay", "start": "start_date"}]},
        {"name": "StayInput", "is_input": true,
         "fields": [{"name": "start_date", "type": "Date", "nullable": false}],
         "periods": [{"name": "stay", "start": "start_date"}]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-RETIRED", "aggregate_queries"),
            ("E-SCHEMA-MISPLACED", "types[1].periods"),
            ("E-SCHEMA-MISPLACED", "types[2].periods"),
        ])
    );
}

/// A zone the time-zone database does not know is refused once. A type that declares
/// periods, whose fields all convert, then has its periods skipped, not refused again for
/// want of a zone, and every other check on it and on the other types still runs.
#[test]
fn an_unknown_default_zone_is_reported_once_and_every_type_is_still_checked() {
    let mut doc = document();
    doc["periods"] = json!({"default_zone": "Mars/Olympus"});
    doc["types"] = json!([
        {"name": "Booking", "sql_source": "v_booking",
         "fields": [{"name": "id", "type": "ID", "nullable": false},
                    {"name": "start_date", "type": "Date", "nullable": false},
                    {"name": "note", "type": "String", "nullable": true}],
         "inject_params": {"org_id": "header:x-org"},
         "periods": [{"name": "stay", "start": "start_date"}]},
        {"name": "Order", "sql_source": "v_order",
         "fields": [{"name": "id", "type": "ID", "nullable": false,
                     "function": "fn_id"}]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "periods.default_zone"),
            ("E-SCHEMA-INVALID-VALUE", "types[0].inject_params.org_id"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[0].function"),
        ])
    );
}

// ── B: types ───────────────────────────────────────────────────────────────────────────

/// One refusal in each of two types.
#[test]
fn a_refused_type_does_not_stop_the_next() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["function"] = json!("fn_total");
    push(
        &mut doc,
        "types",
        json!({"name": "Customer", "sql_source": "v_customer",
                             "fields": [{"name": "id", "type": "ID", "nullable": false,
                                         "function": "fn_id"}]}),
    );
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].function"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[0].function"),
        ])
    );
}

/// One refusal in each of two fields of one type.
#[test]
fn a_refused_field_does_not_stop_the_next() {
    let mut doc = document();
    doc["types"][0]["fields"][0]["directives"] = json!([{"name": "audited"}]);
    doc["types"][0]["fields"][1]["directives"] = json!([{"name": "masked"}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[0].fields[0].directives"),
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].directives"),
        ])
    );
}

/// Every refusal of one field: a function, each directive it cannot carry, and a vector
/// config on a field that is not a vector.
#[test]
fn every_refusal_of_one_field_is_reported() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["function"] = json!("fn_total");
    doc["types"][0]["fields"][1]["directives"] = json!([{"name": "audited"}, {"name": "masked"}]);
    doc["types"][0]["fields"][1]["vector_config"] = json!({"dimensions": 3});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].function"),
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].directives"),
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].directives"),
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].vector_config"),
        ])
    );
}

/// Each distance field that names no field of its type.
#[test]
fn every_vector_distance_is_checked() {
    let mut doc = document();
    doc["types"][0]["fields"] = json!([
        {"name": "id", "type": "ID", "nullable": false},
        {"name": "near", "type": "Float", "nullable": true, "vector_distance": "embedding"},
        {"name": "far", "type": "Float", "nullable": true, "vector_distance": "summary"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "types[0].fields[1].vector_distance"),
            ("E-SCHEMA-INVALID-VALUE", "types[0].fields[2].vector_distance"),
        ])
    );
}

/// Each period that shares a name with an earlier one.
#[test]
fn every_period_named_twice_is_reported() {
    let mut doc = document();
    doc["periods"] = json!({"default_zone": "UTC"});
    doc["types"][0]["fields"] = json!([
        {"name": "id", "type": "ID", "nullable": false},
        {"name": "start_date", "type": "Date", "nullable": false}
    ]);
    doc["types"][0]["periods"] = json!([
        {"name": "stay", "start": "start_date"},
        {"name": "stay", "start": "start_date"},
        {"name": "stay", "start": "start_date"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-DUPLICATE-NAME", "types[0].periods[1].name"),
            ("E-SCHEMA-DUPLICATE-NAME", "types[0].periods[2].name"),
        ])
    );
}

/// Each of a type's inject params whose source is refused.
#[test]
fn every_inject_param_of_a_type_is_checked() {
    let mut doc = document();
    doc["types"][0]["inject_params"] = json!({"org_id": "header:x-org", "user_id": "cookie:u"});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "types[0].inject_params.org_id"),
            ("E-SCHEMA-INVALID-VALUE", "types[0].inject_params.user_id"),
        ])
    );
}

/// Each custom scalar that declares rules no compiled schema carries.
#[test]
fn every_custom_scalar_is_checked() {
    let mut doc = document();
    doc["custom_scalars"] = json!([
        {"name": "Email", "base_type": "String", "validation_rules": [{"type": "email"}]},
        {"name": "Slug", "base_type": "String", "validation_rules": [{"type": "email"}]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "custom_scalars[0].validation_rules"),
            ("E-SCHEMA-MISPLACED", "custom_scalars[1].validation_rules"),
        ])
    );
}

// ── C: queries ─────────────────────────────────────────────────────────────────────────

/// One refusal in each of two queries.
#[test]
fn a_refused_query_does_not_stop_the_next() {
    let mut doc = document();
    doc["queries"] = json!([
        {"name": "orders", "return_type": "Order", "returns_list": false,
         "sql_source": "v_order", "relay": true},
        {"name": "order_list", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order", "additional_views": ["v_order line"]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "queries[0].relay"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "queries[1].additional_views[0]"),
        ])
    );
}

/// Every independent refusal of one query.
#[test]
fn every_refusal_of_one_query_is_reported() {
    let mut doc = document();
    doc["queries"][0]["returns_list"] = json!(false);
    doc["queries"][0]["relay"] = json!(true);
    doc["queries"][0]["rest_stream"] = json!(true);
    doc["queries"][0]["additional_views"] = json!(["v_ok", "v_order line", "v_line; x"]);
    doc["queries"][0]["rest"] = json!({"path": "orders", "method": "FETCH"});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "queries[0].relay"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "queries[0].additional_views[1]"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "queries[0].additional_views[2]"),
            ("E-SCHEMA-INVALID-VALUE", "queries[0].rest.path"),
            ("E-SCHEMA-INVALID-VALUE", "queries[0].rest.method"),
            ("E-SCHEMA-CONFLICT", "queries[0].rest_stream"),
        ])
    );
}

/// Each SQL setting a function-backed query declares beside its function.
#[test]
fn every_setting_beside_a_function_is_reported() {
    let mut doc = document();
    doc["queries"][0] = json!({
        "name": "orders", "return_type": "Order", "returns_list": true,
        "function": "list_orders", "sql_source": "v_order", "cache_ttl_seconds": 30,
        "additional_views": ["v_line"], "auto_params": {"where": true, "limit": true}
    });
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "queries[0].sql_source"),
            ("E-SCHEMA-CONFLICT", "queries[0].cache_ttl_seconds"),
            ("E-SCHEMA-CONFLICT", "queries[0].additional_views"),
            ("E-SCHEMA-CONFLICT", "queries[0].auto_params.where"),
            ("E-SCHEMA-CONFLICT", "queries[0].auto_params.limit"),
        ])
    );
}

/// Each of a query's inject params whose source is refused.
#[test]
fn every_inject_param_of_a_query_is_checked() {
    let mut doc = document();
    doc["queries"][0]["inject_params"] =
        json!({"org_id": "header:x-org", "user_id": "jwt_optional:sub"});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "queries[0].inject_params.org_id"),
            ("E-SCHEMA-INVALID-VALUE", "queries[0].inject_params.user_id"),
        ])
    );
}

/// Each argument whose `from_where` does not parse.
#[test]
fn every_argument_of_a_query_is_checked() {
    let mut doc = document();
    doc["queries"][0]["arguments"] = json!([
        {"name": "since", "type": "Float", "nullable": true, "from_where": "total"},
        {"name": "until", "type": "Float", "nullable": true, "from_where": "total.between"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "queries[0].arguments[0].from_where"),
            ("E-SCHEMA-INVALID-VALUE", "queries[0].arguments[1].from_where"),
        ])
    );
}

/// Each query whose generated count sibling takes a name another query has.
#[test]
fn every_count_sibling_named_twice_is_reported() {
    let mut doc = document();
    doc["queries"] = json!([
        {"name": "orders", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order", "count": true},
        {"name": "ordersCount", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order"},
        {"name": "lines", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order", "count": true},
        {"name": "linesCount", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-DUPLICATE-NAME", "queries[1].name"),
            ("E-SCHEMA-DUPLICATE-NAME", "queries[3].name"),
        ])
    );
}

/// Each parameter a function root fills from `where` that its return type cannot give.
#[test]
fn every_where_bound_parameter_is_checked() {
    let mut doc = document();
    doc["queries"][0] = json!({
        "name": "orders", "return_type": "Order", "returns_list": true,
        "sql_source": "fn_orders", "sql_source_kind": "function",
        "arguments": [{"name": "above", "type": "Float", "nullable": true, "from_where": "total.gt"},
                      {"name": "code", "type": "String", "nullable": true, "from_where": "code.eq"},
                      {"name": "ident", "type": "Float", "nullable": true, "from_where": "id.eq"}]
    });
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-UNKNOWN-FIELD", "queries[0].arguments"),
            ("E-SCHEMA-INVALID-VALUE", "queries[0].arguments"),
        ])
    );
}

/// A refused type stops the `from_where` check, which reads the types: it is not run, and
/// what it would say about a parameter is not reported.
#[test]
fn a_refused_type_stops_the_where_bound_check_and_nothing_else() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["function"] = json!("fn_total");
    doc["queries"][0] = json!({
        "name": "orders", "return_type": "Order", "returns_list": true,
        "sql_source": "fn_orders", "sql_source_kind": "function",
        "arguments": [{"name": "code", "type": "String", "nullable": true, "from_where": "code.eq"}]
    });
    doc["mutations"] = json!([{"name": "createOrder", "return_type": "Order",
                               "sql_source": "fn_create_order", "operation": "UPSERT"}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].function"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].operation"),
        ])
    );
}

/// Each read a function root cannot serve.
#[test]
fn every_read_a_function_root_cannot_serve_is_reported() {
    let mut doc = document();
    doc["queries"][0] = json!({
        "name": "orders", "return_type": "Order", "returns_list": true,
        "sql_source": "fn_orders", "sql_source_kind": "function",
        "relay": true, "rest_stream": true
    });
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "queries[0].relay"),
            ("E-SCHEMA-CONFLICT", "queries[0].rest_stream"),
        ])
    );
}

/// One `from_where` refusal in each of two function roots.
#[test]
fn every_function_root_filled_from_where_is_checked() {
    let root = |name: &str| {
        json!({"name": name, "return_type": "Order", "returns_list": true,
               "sql_source": "fn_orders", "sql_source_kind": "function",
               "arguments": [{"name": "code", "type": "String", "nullable": true,
                              "from_where": "code.eq"}]})
    };
    let mut doc = document();
    doc["queries"] = json!([root("orders"), root("open_orders")]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-UNKNOWN-FIELD", "queries[0].arguments"),
            ("E-SCHEMA-UNKNOWN-FIELD", "queries[1].arguments"),
        ])
    );
}

// ── D: mutations ───────────────────────────────────────────────────────────────────────

/// One refusal in each of two mutations.
#[test]
fn a_refused_mutation_does_not_stop_the_next() {
    let mut doc = document();
    doc["mutations"] = json!([
        {"name": "createOrder", "return_type": "Order", "sql_source": "fn_create_order",
         "invalidates_views": ["v order"]},
        {"name": "deleteOrder", "return_type": "Order", "sql_source": "fn_delete_order",
         "operation": "ERASE"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-IDENTIFIER", "mutations[0].invalidates_views[0]"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[1].operation"),
        ])
    );
}

/// Every independent refusal of one mutation.
#[test]
fn every_refusal_of_one_mutation_is_reported() {
    let mut doc = document();
    doc["mutations"] = json!([{
        "name": "createOrder", "return_type": "Order", "sql_source": "fn_create_order",
        "operation": "ERASE", "invalidates_views": ["v order", "v line"],
        "invalidates_fact_tables": ["tf sales", "tf stock"], "requires_actor": ["robot"]
    }]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].operation"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "mutations[0].invalidates_fact_tables[0]"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "mutations[0].invalidates_fact_tables[1]"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "mutations[0].invalidates_views[0]"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "mutations[0].invalidates_views[1]"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].requires_actor[0]"),
        ])
    );
}

/// Each SQL setting a function-backed mutation declares beside its function.
#[test]
fn every_setting_beside_a_mutation_function_is_reported() {
    let mut doc = document();
    doc["mutations"] = json!([{
        "name": "createOrder", "return_type": "Order", "function": "create_order",
        "sql_source": "fn_create_order", "operation": "CREATE"
    }]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "mutations[0].sql_source"),
            ("E-SCHEMA-CONFLICT", "mutations[0].operation"),
        ])
    );
}

/// Each argument of a mutation and of a subscription that only a query's argument may be.
#[test]
fn every_argument_of_a_mutation_and_a_subscription_is_checked() {
    let argument = |name: &str| json!({"name": name, "type": "Float", "nullable": true, "from_where": "total.gt"});
    let mut doc = document();
    doc["mutations"] = json!([{"name": "createOrder", "return_type": "Order",
                               "sql_source": "fn_create_order",
                               "arguments": [argument("above"), argument("below")]}]);
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "arguments": [argument("above"), argument("below")]}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].arguments[0].from_where"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].arguments[1].from_where"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].arguments[0].from_where"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].arguments[1].from_where"),
        ])
    );
}

/// Each success field that takes a name the payload has, or one taken twice.
#[test]
fn every_success_field_is_checked() {
    let mut doc = document();
    doc["mutations"] = json!([{
        "name": "createOrder", "return_type": "Order", "sql_source": "fn_create_order",
        "cascade": true,
        "success_fields": [{"name": "entity", "type": "String", "nullable": true},
                           {"name": "count", "type": "Int", "nullable": true},
                           {"name": "count", "type": "Int", "nullable": true}]
    }]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-DUPLICATE-NAME", "mutations[0].success_fields[0].name"),
            ("E-SCHEMA-DUPLICATE-NAME", "mutations[0].success_fields[2].name"),
        ])
    );
}

// ── E–H: input objects, interfaces, subscriptions, fact tables, sections ──────────────

/// Each output-only attribute an `is_input` type sets, and each of its fields that sets
/// one.
#[test]
fn every_output_attribute_of_an_input_type_is_reported() {
    let mut doc = document();
    push(
        &mut doc,
        "types",
        json!({
            "name": "OrderInput", "is_input": true, "sql_source": "v_order", "relay": true,
            "fields": [{"name": "id", "type": "ID", "nullable": false, "requires_scope": "a"},
                       {"name": "note", "type": "String", "nullable": true, "unique": true,
                    "authorize": true,
                    "directives": [{"name": "trimmed"}, {"name": "lowered"}]}]
        }),
    );
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[1].sql_source"),
            ("E-SCHEMA-MISPLACED", "types[1].relay"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[0].requires_scope"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[1].authorize"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[1].unique"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[1].directives"),
            ("E-SCHEMA-MISPLACED", "types[1].fields[1].directives"),
        ])
    );
}

/// Each input object declared both in `input_types` and as an `is_input` type.
#[test]
fn every_input_object_declared_twice_is_reported() {
    let mut doc = document();
    doc["input_types"] = json!([
        {"name": "OrderInput", "fields": [{"name": "id", "type": "ID", "nullable": false}]},
        {"name": "LineInput", "fields": [{"name": "id", "type": "ID", "nullable": false}]}
    ]);
    push(
        &mut doc,
        "types",
        json!({"name": "OrderInput", "is_input": true,
                             "fields": [{"name": "id", "type": "ID", "nullable": false}]}),
    );
    push(
        &mut doc,
        "types",
        json!({"name": "LineInput", "is_input": true,
                             "fields": [{"name": "id", "type": "ID", "nullable": false}]}),
    );
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-DUPLICATE-NAME", "types[1]"),
            ("E-SCHEMA-DUPLICATE-NAME", "types[2]"),
        ])
    );
}

/// One refusal in each of two interfaces.
#[test]
fn a_refused_interface_does_not_stop_the_next() {
    let mut doc = document();
    doc["interfaces"] = json!([
        {"name": "Node", "fields": [{"name": "id", "type": "ID", "nullable": false,
                                     "function": "fn_id"}]},
        {"name": "Priced", "fields": [{"name": "total", "type": "Float", "nullable": false,
                                       "directives": [{"name": "audited"}]},
                                      {"name": "tax", "type": "Float", "nullable": false,
                                       "function": "fn_tax"}]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "interfaces[0].fields[0].function"),
            ("E-SCHEMA-MISPLACED", "interfaces[1].fields[0].directives"),
            ("E-SCHEMA-MISPLACED", "interfaces[1].fields[1].function"),
        ])
    );
}

/// Each filter condition whose path does not parse, in each subscription.
#[test]
fn every_subscription_filter_condition_is_checked() {
    let mut doc = document();
    doc["subscriptions"] = json!([
        {"name": "orderChanged", "return_type": "Order",
         "arguments": [{"name": "id", "type": "ID", "nullable": false},
                       {"name": "total", "type": "Float", "nullable": false}],
         "filter": {"conditions": [{"argument": "id", "path": "a b"},
                                   {"argument": "total", "path": "c d"}]}},
        {"name": "orderPaid", "return_type": "Order",
         "arguments": [{"name": "id", "type": "ID", "nullable": false}],
         "filter": {"conditions": [{"argument": "id", "path": "e f"}]}}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].filter.conditions[0].path"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].filter.conditions[1].path"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[1].filter.conditions[0].path"),
        ])
    );
}

/// Each fact table that declares the removed `native_measures`, and each of its inject
/// params whose source is refused.
#[test]
fn every_fact_table_is_checked() {
    let fact_table = |name: &str| {
        json!({"table_name": name, "measures": [],
               "dimensions": {"name": "data", "paths": []}, "denormalized_filters": [],
               "native_measures": {"volume": "volume_total"}})
    };
    let mut doc = document();
    let mut sales = fact_table("tf_sales");
    sales["inject_params"] = json!({"org_id": "header:x-org", "user_id": "cookie:u"});
    doc["fact_tables"] = json!([sales, fact_table("tf_stock")]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-RETIRED", "fact_tables[0].native_measures"),
            ("E-SCHEMA-INVALID-VALUE", "fact_tables[0].inject_params.org_id"),
            ("E-SCHEMA-INVALID-VALUE", "fact_tables[0].inject_params.user_id"),
            ("E-SCHEMA-RETIRED", "fact_tables[1].native_measures"),
        ])
    );
}

/// Each key of the observers section the compiled schema does not take.
#[test]
fn every_refused_key_of_the_observers_section_is_reported() {
    let mut doc = document();
    doc["observers_config"] = json!({
        "enabled": true, "handlers": [{"name": "audit"}], "redis_url": "redis://cache"
    });
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "observers_config.handlers"),
            ("E-SCHEMA-MISPLACED", "observers_config.redis_url"),
        ])
    );
}

/// A refusal in each stage is reported beside the others: a type's, a query's, a
/// mutation's, a subscription's and a section's.
#[test]
fn a_refusal_in_each_stage_is_reported_in_one_run() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["function"] = json!("fn_total");
    doc["queries"][0]["additional_views"] = json!(["v order"]);
    doc["mutations"] = json!([{"name": "createOrder", "return_type": "Order",
                               "sql_source": "fn_create_order", "operation": "ERASE"}]);
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "arguments": [{"name": "id", "type": "ID",
                                                  "nullable": false}],
                                   "filter": {"conditions": [{"argument": "id",
                                                              "path": "a b"}]}}]);
    doc["observers_config"] = json!({"enabled": true, "redis_url": "redis://cache"});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISPLACED", "types[0].fields[1].function"),
            ("E-SCHEMA-INVALID-IDENTIFIER", "queries[0].additional_views[0]"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].operation"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].filter.conditions[0].path"),
            ("E-SCHEMA-MISPLACED", "observers_config.redis_url"),
        ])
    );
}

/// A run refused while converting lists the validator's warnings too, before its errors,
/// each with severity warning: one envelope holds everything the run found.
#[test]
fn a_refused_conversion_lists_the_validators_warnings() {
    let mut doc = document();
    doc["types"][0]["fields"][1]["function"] = json!("fn_total");
    push(
        &mut doc,
        "queries",
        json!({"name": "unsourced", "return_type": "Order",
                               "returns_list": true}),
    );
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "schema.json",
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let found: Vec<Value> = report["error"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| json!([d["code"], d["severity"], d["path"]]))
        .collect();
    assert_eq!(
        found,
        vec![
            json!(["W-SCHEMA-NO-SOURCE", "warning", "queries[1]"]),
            json!(["E-SCHEMA-MISPLACED", "error", "types[0].fields[1].function"]),
        ],
        "{report}"
    );
}

// ── I: the assembled schema ────────────────────────────────────────────────────────────

/// `[observers]` enabled.
fn with_observers(doc: &mut Value) {
    doc["observers_config"] = json!({"enabled": true});
}

/// A webhook action to `path`, with `extra` keys.
fn webhook(path: &str, extra: &Value) -> Value {
    let mut action = json!({"type": "webhook", "url": format!("https://hooks.example/{path}")});
    for (key, value) in extra.as_object().unwrap() {
        action[key] = value.clone();
    }
    action
}

/// Each observer's condition and each of its actions, in each observer.
#[test]
fn every_observer_refusal_is_reported() {
    let mut doc = document();
    with_observers(&mut doc);
    doc["observers"] = json!([
        {"name": "audit", "entity": "Order", "event": "INSERT", "condition": "((",
         "actions": [webhook("a", &json!({})),
                     webhook("b", &json!({"signing_secret": "x"}))]},
        {"name": "notify", "entity": "Order", "event": "UPDATE",
         "actions": [webhook("c", &json!({"headers": {"Authorization": "x"}})),
                     webhook("d", &json!({"body_template": "{\"n\": \"{{ nope }}\"}"}))]}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "observers[0].condition"),
            ("E-SCHEMA-MISPLACED", "observers[0].actions[1].signing_secret"),
            ("E-SCHEMA-MISPLACED", "observers[1].actions[0].headers.Authorization"),
            ("E-SCHEMA-UNKNOWN-FIELD", "observers[1].actions[1].body_template"),
        ])
    );
}

/// Observers with `[observers]` not enabled are refused once, together, and not each
/// checked; the next check still runs.
#[test]
fn observers_without_the_observer_runtime_are_refused_once() {
    let mut doc = document();
    doc["observers"] = json!([
        {"name": "audit", "entity": "Order", "event": "INSERT", "condition": "((",
         "actions": [webhook("a", &json!({"signing_secret": "x"}))]},
        {"name": "notify", "entity": "Order", "event": "UPDATE",
         "actions": [webhook("b", &json!({"signing_secret": "x"}))]}
    ]);
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "fields": ["nope"]}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-CONFLICT", "observers"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].fields"),
        ])
    );
}

/// Each subscription's `fields`, and the change-log exposed without the observer runtime.
#[test]
fn every_subscription_and_the_changelog_are_checked() {
    let mut doc = document();
    doc["subscriptions"] = json!([
        {"name": "orderChanged", "return_type": "Order", "fields": ["nope"]},
        {"name": "orderPaid", "return_type": "Order", "fields": ["total", "paid_at"]}
    ]);
    doc["changelog_config"] = json!({"expose": true});
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].fields"),
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[1].fields"),
            ("E-SCHEMA-CONFLICT", "changelog_config.expose"),
        ])
    );
}

/// The federation section, with a key on a field each entity does not have.
fn with_federation_keys(doc: &mut Value, keys: &[(&str, &str)]) {
    doc["federation"] = json!({
        "enabled": true, "service_name": "orders", "version": "v2",
        "entities": keys.iter()
            .map(|(name, key)| json!({"name": name, "key_fields": [key]}))
            .collect::<Vec<_>>()
    });
}

/// Each problem the assembled schema's validation finds is its own diagnostic.
#[test]
fn every_problem_of_the_assembled_schema_is_reported() {
    let mut doc = document();
    push(
        &mut doc,
        "types",
        json!({"name": "Line", "sql_source": "v_line",
                             "fields": [{"name": "id", "type": "ID", "nullable": false}]}),
    );
    with_federation_keys(&mut doc, &[("Order", "region"), ("Line", "sku")]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "federation_config"),
            ("E-SCHEMA-INVALID-VALUE", "federation_config"),
        ])
    );
}

/// Each relay type without `id: ID`. A refused synthesis stops the validation, which
/// reads what it adds, and nothing else.
#[test]
fn every_relay_type_without_an_id_is_reported_and_stops_only_the_validation() {
    let mut doc = document();
    doc["types"] = json!([
        {"name": "Order", "sql_source": "v_order", "relay": true,
         "fields": [{"name": "code", "type": "String", "nullable": false}]},
        {"name": "Line", "sql_source": "v_line", "relay": true,
         "fields": [{"name": "sku", "type": "String", "nullable": false}]}
    ]);
    doc["queries"] = json!([{"name": "orders", "return_type": "Order", "returns_list": true,
                             "sql_source": "v_order"}]);
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "fields": ["nope"]}]);
    with_federation_keys(&mut doc, &[("Order", "region")]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].fields"),
            ("E-SCHEMA-MISSING", "types[0].fields"),
            ("E-SCHEMA-MISSING", "types[1].fields"),
        ])
    );
}

/// Each cascade entity without `id: ID`.
#[test]
fn every_cascade_entity_without_an_id_is_reported() {
    let mut doc = document();
    doc["types"] = json!([
        {"name": "Order", "sql_source": "v_order",
         "fields": [{"name": "code", "type": "String", "nullable": false}]},
        {"name": "Line", "sql_source": "v_line",
         "fields": [{"name": "sku", "type": "String", "nullable": false}]}
    ]);
    doc["queries"] = json!([{"name": "orders", "return_type": "Order", "returns_list": true,
                             "sql_source": "v_order"}]);
    doc["mutations"] = json!([{"name": "createOrder", "return_type": "Order",
                               "sql_source": "fn_create_order", "cascade": true}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISSING", "types[0].fields"),
            ("E-SCHEMA-MISSING", "types[1].fields"),
        ])
    );
}

/// A function trigger that does not parse is refused alone: the other function checks
/// read the parsed triggers. Every check before them still reports.
#[test]
fn an_unparsed_trigger_stops_only_the_function_checks() {
    let mut doc = document();
    doc["functions"] = json!([
        {"name": "a", "trigger": "whenever:x", "runtime": "Deno"},
        {"name": "b", "trigger": "before:mutation:nope", "runtime": "Deno"}
    ]);
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "fields": ["nope"]}]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "subscriptions[0].fields"),
            ("E-SCHEMA-INVALID-VALUE", "functions"),
        ])
    );
}

/// Each query whose function is not declared, each function no query names, and each
/// function that cannot fire.
#[test]
fn every_function_that_does_not_pair_or_fire_is_reported() {
    let backed = |name: &str, function: &str| {
        json!({"name": name, "return_type": "Order", "returns_list": false,
               "nullable": true, "function": function,
               "arguments": [{"name": "code", "type": "String", "nullable": false}]})
    };
    let mut doc = document();
    push(&mut doc, "queries", backed("preview", "missing_a"));
    push(&mut doc, "queries", backed("quote", "missing_b"));
    doc["functions"] = json!([
        {"name": "unnamed", "trigger": "request:query", "runtime": "Deno"},
        {"name": "b", "trigger": "before:mutation:nope", "runtime": "Deno"},
        {"name": "c", "trigger": "before:mutation:gone", "runtime": "Deno"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISSING", "queries[1].function"),
            ("E-SCHEMA-MISSING", "queries[2].function"),
            ("E-SCHEMA-MISSING", "functions[0]"),
            ("E-SCHEMA-INVALID-VALUE", "functions[1].trigger"),
            ("E-SCHEMA-INVALID-VALUE", "functions[2].trigger"),
        ])
    );
}

/// A warning never stops the checks on the assembled schema: a schema whose only other
/// finding is a warning still has them run, and the run lists both.
#[test]
fn a_warning_does_not_stop_the_checks_on_the_assembled_schema() {
    let mut doc = document();
    push(
        &mut doc,
        "queries",
        json!({"name": "unsourced", "return_type": "Order",
                               "returns_list": true}),
    );
    doc["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order",
                                   "fields": ["nope"]}]);
    let dir = TempDir::new().unwrap();
    fs::write(dir.path().join("schema.json"), doc.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "--json",
            "compile",
            "schema.json",
            "--output",
            "schema.compiled.json",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    let found: Vec<Value> = report["error"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| json!([d["code"], d["severity"], d["path"]]))
        .collect();
    assert_eq!(
        found,
        vec![
            json!(["W-SCHEMA-NO-SOURCE", "warning", "queries[1]"]),
            json!(["E-SCHEMA-INVALID-VALUE", "error", "subscriptions[0].fields"]),
        ],
        "{report}"
    );
}

/// Each cascade mutation whose success fields would be served on a payload a declared
/// type already names.
#[test]
fn every_cascade_payload_a_type_already_names_is_reported() {
    let payload = |name: &str| {
        json!({"name": name, "sql_source": format!("v_{}", name.to_lowercase()),
               "fields": [{"name": "id", "type": "ID", "nullable": false}]})
    };
    let mutation = |name: &str| {
        json!({"name": name, "return_type": "Order", "sql_source": format!("fn_{name}"),
               "cascade": true,
               "success_fields": [{"name": "count", "type": "Int", "nullable": true}]})
    };
    let mut doc = document();
    push(&mut doc, "types", payload("CreateOrderPayload"));
    push(&mut doc, "types", payload("CloseOrderPayload"));
    doc["mutations"] = json!([mutation("createOrder"), mutation("closeOrder")]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "mutations[0].success_fields"),
            ("E-SCHEMA-INVALID-VALUE", "mutations[1].success_fields"),
        ])
    );
}

/// Each mutation whose function is not declared.
#[test]
fn every_mutation_that_does_not_pair_is_reported() {
    let mut doc = document();
    doc["mutations"] = json!([
        {"name": "createOrder", "return_type": "Order", "function": "missing_a"},
        {"name": "closeOrder", "return_type": "Order", "function": "missing_b"}
    ]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-MISSING", "mutations[0].function"),
            ("E-SCHEMA-MISSING", "mutations[1].function"),
        ])
    );
}

/// A mutation writing `Order`, which function triggers can name.
fn with_create_order(doc: &mut Value) {
    doc["mutations"] = json!([{"name": "createOrder", "return_type": "Order",
                               "sql_source": "fn_create_order"}]);
}

/// Each operation a function lists and each field its `when` reads.
#[test]
fn every_operation_and_predicate_of_a_function_is_checked() {
    let mut doc = document();
    with_create_order(&mut doc);
    doc["functions"] = json!([{
        "name": "stamp", "trigger": "after:mutation:Order:update", "runtime": "Deno",
        "operations": ["nope", "gone"],
        "when": [{"field": "nope", "eq": 1}, {"field": "gone", "eq": 2}]
    }]);
    assert_eq!(
        refused(&doc),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "functions[0].operations"),
            ("E-SCHEMA-INVALID-VALUE", "functions[0].operations"),
            ("E-SCHEMA-INVALID-VALUE", "functions[0].when"),
            ("E-SCHEMA-INVALID-VALUE", "functions[0].when"),
        ])
    );
}

/// Each function with no module in a module directory that exists.
#[test]
fn every_function_without_a_module_is_reported() {
    let mut doc = document();
    with_create_order(&mut doc);
    doc["functions"] = json!([
        {"name": "a", "trigger": "before:mutation:createOrder", "runtime": "Deno"},
        {"name": "b", "trigger": "before:mutation:createOrder", "runtime": "Deno"}
    ]);
    assert_eq!(
        refused_beside(&doc, &["functions"]),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "functions[0]"),
            ("E-SCHEMA-INVALID-VALUE", "functions[1]"),
        ])
    );
}

/// Each enabled source with no connector module.
#[test]
fn every_source_without_a_connector_is_reported() {
    let mut doc = document();
    doc["sources"] = json!([
        {"name": "orders", "schedule": "*/5 * * * *", "function": "pollOrders"},
        {"name": "lines", "schedule": "*/5 * * * *", "function": "pollLines"}
    ]);
    assert_eq!(
        refused_beside(&doc, &["functions"]),
        expected(&[
            ("E-SCHEMA-INVALID-VALUE", "sources[0].function"),
            ("E-SCHEMA-INVALID-VALUE", "sources[1].function"),
        ])
    );
}
