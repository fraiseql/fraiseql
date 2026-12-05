//! Docker Compose Federation Tests - queries at the scale the router batches
//!
//! Router queries over many users, each resolving every user's orders (and each order's
//! products and user) from the subgraph that holds them; mutations in a row; the composed
//! schema. No test times a query: a wall-clock bound on a shared runner measures the
//! runner.

#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: CLI / test / example / bench code prints to stdout/stderr by design
use super::common::*;

/// `users(limit:)` through the router lists exactly `limit` users, each with its `orders`
/// list resolved.
fn assert_users_with_orders(data: &serde_json::Value, limit: usize) {
    let users = data["users"].as_array().expect("Should return users");
    assert_eq!(users.len(), limit, "{data}");
    for user in users {
        assert!(user["orders"].is_array(), "orders not resolved for {user}");
    }
}

#[tokio::test]
async fn test_the_router_lists_users_with_their_orders() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let data = query_data(
        &stack.router,
        "query { users(limit: 10) { id identifier orders { id status } } }",
    )
    .await;
    assert_users_with_orders(&data, 10);
}

#[tokio::test]
async fn test_orders_created_in_a_row_each_return_an_id() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    for i in 0..5 {
        let mutation = format!(
            r#"mutation {{ createOrder(userId: "{}", status: "pending", total: {}.99) {{ id }} }}"#,
            seed::ALICE,
            i * 10
        );
        let data = query_data(&stack.orders, &mutation).await;
        assert!(data["createOrder"]["id"].as_str().is_some_and(|id| !id.is_empty()), "{data}");
    }
}

/// Each order the router lists under a user resolves its `user` back to that user.
#[tokio::test]
async fn test_each_order_under_a_user_resolves_that_user_back() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let data = query_data(
        &stack.router,
        "query { users(limit: 20) { id identifier orders { id status user { id identifier } } } }",
    )
    .await;
    assert_users_with_orders(&data, 20);
    for user in data["users"].as_array().into_iter().flatten() {
        for order in user["orders"].as_array().into_iter().flatten() {
            assert_eq!(order["user"]["id"], user["id"], "{order} under {user}");
            assert_eq!(order["user"]["identifier"], user["identifier"], "{order} under {user}");
        }
    }
}

#[tokio::test]
async fn test_three_subgraph_batch_entity_resolution() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let data = query_data(
        &stack.router,
        "query { users(limit: 5) { id identifier orders { id status products { id name price } } } }",
    )
    .await;
    assert_users_with_orders(&data, 5);
    for order in data["users"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|u| u["orders"].as_array().into_iter().flatten())
    {
        assert!(order["products"].is_array(), "products not resolved for {order}");
    }
}

#[tokio::test]
async fn test_three_subgraph_gateway_composition() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let data = query_data(&stack.router, "query { __schema { types { name } } }").await;
    let names: Vec<&str> = data["__schema"]["types"]
        .as_array()
        .expect("Should return types")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for entity in ["User", "Order", "Product"] {
        assert!(names.contains(&entity), "the composed schema has no {entity}: {names:?}");
    }
}

#[tokio::test]
async fn test_the_router_lists_users_with_orders_and_products() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let data = query_data(
        &stack.router,
        "query { users(limit: 10) { id identifier orders { id status products { id name price } } } }",
    )
    .await;
    assert_users_with_orders(&data, 10);
}
