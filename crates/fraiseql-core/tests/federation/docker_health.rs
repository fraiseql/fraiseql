//! Docker Compose Federation Integration Tests - Service Health & Composition
//!
//! Tests validate service startup, health checks, and schema composition.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code, panics acceptable
use super::common::*;

// ============================================================================
// Service Health & Composition Tests
// ============================================================================

#[tokio::test]
async fn test_users_subgraph_health() {
    let Some(stack) = stack() else {
        return;
    };
    if let Err(e) = wait_for_service(&stack.users, 30).await {
        panic!("Users subgraph health check failed: {}", e);
    }
}

#[tokio::test]
async fn test_orders_subgraph_health() {
    let Some(stack) = stack() else {
        return;
    };
    if let Err(e) = wait_for_service(&stack.orders, 30).await {
        panic!("Orders subgraph health check failed: {}", e);
    }
}

#[tokio::test]
async fn test_products_subgraph_health() {
    let Some(stack) = stack() else {
        return;
    };
    if let Err(e) = wait_for_service(&stack.products, 30).await {
        panic!("Products subgraph health check failed: {}", e);
    }
}

#[tokio::test]
async fn test_apollo_router_health() {
    let Some(stack) = stack() else {
        return;
    };
    if let Err(e) = wait_for_service(&stack.router, 30).await {
        panic!("Apollo Router health check failed: {}", e);
    }
}

/// The field names `__type(name:)` lists for `type_name` through `endpoint`.
async fn type_fields(endpoint: &str, type_name: &str) -> Vec<String> {
    let query = format!(r#"{{ __type(name: "{type_name}") {{ fields {{ name }} }} }}"#);
    let response = graphql_query(endpoint, &query).await.expect("Introspection should succeed");
    assert!(!has_errors(&response), "introspecting {type_name}: {response}");
    let mut names: Vec<String> = extract_data(&response)
        .and_then(|d| d["__type"]["fields"].as_array().cloned())
        .unwrap_or_else(|| panic!("{endpoint} does not publish {type_name}: {response}"))
        .iter()
        .filter_map(|f| f["name"].as_str().map(ToString::to_string))
        .collect();
    names.sort();
    names
}

/// The router publishes the composition of the three subgraphs: every subgraph's root
/// fields, and each entity with the fields every subgraph contributes to it. Each root
/// field answers through the router what the subgraph that owns it answers.
///
/// The router serves no `_service` (that is a subgraph's), and its API schema carries no
/// federation directive; the keys are what let `User.orders` and `Order.products` resolve
/// across subgraphs, which `docker_two_subgraph` and `docker_three_subgraph` exercise.
#[tokio::test]
async fn test_apollo_router_composes_every_subgraphs_root_fields_and_entities() {
    let Some(stack) = stack() else {
        return;
    };
    wait_for_service(&stack.router, 30).await.expect("Gateway should be ready");

    let response = graphql_query(&stack.router, "{ __schema { queryType { fields { name } } } }")
        .await
        .expect("Introspection should succeed");
    assert!(!has_errors(&response), "router introspection: {response}");
    let mut roots: Vec<&str> = extract_data(&response)
        .and_then(|d| d["__schema"]["queryType"]["fields"].as_array())
        .expect("Should list the root fields")
        .iter()
        .filter_map(|f| f["name"].as_str())
        .collect();
    roots.sort_unstable();
    assert_eq!(roots, ["order", "orders", "product", "products", "user", "users"], "{response}");

    // `User` from users (identifier, name, email) and orders (orders); `Order` from orders
    // and products (products).
    assert_eq!(
        type_fields(&stack.router, "User").await,
        ["email", "id", "identifier", "name", "orders"]
    );
    assert_eq!(
        type_fields(&stack.router, "Order").await,
        ["id", "products", "status", "total", "user", "userId"]
    );
    assert_eq!(type_fields(&stack.router, "Product").await, ["id", "name", "price"]);

    // Each root field, sent to the router and to the subgraph that owns it, answers alike.
    for (subgraph, document) in [
        (
            &stack.users,
            r#"{ user(id: "550e8400-e29b-41d4-a716-446655440001") { id identifier } }"#,
        ),
        (&stack.users, "{ users(limit: 3) { id identifier } }"),
        (
            &stack.orders,
            r#"{ order(id: "a0000000-0000-4000-8000-000000000001") { id status } }"#,
        ),
        (&stack.orders, "{ orders(limit: 3) { id status } }"),
        (
            &stack.products,
            r#"{ product(id: "b0000000-0000-4000-8000-000000000001") { id name } }"#,
        ),
        (&stack.products, "{ products(limit: 3) { id name } }"),
    ] {
        let direct = graphql_query(subgraph, document).await.expect("Subgraph should answer");
        let routed = graphql_query(&stack.router, document).await.expect("Router should answer");
        assert!(!has_errors(&direct), "{document} on its subgraph: {direct}");
        assert!(!has_errors(&routed), "{document} through the router: {routed}");
        let direct_data = extract_data(&direct).expect("Subgraph should return data");
        assert!(
            direct_data.as_object().is_some_and(|d| d.values().all(|v| !v.is_null())),
            "{document} found nothing on its subgraph: {direct}"
        );
        assert_eq!(extract_data(&routed), Some(direct_data), "{document}");
    }
}

#[tokio::test]
async fn test_two_subgraph_setup_validation() {
    let Some(stack) = stack() else {
        return;
    };
    // Validate that 2-subgraph setup is working
    if let Err(e) = setup_federation_tests(&stack).await {
        panic!("2-subgraph federation setup failed: {}", e);
    }
}

// ============================================================================
// Integration Test Suite
// ============================================================================

#[test]
fn test_suite_documentation() {
    println!("\n============================================================================");
    println!("Docker Compose Federation Integration Tests");
    println!("============================================================================");
    println!("\nTo run these tests:");
    println!("1. Start Docker Compose:");
    println!("   cd tests/integration && docker-compose up -d");
    println!("\n2. Run integration tests:");
    println!("   cargo test --test federation_docker_compose_integration -- --ignored --nocapture");
    println!("\n3. View logs:");
    println!("   docker-compose logs -f [service-name]");
    println!("\n4. Stop services:");
    println!("   docker-compose down -v");
    println!("============================================================================\n");
}
