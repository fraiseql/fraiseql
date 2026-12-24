//! Declared input rules: a value at an input field is held to every rule the field
//! declares, by the walk every write and every resolved read takes, so each transport
//! refuses it before any SQL.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use serde_json::{Value, json};

use super::*;
use crate::{
    schema::{CompiledSchema, InputFieldDefinition, InputObjectDefinition},
    validation::{CompiledPattern, ValidationRule},
};

fn pattern(source: &str) -> ValidationRule {
    ValidationRule::Pattern {
        pattern: CompiledPattern::new(source).unwrap(),
        message: None,
    }
}

fn checksum(algorithm: &str) -> ValidationRule {
    ValidationRule::Checksum {
        algorithm: algorithm.to_string(),
    }
}

/// `CreateContactInput` with one field per rule kind, a nested copy of itself and a list
/// of itself, so a path through an object and through a list is exercised.
fn rules_schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let field = |name: &str, field_type: &str, rule: ValidationRule| {
        InputFieldDefinition::new(name, field_type).with_validation_rule(rule)
    };
    schema.input_types.push(
        InputObjectDefinition::new("CreateContactInput")
            .with_field(field("email", "String", ValidationRule::Email))
            .with_field(field("phone", "String", ValidationRule::Phone))
            .with_field(field("code", "String", pattern("[a-z]+")))
            .with_field(field(
                "name",
                "String",
                ValidationRule::Length {
                    min: Some(3),
                    max: Some(5),
                },
            ))
            .with_field(field(
                "age",
                "Int",
                ValidationRule::Range {
                    min: Some(0),
                    max: Some(10),
                },
            ))
            .with_field(field(
                "score",
                "Float",
                ValidationRule::Range {
                    min: None,
                    max: Some(10),
                },
            ))
            .with_field(field(
                "tier",
                "String",
                ValidationRule::Enum {
                    values: vec!["gold".to_string(), "silver".to_string()],
                },
            ))
            .with_field(field("card", "String", checksum("luhn")))
            .with_field(field("iban", "String", checksum("mod97")))
            .with_field(field(
                "handle",
                "String",
                ValidationRule::All(vec![
                    ValidationRule::Length {
                        min: None,
                        max: Some(8),
                    },
                    pattern("[a-z]+"),
                ]),
            ))
            .with_field(field(
                "reach",
                "String",
                ValidationRule::Any(vec![ValidationRule::Email, ValidationRule::Phone]),
            ))
            .with_field(
                InputFieldDefinition::new("label", "String")
                    .with_validation_rule(ValidationRule::Length {
                        min: None,
                        max: Some(3),
                    })
                    .with_validation_rule(ValidationRule::Email),
            )
            .with_field(field("tags", "[String!]", ValidationRule::Email))
            .with_field(field("legacy", "String", ValidationRule::Required))
            .with_field(InputFieldDefinition::new("nested", "CreateContactInput"))
            .with_field(InputFieldDefinition::new("items", "[CreateContactInput!]")),
    );
    schema
}

fn input_arg() -> Vec<ArgumentDefinition> {
    vec![ArgumentDefinition::optional(
        "input",
        // The compiler emits an input-type reference as `Object`, never `Input`.
        FieldType::Object("CreateContactInput".to_string()),
    )]
}

fn write(input: &Value) -> Result<()> {
    let values = json!({ "input": input });
    validate_mutation_argument_values(
        &rules_schema(),
        "Mutation.createContact",
        &input_arg(),
        Some(&values),
    )
}

fn refusal(input: &Value) -> (String, Option<String>) {
    match write(input) {
        Err(FraiseQLError::Validation { message, path }) => (message, path),
        other => panic!("{input} must be refused with a Validation error, got {other:?}"),
    }
}

/// The issue's acceptance case: a field declared `email` refuses a value that is not
/// one, at its path, naming the rule and never the value.
#[test]
fn a_field_declared_email_refuses_a_value_that_is_not_an_address() {
    let (message, path) = refusal(&json!({"email": "not-an-address"}));
    assert_eq!(path.as_deref(), Some("input.email"), "{message}");
    assert!(message.contains("input.email"), "names the path: {message}");
    assert!(message.contains("`email`"), "names the rule kind: {message}");
    assert!(!message.contains("not-an-address"), "never quotes the value (#1197): {message}");
}

/// Each kind the walk enforces, with a value that breaks it and one that keeps it. The
/// refusal names the field's path and the kind.
#[test]
fn every_enforced_kind_refuses_a_breaking_value_and_accepts_a_keeping_one() {
    let cases: [(&str, &str, Value, Value); 15] = [
        ("email", "email", json!("x"), json!("ada@example.org")),
        // E.164 needs the leading `+`.
        ("phone", "phone", json!("14155552671"), json!("+14155552671")),
        ("phone", "phone", json!("+0155552671"), json!("+447911123456")),
        // A pattern matches the whole value, not a part of it.
        ("code", "pattern", json!("1a"), json!("abc")),
        // Length counts characters.
        ("name", "length", json!("ab"), json!("abc")),
        ("name", "length", json!("abcdef"), json!("ééééé")),
        ("age", "range", json!(11), json!(10)),
        ("age", "range", json!(-1), json!(0)),
        ("score", "range", json!(10.5), json!(9.5)),
        ("tier", "enum", json!("bronze"), json!("gold")),
        ("card", "checksum", json!("79927398710"), json!("79927398713")),
        (
            "iban",
            "checksum",
            json!("GB82WEST12345698765433"),
            json!("GB82WEST12345698765432"),
        ),
        ("handle", "pattern", json!("ab1"), json!("abc")),
        ("handle", "length", json!("abcdefghi"), json!("abcdefgh")),
        ("reach", "any", json!("neither"), json!("+14155552671")),
    ];
    for (field, kind, breaks, keeps) in cases {
        let (message, path) = refusal(&json!({ field: breaks }));
        let at = format!("input.{field}");
        assert_eq!(path.as_deref(), Some(at.as_str()), "{field} = {breaks}: {message}");
        assert!(message.contains(&format!("`{kind}`")), "{field} = {breaks}: {message}");
        assert!(
            write(&json!({ field: keeps })).is_ok(),
            "{field} = {keeps} keeps its `{kind}` rule and must pass"
        );
    }
}

/// The first rule a value breaks is the one reported: `label` declares `length` before
/// `email`, and `"toolong"` breaks both.
#[test]
fn the_first_rule_broken_is_the_one_reported() {
    let (message, _) = refusal(&json!({"label": "toolong"}));
    assert!(message.contains("`length`"), "{message}");
    assert!(!message.contains("`email`"), "only the first violation: {message}");
}

#[test]
fn a_rule_is_enforced_one_input_object_deeper() {
    let (message, path) = refusal(&json!({"nested": {"email": "x"}}));
    assert_eq!(path.as_deref(), Some("input.nested.email"), "{message}");
}

/// `leaf` under `levels` nested copies of the input.
fn nested(levels: usize, leaf: Value) -> Value {
    (0..levels).fold(leaf, |inner, _| json!({ "nested": inner }))
}

/// A value nested deeper than the old 32-level stop, within the literal cap, is still
/// held to its rules at the bottom.
#[test]
fn a_rule_is_enforced_forty_input_objects_deep() {
    let (message, path) = refusal(&nested(40, json!({"email": "x"})));
    assert!(path.as_deref().is_some_and(|p| p.ends_with(".nested.email")), "{message}");
    assert!(message.contains("`email`"), "{message}");
}

/// A value nested past the limit is refused, not passed unchecked below it.
#[test]
fn a_value_nested_past_the_limit_is_refused() {
    let (message, _) = refusal(&nested(MAX_WALK_DEPTH + 4, json!({"email": "ada@example.org"})));
    assert!(message.contains("deeper than"), "{message}");
}

/// An argument whose compiled type nests lists past the limit is refused there too: the
/// walk of a compiled type stops at the limit as the walk of a written one does.
#[test]
fn an_argument_listed_past_the_limit_is_refused() {
    let mut declared = FieldType::String;
    let mut value = json!("x");
    for _ in 0..MAX_WALK_DEPTH + 4 {
        declared = FieldType::List {
            item:           Box::new(declared),
            nullable_items: true,
        };
        value = json!([value]);
    }
    let arguments = vec![ArgumentDefinition::optional("tags", declared)];
    let values = json!({ "tags": value });
    match validate_mutation_argument_values(
        &CompiledSchema::new(),
        "Mutation.tag",
        &arguments,
        Some(&values),
    ) {
        Err(FraiseQLError::Validation { message, .. }) => {
            assert!(message.contains("deeper than"), "{message}");
        },
        other => panic!("a list nested past the limit must be refused, got {other:?}"),
    }
}

#[test]
fn a_rule_is_enforced_inside_a_list_of_input_objects() {
    let (message, path) =
        refusal(&json!({"items": [{"email": "ada@example.org"}, {"email": "x"}]}));
    assert_eq!(path.as_deref(), Some("input.items[1].email"), "{message}");
}

/// A read whose argument is an input type holds it to the same rules: introspection
/// publishes the rule on the type, whichever operation takes it.
#[test]
fn a_resolved_read_argument_is_held_to_the_same_rules() {
    let schema = rules_schema();
    let input = json!({"email": "x"});
    let result = validate_resolved_arguments(
        &schema,
        || "Query.contacts".to_string(),
        &input_arg(),
        |name| (name == "input").then_some(&input),
    );
    match result {
        Err(FraiseQLError::Validation { path, .. }) => {
            assert_eq!(path.as_deref(), Some("input.email"));
        },
        other => panic!("a resolved read must refuse the value, got {other:?}"),
    }
}

/// A field whose type is a list holds each item to its rules, and names the item.
#[test]
fn a_list_typed_field_holds_each_item_to_its_rules() {
    let (message, path) = refusal(&json!({"tags": ["ada@example.org", "x"]}));
    assert_eq!(path.as_deref(), Some("input.tags[1]"), "{message}");
    assert!(write(&json!({"tags": ["ada@example.org", "+x@example.org"]})).is_ok());
}

/// A rule the loader refuses never loads; met in a schema built in code, it refuses every
/// value rather than pass one it does not check.
#[test]
fn a_rule_the_loader_refuses_refuses_every_value_it_meets() {
    let (message, path) = refusal(&json!({"legacy": "anything"}));
    assert_eq!(path.as_deref(), Some("input.legacy"), "{message}");
    assert!(message.contains("`required`"), "{message}");
}
