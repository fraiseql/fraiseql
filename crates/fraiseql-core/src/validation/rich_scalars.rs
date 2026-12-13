//! The email check the `email` rule applies.

use std::sync::LazyLock;

use regex::Regex;

use crate::validation::patterns;

/// Email format regex — canonical pattern from [`patterns::EMAIL`].
static EMAIL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(patterns::EMAIL).expect("email regex is valid"));

/// Email address validator.
pub struct EmailValidator;

impl EmailValidator {
    /// Validate an email address format.
    ///
    /// Uses a practical regex pattern that handles most common email formats.
    /// The format only: whether the domain exists is not checked.
    pub fn validate(value: &str) -> bool {
        !value.is_empty() && value.len() <= 254 && EMAIL_REGEX.is_match(value)
    }

    /// Return the standard validation error message for an invalid email.
    #[must_use]
    pub const fn error_message() -> &'static str {
        "Invalid email format"
    }
}
