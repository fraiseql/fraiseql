//! The rules an input field declares: whether a declaration can hold of its field, and
//! which rule a written value breaks.
//!
//! The loader and the compiler ask [`check_declaration`] of every rule an input field
//! declares, so a rule that loads is one [`first_broken`] enforces: introspection
//! publishes only what the input walk holds values to. Each answer is an exhaustive
//! `match`, so a new [`ValidationRule`] variant does not compile until both say what it
//! means.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{
    checksum::{LuhnValidator, Mod97Validator},
    rich_scalars::EmailValidator,
    rules::{LengthCheck, ValidationRule, check_length},
};

/// E.164: a `+`, a country code that does not start with 0, at most 15 digits in all.
static PHONE_E164: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\+[1-9]\d{1,14}$").expect("E.164 regex is valid"));

/// The checksum algorithms a `checksum` rule may name.
const CHECKSUM_ALGORITHMS: [&str; 2] = ["luhn", "mod97"];

/// The name a rule is declared under, as the compiled schema spells its `type`.
#[must_use]
pub const fn kind(rule: &ValidationRule) -> &'static str {
    match rule {
        ValidationRule::Required => "required",
        ValidationRule::Pattern { .. } => "pattern",
        ValidationRule::Length { .. } => "length",
        ValidationRule::Range { .. } => "range",
        ValidationRule::Enum { .. } => "enum",
        ValidationRule::Checksum { .. } => "checksum",
        ValidationRule::CrossField { .. } => "cross_field",
        ValidationRule::Conditional { .. } => "conditional",
        ValidationRule::All(_) => "all",
        ValidationRule::Any(_) => "any",
        ValidationRule::OneOf { .. } => "one_of",
        ValidationRule::AnyOf { .. } => "any_of",
        ValidationRule::ConditionalRequired { .. } => "conditional_required",
        ValidationRule::RequiredIfAbsent { .. } => "required_if_absent",
        ValidationRule::Email => "email",
        ValidationRule::Phone => "phone",
    }
}

/// What a field's declared type lets a rule check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `String` or `ID`.
    Text,
    /// `Int` or `Float`.
    Number,
    /// Anything else: a scalar of the project's, an enum, an input object.
    Other,
}

/// The shape of the type a field holds, under any list and non-null wrappers.
fn shape(field_type: &str) -> Shape {
    let named = field_type.trim_matches(|c: char| c == '[' || c == ']' || c == '!' || c == ' ');
    match named {
        "String" | "ID" => Shape::Text,
        "Int" | "Float" => Shape::Number,
        _ => Shape::Other,
    }
}

/// Whether `rule` can be declared on a field of `field_type` and is one the input walk
/// enforces.
///
/// # Errors
///
/// Returns what is wrong with the declaration, naming the rule's kind, to be prefixed
/// with the field it is declared on.
pub fn check_declaration(rule: &ValidationRule, field_type: &str) -> Result<(), String> {
    let applies_to = |wanted: Shape, types: &str| {
        if shape(field_type) == wanted {
            Ok(())
        } else {
            Err(format!(
                "a `{}` rule, which applies to {types}, on a field of type `{field_type}`",
                kind(rule)
            ))
        }
    };
    match rule {
        ValidationRule::Required => Err("a `required` rule; declare the field non-null \
                                         instead, and add a `length` rule with `min: 1` to \
                                         refuse an empty string"
            .to_string()),
        ValidationRule::Conditional { .. } => Err("a `conditional` rule, which nothing \
                                                   evaluates; remove it"
            .to_string()),
        ValidationRule::CrossField { .. }
        | ValidationRule::OneOf { .. }
        | ValidationRule::AnyOf { .. }
        | ValidationRule::ConditionalRequired { .. }
        | ValidationRule::RequiredIfAbsent { .. } => Err(format!(
            "a `{}` rule, which reads several fields of the input object, so no one field \
             can declare it (rules on an input type: #3335)",
            kind(rule)
        )),
        ValidationRule::Pattern { .. } | ValidationRule::Email | ValidationRule::Phone => {
            applies_to(Shape::Text, "String and ID")
        },
        ValidationRule::Length { min, max } => {
            applies_to(Shape::Text, "String and ID")?;
            match (min, max) {
                (Some(min), Some(max)) if min > max => {
                    Err(format!("a `length` rule whose `min` {min} exceeds its `max` {max}"))
                },
                _ => Ok(()),
            }
        },
        ValidationRule::Range { min, max } => {
            applies_to(Shape::Number, "Int and Float")?;
            match (min, max) {
                (Some(min), Some(max)) if min > max => {
                    Err(format!("a `range` rule whose `min` {min} exceeds its `max` {max}"))
                },
                _ => Ok(()),
            }
        },
        ValidationRule::Enum { values } => {
            applies_to(Shape::Text, "String and ID")?;
            if values.is_empty() {
                Err("an `enum` rule with no values, which refuses every value".to_string())
            } else {
                Ok(())
            }
        },
        ValidationRule::Checksum { algorithm } => {
            applies_to(Shape::Text, "String and ID")?;
            if CHECKSUM_ALGORITHMS.contains(&algorithm.as_str()) {
                Ok(())
            } else {
                Err(format!(
                    "a `checksum` rule naming the algorithm `{algorithm}`; the algorithms are \
                     {}",
                    CHECKSUM_ALGORITHMS.join(" and ")
                ))
            }
        },
        ValidationRule::All(rules) | ValidationRule::Any(rules) => {
            if rules.is_empty() {
                return Err(format!("an empty `{}` rule", kind(rule)));
            }
            rules.iter().try_for_each(|inner| check_declaration(inner, field_type))
        },
    }
}

/// The first rule in `rules` that `value` breaks, with the kind it breaks, or `None`
/// when it keeps them all.
///
/// A composite reports the kind its value breaks: the first broken rule inside an `all`,
/// or `any` itself when no rule inside it holds. A rule [`check_declaration`] refuses
/// never loads; met here anyway (a schema built in code), it refuses every value rather
/// than pass one unchecked.
#[must_use]
pub fn first_broken<'r>(
    rules: &'r [ValidationRule],
    value: &Value,
) -> Option<(&'r ValidationRule, &'static str)> {
    rules.iter().find_map(|rule| broken(rule, value).map(|kind| (rule, kind)))
}

/// The kind `value` breaks under `rule`, if it breaks it.
fn broken(rule: &ValidationRule, value: &Value) -> Option<&'static str> {
    let text = value.as_str();
    let holds = match rule {
        ValidationRule::All(rules) => return rules.iter().find_map(|inner| broken(inner, value)),
        ValidationRule::Any(rules) => rules.iter().any(|inner| broken(inner, value).is_none()),
        ValidationRule::Pattern { pattern, .. } => text.is_some_and(|s| pattern.is_match(s)),
        ValidationRule::Length { min, max } => {
            text.is_some_and(|s| check_length(s, *min, *max) == LengthCheck::Ok)
        },
        ValidationRule::Range { min, max } => in_range(value, *min, *max),
        ValidationRule::Enum { values } => text.is_some_and(|s| values.iter().any(|v| v == s)),
        ValidationRule::Checksum { algorithm } => text.is_some_and(|s| match algorithm.as_str() {
            "luhn" => LuhnValidator::validate(s),
            "mod97" => Mod97Validator::validate(s),
            _ => false,
        }),
        ValidationRule::Email => text.is_some_and(EmailValidator::validate),
        ValidationRule::Phone => text.is_some_and(|s| PHONE_E164.is_match(s)),
        ValidationRule::Required
        | ValidationRule::Conditional { .. }
        | ValidationRule::CrossField { .. }
        | ValidationRule::OneOf { .. }
        | ValidationRule::AnyOf { .. }
        | ValidationRule::ConditionalRequired { .. }
        | ValidationRule::RequiredIfAbsent { .. } => false,
    };
    (!holds).then(|| kind(rule))
}

/// Whether a number lies within the inclusive bounds. An integer is compared exactly; a
/// float against the bounds as floats.
fn in_range(value: &Value, min: Option<i64>, max: Option<i64>) -> bool {
    if let Some(n) = value.as_i64() {
        return min.is_none_or(|min| n >= min) && max.is_none_or(|max| n <= max);
    }
    let Some(n) = value.as_f64() else {
        return false;
    };
    // Reason: a bound is a declared integer, compared as a float only against a float.
    #[allow(clippy::cast_precision_loss)]
    let (min, max) = (min.map(|m| m as f64), max.map(|m| m as f64));
    min.is_none_or(|min| n >= min) && max.is_none_or(|max| n <= max)
}
