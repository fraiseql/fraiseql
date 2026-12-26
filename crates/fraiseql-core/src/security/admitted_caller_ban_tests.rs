//! Producing an admitted caller outside admission is refused.
//!
//! `.clippy.toml` bans the two constructors outside the server's admission step and its
//! query bridge. A ban whose path stops resolving is only a configuration warning, so these
//! tests also name each constructor by the banned path and check the configuration still
//! bans it. The path is where the type is defined, `security::admitted_caller`: clippy does
//! not follow the `security` re-export, so each banned path is checked against the name
//! the compiler gives the constructor.

use std::any::type_name_of_val;

const BANNED: [&str; 2] = [
    "fraiseql_core::security::admitted_caller::AdmittedCaller::from_admission",
    "fraiseql_core::security::admitted_caller::DeclaredCaller::from_run_as",
];

#[test]
#[allow(clippy::disallowed_methods)] // Reason: names the banned constructors to prove the paths resolve
fn the_banned_paths_name_the_two_constructors() {
    let admitted = super::AdmittedCaller::from_admission;
    let declared = super::DeclaredCaller::from_run_as;
    // `from_run_as` is generic over its identifiers: one use fixes them.
    let _ = || declared(&crate::schema::RunAs::default(), String::new(), String::new());
    // A generic function's name ends in its parameters, which the banned path omits.
    let named = [type_name_of_val(&admitted), type_name_of_val(&declared)]
        .map(|name| name.split('<').next().unwrap_or(name));
    assert_eq!(named, BANNED, "a banned path is not where its constructor is defined");
}

#[test]
fn the_clippy_configuration_bans_the_two_constructors() {
    let config = include_str!("../../../../.clippy.toml");
    for path in BANNED {
        assert!(
            config.contains(&format!("{{ path = \"{path}\", reason = ")),
            "`.clippy.toml` no longer bans `{path}`"
        );
    }
}
