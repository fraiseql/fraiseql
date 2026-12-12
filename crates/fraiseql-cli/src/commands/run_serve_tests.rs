//! `fraiseql run` builds its server the way the binary does.
//!
//! `run` used to construct its server without a database pool, so every capability
//! that needs one was built inert even with its feature compiled in: the schema-driven
//! `cron:` functions and scheduled sources never ran, and functions were refused
//! outright. The observer runtime is the observable here: it starts only on a server
//! that holds the pool, and `/health` reports it.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code
#![allow(clippy::print_stderr)] // Reason: skip messages when the build or the database lacks what a test needs.

use std::time::Duration;

use fraiseql_core::schema::CompiledSchema;
use fraiseql_server::{ServerConfig, capability::REGISTRY};
use tokio::net::TcpListener;

use super::run::{ServerFile, build_config_from, build_server};
use crate::config::runtime::{DatabaseRuntimeConfig, ServerRuntimeConfig};

fn compiled_in(name: &str) -> bool {
    REGISTRY.iter().any(|entry| entry.meta.name == name && entry.compiled_in)
}

/// The database the suite binds, read under `temp_env`'s lock.
///
/// Sibling tests in this binary unset `DATABASE_URL` inside `temp_env` while they run. A
/// read that does not take the same lock can land inside one of those windows, see the
/// variable unset, and fail a run that binds a database.
fn database_url() -> Option<String> {
    temp_env::with_vars(Vec::<(&str, Option<&str>)>::new(), fraiseql_test_support::try_database_url)
}

#[tokio::test]
async fn run_starts_a_compiled_in_observer_runtime() {
    if !compiled_in("observers") {
        eprintln!("SKIP run_starts_a_compiled_in_observer_runtime: observers not compiled in");
        return;
    }
    let Some(url) = database_url() else {
        eprintln!("SKIP run_starts_a_compiled_in_observer_runtime: no DATABASE_URL");
        return;
    };
    // The change log the runtime reads, which the application supplies (`fraiseql setup`
    // installs it); `fraiseql run` provisions the runtime's own tables.
    let pool = fraiseql_server::sqlx::PgPool::connect(&url).await.unwrap();
    fraiseql_server::migration_lock::run_migration(
        &pool,
        fraiseql_observers::migrations::entity_change_log_contract_sql(),
    )
    .await
    .unwrap();
    pool.close().await;
    // `fraiseql run` writes no `[observers]` into the server config: the compiled
    // `observers_config` is all it has, as `fraiseql.toml [observers]` compiles it.
    let config: ServerConfig = serde_json::from_value(serde_json::json!({
        "database_url": url,
        "cors_enabled": false,
    }))
    .unwrap();
    let mut schema = CompiledSchema::new();
    schema.observers_config = Some(fraiseql_core::schema::ObserversConfig {
        enabled: true,
        ..Default::default()
    });
    let server = build_server(config, schema.into()).await.unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_on_listener(listener, async {
        let _ = stopped.await;
    }));

    let observers = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let health: serde_json::Value = reqwest::get(format!("http://{addr}/health"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if health["observers"]["running"] == true {
                return health["observers"].clone();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;

    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    assert!(
        observers.is_ok(),
        "a compiled `observers_config` with `enabled = true` and a compiled-in runtime: \
         the server `fraiseql run` builds never started it (no database pool, or the \
         compiled section was not honoured)"
    );
}

/// `enabled` is the compiler's key: a server config that enables observers the compiled
/// schema does not is refused, not started.
#[tokio::test]
async fn run_refuses_observers_enabled_only_in_the_server_config() {
    if !compiled_in("observers") {
        eprintln!("SKIP run_refuses_observers_enabled_only_in_the_server_config: not compiled in");
        return;
    }
    // The assembly connects before it builds the runtime, so the refusal needs a database.
    let Some(url) = database_url() else {
        eprintln!("SKIP run_refuses_observers_enabled_only_in_the_server_config: no DATABASE_URL");
        return;
    };
    let config: ServerConfig = serde_json::from_value(serde_json::json!({
        "database_url": url,
        "cors_enabled": false,
        "observers": { "enabled": true },
    }))
    .unwrap();
    let Err(err) = build_server(config, CompiledSchema::new().into()).await else {
        panic!("a server-only `[observers] enabled = true` built a server");
    };
    let err = format!("{err:#}");
    assert!(err.contains("fraiseql.toml [observers]"), "{err}");
}

/// `fraiseql run` builds through the binary's assembly ([`build_server`] above) and serves
/// through `serve_with_shutdown`, the binary's entry point, so it starts what the binary
/// starts. The registry must not declare otherwise for any capability.
#[test]
fn run_is_declared_to_start_what_the_binary_starts() {
    for entry in REGISTRY {
        let declared = entry.meta.entry_points;
        assert_eq!(
            declared.run, declared.binary,
            "`{}` declares `fraiseql run` and the binary differently, but they share one \
             assembly and one entry point",
            entry.meta.name
        );
    }
}

/// The compiled schema of an authored one declaring `on_probe_created`, as the project
/// `probe-app` compiles it.
fn schema_declaring_a_probe_observer(release: u32) -> CompiledSchema {
    project_declaring(Some("probe-app"), "on_probe_created", release)
}

/// The compiled schema of an authored one declaring `observer`: a `database` action that
/// hands every `Probe` insert to `core.fn_declared_probe`, with `release` as its
/// parameter. `project` is the `[project] name` the compile carries into it.
fn project_declaring(project: Option<&str>, observer: &str, release: u32) -> CompiledSchema {
    let authored = serde_json::json!({
        "types": [
            {"name": "Probe", "sql_source": "v_probe",
             "fields": [{"name": "id", "type": "ID", "nullable": false}]}
        ],
        "queries": [
            {"name": "probes", "return_type": "Probe", "returns_list": true,
             "sql_source": "v_probe"}
        ],
        "observers_config": {"enabled": true},
        "observers": [{
            "name": observer,
            "entity": "Probe",
            "event": "INSERT",
            "actions": [{"type": "database", "function_name": "core.fn_declared_probe",
                         "params": {"release": release}}],
            "retry": {"max_attempts": 1, "backoff_strategy": "fixed",
                      "initial_delay_ms": 100, "max_delay_ms": 100}
        }]
    });
    let intermediate = serde_json::from_value(authored).unwrap();
    let mut compiled = crate::schema::SchemaConverter::convert(intermediate).unwrap();
    compiled.project_name = project.map(str::to_owned);
    compiled
}

/// Boot `schema` through `fraiseql run`'s assembly until its observer runtime runs, then
/// stop it. `Err` carries the refusal of a server that did not boot.
async fn boot_until_observers_run(url: &str, schema: CompiledSchema) -> Result<(), String> {
    let config: ServerConfig = serde_json::from_value(serde_json::json!({
        "database_url": url,
        "cors_enabled": false,
    }))
    .unwrap();
    let server = build_server(config, schema.into()).await.map_err(|e| format!("{e:#}"))?;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_on_listener(listener, async {
        let _ = stopped.await;
    }));
    let running = tokio::time::timeout(Duration::from_secs(20), async {
        while !serving.is_finished() {
            let health = match reqwest::get(format!("http://{addr}/health")).await {
                Ok(response) => response.json::<serde_json::Value>().await.ok(),
                Err(_) => None,
            };
            if health.is_some_and(|h| h["observers"]["running"] == true) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    let _ = stop.send(());
    let served = serving.await.unwrap().map_err(|e| format!("{e:#}"));
    running.map_err(|_| "the observer runtime never reported running".to_owned())?;
    served
}

/// A database holding the change log and the probe function, and none of the observer
/// runtime's own tables.
///
/// The suite shares its database with every other one, so a test builds all the observer
/// state it reads: a change log, a checkpoint or a dispatch ledger left by an earlier
/// suite must not decide whether a probe is delivered.
async fn database_with_no_observer_state(url: &str) -> fraiseql_server::sqlx::PgPool {
    let pool = fraiseql_server::sqlx::PgPool::connect(url).await.unwrap();
    fraiseql_server::sqlx::raw_sql(
        // Reason: the shared fixture's fixed change-log DDL.
        sqlx::AssertSqlSafe(fraiseql_test_support::changelog::entity_change_log_provision_sql()),
    )
    .execute(&pool)
    .await
    .unwrap();
    fraiseql_server::sqlx::raw_sql(
        "DROP TABLE IF EXISTS core.tb_declared_probe;
         CREATE TABLE core.tb_declared_probe (probe_id TEXT PRIMARY KEY, release BIGINT);
         CREATE OR REPLACE FUNCTION core.fn_declared_probe(p JSONB) RETURNS VOID
         LANGUAGE sql AS $$
             INSERT INTO core.tb_declared_probe
             VALUES (p -> 'event' ->> 'entity_id', (p -> 'params' ->> 'release')::bigint)
         $$;
         DROP TABLE IF EXISTS core.tb_observer_log, core.tb_observer,
             core.tb_observer_dispatch, core.observer_checkpoints,
             core.observer_checkpoints_history CASCADE;",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

/// `(name, owner)` of every live observer, by name.
async fn stored_observers(pool: &fraiseql_server::sqlx::PgPool) -> Vec<(String, Option<String>)> {
    fraiseql_server::sqlx::query_as(
        "SELECT name::text, managed_by::text FROM core.tb_observer WHERE deleted_at IS NULL \
         ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Serve `schema` through `fraiseql run`'s assembly, write one `Probe` insert into the
/// change log once the observer runtime runs, and return the `release` the declared
/// observer's function recorded for it.
async fn release_recorded_for_a_change(url: &str, schema: CompiledSchema) -> Option<i64> {
    let config: ServerConfig = serde_json::from_value(serde_json::json!({
        "database_url": url,
        "cors_enabled": false,
    }))
    .unwrap();
    let server = build_server(config, schema.into()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_on_listener(listener, async {
        let _ = stopped.await;
    }));

    let pool = fraiseql_server::sqlx::PgPool::connect(url).await.unwrap();
    let (probe_id,): (String,) = fraiseql_server::sqlx::query_as("SELECT gen_random_uuid()::text")
        .fetch_one(&pool)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let health: serde_json::Value = reqwest::get(format!("http://{addr}/health"))
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if health["observers"]["running"] == true {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the observer runtime never reported running on /health");
    let recorded = tokio::time::timeout(Duration::from_secs(20), async {
        fraiseql_server::sqlx::query(
            "INSERT INTO core.tb_entity_change_log \
                 (object_type, object_id, modification_type, object_data) \
             VALUES ('Probe', $1::uuid, 'INSERT', jsonb_build_object('id', $1))",
        )
        .bind(&probe_id)
        .execute(&pool)
        .await
        .unwrap();
        loop {
            let release: Option<(i64,)> = fraiseql_server::sqlx::query_as(
                "SELECT release FROM core.tb_declared_probe WHERE probe_id = $1",
            )
            .bind(&probe_id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            if let Some((release,)) = release {
                return release;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .ok();

    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    pool.close().await;
    recorded
}

/// An observer declared in the authoring schema fires on a server that was only
/// deployed: nothing writes `core.tb_observer` but the boot. Editing the declaration and
/// redeploying changes what fires.
#[tokio::test]
async fn an_observer_declared_in_the_schema_fires_after_deploy_and_follows_a_redeploy() {
    if !compiled_in("observers") {
        eprintln!("SKIP an_observer_declared_in_the_schema_fires: observers not compiled in");
        return;
    }
    let Some(url) = database_url() else {
        eprintln!("SKIP an_observer_declared_in_the_schema_fires: no DATABASE_URL");
        return;
    };
    let pool = database_with_no_observer_state(&url).await;

    let deployed = release_recorded_for_a_change(&url, schema_declaring_a_probe_observer(1)).await;
    let redeployed =
        release_recorded_for_a_change(&url, schema_declaring_a_probe_observer(2)).await;
    let stored = stored_observers(&pool).await;
    pool.close().await;

    assert_eq!(deployed, Some(1), "the declared observer fired with nothing seeded");
    assert_eq!(redeployed, Some(2), "the edited declaration is the one that fires");
    assert_eq!(stored, [("on_probe_created".to_owned(), Some("schema:probe-app".to_owned()))]);
}

/// Two projects served from one database each keep the observers they declare: a boot of
/// one removes nothing of the other. An observer name both declare refuses the second
/// boot, and a schema that declares observers under no project name does not boot.
#[tokio::test]
async fn two_projects_on_one_database_each_keep_their_declared_observers() {
    if !compiled_in("observers") {
        eprintln!("SKIP two_projects_on_one_database: observers not compiled in");
        return;
    }
    let Some(url) = database_url() else {
        eprintln!("SKIP two_projects_on_one_database: no DATABASE_URL");
        return;
    };
    let pool = database_with_no_observer_state(&url).await;
    let billing = || project_declaring(Some("billing"), "on_probe_billed", 1);
    let shipping = || project_declaring(Some("shipping"), "on_probe_shipped", 1);

    boot_until_observers_run(&url, billing()).await.unwrap();
    boot_until_observers_run(&url, shipping()).await.unwrap();
    boot_until_observers_run(&url, billing()).await.unwrap();
    let kept = stored_observers(&pool).await;

    let same_name = project_declaring(Some("shipping"), "on_probe_billed", 1);
    let refused = boot_until_observers_run(&url, same_name).await;
    let unnamed = boot_until_observers_run(&url, project_declaring(None, "on_probe_lost", 1)).await;
    let after_refusals = stored_observers(&pool).await;
    pool.close().await;

    let both = [
        ("on_probe_billed".to_owned(), Some("schema:billing".to_owned())),
        ("on_probe_shipped".to_owned(), Some("schema:shipping".to_owned())),
    ];
    assert_eq!(kept, both, "each project's observer outlives the other's boots");
    let refused = refused.expect_err("a name another project declares booted");
    assert!(
        refused.contains("project `billing`") && refused.contains("project `shipping`"),
        "names both projects: {refused}"
    );
    let unnamed = unnamed.expect_err("observers under no project name booted");
    assert!(unnamed.contains("[project] name"), "names the key to set: {unnamed}");
    assert_eq!(after_refusals, both, "a refused boot wrote nothing");
}

/// An `[auth]` validator whose JWKS URI is pinned, as a server file declares it.
const AUTH: &str = "[auth]\naudience = \"https://api.example.test\"\n\
                    jwks_uri = \"https://idp.example.test/.well-known/jwks.json\"\n";

/// `fraiseql run` over a server file holding `server_toml`, assembled as the command
/// assembles it, serving on an ephemeral port until the returned sender drops.
async fn serve_run(
    url: &str,
    server_toml: &str,
) -> (std::net::SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("server.toml");
    std::fs::write(&path, server_toml).unwrap();
    let file = ServerFile::load(path.to_str().unwrap()).unwrap();
    let config = build_config_from(
        url,
        "127.0.0.1:0".parse().unwrap(),
        &ServerRuntimeConfig::default(),
        &DatabaseRuntimeConfig::default(),
        false,
        Some(&file),
    )
    .unwrap();
    let server = build_server(config, CompiledSchema::new().into()).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(server.serve_on_listener(listener, async {
        let _ = stopped.await;
    }));
    (addr, stop)
}

/// A server file that enables introspection and leaves its auth switch at the default:
/// `fraiseql run` serves introspection, schema export and metadata only to an
/// authenticated caller, as the server binary does on the same file.
#[tokio::test]
async fn run_serves_an_enabled_introspection_only_to_an_authenticated_caller() {
    let Some(url) = database_url() else {
        eprintln!(
            "SKIP run_serves_an_enabled_introspection_only_to_an_authenticated_caller: no \
             DATABASE_URL"
        );
        return;
    };
    let (addr, _stop) =
        serve_run(&url, &format!("cors_enabled = false\nintrospection_enabled = true\n{AUTH}"))
            .await;

    for path in [
        "/introspection",
        "/api/v1/schema.graphql",
        "/api/v1/schema.json",
        "/api/v1/schema/metadata",
    ] {
        let status = reqwest::get(format!("http://{addr}{path}")).await.unwrap().status();
        assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "{path} served an anonymous caller");
    }
}

/// `fraiseql run` with no authentication keeps its subscription endpoint: `/graphql`
/// serves anonymous callers there, and so does `/ws`.
#[tokio::test]
async fn run_without_authentication_keeps_its_subscription_endpoint() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some(url) = database_url() else {
        eprintln!(
            "SKIP run_without_authentication_keeps_its_subscription_endpoint: no DATABASE_URL"
        );
        return;
    };
    let (addr, _stop) = serve_run(&url, "cors_enabled = false\n").await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let request = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = [0_u8; 64];
    let read = stream.read(&mut head).await.unwrap();
    let line = String::from_utf8_lossy(&head[..read]).into_owned();
    assert!(line.starts_with("HTTP/1.1 101"), "/ws did not serve the upgrade: {line:?}");
}
