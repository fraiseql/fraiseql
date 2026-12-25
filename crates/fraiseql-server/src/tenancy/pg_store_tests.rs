//! The registry's transaction-scoped lock key is no other feature's.

#![allow(clippy::unwrap_used)] // Reason: test code

use std::path::Path;

/// Every `*LOCK_KEY` or `*_LOCK` `i64` constant under `crates/`, as `(file::NAME, value)`.
fn lock_keys(dir: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name != "target") {
                lock_keys(&path, found);
            }
            continue;
        }
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let line = line.trim_start();
            let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
            let line = line.strip_prefix("pub ").unwrap_or(line);
            let Some((name, value)) =
                line.strip_prefix("const ").and_then(|rest| rest.split_once(": i64 = "))
            else {
                continue;
            };
            if name.ends_with("LOCK_KEY") || name.ends_with("_LOCK") {
                let value = value.split(';').next().unwrap_or(value);
                let value = value.trim().replace('_', "").to_lowercase();
                found.push((format!("{}::{name}", path.display()), value));
            }
        }
    }
}

/// Two features on one transaction-level lock key would wait on each other's
/// transactions: the registry's key is its own.
#[test]
fn the_registry_lock_key_is_no_other_lock_key() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut keys = Vec::new();
    lock_keys(crates, &mut keys);
    assert!(
        keys.iter().any(|(name, _)| name.ends_with("pg_store.rs::REGISTRY_LOCK_KEY")),
        "the scan finds the registry's key: {keys:?}"
    );
    assert!(keys.len() >= 4, "the scan finds the other keys too: {keys:?}");
    for (at, (name, value)) in keys.iter().enumerate() {
        for (other, other_value) in &keys[at + 1..] {
            assert_ne!(value, other_value, "{name} and {other} share a lock key");
        }
    }
}
