//! Tests for the reload gate: what a reload reapplies and what it refuses.

use fraiseql_core::schema::{
    ApiKeySecurityConfig, CompiledSchema, ObserverDefinition, ObserversConfig, SecurityConfig,
};

use super::{RELOAD_REAPPLIED, boot_frozen_drift};

#[test]
fn a_changed_observer_declaration_is_reapplied_not_refused() {
    let next = CompiledSchema {
        observers: vec![ObserverDefinition::new("order_created", "Order", "INSERT")],
        ..CompiledSchema::default()
    };

    let drift = boot_frozen_drift(&CompiledSchema::default(), &next);
    assert!(drift.is_empty(), "{drift:?}");
    assert!(RELOAD_REAPPLIED.contains(&"observers"));
}

/// The runtime's own configuration is read at boot: only the declarations are re-applied.
#[test]
fn a_changed_observer_runtime_configuration_still_needs_a_restart() {
    let next = CompiledSchema {
        observers_config: Some(ObserversConfig::default()),
        ..CompiledSchema::default()
    };

    assert_eq!(boot_frozen_drift(&CompiledSchema::default(), &next), ["observers_config"]);
}

/// REST reads which operators it accepts from the schema it was mounted with, and GraphQL
/// from the swapped one: a reload changing `[accent_insensitive]` would split them.
#[test]
fn a_changed_accent_insensitive_section_needs_a_restart() {
    let next = CompiledSchema {
        accent_insensitive: Some(fraiseql_core::schema::AccentInsensitiveConfig::default()),
        ..CompiledSchema::default()
    };

    assert_eq!(boot_frozen_drift(&CompiledSchema::default(), &next), ["accent_insensitive"]);
}

fn with_api_keys(api_keys: ApiKeySecurityConfig) -> CompiledSchema {
    CompiledSchema {
        security: Some(SecurityConfig {
            api_keys: Some(api_keys),
            ..SecurityConfig::default()
        }),
        ..CompiledSchema::default()
    }
}

/// The header the server reads an API key from is set at boot, and a tenant's session
/// variables are checked against it: a reload may not move it.
#[test]
fn a_changed_api_key_header_needs_a_restart() {
    let current = with_api_keys(ApiKeySecurityConfig {
        enabled: true,
        ..ApiKeySecurityConfig::default()
    });
    let next = with_api_keys(ApiKeySecurityConfig {
        enabled: true,
        header: "X-Service-Key".to_string(),
        ..ApiKeySecurityConfig::default()
    });

    assert_eq!(boot_frozen_drift(&current, &next), ["security"]);
}

/// Turning API keys on adds a header the server reads a credential from: a restart, not a
/// reload.
#[test]
fn enabling_api_keys_needs_a_restart() {
    let current = with_api_keys(ApiKeySecurityConfig::default());
    let next = with_api_keys(ApiKeySecurityConfig {
        enabled: true,
        ..ApiKeySecurityConfig::default()
    });

    assert_eq!(boot_frozen_drift(&current, &next), ["security"]);
}

/// How refused requests are recorded is set for the whole process when the server is
/// built: a reload changing `[security.enterprise]` is refused with a restart, not left
/// half applied.
#[test]
fn a_changed_refusal_record_count_needs_a_restart() {
    let with_count = |per_window| CompiledSchema {
        security: Some(SecurityConfig {
            enterprise: Some(fraiseql_core::schema::EnterpriseSecurityConfig {
                audit_refusals_per_window: per_window,
                ..fraiseql_core::schema::EnterpriseSecurityConfig::default()
            }),
            ..SecurityConfig::default()
        }),
        ..CompiledSchema::default()
    };

    let (current, next) = (std::num::NonZeroU32::MAX, std::num::NonZeroU32::MIN);
    assert_eq!(boot_frozen_drift(&with_count(current), &with_count(next)), ["security"]);
}
