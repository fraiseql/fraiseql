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

/// A declared variable goes only where its declaring observer sends it.
#[test]
fn a_declared_variable_is_declared_only_for_its_declared_destination() {
    let declared = declaring(json!({"type": "webhook", "url": URL,
                                    "headers_env": {"Authorization": "HOOK_TOKEN"}}));
    let elsewhere = action(json!({"type": "webhook", "url": "https://elsewhere.example.test/",
                                  "headers_env": {"Authorization": "HOOK_TOKEN"}}));
    assert_eq!(
        undeclared_variables(&elsewhere, &declared),
        [("headers_env.Authorization".to_string(), "HOOK_TOKEN".to_string())]
    );
}

/// A declaring observer that takes its destination from a variable: no literal URL is
/// that destination, so the admin API, which takes only a literal, refuses the variable.
#[test]
fn a_variable_declared_beside_a_url_env_destination_is_refused_for_a_literal_url() {
    let declared = declaring(json!({"type": "webhook", "url_env": "HOOK_URL",
                                    "signing_secret_env": "HOOK_SECRET"}));
    let literal = action(json!({"type": "webhook", "url": URL,
                                "signing_secret_env": "HOOK_SECRET"}));
    assert_eq!(
        undeclared_variables(&literal, &declared),
        [("signing_secret_env".to_string(), "HOOK_SECRET".to_string())]
    );
    // A stored row naming the same destination variable is the declared destination.
    let same = action(json!({"type": "webhook", "url_env": "HOOK_URL",
                             "signing_secret_env": "HOOK_SECRET"}));
    assert_eq!(undeclared_variables(&same, &declared), []);
    // Another destination variable is another destination, and itself undeclared.
    let other = action(json!({"type": "webhook", "url_env": "OTHER_URL",
                              "signing_secret_env": "HOOK_SECRET"}));
    assert_eq!(
        undeclared_variables(&other, &declared),
        [
            ("url_env".to_string(), "OTHER_URL".to_string()),
            ("signing_secret_env".to_string(), "HOOK_SECRET".to_string()),
        ]
    );
}

/// A Slack action reads one variable, its destination: a declared one declares itself,
/// so a schema-managed row reading it still loads.
#[test]
fn a_declared_slack_destination_variable_declares_itself() {
    let slack = json!({"type": "slack", "webhook_url_env": "SLACK_HOOK"});
    assert_eq!(undeclared_variables(&action(slack.clone()), &declaring(slack)), []);
}
