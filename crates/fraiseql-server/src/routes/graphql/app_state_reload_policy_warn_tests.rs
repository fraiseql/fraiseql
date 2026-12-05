use fraiseql_core::schema::{
    CompiledSchema, SubscriptionDefinition, SubscriptionPolicy, TypeDefinition,
};

use super::warn_on_subscription_policy_reload;

fn schema(policy: Option<SubscriptionPolicy>) -> CompiledSchema {
    let mut order = TypeDefinition::new("Order", "v_order");
    if let Some(p) = policy {
        order = order.with_subscription_policy(p);
    }
    CompiledSchema {
        types: vec![order],
        subscriptions: vec![SubscriptionDefinition::new("orderUpdated", "Order")],
        ..Default::default()
    }
}

fn policy() -> SubscriptionPolicy {
    SubscriptionPolicy {
        owner_path:     "$.owner_id".to_string(),
        identity_field: "user_id".to_string(),
        bypass_roles:   vec![],
    }
}

#[test]
fn adding_a_policy_on_reload_is_flagged() {
    // #611: a policy added by a hot-reload is a change → operator-visible.
    assert!(warn_on_subscription_policy_reload(&schema(None), &schema(Some(policy()))));
}

#[test]
fn an_unchanged_policy_set_is_not_flagged() {
    assert!(!warn_on_subscription_policy_reload(
        &schema(Some(policy())),
        &schema(Some(policy()))
    ));
    assert!(!warn_on_subscription_policy_reload(&schema(None), &schema(None)));
}
