//! `[tenancy.persistence]`: what validation refuses, and what it accepts.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use super::ServerConfig;

/// A config that passes validation but for `tail`.
fn config(tail: &str) -> ServerConfig {
    toml::from_str(&format!("cors_enabled = false\n{tail}")).unwrap()
}

fn refusal(tail: &str) -> String {
    match config(tail).validate() {
        Err(message) => message,
        Ok(()) => panic!("{tail:?} passed validation"),
    }
}

const RUNTIME: &str = "[tenancy.runtime]\nenabled = true\n";

#[cfg(feature = "secrets")]
#[test]
fn persistence_with_a_prefix_passes() {
    let tail = format!(
        "{RUNTIME}[tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"fraiseql/tenants\"\n"
    );
    assert_eq!(config(&tail).validate(), Ok(()));
}

/// Each tenant's credentials are read from the secrets backend, which a build without
/// `secrets` does not have.
#[cfg(not(feature = "secrets"))]
#[test]
fn persistence_without_the_secrets_feature_is_refused() {
    let message = refusal(&format!(
        "{RUNTIME}[tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"fraiseql/tenants\"\n"
    ));
    assert!(message.contains("`secrets` feature"), "{message}");
}

#[test]
fn persistence_is_off_by_default() {
    let config = config("");
    assert!(!config.tenancy.persistence.enabled);
    assert_eq!(config.validate(), Ok(()));
}

#[test]
fn persistence_without_a_prefix_is_refused_naming_it() {
    let message = refusal(&format!("{RUNTIME}[tenancy.persistence]\nenabled = true\n"));
    assert!(message.contains("[tenancy.persistence]"), "{message}");
    assert!(message.contains("secret_ref_prefix"), "{message}");
}

#[test]
fn a_prefix_with_an_empty_or_dot_segment_is_refused() {
    for prefix in ["", "fraiseql//tenants", "fraiseql/../x", "/fraiseql"] {
        let message = refusal(&format!(
            "{RUNTIME}[tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"{prefix}\"\n"
        ));
        assert!(message.contains("secret_ref_prefix"), "{prefix:?}: {message}");
    }
}

#[test]
fn persistence_without_the_tenancy_runtime_is_refused() {
    let message = refusal(
        "[tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"fraiseql/tenants\"\n",
    );
    assert!(message.contains("[tenancy.runtime]"), "{message}");
}

/// A prefix with persistence off is a setting nothing reads.
#[test]
fn a_prefix_without_persistence_is_refused() {
    let message = refusal(&format!(
        "{RUNTIME}[tenancy.persistence]\nsecret_ref_prefix = \"fraiseql/tenants\"\n"
    ));
    assert!(message.contains("secret_ref_prefix"), "{message}");
    assert!(message.contains("enabled"), "{message}");
}

#[test]
fn an_unknown_key_does_not_parse() {
    let err = toml::from_str::<ServerConfig>("[tenancy.persistence]\nurl = \"x\"\n").unwrap_err();
    assert!(err.to_string().contains("unknown field `url`"), "{err}");
}

/// A held tenant is retried every 30 seconds unless the section says otherwise.
#[test]
fn held_tenants_are_retried_every_30_seconds_by_default() {
    assert_eq!(config("").tenancy.persistence.retry_interval_secs, 30);
}

/// A retry with no interval between attempts would spin on a database that does not answer.
#[cfg(feature = "secrets")]
#[test]
fn a_zero_retry_interval_is_refused_naming_it() {
    let message = refusal(&format!(
        "{RUNTIME}[tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"fraiseql/tenants\"\n\
         retry_interval_secs = 0\n"
    ));
    assert!(message.contains("retry_interval_secs"), "{message}");
}
