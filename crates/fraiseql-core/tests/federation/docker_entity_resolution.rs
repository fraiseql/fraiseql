//! Docker Compose Federation Tests - Entity Resolution & Error Handling
//!
//! Tests validate entity resolution across subgraphs and invalid query error handling.

#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: CLI / test / example / bench code prints to stdout/stderr by design
use super::common::*;

// ============================================================================
// Entity Resolution Tests
// ============================================================================

/// `user(id:)` is the users subgraph's; through the router it resolves to the user the
/// users subgraph holds under that key.
#[tokio::test]
async fn test_user_entity_resolution() {
    let Some(stack) = stack() else {
        return;
    };
    let held = query_data(&stack.users, "query { users(limit: 1) { id identifier } }").await;
    let held = &held["users"][0];
    let user_id = held["id"].as_str().expect("Should extract a user ID");

    let query = format!(r#"query {{ user(id: "{user_id}") {{ id identifier }} }}"#);
    let resolved = query_data(&stack.router, &query).await;

    assert_eq!(&resolved["user"], held, "the router resolves the user the users subgraph holds");
}

// ============================================================================
// Error Handling Tests
// ============================================================================

#[tokio::test]
async fn test_gateway_invalid_query_error_handling() {
    let Some(stack) = stack() else {
        return;
    };
    let response = graphql_query(&stack.router, "query { invalidField { subfield } }")
        .await
        .expect("Request should complete even with invalid query");

    assert_eq!(
        get_error_messages(&response),
        r#"Cannot query field "invalidField" on type "Query"."#,
        "{response}"
    );
    assert!(extract_data(&response).is_none_or(serde_json::Value::is_null), "{response}");
}
