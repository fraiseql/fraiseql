//! Docker Compose Federation Tests - Two-Subgraph Federation
//!
//! Tests validate 2-subgraph federation queries, entity resolution consistency,
//! and data consistency between direct and federated queries.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code, panics acceptable
use super::common::*;

// ============================================================================
// Two-Subgraph Federation Tests
// ============================================================================

#[tokio::test]
async fn test_gateway_two_subgraph_federation() {
    let Some(stack) = stack() else {
        return;
    };
    // Query users with their orders (2-hop federation: gateway -> users -> orders)
    let query = r"
        query {
            users {
                id
                identifier
                orders {
                    id
                    status
                    total
                }
            }
        }
    ";

    let data = query_data(&stack.router, query).await;
    let users = data["users"].as_array().expect("Should return users array");

    assert!(!users.is_empty(), "Should have at least one user");

    // At least some users should have orders
    let has_orders = users
        .iter()
        .any(|u| u.get("orders").and_then(|o| o.as_array()).is_some_and(|arr| !arr.is_empty()));

    assert!(has_orders, "Some users should have orders in federated query");
    println!("✓ Gateway 2-subgraph federation query succeeded");
}

#[tokio::test]
async fn test_gateway_three_subgraph_federation() {
    let Some(stack) = stack() else {
        return;
    };
    // Query users with their orders and order products (3-hop federation)
    let query = r"
        query {
            users {
                id
                identifier
                orders {
                    id
                    status
                    products {
                        id
                        name
                        price
                    }
                }
            }
        }
    ";

    let data = query_data(&stack.router, query).await;
    let users = data["users"].as_array().expect("Should return users array");

    assert!(!users.is_empty(), "Should have at least one user");
    for order in users.iter().flat_map(|u| u["orders"].as_array().into_iter().flatten()) {
        assert!(order["products"].is_array(), "products not resolved for {order}");
    }
}

#[tokio::test]
async fn test_two_subgraph_http_federation_from_orders() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    // An order holds only its user's key; the router resolves the user's other fields from
    // the users subgraph, which owns them.
    let query = r"
        query {
            orders(limit: 5) {
                id
                status
                total
                user {
                    id
                    identifier
                    email
                }
            }
        }
    ";

    let data = query_data(&stack.router, query).await;
    let orders = data["orders"].as_array().expect("Should return orders array");

    assert_eq!(orders.len(), 5, "{data}");
    for order in orders {
        for field in ["id", "identifier", "email"] {
            assert!(order["user"][field].is_string(), "the order's user has no {field}: {order}");
        }
    }
}

#[tokio::test]
async fn test_two_subgraph_federation_through_gateway() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    println!("\n--- Test: Federated query through Apollo Router gateway ---");

    // Query users with their orders through the gateway
    let query = r"
        query {
            users(limit: 3) {
                id
                identifier
                email
                orders {
                    id
                    status
                    total
                }
            }
        }
    ";

    let data = query_data(&stack.router, query).await;
    let users = data["users"].as_array().expect("Should return users array");

    assert_eq!(users.len(), 3, "{data}");
    for user in users {
        assert!(user["orders"].is_array(), "orders not resolved for {user}");
    }
}

#[tokio::test]
async fn test_two_subgraph_entity_resolution_consistency() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    println!("\n--- Test: Entity resolution consistency across subgraphs ---");

    let held = query_data(&stack.users, r"query { users(limit: 1) { id identifier } }").await;
    let held = &held["users"][0];
    let user_id = held["id"].as_str().expect("Should extract user ID");

    // `user(id:)` is the users subgraph's; the router resolves it by that key.
    let query = format!(r#"query {{ user(id: "{user_id}") {{ id identifier }} }}"#);
    let resolved = query_data(&stack.router, &query).await;

    assert_eq!(&resolved["user"], held, "the router resolves the user the users subgraph holds");
}

#[tokio::test]
async fn test_two_subgraph_data_consistency() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    println!("\n--- Test: Data consistency between direct and federated queries ---");

    let query = r"query { users(limit: 3) { id identifier } }";
    let direct = query_data(&stack.users, query).await;
    let federated = query_data(&stack.router, query).await;

    assert_eq!(direct["users"].as_array().map(Vec::len), Some(3), "{direct}");
    assert_eq!(federated, direct, "the router answers what the users subgraph holds");
}
