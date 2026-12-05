#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
use std::collections::HashMap;

use super::*;

fn empty_metadata() -> FactTableMetadata {
    // `dimensions.paths` is empty on purpose: the compiler's dimension
    // allowlist is skipped in that state (the realistic empty-table-at-
    // compile-time default), so parse-time validation is the live guard.
    serde_json::from_value(serde_json::json!({
        "table_name": "tf_sales",
        "measures": [],
        "dimensions": { "name": "dimensions", "paths": [] },
        "denormalized_filters": []
    }))
    .expect("valid empty fact-table metadata")
}

#[test]
fn validate_dimension_key_accepts_plain_identifiers() {
    assert!(validate_dimension_key("category").is_ok());
    assert!(validate_dimension_key("occurred_at_day").is_ok());
    assert!(validate_dimension_key("_private").is_ok());
}

#[test]
fn validate_dimension_key_rejects_injection_shapes() {
    assert!(validate_dimension_key("a, (SELECT 1) AS x").is_err());
    assert!(validate_dimension_key("x; DROP TABLE t").is_err());
    assert!(validate_dimension_key("1leading_digit").is_err());
    assert!(validate_dimension_key("dotted.path").is_err());
    assert!(validate_dimension_key("").is_err());
}

#[test]
fn parse_rejects_hostile_group_by_key_with_empty_allowlist() {
    // The H1 exploit: an alias that appends a scalar-subquery column. With
    // `dimensions.paths` empty the compiler allowlist never fires, so parse-
    // time validation must reject this on its own.
    let query = serde_json::json!({
        "groupBy": {
            "a, (SELECT string_agg(rolpassword, ',') FROM pg_authid) AS leak": true
        }
    });
    let err = AggregateQueryParser::parse(&query, &empty_metadata(), &HashMap::new())
        .expect_err("hostile groupBy key must be rejected at parse time");
    assert!(matches!(err, FraiseQLError::Validation { .. }), "got {err:?}");
}

#[test]
fn parse_accepts_plain_group_by_key() {
    let query = serde_json::json!({
        "groupBy": { "category": true }
    });
    let req = AggregateQueryParser::parse(&query, &empty_metadata(), &HashMap::new())
        .expect("plain groupBy key must parse");
    assert_eq!(req.group_by.len(), 1);
}

#[test]
fn camel_group_by_dimension_recases_path_but_keeps_alias() {
    // #486: a camelCase groupBy dimension must extract the snake_case JSONB key
    // (`data->>'machine_status'`) so grouping actually buckets rows, while the
    // alias stays the camel surface name because `AggregationProjector` uses it
    // verbatim as the GraphQL response key (#418/#410 "output key is the alias").
    let query = serde_json::json!({
        "groupBy": { "machineStatus": true }
    });
    let req = AggregateQueryParser::parse(&query, &empty_metadata(), &HashMap::new())
        .expect("camel groupBy key must parse");
    match req.group_by.as_slice() {
        [GroupBySelection::Dimension { path, alias }] => {
            assert_eq!(path, "machine_status", "path is the snake JSONB key");
            assert_eq!(alias, "machineStatus", "alias is the camel response key");
        },
        other => panic!("expected a single Dimension, got {other:?}"),
    }
}
