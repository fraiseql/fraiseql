//! A function-only operation declaring a client surface is refused at load, naming the
//! operation and the surface: no client may call it, so the declaration could only be a
//! mistake, and the surface would be built for nothing or answer as if it did not exist.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use serde_json::{Value, json};

use super::CompiledSchema;

/// `hiddenReport` and `hideItem` are for functions; `items` and `saveItem` are public.
/// `public` gives each public operation the declaration `declare` gives a function-only one.
fn document(declare: impl Fn(&mut Value), public: bool) -> Value {
    let mut document = json!({
        "types": [
            {"name": "Item", "sql_source": "v_item", "fields": [{"name": "id", "field_type": "ID"}]},
            {"name": "HiddenResult", "sql_source": "v_hidden",
             "fields": [{"name": "id", "field_type": "ID"}]}
        ],
        "queries": [
            {"name": "hiddenReport", "return_type": "HiddenResult", "sql_source": "v_hidden",
             "expose": "functions"},
            {"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"}
        ],
        "mutations": [
            {"name": "hideItem", "return_type": "HiddenResult", "sql_source": "fn_hide_item",
             "expose": "functions"},
            {"name": "saveItem", "return_type": "Item", "sql_source": "fn_save_item"}
        ]
    });
    if public {
        for list in ["queries", "mutations"] {
            for operation in document[list].as_array_mut().unwrap() {
                operation.as_object_mut().unwrap().remove("expose");
            }
        }
    }
    declare(&mut document);
    document
}

fn refusal(declare: impl Fn(&mut Value)) -> String {
    let public = document(&declare, true).to_string();
    if let Err(error) = CompiledSchema::from_json(&public, false) {
        panic!("the same declaration on a public operation is refused: {error}");
    }
    match CompiledSchema::from_json(&document(&declare, false).to_string(), false) {
        Ok(_) => panic!("a client surface on a function-only operation loaded"),
        Err(error) => error.to_string(),
    }
}

fn query(document: &mut Value) -> &mut serde_json::Map<String, Value> {
    document["queries"][0].as_object_mut().unwrap()
}

fn mutation(document: &mut Value) -> &mut serde_json::Map<String, Value> {
    document["mutations"][0].as_object_mut().unwrap()
}

#[test]
fn a_function_only_query_with_a_rest_route_is_refused() {
    let refused = refusal(|d| {
        query(d).insert("rest_path".into(), json!("/reports"));
        query(d).insert("rest_method".into(), json!("GET"));
    });
    assert!(refused.contains("`hiddenReport`") && refused.contains("REST"), "{refused}");
}

#[test]
fn a_function_only_query_streamed_over_rest_is_refused() {
    let refused = refusal(|d| {
        query(d).insert("rest_stream".into(), json!(true));
    });
    assert!(refused.contains("`hiddenReport`") && refused.contains("REST"), "{refused}");
}

#[test]
fn a_function_only_mutation_with_a_rest_route_is_refused() {
    let refused = refusal(|d| {
        mutation(d).insert("rest_path".into(), json!("/items/hide"));
        mutation(d).insert("rest_method".into(), json!("POST"));
    });
    assert!(refused.contains("`hideItem`") && refused.contains("REST"), "{refused}");
}

#[test]
fn a_function_only_relay_query_is_refused() {
    let refused = refusal(|d| {
        // A relay query returns a Relay type, so the refusal is the audience's alone.
        d["types"][1]["relay"] = json!(true);
        query(d).insert("relay".into(), json!(true));
        query(d).insert("returns_list".into(), json!(true));
        query(d).insert("relay_cursor_column".into(), json!("pk_hidden"));
    });
    assert!(refused.contains("`hiddenReport`") && refused.contains("relay"), "{refused}");
}

#[test]
fn a_function_only_query_with_a_response_cache_ttl_is_refused() {
    let refused = refusal(|d| {
        query(d).insert("cache_ttl_seconds".into(), json!(60));
    });
    assert!(
        refused.contains("`hiddenReport`") && refused.contains("cache_ttl_seconds"),
        "{refused}"
    );
}

#[test]
fn an_mcp_include_naming_a_function_only_operation_is_refused() {
    for name in ["hiddenReport", "hideItem"] {
        let refused = refusal(|d| {
            d["mcp_config"] = json!({"enabled": true, "include": [name]});
        });
        assert!(refused.contains(&format!("`{name}`")) && refused.contains("MCP"), "{refused}");
    }
}

/// MCP lists an operation under its display name, so an include written as a camelCase
/// schema shows the root names the same operation as its authored `snake_case` name.
#[test]
fn an_mcp_include_naming_a_function_only_operations_display_name_is_refused() {
    for (authored, display) in [("hidden_report", "hiddenReport"), ("hide_item", "hideItem")] {
        let refused = refusal(|d| {
            d["naming_convention"] = json!("camelCase");
            d["queries"][0]["name"] = json!("hidden_report");
            d["mutations"][0]["name"] = json!("hide_item");
            d["mcp_config"] = json!({"enabled": true, "include": [display]});
        });
        assert!(
            refused.contains(&format!("`{authored}`")) && refused.contains("MCP"),
            "{refused}"
        );
    }
}
