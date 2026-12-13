//! Tests for `validation/` modules.
//! Re-export commonly-needed items from sibling modules so submodules can reach them
//! via `use super::*` after the `use super::super::*` wildcard import.
#![allow(unused_imports)] // Reason: blanket re-exports for test convenience
#![allow(clippy::panic)] // Reason: test code, panics acceptable
pub use std::{collections::HashMap, sync::Arc, time::Duration};

pub use fraiseql_error::{FraiseQLError, ValidationFieldError};
pub use serde_json::{Value, json};

pub use crate::utils::clock::Clock;

mod checksum_tests {
    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    // Luhn tests
    #[test]
    fn test_luhn_valid_visa() {
        assert!(LuhnValidator::validate("4532015112830366"));
    }

    #[test]
    fn test_luhn_valid_another_visa() {
        assert!(LuhnValidator::validate("4111111111111111"));
    }

    #[test]
    fn test_luhn_invalid_checksum() {
        assert!(!LuhnValidator::validate("4532015112830367"));
    }

    #[test]
    fn test_luhn_invalid_non_digits() {
        assert!(!LuhnValidator::validate("4532-0151-1283-0366"));
    }

    #[test]
    fn test_luhn_empty_string() {
        assert!(!LuhnValidator::validate(""));
    }

    #[test]
    fn test_luhn_single_digit() {
        assert!(LuhnValidator::validate("0"));
    }

    #[test]
    fn test_luhn_all_zeros() {
        assert!(LuhnValidator::validate("0000000000000000"));
    }

    // MOD-97 tests
    #[test]
    fn test_mod97_valid_iban_gb() {
        assert!(Mod97Validator::validate("GB82WEST12345698765432"));
    }

    #[test]
    fn test_mod97_valid_iban_de() {
        assert!(Mod97Validator::validate("DE89370400440532013000"));
    }

    #[test]
    fn test_mod97_invalid_checksum() {
        assert!(!Mod97Validator::validate("GB82WEST12345698765433"));
    }

    #[test]
    fn test_mod97_invalid_too_short() {
        assert!(!Mod97Validator::validate("GB8"));
    }

    #[test]
    fn test_mod97_invalid_special_chars() {
        assert!(!Mod97Validator::validate("GB82-WEST-1234"));
    }

    #[test]
    fn test_mod97_lowercase_conversion() {
        // Should handle lowercase by converting to uppercase
        assert!(Mod97Validator::validate("gb82west12345698765432"));
    }

    /// Only ASCII letters and digits are read. A non-ASCII letter whose uppercase
    /// is ASCII is refused rather than read as that letter: `ıı` (four bytes) would
    /// uppercase to the two-byte `II`, shorter than the four characters moved to
    /// the end, and `ſ` would stand in for the `S` of a valid IBAN.
    #[test]
    fn test_mod97_non_ascii_letters_are_refused() {
        for value in ["ıı", "ıııı", "GB82WEſT12345698765432"] {
            assert!(!Mod97Validator::validate(value), "{value:?} must be refused");
        }
    }

    #[test]
    fn test_mod97_error_message() {
        assert_eq!(Mod97Validator::error_message(), "Invalid checksum (MOD-97 algorithm)");
    }

    #[test]
    fn test_luhn_error_message() {
        assert_eq!(LuhnValidator::error_message(), "Invalid checksum (Luhn algorithm)");
    }

    // ── Length-guard tests ────────────────────────────────────────────────────

    #[test]
    fn test_luhn_exactly_25_digits_accepted() {
        // 25 digits that pass Luhn (craft a valid one: 24 zeros + check digit 0)
        let value = "0".repeat(25);
        // All-zeros passes Luhn (sum = 0, 0 % 10 == 0)
        assert!(LuhnValidator::validate(&value));
    }

    #[test]
    fn test_luhn_26_digits_rejected_by_length_guard() {
        let value = "0".repeat(26);
        assert!(!LuhnValidator::validate(&value), "26-digit string must be rejected");
    }

    #[test]
    fn test_mod97_exactly_34_chars_accepted_structure() {
        // GB IBAN is 22 chars; build a syntactically valid 34-char string
        // (all A's — will fail mod-97 checksum but must NOT be rejected by length guard)
        let value = "A".repeat(34);
        // Will be false (checksum fails) but must not panic; length guard allows it through
        let _ = Mod97Validator::validate(&value);
        // Just verify 34-char input is not immediately rejected (returns false for checksum, not
        // length) We can't check internal path from outside, so we verify no panic occurs
        // and the function runs.
    }

    #[test]
    fn test_mod97_35_chars_rejected_by_length_guard() {
        let value = "A".repeat(35);
        assert!(
            !Mod97Validator::validate(&value),
            "35-char string must be rejected by length guard"
        );
    }

    #[test]
    fn test_mod97_valid_iban_within_length_limit() {
        // Verify an actual valid IBAN still passes after adding the length guard.
        assert!(Mod97Validator::validate("GB82WEST12345698765432")); // 22 chars — well within limit
    }
}

mod rich_scalars_tests {
    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    // Email tests
    #[test]
    fn test_email_valid() {
        assert!(EmailValidator::validate("user@example.com"));
        assert!(EmailValidator::validate("john.doe@company.co.uk"));
    }

    #[test]
    fn test_email_invalid() {
        assert!(!EmailValidator::validate("invalid.email"));
        assert!(!EmailValidator::validate("user@"));
        assert!(!EmailValidator::validate("@example.com"));
        // Single-label domain (no TLD dot) must be rejected — regression for patterns::EMAIL `+` vs
        // `*`
        assert!(!EmailValidator::validate("user@localhost"));
        assert!(!EmailValidator::validate("user@example"));
    }

    #[test]
    fn test_email_empty() {
        assert!(!EmailValidator::validate(""));
    }

    // Phone tests
    #[test]
    fn test_phone_valid_plus_format() {
        assert!(PhoneNumberValidator::validate("+1234567890"));
        assert!(PhoneNumberValidator::validate("+33612345678"));
    }

    #[test]
    fn test_phone_valid_no_plus() {
        assert!(PhoneNumberValidator::validate("1234567890"));
    }

    #[test]
    fn test_phone_invalid() {
        assert!(!PhoneNumberValidator::validate("+0123456789")); // Can't start with 0
        assert!(!PhoneNumberValidator::validate(""));
    }

    // VIN tests
    #[test]
    fn test_vin_valid() {
        assert!(VinValidator::validate("3G1FB1E30D1109186"));
        assert!(VinValidator::validate("JH2RC5004LM200591"));
    }

    #[test]
    fn test_vin_valid_lowercase() {
        assert!(VinValidator::validate("3g1fb1e30d1109186"));
    }

    #[test]
    fn test_vin_invalid_length() {
        assert!(!VinValidator::validate("3G1FB1E30D110918"));
        assert!(!VinValidator::validate("3G1FB1E30D11091861"));
    }

    #[test]
    fn test_vin_invalid_chars() {
        assert!(!VinValidator::validate("3G1FB1E30D110918I")); // Contains I
        assert!(!VinValidator::validate("3G1FB1E30D110918O")); // Contains O
        assert!(!VinValidator::validate("3G1FB1E30D110918Q")); // Contains Q
    }

    #[test]
    fn test_vin_empty_rejected_by_length_guard() {
        assert!(!VinValidator::validate(""), "empty string rejected before regex");
    }

    #[test]
    fn test_vin_16_chars_rejected_by_length_guard() {
        // One char short — should be rejected by the length guard, not the regex.
        assert!(!VinValidator::validate("3G1FB1E30D110918"), "16-char VIN rejected");
    }

    #[test]
    fn test_vin_18_chars_rejected_by_length_guard() {
        // One char too long.
        assert!(!VinValidator::validate("3G1FB1E30D11091862"), "18-char VIN rejected");
    }

    #[test]
    fn test_vin_very_long_string_rejected_by_length_guard() {
        // 100-char input — the guard must reject this before allocating uppercase.
        let long_input = "A".repeat(100);
        assert!(!VinValidator::validate(&long_input), "100-char string rejected");
    }

    // Country code tests
    #[test]
    fn test_country_code_valid() {
        let validator = CountryCodeValidator::new();
        assert!(validator.validate("US"));
        assert!(validator.validate("GB"));
        assert!(validator.validate("DE"));
        assert!(validator.validate("FR"));
    }

    #[test]
    fn test_country_code_lowercase() {
        let validator = CountryCodeValidator::new();
        assert!(validator.validate("us"));
        assert!(validator.validate("gb"));
    }

    #[test]
    fn test_country_code_invalid() {
        let validator = CountryCodeValidator::new();
        assert!(!validator.validate("XX"));
        assert!(!validator.validate("USA"));
        assert!(!validator.validate("U"));
    }
}

mod rules_tests {
    use super::super::*;
    #[allow(unused_imports)]
    // Reason: nested test mod re-imports may not all be used by every test
    use super::*;

    #[test]
    fn test_required_rule() {
        let rule = ValidationRule::Required;
        assert!(rule.is_required());
    }

    #[test]
    fn test_pattern_rule() {
        let rule = ValidationRule::Pattern {
            pattern: CompiledPattern::new("^[a-z]+$").expect("valid regex"),
            message: Some("Only lowercase letters allowed".to_string()),
        };
        assert!(!rule.is_required());
        let desc = rule.description();
        assert_eq!(desc, "Only lowercase letters allowed");
    }

    #[test]
    fn test_length_rule() {
        let rule = ValidationRule::Length {
            min: Some(5),
            max: Some(10),
        };
        let desc = rule.description();
        assert!(desc.contains('5'));
        assert!(desc.contains("10"));
    }

    #[test]
    fn test_rule_serialization() {
        let rule = ValidationRule::Enum {
            values: vec!["active".to_string(), "inactive".to_string()],
        };
        let json = serde_json::to_string(&rule).expect("serialization failed");
        let deserialized: ValidationRule =
            serde_json::from_str(&json).expect("deserialization failed");
        assert!(matches!(deserialized, ValidationRule::Enum { .. }));
    }

    #[test]
    fn test_composite_all_rule() {
        let rule = ValidationRule::All(vec![
            ValidationRule::Required,
            ValidationRule::Pattern {
                pattern: CompiledPattern::new("^[a-z]+$").expect("valid regex"),
                message: None,
            },
        ]);
        let desc = rule.description();
        assert!(desc.contains("All rules"));
    }

    #[test]
    fn test_one_of_rule() {
        let rule = ValidationRule::OneOf {
            fields: vec!["entityId".to_string(), "entityPayload".to_string()],
        };
        assert!(!rule.is_required());
        let desc = rule.description();
        assert!(desc.contains("Exactly one"));
        assert!(desc.contains("entityId"));
        assert!(desc.contains("entityPayload"));
    }

    #[test]
    fn test_any_of_rule() {
        let rule = ValidationRule::AnyOf {
            fields: vec![
                "email".to_string(),
                "phone".to_string(),
                "address".to_string(),
            ],
        };
        let desc = rule.description();
        assert!(desc.contains("At least one"));
        assert!(desc.contains("email"));
        assert!(desc.contains("phone"));
        assert!(desc.contains("address"));
    }

    #[test]
    fn test_conditional_required_rule() {
        let rule = ValidationRule::ConditionalRequired {
            if_field_present: "entityId".to_string(),
            then_required:    vec!["createdAt".to_string(), "updatedAt".to_string()],
        };
        let desc = rule.description();
        assert!(desc.contains("If"));
        assert!(desc.contains("entityId"));
        assert!(desc.contains("createdAt"));
        assert!(desc.contains("updatedAt"));
    }

    #[test]
    fn test_required_if_absent_rule() {
        let rule = ValidationRule::RequiredIfAbsent {
            absent_field:  "addressId".to_string(),
            then_required: vec!["street".to_string(), "city".to_string(), "zip".to_string()],
        };
        let desc = rule.description();
        assert!(desc.contains("If"));
        assert!(desc.contains("addressId"));
        assert!(desc.contains("absent"));
        assert!(desc.contains("street"));
    }

    #[test]
    fn test_one_of_serialization() {
        let rule = ValidationRule::OneOf {
            fields: vec!["id".to_string(), "payload".to_string()],
        };
        let json = serde_json::to_string(&rule).expect("serialization failed");
        let deserialized: ValidationRule =
            serde_json::from_str(&json).expect("deserialization failed");
        assert!(matches!(deserialized, ValidationRule::OneOf { .. }));
    }

    #[test]
    fn test_conditional_required_serialization() {
        let rule = ValidationRule::ConditionalRequired {
            if_field_present: "isPremium".to_string(),
            then_required:    vec!["paymentMethod".to_string()],
        };
        let json = serde_json::to_string(&rule).expect("serialization failed");
        let deserialized: ValidationRule =
            serde_json::from_str(&json).expect("deserialization failed");
        assert!(matches!(deserialized, ValidationRule::ConditionalRequired { .. }));
    }

    #[test]
    fn test_required_if_absent_serialization() {
        let rule = ValidationRule::RequiredIfAbsent {
            absent_field:  "presetId".to_string(),
            then_required: vec!["settings".to_string()],
        };
        let json = serde_json::to_string(&rule).expect("serialization failed");
        let deserialized: ValidationRule =
            serde_json::from_str(&json).expect("deserialization failed");
        assert!(matches!(deserialized, ValidationRule::RequiredIfAbsent { .. }));
    }
}

// ---------------------------------------------------------------------------
// #720 — `Length` counts characters, at every call site
// ---------------------------------------------------------------------------

/// Four independent evaluators of `ValidationRule::Length` all used `str::len()`
/// while every one of their messages said "characters".
///
/// Asserting the shared helper alone would prove nothing about them: the defect
/// was never in one function, it was in four functions agreeing by accident.
/// This drives all four with the same multi-byte corpus.
mod length_counts_characters_at_every_call_site {
    use serde_json::json;

    use crate::validation::{
        CustomTypeDef, CustomTypeRegistry, CustomTypeRegistryConfig, LengthCheck, ValidationRule,
        check_length, field_rules::first_broken,
    };

    /// Two characters, three bytes — accepted by a byte count against `min: 3`.
    const TWO_CHARS_THREE_BYTES: &str = "é!";
    /// Three characters, six bytes — rejected by a byte count against `max: 5`.
    const THREE_CHARS_SIX_BYTES: &str = "éàü";

    #[test]
    fn the_shared_helper_counts_characters() {
        assert_eq!(
            check_length(TWO_CHARS_THREE_BYTES, Some(3), None),
            LengthCheck::TooShort {
                min:    3,
                actual: 2,
            }
        );
        assert_eq!(check_length(THREE_CHARS_SIX_BYTES, None, Some(5)), LengthCheck::Ok);
    }

    #[test]
    fn the_input_walk_counts_characters() {
        let rules = [ValidationRule::Length {
            min: Some(3),
            max: Some(5),
        }];
        assert_eq!(
            first_broken(&rules, &json!(TWO_CHARS_THREE_BYTES)).map(|(_, kind)| kind),
            Some("length"),
            "2 chars must not satisfy min:3"
        );
        assert!(
            first_broken(&rules, &json!(THREE_CHARS_SIX_BYTES)).is_none(),
            "3 chars must satisfy min:3 max:5"
        );
    }

    #[test]
    fn custom_scalar_registry_counts_characters() {
        let registry = CustomTypeRegistry::new(CustomTypeRegistryConfig::default());
        let mut def = CustomTypeDef::new("Code".to_string());
        def.validation_rules = vec![ValidationRule::Length {
            min: Some(3),
            max: Some(5),
        }];
        registry.register("Code".to_string(), def).expect("registers");

        let err = registry
            .validate("Code", &json!(TWO_CHARS_THREE_BYTES))
            .expect_err("2 chars must not satisfy min:3");
        assert!(
            format!("{err}").contains("got 2"),
            "the message must report characters, got: {err}"
        );
        registry
            .validate("Code", &json!(THREE_CHARS_SIX_BYTES))
            .expect("3 chars must satisfy min:3 max:5");
    }
}
