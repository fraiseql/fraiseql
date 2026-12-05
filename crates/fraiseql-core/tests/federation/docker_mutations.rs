//! Federation stack mutations: each subgraph's own mutations, sent to it directly and
//! through the router, and what they leave behind.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code: a panic names the missing field; CLI / test code prints by design
use super::common::*;

/// The `id` of the first user the users subgraph lists.
async fn first_user_id(endpoint: &str) -> String {
    let response = graphql_query(endpoint, r"query { users(limit: 1) { id } }")
        .await
        .expect("Get users query should succeed");
    assert!(!has_errors(&response), "users query failed: {}", get_error_messages(&response));
    extract_data(&response)
        .and_then(|d| d.get("users"))
        .and_then(|u| u.as_array())
        .and_then(|arr| arr.first())
        .and_then(|user| user.get("id"))
        .and_then(|id| id.as_str())
        .expect("Should have user ID")
        .to_string()
}

#[tokio::test]
async fn test_extended_mutation_user_from_authoritative_subgraph() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let mutation = r#"
        mutation {
            createUser(
                identifier: "test_user_direct@example.com"
                name: "Test User Direct"
                email: "test_user_direct@example.com"
            ) {
                id
                identifier
                name
                email
            }
        }
    "#;

    let response = graphql_query(&stack.users, mutation)
        .await
        .expect("Create user mutation should succeed");

    assert!(!has_errors(&response), "createUser failed: {}", get_error_messages(&response));
    let user = extract_data(&response)
        .and_then(|d| d.get("createUser"))
        .expect("Should return created user");
    assert!(
        user.get("id").and_then(|id| id.as_str()).is_some_and(|id| !id.is_empty()),
        "{user}"
    );
    assert_eq!(user["identifier"], "test_user_direct@example.com", "{user}");
    assert_eq!(user["name"], "Test User Direct", "{user}");
    assert_eq!(user["email"], "test_user_direct@example.com", "{user}");
}

/// An order created in the orders subgraph references its user by key; the router
/// resolves the rest of that user from the users subgraph.
#[tokio::test]
async fn test_extended_mutation_create_order_with_user_reference() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let user_id = first_user_id(&stack.users).await;
    let mutation = format!(
        r#"
        mutation {{
            createOrder(
                userId: "{user_id}"
                status: "pending"
                total: 99.99
            ) {{
                id
                status
                total
                user {{
                    id
                    identifier
                }}
            }}
        }}
    "#
    );

    let response = graphql_query(&stack.router, &mutation)
        .await
        .expect("Create order mutation should succeed");

    assert!(!has_errors(&response), "createOrder failed: {}", get_error_messages(&response));
    let order = extract_data(&response)
        .and_then(|d| d.get("createOrder"))
        .expect("Should return created order");
    assert!(
        order.get("id").and_then(|id| id.as_str()).is_some_and(|id| !id.is_empty()),
        "{order}"
    );
    assert_eq!(order["status"], "pending", "{order}");
    assert_eq!(order["user"]["id"], user_id.as_str(), "{order}");
    assert!(
        order["user"]["identifier"].as_str().is_some_and(|i| !i.is_empty()),
        "the router did not resolve the user's identifier from the users subgraph: {order}"
    );
}

#[tokio::test]
async fn test_extended_mutation_error_handling() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let mutation = r#"
        mutation {
            updateUser(
                id: "00000000-0000-0000-0000-000000000000"
                name: "Nonexistent"
            ) {
                id
                name
            }
        }
    "#;

    let response = graphql_query(&stack.users, mutation).await.expect("Query should complete");

    assert!(
        has_errors(&response),
        "updating a user that does not exist succeeded: {response}"
    );
    let result = extract_data(&response).and_then(|d| d.get("updateUser"));
    assert!(
        result.is_none_or(serde_json::Value::is_null),
        "updating a user that does not exist returned one: {response}"
    );
}

#[tokio::test]
async fn test_extended_mutation_data_consistency_after_mutation() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let user_id = first_user_id(&stack.users).await;
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let new_name = format!("Updated_{timestamp}");
    let mutation = format!(
        r#"
        mutation {{
            updateUser(
                id: "{user_id}"
                name: "{new_name}"
            ) {{
                id
                name
            }}
        }}
    "#
    );

    let update_response = graphql_query(&stack.users, &mutation)
        .await
        .expect("Update mutation should succeed");
    assert!(
        !has_errors(&update_response),
        "updateUser failed: {}",
        get_error_messages(&update_response)
    );

    let query = format!(r#"query {{ user(id: "{user_id}") {{ id name }} }}"#);
    let verify_response = graphql_query(&stack.users, &query)
        .await
        .expect("Verification query should succeed");
    assert!(
        !has_errors(&verify_response),
        "reading the user back failed: {}",
        get_error_messages(&verify_response)
    );
    let verified_name = extract_data(&verify_response)
        .and_then(|d| d.get("user"))
        .and_then(|u| u.get("name"))
        .and_then(|n| n.as_str())
        .expect("Should have name");
    assert_eq!(verified_name, new_name, "Updated name should persist after mutation");
}

#[tokio::test]
async fn test_extended_mutation_through_gateway() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let user_id = first_user_id(&stack.router).await;
    let mutation = format!(
        r#"
        mutation {{
            updateUser(
                id: "{user_id}"
                name: "Updated via Gateway"
            ) {{
                id
                name
            }}
        }}
    "#
    );

    let response = graphql_query(&stack.router, &mutation)
        .await
        .expect("Gateway mutation should complete");

    assert!(
        !has_errors(&response),
        "updateUser through the router failed: {}",
        get_error_messages(&response)
    );
    let result = extract_data(&response)
        .and_then(|d| d.get("updateUser"))
        .expect("Should return result");
    assert_eq!(result["id"], user_id.as_str(), "{result}");
    assert_eq!(result["name"], "Updated via Gateway", "{result}");
}

#[tokio::test]
async fn test_composite_key_mutation_with_isolation() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let mutation = r#"
        mutation {
            createUser(
                identifier: "composite_key_test@example.com"
                name: "Composite Key Test"
                email: "composite_key_test@example.com"
            ) {
                id
                identifier
            }
        }
    "#;

    let response = graphql_query(&stack.users, mutation).await.expect("Mutation should succeed");
    assert!(!has_errors(&response), "createUser failed: {}", get_error_messages(&response));
    let user_id = extract_data(&response)
        .and_then(|d| d.get("createUser"))
        .and_then(|u| u.get("id"))
        .and_then(|id| id.as_str())
        .expect("Should have ID")
        .to_string();

    // The created user is read back by its key.
    let query = format!(r#"query {{ user(id: "{user_id}") {{ id identifier }} }}"#);
    let verify_response = graphql_query(&stack.users, &query).await.expect("Query should succeed");
    assert!(
        !has_errors(&verify_response),
        "reading the created user back failed: {}",
        get_error_messages(&verify_response)
    );
    let verified = extract_data(&verify_response)
        .and_then(|d| d.get("user"))
        .expect("Should return user");
    assert_eq!(verified["id"], user_id.as_str(), "{verified}");
    assert_eq!(verified["identifier"], "composite_key_test@example.com", "{verified}");
}

/// A user the orders subgraph holds no orders for is listed through the router with
/// `orders: []`. The orders subgraph extends `User` with a non-null `orders`, so it must
/// answer every user key the users subgraph sends, not only those it has rows for.
#[tokio::test]
async fn test_a_user_without_orders_is_listed_through_the_router_with_none() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let identifier = format!("no_orders_{timestamp}@example.com");
    let mutation = format!(
        r#"mutation {{ createUser(identifier: "{identifier}", name: "No Orders", email: "{identifier}") {{ id }} }}"#
    );
    let response = graphql_query(&stack.users, &mutation).await.expect("Mutation should succeed");
    assert!(!has_errors(&response), "createUser failed: {}", get_error_messages(&response));
    let user_id = extract_data(&response)
        .and_then(|d| d.get("createUser"))
        .and_then(|u| u.get("id"))
        .and_then(|id| id.as_str())
        .expect("Should have ID")
        .to_string();

    let response = graphql_query(&stack.router, r"query { users { id orders { id } } }")
        .await
        .expect("Query should succeed");
    assert!(!has_errors(&response), "users {{ orders }} failed: {response}");
    let users = extract_data(&response)
        .and_then(|d| d.get("users"))
        .and_then(|u| u.as_array())
        .unwrap_or_else(|| panic!("the router answered no users list: {response}"));
    let user = users
        .iter()
        .find(|u| u["id"] == user_id.as_str())
        .unwrap_or_else(|| panic!("user {user_id} is missing from the router's users: {response}"));
    assert_eq!(user["orders"], serde_json::json!([]), "{user}");
}
