//! Federation stack entity batching: one router query over every user resolves each
//! user's orders, and each order's products, in batches of many keys, and answers what
//! the owning subgraphs hold, including users without orders and orders without products.
//! A subgraph refuses a batch over the keys it resolves at once.

#![allow(clippy::panic, clippy::print_stdout, clippy::print_stderr)] // Reason: test code: a panic names the missing field; CLI / test code prints by design
use std::collections::BTreeMap;

use serde_json::Value;

use super::common::*;

/// The keys one `_entities` request may carry before a subgraph refuses it.
const ENTITY_BATCH_CAP: usize = 1000;

fn array<'v>(value: &'v Value, field: &str) -> &'v [Value] {
    value[field].as_array().unwrap_or_else(|| panic!("no {field} list in {value}"))
}

fn id(value: &Value) -> String {
    value["id"].as_str().unwrap_or_else(|| panic!("no id in {value}")).to_string()
}

/// `_entities` representations of `typename` for each of `ids`, as a GraphQL literal.
fn representations(typename: &str, ids: impl IntoIterator<Item = String>) -> String {
    let reps: Vec<String> = ids
        .into_iter()
        .map(|id| format!(r#"{{__typename: "{typename}", id: "{id}"}}"#))
        .collect();
    format!("[{}]", reps.join(", "))
}

#[tokio::test]
async fn test_one_router_query_over_every_user_answers_what_each_subgraph_holds() {
    let Some(stack) = stack() else {
        return;
    };
    setup_three_subgraph_tests(&stack).await.expect("Setup should succeed");

    // What each owning subgraph holds, read from it directly.
    let users: Vec<String> =
        array(&query_data(&stack.users, "query { users { id } }").await, "users")
            .iter()
            .map(id)
            .collect();
    let mut orders_by_user: BTreeMap<String, Vec<String>> =
        users.iter().map(|user| (user.clone(), Vec::new())).collect();
    for order in array(&query_data(&stack.orders, "query { orders { id userId } }").await, "orders")
    {
        let user = order["userId"].as_str().unwrap_or_else(|| panic!("no userId in {order}"));
        orders_by_user.entry(user.to_string()).or_default().push(id(order));
    }
    let order_ids: Vec<String> = orders_by_user.values().flatten().cloned().collect();
    let held_products = query_data(
        &stack.products,
        &format!(
            "query {{ _entities(representations: {}) {{ ... on Order {{ id products {{ id }} }} }} }}",
            representations("Order", order_ids.iter().cloned())
        ),
    )
    .await;
    let products_by_order: BTreeMap<String, Vec<String>> = array(&held_products, "_entities")
        .iter()
        .map(|order| (id(order), array(order, "products").iter().map(id).collect()))
        .collect();

    // The same, through the router in one query.
    let answer =
        query_data(&stack.router, "query { users { id orders { id products { id } } } }").await;
    let mut routed_users = Vec::new();
    let mut routed_orders = 0;
    for user in array(&answer, "users") {
        let user_id = id(user);
        let orders = array(user, "orders");
        let mut routed: Vec<String> = orders.iter().map(id).collect();
        let mut held = orders_by_user[&user_id].clone();
        routed.sort();
        held.sort();
        assert_eq!(routed, held, "the orders the router gives user {user_id}");
        for order in orders {
            let order_id = id(order);
            assert_eq!(
                array(order, "products").iter().map(id).collect::<Vec<_>>(),
                products_by_order[&order_id],
                "the products the router gives order {order_id}"
            );
            routed_orders += 1;
        }
        routed_users.push(user_id);
    }
    routed_users.sort();
    let mut held_users = users.clone();
    held_users.sort();
    assert_eq!(routed_users, held_users, "the users the router lists");
    assert_eq!(routed_orders, order_ids.len(), "the orders the router lists");

    // The seed holds both shapes the router must answer with an empty list.
    assert!(
        orders_by_user.values().any(Vec::is_empty),
        "no user without orders: the stub for an extended User is never exercised"
    );
    assert!(orders_by_user.values().any(|orders| !orders.is_empty()), "no user with orders");
    assert!(
        products_by_order.values().any(Vec::is_empty),
        "no order without products: the stub for an extended Order is never exercised"
    );
    assert!(
        products_by_order.values().any(|products| !products.is_empty()),
        "no order with products"
    );
    println!("{} users and {} orders through the router", routed_users.len(), routed_orders);
}

/// A subgraph resolves up to `ENTITY_BATCH_CAP` keys in one request and refuses one more.
/// The router (Apollo Router v1.45, as observed) sends every key at one level in one
/// request and does not split it, so a router query over more parents than the cap gets
/// this refusal.
#[tokio::test]
async fn test_a_subgraph_refuses_an_entity_batch_over_its_cap() {
    let Some(stack) = stack() else {
        return;
    };
    setup_federation_tests(&stack).await.expect("Setup should succeed");

    let batch = |size: usize| {
        let ids = (1..=size).map(|n| format!("f0000000-0000-4000-8000-{n:012}"));
        format!(
            "query {{ _entities(representations: {}) {{ ... on User {{ id }} }} }}",
            representations("User", ids)
        )
    };

    let at_cap = query_data(&stack.orders, &batch(ENTITY_BATCH_CAP)).await;
    assert_eq!(array(&at_cap, "_entities").len(), ENTITY_BATCH_CAP, "a batch at the cap");

    let over_cap = graphql_query(&stack.orders, &batch(ENTITY_BATCH_CAP + 1))
        .await
        .expect("Query should succeed");
    assert_eq!(
        get_error_messages(&over_cap),
        format!(
            "Validation error: Too many entity representations: {} (max {ENTITY_BATCH_CAP})",
            ENTITY_BATCH_CAP + 1
        ),
        "{over_cap}"
    );
    assert!(
        extract_data(&over_cap).is_none_or(|d| d["_entities"].is_null()),
        "a refused batch answers no entities: {over_cap}"
    );
}
