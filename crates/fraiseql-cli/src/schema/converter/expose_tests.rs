//! An operation's `expose` reaches the compiled schema as authored.
#![allow(clippy::unwrap_used)] // Reason: test code

use fraiseql_core::schema::OperationAudience;
use serde_json::{Value, json};

use super::SchemaConverter;
use crate::schema::intermediate::IntermediateSchema;

fn schema(expose: &Value) -> Value {
    let mut query = json!({"name": "dueReport", "return_type": "Item", "sql_source": "v_due"});
    let mut mutation = json!({"name": "settleDue", "return_type": "Item",
        "sql_source": "fn_settle_due", "operation": "update"});
    if !expose.is_null() {
        query["expose"] = expose.clone();
        mutation["expose"] = expose.clone();
    }
    json!({
        "types": [{"name": "Item", "fields": [{"name": "id", "type": "ID", "nullable": false}]}],
        "queries": [query],
        "mutations": [mutation]
    })
}

fn audiences(expose: &Value) -> (OperationAudience, OperationAudience) {
    let intermediate: IntermediateSchema = serde_json::from_value(schema(expose)).unwrap();
    let compiled = SchemaConverter::convert(intermediate).expect("convert");
    (compiled.queries[0].expose, compiled.mutations[0].expose)
}

#[test]
fn an_operation_for_functions_compiles_for_functions() {
    assert_eq!(
        audiences(&json!("functions")),
        (OperationAudience::Functions, OperationAudience::Functions)
    );
}

#[test]
fn an_operation_without_expose_compiles_public() {
    assert_eq!(audiences(&Value::Null), (OperationAudience::Public, OperationAudience::Public));
    assert_eq!(
        audiences(&json!("public")),
        (OperationAudience::Public, OperationAudience::Public)
    );
}

#[test]
fn an_unknown_audience_is_refused() {
    let error = serde_json::from_value::<IntermediateSchema>(schema(&json!("internal")))
        .expect_err("an audience no reader knows")
        .to_string();
    assert!(error.contains("internal"), "{error}");
}
