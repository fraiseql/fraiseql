//! Integration test for the `[storage.<name>]` → `StorageState` boot wiring
//! (#334).
//!
//! Verifies that `build_storage_state` connects to PostgreSQL, ensures the
//! object-metadata table exists as the engine's role and the policy table as the
//! control role, constructs the backend, and assembles a `StorageState` carrying the
//! configured logical bucket. The happy path requires PostgreSQL (`DATABASE_URL`) and
//! skips gracefully when it is unset; the "no storage configured" and "no control pool"
//! paths make no database connection and always run.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::print_stderr)] // Reason: test code.

use std::collections::HashMap;

use fraiseql_server::{
    ServerConfig,
    server_config::{StorageSectionConfig, build_storage_state},
};

#[tokio::test]
async fn build_storage_state_returns_none_without_config() {
    // No `[storage.<name>]` section: resolves to None before any DB connection,
    // so this runs without PostgreSQL.
    let config = ServerConfig::default();
    let state = build_storage_state(&config, None)
        .await
        .expect("no storage section must not error");
    assert!(state.is_none(), "no [storage] section should resolve to None");
}

/// A local `[storage.assets]` section under `dir`.
fn storage_in(dir: &std::path::Path) -> HashMap<String, StorageSectionConfig> {
    let mut storage = HashMap::new();
    storage.insert(
        "assets".to_string(),
        StorageSectionConfig {
            backend:             "local".to_string(),
            path:                Some(dir.to_string_lossy().into_owned()),
            bucket:              None,
            region:              None,
            endpoint:            None,
            project_id:          None,
            account_name:        None,
            access:              Some("public_read".to_string()),
            max_object_bytes:    Some(1024),
            allowed_mime_types:  None,
            serve_inline:        None,
            policies:            None,
            upload_ttl_secs:     None,
            transform_presets:   None,
            default_resize_mode: None,
            watermark_font:      None,
            link_functions:      None,
            link_max_secs:       None,
        },
    );

    storage
}

#[tokio::test]
async fn storage_without_a_control_pool_is_refused_naming_the_section() {
    let tmp = tempfile::tempdir().expect("create temp dir for local backend");
    let config = ServerConfig {
        storage: storage_in(tmp.path()),
        ..ServerConfig::default()
    };
    let refusal = build_storage_state(&config, None).await.err().expect("refused");
    assert!(refusal.contains("[control.database]"), "{refusal}");
    assert!(refusal.contains("fraiseql_control"), "{refusal}");
}

#[tokio::test]
async fn build_storage_state_wires_local_backend_from_config() {
    let Some(db) = fraiseql_test_support::separated::separated_database("storage_wiring").await
    else {
        eprintln!(
            "skipping build_storage_state_wires_local_backend_from_config: DATABASE_URL unset"
        );
        return;
    };

    let tmp = tempfile::tempdir().expect("create temp dir for local backend");
    let config = ServerConfig {
        database_url: db.engine_url(),
        storage: storage_in(tmp.path()),
        ..ServerConfig::default()
    };
    let control = db.control_pool().await;

    let state = build_storage_state(&config, Some(&control))
        .await
        .expect("build_storage_state should succeed against PostgreSQL")
        .expect("a configured [storage.assets] section should yield a StorageState");

    let buckets = state.buckets.load();
    assert!(buckets.contains_key("assets"), "logical bucket 'assets' should be present");
    let bucket = buckets.get("assets").expect("bucket present");
    assert_eq!(bucket.name, "assets");
    assert_eq!(bucket.max_object_bytes, Some(1024));
    drop(buckets);

    let admin = db.admin_pool().await;
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text FROM pg_class c \
         WHERE c.relname IN ('_fraiseql_storage_objects', '_fraiseql_storage_policies') \
         AND c.relkind = 'r' ORDER BY c.relname::text COLLATE \"C\"",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    admin.close().await;
    control.close().await;
    assert_eq!(
        owners,
        [
            ("_fraiseql_storage_objects".to_string(), db.engine_role().to_string()),
            ("_fraiseql_storage_policies".to_string(), db.control_role().to_string()),
        ],
        "the objects are the engine's, the policies the control role's"
    );
}
