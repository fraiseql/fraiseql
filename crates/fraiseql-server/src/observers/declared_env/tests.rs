use serde_json::json;

use super::*;

fn declaring(action: serde_json::Value) -> Vec<ObserverDefinition> {
    vec![ObserverDefinition::new("declared", "Order", "INSERT").with_action(action)]
}

fn action(value: serde_json::Value) -> ActionConfig {
    serde_json::from_value(value).expect("a webhook action")
}

const URL: &str = "https://hooks.example.test/admin";

#[test]
fn a_header_value_a_declared_observer_reads_as_a_header_is_declared() {
    let declared = declaring(json!({"type": "webhook", "url": URL,
                                    "headers_env": {"Authorization": "HOOK_TOKEN"}}));
    let admin =
        action(json!({"type": "webhook", "url": URL, "headers_env": {"X-Token": "HOOK_TOKEN"}}));
    assert_eq!(undeclared_variables(&admin, &declared), []);
}

#[test]
fn a_variable_no_declared_observer_reads_is_undeclared() {
    let admin = action(json!({"type": "webhook", "url": URL,
                              "headers_env": {"X-From-Env": "DATABASE_URL"},
                              "signing_secret_env": "JWT_SECRET"}));
    assert_eq!(
        undeclared_variables(&admin, &[]),
        [
            ("signing_secret_env".to_string(), "JWT_SECRET".to_string()),
            ("headers_env.X-From-Env".to_string(), "DATABASE_URL".to_string()),
        ]
    );
}

/// A declared signing secret is not thereby a header value: sent as one, the secret
/// itself would reach the action's destination.
#[test]
fn a_variable_is_declared_for_the_use_a_declared_observer_makes_of_it() {
    let declared =
        declaring(json!({"type": "webhook", "url": URL, "signing_secret_env": "HOOK_SECRET"}));
    let as_header =
        action(json!({"type": "webhook", "url": URL, "headers_env": {"X-S": "HOOK_SECRET"}}));
    assert_eq!(
        undeclared_variables(&as_header, &declared),
        [("headers_env.X-S".to_string(), "HOOK_SECRET".to_string())]
    );
    let as_secret =
        action(json!({"type": "webhook", "url": URL, "signing_secret_env": "HOOK_SECRET"}));
    assert_eq!(undeclared_variables(&as_secret, &declared), []);
}
