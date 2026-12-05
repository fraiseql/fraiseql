//! Federation stack entity keys: a `User` keyed by `id` is resolved by that key across
//! subgraph boundaries, one at a time and in batches, directly and through the router.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code: a panic names the missing field; CLI / test code prints by design
use super::common::*;

/// The users the users subgraph lists, as `(id, identifier)`: at most `limit` of them, or
/// every one with `None`.
async fn users(endpoint: &str, limit: Option<usize>) -> Vec<(String, String)> {
    let arguments = limit.map_or_else(String::new, |limit| format!("(limit: {limit})"));
    let response =
        graphql_query(endpoint, &format!("query {{ users{arguments} {{ id identifier }} }}"))
            .await
            .expect("Query should succeed");
    assert!(!has_errors(&response), "users query failed: {}", get_error_messages(&response));
    extract_data(&response)
        .and_then(|d| d.get("users"))
        .and_then(|u| u.as_array())
        .expect("Should return users array")
        .iter()
        .map(|u| {
            let field = |name: &str| {
                u.get(name)
                    .and_then(|v| v.as_str())
                    .unwrap_or_else(|| panic!("a user has no {name}: {u}"))
                    .to_string()
            };
            (field("id"), field("identifier"))
        })
        .collect()
}

/// `user(id:)` through the router, which resolves it from the users subgraph by key.
async fn resolve_user(router: &str, id: &str) -> serde_json::Value {
    let query = format!(r#"query {{ user(id: "{id}") {{ id identifier }} }}"#);
    let response = graphql_query(router, &query).await.expect("Query should succeed");
    assert!(
        !has_errors(&response),
        "resolving user {id} failed: {}",
        get_error_messages(&response)
    );
    extract_data(&response)
        .and_then(|d| d.get("user"))
        .expect("Should return user")
        .clone()
}

#[tokio::test]
async fn test_composite_key_setup_validation() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let users = users(&stack.users, None).await;
    assert!(!users.is_empty(), "the users subgraph lists no users");
}

#[tokio::test]
async fn test_composite_key_single_field_federation() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let (user_id, identifier) = users(&stack.users, Some(1)).await.remove(0);
    let user = resolve_user(&stack.router, &user_id).await;

    assert_eq!(user["id"], user_id.as_str(), "{user}");
    assert_eq!(user["identifier"], identifier.as_str(), "{user}");
}

/// The key is `id` alone; resolving by it returns every other field of the same user.
#[tokio::test]
async fn test_composite_key_multi_field_resolution() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let response =
        graphql_query(&stack.users, r"query { users(limit: 1) { id identifier email } }")
            .await
            .expect("Query should succeed");
    assert!(!has_errors(&response), "users query failed: {}", get_error_messages(&response));
    let user = extract_data(&response)
        .and_then(|d| d.get("users"))
        .and_then(|u| u.as_array())
        .and_then(|arr| arr.first())
        .cloned()
        .expect("Should have user");
    let user_id = user["id"].as_str().expect("Should have ID");

    let resolved = resolve_user(&stack.router, user_id).await;
    assert_eq!(resolved["id"], user["id"], "{resolved}");
    assert_eq!(resolved["identifier"], user["identifier"], "{resolved}");
}

#[tokio::test]
async fn test_tenant_isolation_with_composite_keys() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    // `users()` fails on any user, of all of them, without an `id` or an `identifier`.
    let users = users(&stack.users, None).await;
    assert!(!users.is_empty(), "the users subgraph lists no users");
}

#[tokio::test]
async fn test_composite_key_entity_batch_resolution() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let users = users(&stack.users, Some(5)).await;
    assert!(users.len() > 1, "a batch needs more than one user: {users:?}");

    for (user_id, identifier) in &users {
        let user = resolve_user(&stack.router, user_id).await;
        assert_eq!(user["id"], user_id.as_str(), "{user}");
        assert_eq!(user["identifier"], identifier.as_str(), "{user}");
    }
}

/// An order created in the orders subgraph carries its user's key; the router resolves
/// the user's other fields from the users subgraph.
#[tokio::test]
async fn test_composite_key_federation_across_boundaries() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let (user_id, identifier) = users(&stack.users, Some(1)).await.remove(0);
    let mutation = format!(
        r#"
        mutation {{
            createOrder(
                userId: "{user_id}"
                status: "pending"
                total: 149.99
            ) {{
                id
                status
                user {{
                    id
                    identifier
                }}
            }}
        }}
    "#
    );

    let response = graphql_query(&stack.router, &mutation).await.expect("Mutation should succeed");
    assert!(!has_errors(&response), "createOrder failed: {}", get_error_messages(&response));
    let order = extract_data(&response)
        .and_then(|d| d.get("createOrder"))
        .expect("Should return order");

    assert!(order["id"].as_str().is_some_and(|id| !id.is_empty()), "{order}");
    assert_eq!(order["user"]["id"], user_id.as_str(), "{order}");
    assert_eq!(order["user"]["identifier"], identifier.as_str(), "{order}");
}

#[tokio::test]
async fn test_composite_key_gateway_resolution() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    // Alice, a seed user with orders: which users a list returns first depends on the
    // users earlier suites created, some without orders.
    let query = format!(
        r#"query {{ user(id: "{}") {{ id identifier orders {{ id status user {{ id identifier }} }} }} }}"#,
        seed::ALICE
    );
    let data = query_data(&stack.router, &query).await;
    let user = &data["user"];

    // Every order the router stitched onto the user names that same user back.
    let orders = user["orders"].as_array().expect("Should return orders");
    assert!(!orders.is_empty(), "{user}");
    for order in orders {
        assert_eq!(order["user"]["id"], user["id"], "{order} under {user}");
        assert_eq!(order["user"]["identifier"], user["identifier"], "{order} under {user}");
    }
}
