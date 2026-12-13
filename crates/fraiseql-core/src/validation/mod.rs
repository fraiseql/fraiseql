//! Input validation module.
//!
//! The rules an input field declares ([`rules`]), which of them a field can hold and
//! which one a written value breaks ([`field_rules`]), and the leaf checks they use
//! ([`checksum`], [`rich_scalars`]); custom scalar definitions
//! ([`custom_type_registry`]).

pub mod checksum;
pub mod custom_type_registry;
pub mod field_rules;
pub(crate) mod patterns;
pub mod rich_scalars;
pub mod rules;

pub use checksum::{LuhnValidator, Mod97Validator};
pub use custom_type_registry::{CustomTypeDef, CustomTypeRegistry, CustomTypeRegistryConfig};
pub use rich_scalars::{CountryCodeValidator, EmailValidator, PhoneNumberValidator, VinValidator};
pub use rules::{CompiledPattern, LengthCheck, ValidationRule, check_length};

#[cfg(test)]
mod tests;
