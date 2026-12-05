//! Docker Compose Federation Tests - Three-Subgraph Federation
//!
//! Tests validate 3+ subgraph setup, direct product queries, multi-hop
//! federation, entity resolution chains, and cross-boundary queries.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code: a panic names the missing field; CLI / test code prints by design
use super::common::*;

// ============================================================================
// 3+ Subgraph Federation Tests
// ============================================================================

#[tokio::test]
async fn test_three_subgraph_setup_validation() {
    let Some(stack) = stack() else {
        return;
    };
    println!("\n--- Test: 3-subgraph setup validation ---");

    let result = setup_three_subgraph_tests(&stack).await;
    assert!(result.is_ok(), "Setup should succeed: {:?}", result.err());

    // Verify each service independently
    let users_result = wait_for_service(&stack.users, 5).await;
    assert!(users_result.is_ok(), "Users subgraph should be ready");

    let orders_result = wait_for_service(&stack.orders, 5).await;
    assert!(orders_result.is_ok(), "Orders subgraph should be ready");

    let products_result = wait_for_service(&stack.products, 5).await;
    assert!(products_result.is_ok(), "Products subgraph should be ready");

    let gateway_result = wait_for_service(&stack.router, 5).await;
    assert!(gateway_result.is_ok(), "Apollo Router gateway should be ready");

    println!("✓ All 3 subgraphs + gateway validation passed");
}

#[tokio::test]
async fn test_three_subgraph_direct_queries() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    println!("\n--- Test: Direct queries to products subgraph ---");

    let query = r"
        query {
            products {
                id
                name
                price
            }
        }
    ";

    let response = graphql_query(&stack.products, query).await.expect("Query should succeed");

    assert!(
        !has_errors(&response),
        "Query should not have errors: {}",
        get_error_messages(&response)
    );

    let products = extract_data(&response)
        .and_then(|d| d.get("products"))
        .and_then(|p| p.as_array())
        .expect("Should return products array");

    println!("✓ Products subgraph returned {} products", products.len());
    assert!(!products.is_empty(), "Should have products available");
}

/// The products of `order` in `orders`, by id.
fn products_of(orders: &[serde_json::Value], order: &str) -> Vec<String> {
    let order = orders
        .iter()
        .find(|o| o["id"] == order)
        .unwrap_or_else(|| panic!("order {order} missing from {orders:?}"));
    ids(order, "products")
}

/// Each order the orders subgraph owns carries the products the products subgraph lists
/// for it.
#[tokio::test]
async fn test_three_subgraph_order_with_products() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let data =
        query_data(&stack.router, "query { orders { id status products { id name } } }").await;
    let orders = data["orders"].as_array().expect("Should return orders array");

    assert_eq!(products_of(orders, seed::ORDER_KEYBOARD_MOUSE), [seed::KEYBOARD, seed::MOUSE]);
    assert_eq!(products_of(orders, seed::ORDER_MONITOR), [seed::MONITOR]);
}

/// users -> orders -> products in one router query, each hop from its own subgraph.
#[tokio::test]
async fn test_three_subgraph_federation_users_orders_products() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let query = format!(
        r#"query {{ user(id: "{}") {{ id identifier orders {{ id status products {{ id name price }} }} }} }}"#,
        seed::ALICE
    );
    let data = query_data(&stack.router, &query).await;
    let user = &data["user"];

    assert_eq!(user["identifier"], seed::ALICE_IDENTIFIER, "{user}");
    let orders = user["orders"].as_array().expect("Should return orders array");
    assert_eq!(products_of(orders, seed::ORDER_KEYBOARD_MOUSE), [seed::KEYBOARD, seed::MOUSE]);
    assert_eq!(products_of(orders, seed::ORDER_MONITOR), [seed::MONITOR]);
}

/// The chain one hop at a time: the user from the users subgraph, its orders through the
/// router, then each order's products through the router.
#[tokio::test]
async fn test_three_subgraph_entity_resolution_chain() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let user = query_data(
        &stack.users,
        &format!(r#"query {{ user(id: "{}") {{ id identifier }} }}"#, seed::ALICE),
    )
    .await;
    assert_eq!(user["user"]["identifier"], seed::ALICE_IDENTIFIER, "{user}");

    let orders = query_data(
        &stack.router,
        &format!(r#"query {{ user(id: "{}") {{ orders {{ id }} }} }}"#, seed::ALICE),
    )
    .await;
    let order_ids = ids(&orders["user"], "orders");
    assert!(order_ids.iter().any(|id| id == seed::ORDER_KEYBOARD_MOUSE), "{orders}");

    let products = query_data(
        &stack.router,
        &format!(
            r#"query {{ order(id: "{}") {{ id products {{ id name }} }} }}"#,
            seed::ORDER_KEYBOARD_MOUSE
        ),
    )
    .await;
    assert_eq!(ids(&products["order"], "products"), [seed::KEYBOARD, seed::MOUSE]);
}

/// The router's composed graph declares no `limit` argument on a nested list, so it
/// refuses one rather than pass it to the subgraph that owns the list.
#[tokio::test]
async fn test_the_router_refuses_a_limit_on_a_nested_list() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    let response =
        graphql_query(&stack.router, "query { users(limit: 1) { orders(limit: 1) { id } } }")
            .await
            .expect("Query should succeed");
    assert_eq!(
        get_error_messages(&response),
        r#"Unknown argument "limit" on field "User.orders"."#,
        "{response}"
    );
}

#[tokio::test]
async fn test_three_subgraph_cross_boundary_federation() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    println!("\n--- Test: Cross-boundary federation (multi-level extends) ---");

    let query = r"
        query {
            products(limit: 5) {
                id
                name
                price
            }
        }
    ";

    let response = graphql_query(&stack.router, query).await.expect("Query should succeed");

    assert!(
        !has_errors(&response),
        "Query should not have errors: {}",
        get_error_messages(&response)
    );

    let products = extract_data(&response)
        .and_then(|d| d.get("products"))
        .and_then(|p| p.as_array())
        .expect("Should return products");

    println!("✓ Cross-boundary federation returned {} products", products.len());
    assert!(!products.is_empty(), "Should have products");
}
