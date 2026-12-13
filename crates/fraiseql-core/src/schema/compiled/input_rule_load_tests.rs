//! An input field's declared rules at load: a rule the server enforces, on a field of a
//! type it applies to, loads; anything else is refused by name, so a hand-written
//! artifact cannot publish a check that never runs.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use super::schema::CompiledSchema;
use crate::validation::ValidationRule;

/// An artifact whose one input field, `CreateUserInput.<field>: <field_type>`, declares
/// `rules` (a JSON array in the compiled spelling).
fn artifact(field: &str, field_type: &str, rules: &str) -> String {
    format!(
        r#"{{"input_types": [{{"name": "CreateUserInput", "fields": [
            {{"name": "{field}", "field_type": "{field_type}", "validation_rules": {rules}}}
        ]}}]}}"#
    )
}

fn refusal(json: &str) -> String {
    CompiledSchema::from_json(json, false)
        .expect_err("the artifact must be refused")
        .to_string()
}

#[test]
fn an_enforced_rule_on_a_field_it_applies_to_loads() {
    let json = artifact("email", "String", r#"[{"type": "email"}]"#);
    let schema = CompiledSchema::from_json(&json, false).expect("an enforced rule loads");
    let field = &schema.find_input_type("CreateUserInput").unwrap().fields[0];
    assert_eq!(field.validation_rules, vec![ValidationRule::Email]);
}

#[test]
fn every_enforced_kind_loads_on_a_field_it_applies_to() {
    for (field_type, rules) in [
        (
            "String",
            r#"[{"type": "pattern", "value": {"pattern": "[a-z]+", "message": null}}]"#,
        ),
        ("String!", r#"[{"type": "length", "value": {"min": 1, "max": 5}}]"#),
        ("Int", r#"[{"type": "range", "value": {"min": 0, "max": 10}}]"#),
        ("Float", r#"[{"type": "range", "value": {"min": null, "max": 10}}]"#),
        ("String", r#"[{"type": "enum", "value": {"values": ["a", "b"]}}]"#),
        ("String", r#"[{"type": "checksum", "value": {"algorithm": "luhn"}}]"#),
        ("String", r#"[{"type": "checksum", "value": {"algorithm": "mod97"}}]"#),
        ("String", r#"[{"type": "phone"}]"#),
        ("[String!]", r#"[{"type": "email"}]"#),
        (
            "String",
            r#"[{"type": "all", "value": [{"type": "email"}, {"type": "phone"}]}]"#,
        ),
        (
            "String",
            r#"[{"type": "any", "value": [{"type": "email"}, {"type": "phone"}]}]"#,
        ),
    ] {
        let json = artifact("value", field_type, rules);
        if let Err(error) = CompiledSchema::from_json(&json, false) {
            panic!("{rules} on {field_type} must load: {error}");
        }
    }
}

/// `required` says what a non-null type already says.
#[test]
fn required_is_refused_by_name() {
    let message = refusal(&artifact("email", "String", r#"[{"type": "required"}]"#));
    assert!(message.contains("CreateUserInput.email"), "names the field: {message}");
    assert!(message.contains("`required`"), "names the rule: {message}");
    assert!(message.contains("non-null"), "says what to declare instead: {message}");
}

/// A rule nested in a composite is held to the same answer.
#[test]
fn required_inside_a_composite_is_refused_by_name() {
    let message = refusal(&artifact(
        "email",
        "String",
        r#"[{"type": "all", "value": [{"type": "required"}]}]"#,
    ));
    assert!(message.contains("`required`"), "{message}");
}

/// `conditional` carried a free-form condition nothing evaluated: the variant is gone, so
/// the artifact is refused as naming an unknown rule.
#[test]
fn conditional_is_refused_by_name() {
    let message = refusal(&artifact(
        "email",
        "String",
        r#"[{"type": "conditional", "value": {"condition": "x", "then_rules": []}}]"#,
    ));
    assert!(message.contains("unknown variant `conditional`"), "names the rule: {message}");
}

/// The rules that read several fields of the object are not a field's to declare.
#[test]
fn each_object_level_rule_is_refused_by_name() {
    for (kind, value) in [
        ("cross_field", r#"{"field": "other", "operator": "lt"}"#),
        ("one_of", r#"{"fields": ["a", "b"]}"#),
        ("any_of", r#"{"fields": ["a", "b"]}"#),
        ("conditional_required", r#"{"if_field_present": "a", "then_required": ["b"]}"#),
        ("required_if_absent", r#"{"absent_field": "a", "then_required": ["b"]}"#),
    ] {
        let rules = format!(r#"[{{"type": "{kind}", "value": {value}}}]"#);
        let message = refusal(&artifact("email", "String", &rules));
        assert!(message.contains("CreateUserInput.email"), "{kind}: {message}");
        assert!(message.contains(&format!("`{kind}`")), "{kind}: {message}");
        assert!(message.contains("#3335"), "{kind} points at the follow-up: {message}");
    }
}

/// A rule that cannot hold of the field's type is a declaration error, not a refusal of
/// every request.
#[test]
fn a_rule_on_a_field_it_does_not_apply_to_is_refused() {
    for (field_type, kind, rules) in [
        ("Int", "length", r#"[{"type": "length", "value": {"min": 1, "max": null}}]"#),
        ("Int", "email", r#"[{"type": "email"}]"#),
        (
            "Boolean",
            "pattern",
            r#"[{"type": "pattern", "value": {"pattern": "a", "message": null}}]"#,
        ),
        ("String", "range", r#"[{"type": "range", "value": {"min": 0, "max": 1}}]"#),
        ("CreateUserInput", "email", r#"[{"type": "email"}]"#),
    ] {
        let message = refusal(&artifact("value", field_type, rules));
        assert!(message.contains("CreateUserInput.value"), "{kind} on {field_type}: {message}");
        assert!(message.contains(&format!("`{kind}`")), "{kind} on {field_type}: {message}");
        assert!(message.contains(field_type), "{kind} on {field_type}: {message}");
    }
}

#[test]
fn an_unknown_checksum_algorithm_is_refused_by_name() {
    let message = refusal(&artifact(
        "card",
        "String",
        r#"[{"type": "checksum", "value": {"algorithm": "crc32"}}]"#,
    ));
    assert!(message.contains("crc32"), "names the algorithm: {message}");
}

#[test]
fn a_range_whose_bounds_cross_is_refused() {
    let message = refusal(&artifact(
        "age",
        "Int",
        r#"[{"type": "range", "value": {"min": 10, "max": 1}}]"#,
    ));
    assert!(message.contains("CreateUserInput.age"), "{message}");
    assert!(message.contains("`range`"), "{message}");
}
