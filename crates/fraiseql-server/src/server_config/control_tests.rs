#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use fraiseql_core::schema::{ApiKeySecurityConfig, CompiledSchema, SecurityConfig};
use sqlx::postgres::PgSslMode;

use super::*;

const ENGINE_URL: &str = "postgres://engine@127.0.0.1:1/app";
const CONTROL_URL: &str = "postgres://control:control-pw@127.0.0.1:1/app";

fn config(toml_tail: &str) -> ServerConfig {
    toml::from_str(&format!("database_url = \"{ENGINE_URL}\"\n{toml_tail}")).unwrap()
}

fn section() -> ServerConfig {
    config("[control.database]\nurl_env = \"FQ_CONTROL_URL\"\n")
}

fn env(url: &'static str) -> impl Fn(&str) -> Option<String> {
    move |name| (name == "FQ_CONTROL_URL").then(|| url.to_string())
}

fn opened(config: &ServerConfig, url: &'static str) -> PgPool {
    match open_control_pool(config, ControlDatabaseConfig::DEFAULT_POOL_MAX, env(url)) {
        Ok(Some(pool)) => pool,
        other => panic!("expected a control pool, got {other:?}"),
    }
}

fn refused(config: &ServerConfig, url: &'static str) -> String {
    match open_control_pool(config, ControlDatabaseConfig::DEFAULT_POOL_MAX, env(url)) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn no_control_section_opens_no_pool() {
    let config = config("");
    assert!(matches!(
        open_control_pool(&config, ControlDatabaseConfig::DEFAULT_POOL_MAX, env(CONTROL_URL)),
        Ok(None)
    ));
}

#[test]
fn an_unknown_key_in_the_section_does_not_parse() {
    let err = toml::from_str::<ServerConfig>(
        "[control.database]\nurl_env = \"FQ_CONTROL_URL\"\nurl = \"postgres://x\"\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field `url`"), "{err}");
}

#[tokio::test]
async fn the_control_pool_holds_two_connections_and_keeps_none_idle() {
    let pool = opened(&section(), CONTROL_URL);
    assert_eq!(pool.options().get_max_connections(), 2);
    assert_eq!(pool.options().get_min_connections(), 0);
    assert_eq!(pool.options().get_acquire_timeout(), Duration::from_secs(30));
    assert_eq!(pool.size(), 0, "building the pool opens no connection");
    assert_eq!(pool.connect_options().get_username(), "control");
}

#[tokio::test]
async fn the_control_pool_takes_its_sizing_from_its_section() {
    let config = config(
        "[control.database]\nurl_env = \"FQ_CONTROL_URL\"\npool_min = 1\npool_max = 4\n\
         acquire_timeout_secs = 7\n",
    );
    let pool = opened(&config, CONTROL_URL);
    assert_eq!(pool.options().get_min_connections(), 1);
    assert_eq!(pool.options().get_max_connections(), 4);
    assert_eq!(pool.options().get_acquire_timeout(), Duration::from_secs(7));
}

#[tokio::test]
async fn every_control_connection_pins_its_search_path() {
    let pool = opened(&section(), CONTROL_URL);
    let options = pool.connect_options().get_options().unwrap_or_default().to_string();
    assert!(
        options.contains("search_path=pg_catalog,fraiseql_control"),
        "startup options: {options:?}"
    );
}

#[tokio::test]
async fn database_tls_applies_to_the_control_pool() {
    let mut config = section();
    config.database_tls = Some(toml::from_str("postgres_ssl_mode = \"verify-full\"").unwrap());
    let pool = opened(&config, "postgres://control@db.example.com/app?sslmode=disable");
    assert!(matches!(pool.connect_options().get_ssl_mode(), PgSslMode::VerifyFull));
}

#[tokio::test]
async fn an_unset_tls_mode_leaves_the_control_url_to_decide() {
    let pool = opened(&section(), "postgres://control@db.example.com/app?sslmode=require");
    assert!(matches!(pool.connect_options().get_ssl_mode(), PgSslMode::Require));
}

#[tokio::test]
async fn the_engine_role_as_the_control_role_is_refused() {
    let message = refused(&section(), "postgres://engine:other-pw@127.0.0.1:1/app");
    assert!(message.contains("[control.database]"), "{message}");
    assert!(message.contains("`engine`"), "{message}");
    assert!(!message.contains("postgres://") && !message.contains("other-pw"), "{message}");
}

#[test]
fn an_unset_variable_is_refused_by_name() {
    let message =
        match open_control_pool(&section(), ControlDatabaseConfig::DEFAULT_POOL_MAX, |_| None) {
            Err(message) => message,
            other => panic!("expected a refusal, got {other:?}"),
        };
    assert!(message.contains("`FQ_CONTROL_URL`") && message.contains("not set"), "{message}");
}

#[test]
fn an_empty_variable_is_refused_by_name() {
    let message = refused(&section(), "  ");
    assert!(message.contains("`FQ_CONTROL_URL`") && message.contains("empty"), "{message}");
}

#[test]
fn a_value_that_is_not_a_url_is_refused_without_quoting_it() {
    let message = refused(&section(), "control secret-pw somewhere");
    assert!(message.contains("`FQ_CONTROL_URL`"), "{message}");
    assert!(!message.contains("secret-pw"), "{message}");
}

#[tokio::test]
async fn opening_the_pool_refuses_a_malformed_section() {
    let config =
        config("[control.database]\nurl_env = \"FQ_CONTROL_URL\"\npool_min = 3\npool_max = 2\n");
    let message = refused(&config, CONTROL_URL);
    assert!(message.contains("[control.database] pool_min"), "{message}");
}

#[test]
fn a_malformed_section_is_refused_at_validation_naming_the_key() {
    let well_formed =
        config("cors_enabled = false\n[control.database]\nurl_env = \"FQ_CONTROL_URL\"\n");
    assert_eq!(well_formed.validate(), Ok(()), "the baseline passes validation");
    for (tail, key, absent) in [
        ("url_env = \" \"\n", "url_env", ""),
        ("url_env = \"postgres://control:pw@h/app\"\n", "url_env", "pw@h"),
        ("url_env = \"FQ_CONTROL_URL\"\npool_max = 0\n", "pool_max", ""),
        ("url_env = \"FQ_CONTROL_URL\"\npool_min = 3\npool_max = 2\n", "pool_min", ""),
    ] {
        let config = config(&format!("cors_enabled = false\n[control.database]\n{tail}"));
        let Err(message) = config.validate() else {
            panic!("{tail:?} passed validation");
        };
        assert!(message.contains(&format!("[control.database] {key}")), "{tail:?}: {message}");
        assert!(absent.is_empty() || !message.contains(absent), "{tail:?}: {message}");
    }
}

/// The binary's boot: with `admin_token` and no section, the open refuses naming both,
/// before any pool or listener exists. The constructor holds its own refusal; this one
/// stands without it.
#[test]
fn an_admin_token_without_the_section_is_refused_at_the_open() {
    let config = config(&format!("admin_token = \"{}\"\n", "a".repeat(32)));
    let message = match open_for_control_stores(&config, &CompiledSchema::new()) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("admin_token"), "{message}");
    assert!(message.contains("[control.database]"), "{message}");
}

#[test]
fn a_section_with_nothing_to_hold_is_refused_at_the_open() {
    let message = match open_for_control_stores(&section(), &CompiledSchema::new()) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("nothing would use it"), "{message}");
}

/// #1637: kept tenants live in schema `fraiseql_control`. The admin routes and the boot
/// read them, no request does, so they leave the pool at its smaller default.
#[test]
fn kept_tenants_are_a_control_store_off_the_request_path() {
    let kept = config(
        "[tenancy.runtime]\nenabled = true\n\
         [tenancy.persistence]\nenabled = true\nsecret_ref_prefix = \"fraiseql/tenants\"\n",
    );
    let stores = control_stores(&kept, &CompiledSchema::new());
    let names: Vec<&str> = stores.iter().map(|store| store.name).collect();
    assert_eq!(stores.len(), 1, "{names:?}");
    assert!(stores[0].name.contains("[tenancy.persistence]"), "{names:?}");
    assert!(!stores[0].per_request, "the boot and the admin routes read it, no request does");

    let message = match open_for_control_stores(&kept, &CompiledSchema::new()) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("[tenancy.persistence]"), "{message}");
    assert!(message.contains("[control.database]"), "{message}");

    let in_memory = config("[tenancy.runtime]\nenabled = true\n");
    let names: Vec<&str> = control_stores(&in_memory, &CompiledSchema::new())
        .iter()
        .map(|store| store.name)
        .collect();
    assert_eq!(names, Vec::<&str>::new(), "tenants kept in memory need no control store");
}

#[test]
fn no_store_and_no_section_open_nothing() {
    assert!(matches!(open_for_control_stores(&config(""), &CompiledSchema::new()), Ok(None)));
}

/// A compiled schema whose `[security.api_keys]` is on, kept in `storage`.
fn api_keys_in(storage: &str, enabled: bool) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.security = Some(SecurityConfig {
        api_keys: Some(ApiKeySecurityConfig {
            enabled,
            storage: storage.to_string(),
            ..ApiKeySecurityConfig::default()
        }),
        ..SecurityConfig::default()
    });
    schema
}

#[test]
fn the_admin_routes_alone_size_the_pool_at_two() {
    let config = config(&format!("admin_token = \"{}\"\n", "a".repeat(32)));
    let stores = control_stores(&config, &CompiledSchema::new());
    assert_eq!(stores.len(), 1, "{stores:?}");
    assert_eq!(default_pool_max(&stores), 2);
}

#[test]
fn postgres_api_keys_size_the_pool_for_the_request_path() {
    let stores = control_stores(&config(""), &api_keys_in("postgres", true));
    assert_eq!(stores.len(), 1, "{stores:?}");
    assert_eq!(default_pool_max(&stores), 10);
}

#[test]
fn api_keys_kept_elsewhere_or_off_keep_nothing_in_the_control_schema() {
    for schema in [api_keys_in("env", true), api_keys_in("postgres", false)] {
        assert_eq!(control_stores(&config(""), &schema), Vec::new());
    }
}

#[tokio::test]
async fn an_explicit_pool_max_wins_over_either_default() {
    let config = config("[control.database]\nurl_env = \"FQ_CONTROL_URL\"\npool_max = 4\n");
    for default_max in [
        ControlDatabaseConfig::DEFAULT_POOL_MAX,
        ControlDatabaseConfig::DEFAULT_REQUEST_POOL_MAX,
    ] {
        let pool = open_control_pool(&config, default_max, env(CONTROL_URL)).unwrap().unwrap();
        assert_eq!(pool.options().get_max_connections(), 4);
    }
}

#[tokio::test]
async fn the_default_size_is_the_one_the_stores_ask_for() {
    let pool = open_control_pool(
        &section(),
        ControlDatabaseConfig::DEFAULT_REQUEST_POOL_MAX,
        env(CONTROL_URL),
    )
    .unwrap()
    .unwrap();
    assert_eq!(pool.options().get_max_connections(), 10);
}

#[tokio::test]
async fn a_pool_min_above_the_default_size_is_refused_where_the_pool_opens() {
    let config = config(
        "cors_enabled = false\n[control.database]\nurl_env = \"FQ_CONTROL_URL\"\npool_min = 3\n",
    );
    assert_eq!(config.validate(), Ok(()), "no pool_max to compare against at validation");
    let message = refused(&config, CONTROL_URL);
    assert!(
        message.contains("pool_min = 3") && message.contains("set pool_max"),
        "{message}"
    );
    let opened = open_control_pool(
        &config,
        ControlDatabaseConfig::DEFAULT_REQUEST_POOL_MAX,
        env(CONTROL_URL),
    );
    assert!(matches!(opened, Ok(Some(_))), "{opened:?}");
}

#[test]
fn postgres_api_keys_without_the_section_are_refused_at_the_open_by_name() {
    let message = match open_for_control_stores(&config(""), &api_keys_in("postgres", true)) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("[security.api_keys] storage = \"postgres\""), "{message}");
    assert!(message.contains("[control.database]"), "{message}");
}

/// A compiled schema whose `[security.token_revocation]` is on, kept in `backend`.
fn revocation_in(backend: &str, enabled: bool) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.security = Some(SecurityConfig {
        token_revocation: Some(
            serde_json::from_value(serde_json::json!({ "enabled": enabled, "backend": backend }))
                .unwrap(),
        ),
        ..SecurityConfig::default()
    });
    schema
}

#[test]
fn postgres_revocation_sizes_the_pool_for_the_request_path() {
    let stores = control_stores(&config(""), &revocation_in("postgres", true));
    assert_eq!(stores.len(), 1, "{stores:?}");
    assert_eq!(default_pool_max(&stores), 10);
}

#[test]
fn revocation_kept_elsewhere_or_off_keeps_nothing_in_the_control_schema() {
    for schema in [
        revocation_in("memory", true),
        revocation_in("postgres", false),
    ] {
        assert_eq!(control_stores(&config(""), &schema), Vec::new());
    }
}

#[test]
fn postgres_revocation_without_the_section_is_refused_at_the_open_by_name() {
    let message = match open_for_control_stores(&config(""), &revocation_in("postgres", true)) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(
        message.contains("[security.token_revocation] backend = \"postgres\""),
        "{message}"
    );
    assert!(message.contains("[control.database]"), "{message}");
}

/// A local `[storage.files]` section.
const STORAGE: &str = "[storage.files]\nbackend = \"local\"\npath = \"objects\"\n";

#[test]
fn storage_keeps_its_policies_in_the_control_schema_off_the_request_path() {
    let stores = control_stores(&config(STORAGE), &CompiledSchema::new());
    assert_eq!(stores.len(), 1, "{stores:?}");
    assert_eq!(default_pool_max(&stores), 2);
}

#[test]
fn storage_without_the_section_is_refused_at_the_open_by_name() {
    let message = match open_for_control_stores(&config(STORAGE), &CompiledSchema::new()) {
        Err(message) => message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("[storage.<name>]"), "{message}");
    assert!(message.contains("[control.database]"), "{message}");
}
