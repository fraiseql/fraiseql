//! Tests for the `response` module.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::missing_panics_doc)] // Reason: test code

use axum::http::{HeaderMap, HeaderValue};
use serde_json::json;

use super::helpers::{
    check_if_none_match, compute_etag, extract_id_from_data, extract_mutation_data,
    format_id_for_url,
};

#[test]
fn compute_etag_is_consistent() {
    let data = b"test data";
    let etag1 = compute_etag(data);
    let etag2 = compute_etag(data);
    assert_eq!(etag1, etag2);
}

#[test]
fn compute_etag_differs_for_different_data() {
    let etag1 = compute_etag(b"data1");
    let etag2 = compute_etag(b"data2");
    assert_ne!(etag1, etag2);
}

#[test]
fn check_if_none_match_wildcard() {
    let mut headers = HeaderMap::new();
    headers.insert("if-none-match", HeaderValue::from_static("*"));
    assert!(check_if_none_match(&headers, "W/\"abc\"").unwrap());
}

#[test]
fn check_if_none_match_exact() {
    let mut headers = HeaderMap::new();
    headers.insert("if-none-match", HeaderValue::from_static("W/\"abc\""));
    assert!(check_if_none_match(&headers, "W/\"abc\"").unwrap());
}

#[test]
fn check_if_none_match_no_match() {
    let mut headers = HeaderMap::new();
    headers.insert("if-none-match", HeaderValue::from_static("W/\"abc\""));
    assert!(!check_if_none_match(&headers, "W/\"def\"").unwrap());
}

#[test]
fn extract_id_from_data_present() {
    let data = json!({ "id": 42, "name": "test" });
    assert_eq!(extract_id_from_data(&data).unwrap(), &json!(42));
}

#[test]
fn extract_id_from_data_missing() {
    let data = json!({ "name": "test" });
    assert!(extract_id_from_data(&data).is_none());
}

#[test]
fn format_id_for_url_string() {
    assert_eq!(format_id_for_url(&json!("user-123")), "user-123");
}

#[test]
fn format_id_for_url_number() {
    assert_eq!(format_id_for_url(&json!(42)), "42");
}

/// A created entity's `Location` is built from the `entity` of its mutation response, when
/// there is one, else from the response itself.
#[test]
fn extract_mutation_data_takes_the_entity() {
    let with_entity = json!({ "data": { "createUser": { "entity": { "id": 42 } } } });
    assert_eq!(extract_mutation_data(&with_entity).unwrap(), json!({ "id": 42 }));
    let without = json!({ "data": { "createUser": { "id": 7, "entity": null } } });
    assert_eq!(extract_mutation_data(&without).unwrap(), json!({ "id": 7, "entity": null }));
}
