#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use super::*;

#[test]
fn changelog_defaults_to_disabled_with_secure_roles() {
    let cfg = ChangelogConfig::default();
    assert!(!cfg.expose, "exposure must be opt-in");
    assert_eq!(cfg.schema, "core");
    assert_eq!(cfg.read_role.as_deref(), Some("changelog_reader"));
    assert_eq!(cfg.write_role.as_deref(), Some("changelog_writer"));
    assert_eq!(cfg.max_limit, 1_000);
}

#[test]
fn changelog_partial_toml_fills_defaults() {
    // A block that only flips `expose` must inherit every other default,
    // including the secure-by-default RBAC roles.
    let cfg: ChangelogConfig = serde_json::from_str(r#"{"expose": true}"#).unwrap();
    assert!(cfg.expose);
    assert_eq!(cfg.schema, "core");
    assert_eq!(cfg.read_role.as_deref(), Some("changelog_reader"));
    assert_eq!(cfg.max_limit, 1_000);
}

#[test]
fn changelog_explicit_null_role_disables_gate() {
    let cfg: ChangelogConfig =
        serde_json::from_str(r#"{"expose": true, "read_role": null}"#).unwrap();
    assert!(cfg.read_role.is_none(), "null read_role disables the read gate");
}

#[test]
fn changelog_round_trips_through_json() {
    let cfg = ChangelogConfig {
        expose:        true,
        schema:        "audit".to_string(),
        read_role:     Some("ops".to_string()),
        write_role:    None,
        max_limit:     250,
        write_enabled: false,
    };
    let json = serde_json::to_string(&cfg).unwrap();
    let back: ChangelogConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(cfg, back);
}
