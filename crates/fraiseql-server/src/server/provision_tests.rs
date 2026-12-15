//! The boot provisioning table: how its failures surface.

#![allow(clippy::unwrap_used)] // Reason: test code
#![allow(clippy::print_stderr)] // Reason: skip message when no backing Postgres is available.
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use std::{sync::Arc, time::Duration};

use fraiseql_core::schema::CompiledSchema;
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use sqlx::postgres::PgPoolOptions;

use crate::{Server, ServerError, server_config::ServerConfig};

/// A pool that can never connect: port 1 refuses, and the acquire gives up quickly.
fn unreachable_pool() -> sqlx::PgPool {
    PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy("postgres://fraiseql:fraiseql@127.0.0.1:1/fraiseql")
        .unwrap()
}

#[tokio::test]
async fn a_database_that_refuses_the_boot_ddl_is_a_database_error() {
    // The admin-token table is provisioned on every feature set, so this is the one
    // step every build runs once a pool and a token are configured.
    let config = ServerConfig {
        admin_token: Some("a".repeat(32)),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let mut server = Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        crate::ServerPools::one_for_tests(unreachable_pool()),
    ))
    .await
    .unwrap();

    let error = server.provisioned_app_state().await.err().expect("the boot must fail");

    assert!(
        matches!(error, ServerError::Database(_)),
        "an unreachable database is not a configuration mistake; got {error:?}"
    );
}

/// An embedder that builds a server over a database pool with an admin token and no
/// control pool is refused at construction, naming the section: on the engine's pool, the
/// engine's role would own the tenant admin tokens and role assignments.
#[tokio::test]
async fn an_admin_token_without_a_control_pool_is_refused_at_construction() {
    let config = ServerConfig {
        admin_token: Some("a".repeat(32)),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let pools = crate::ServerPools::from(Some(unreachable_pool()));
    assert!(pools.control().is_none(), "the pools carry no control pool");
    let error = Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        pools,
    ))
    .await
    .err()
    .expect("construction must refuse");

    assert!(
        matches!(error, ServerError::ConfigError(_)),
        "a missing section is a configuration mistake; got {error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("admin_token"), "{message}");
    assert!(message.contains("[control.database]"), "{message}");
}

#[tokio::test]
async fn a_script_two_steps_need_runs_once_under_the_first() {
    use super::provision::{ProvisionStep, without_repeats};

    let pool = unreachable_pool();
    let step = |name, scripts: &[&'static str]| ProvisionStep::new(name, &pool, scripts);
    let steps = without_repeats(vec![
        step("first", &["sessions", "accounts"]),
        step("second", &["accounts", "otp", "sessions"]),
        step("third", &["otp"]),
    ]);

    let planned: Vec<_> = steps.iter().map(|s| (s.name, s.scripts.clone())).collect();
    assert_eq!(
        planned,
        vec![
            ("first", vec!["sessions", "accounts"]),
            ("second", vec!["otp"])
        ],
        "each script runs once, under the first step that needs it; a step left with \
         nothing to run is dropped"
    );
}

#[tokio::test]
async fn a_script_two_roles_need_runs_once_per_role() {
    use super::provision::{ProvisionStep, without_repeats};

    // The same script run as the engine role and as the auth role creates objects with
    // different owners; neither run stands in for the other.
    let lazy = |user: &str| {
        PgPoolOptions::new()
            .connect_lazy(&format!("postgres://{user}:pw@127.0.0.1:1/fraiseql"))
            .unwrap()
    };
    let (engine, auth) = (lazy("engine"), lazy("auth"));
    let steps = without_repeats(vec![
        ProvisionStep::new("engine", &engine, &["sessions"]),
        ProvisionStep::new("auth", &auth, &["sessions"]),
        ProvisionStep::new("auth again", &auth, &["sessions"]),
    ]);

    let planned: Vec<_> = steps.iter().map(|s| (s.name, s.scripts.clone())).collect();
    assert_eq!(
        planned,
        vec![("engine", vec!["sessions"]), ("auth", vec!["sessions"])],
        "a script runs once per pool's role and database, not once per boot"
    );
}

/// A database of its own: the race needs the tables absent.
const SCRATCH_DB: &str = "provision_steps_race";

/// Four replicas booting together against one database must all provision, cold and
/// warm. The scripts are `IF NOT EXISTS` DDL, which is not atomic: unlocked, concurrent
/// runners lose on the catalogue's unique indexes.
#[tokio::test]
async fn replicas_booting_together_all_provision() {
    use fraiseql_auth::{account_linking, session_postgres::SESSIONS_SCHEMA_SQL};

    use super::provision::{ProvisionStep, run};

    let Some(svc) = fraiseql_test_support::postgres().await else {
        eprintln!("SKIP replicas_booting_together_all_provision: no postgres");
        return;
    };
    let base = svc.url();
    let (prefix, tail) = base.rsplit_once('/').expect("a PostgreSQL URL carries a database path");
    let query = tail.find('?').map_or("", |i| &tail[i..]);
    let admin = sqlx::PgPool::connect(base).await.unwrap();
    for ddl in [
        format!("DROP DATABASE IF EXISTS {SCRATCH_DB} WITH (FORCE)"),
        format!("CREATE DATABASE {SCRATCH_DB}"),
    ] {
        // Reason: test SQL: the test's scratch-database constants, or the crate's own DDL.
        sqlx::query(sqlx::AssertSqlSafe(ddl.as_str())).execute(&admin).await.unwrap();
    }
    let pool = sqlx::PgPool::connect(&format!("{prefix}/{SCRATCH_DB}{query}")).await.unwrap();

    for phase in ["cold", "warm"] {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let steps = vec![
                ProvisionStep::new(
                    "RBAC",
                    &pool,
                    &[crate::api::rbac_management::db_backend::RBAC_SCHEMA_SQL],
                ),
                ProvisionStep::new(
                    "admin-token",
                    &pool,
                    &[crate::api::admin_principal::SCHEMA_SQL],
                ),
                ProvisionStep::new(
                    "SCIM",
                    &pool,
                    &[
                        account_linking::SCHEMA_SQL,
                        SESSIONS_SCHEMA_SQL,
                        fraiseql_auth::scim::PG_SCIM_SCHEMA_SQL,
                    ],
                ),
            ];
            set.spawn(run(steps));
        }
        let mut errors = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Err(e) = joined.unwrap() {
                errors.push(e.to_string());
            }
        }
        assert!(
            errors.is_empty(),
            "{phase} start: {} of 4 boots failed: {errors:?}",
            errors.len()
        );
    }

    pool.close().await;
    // Reason: test SQL: the test's scratch-database constants, or the crate's own DDL.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {SCRATCH_DB} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();
}

/// A database of its own: the probe needs every table absent.
const CTOR_SCRATCH_DB: &str = "server_ctor_runs_no_ddl";

/// Tables outside the system catalogues.
async fn user_tables(pool: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT schemaname || '.' || tablename FROM pg_tables \
         WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Constructing a server creates no table: every boot script is a provisioning step, so
/// it runs under the boot lock when the server is served, and a server that is built and
/// never served leaves the database as it found it. Provisioning then creates them.
#[tokio::test]
async fn tables_are_created_by_provisioning_not_by_the_constructor() {
    let Some(svc) = fraiseql_test_support::postgres().await else {
        eprintln!("SKIP tables_are_created_by_provisioning_not_by_the_constructor: no postgres");
        return;
    };
    let base = svc.url();
    let (prefix, tail) = base.rsplit_once('/').expect("a PostgreSQL URL carries a database path");
    let query = tail.find('?').map_or("", |i| &tail[i..]);
    let admin = sqlx::PgPool::connect(base).await.unwrap();
    for ddl in [
        format!("DROP DATABASE IF EXISTS {CTOR_SCRATCH_DB} WITH (FORCE)"),
        format!("CREATE DATABASE {CTOR_SCRATCH_DB}"),
    ] {
        // Reason: test SQL: the test's scratch-database constants, or the crate's own DDL.
        sqlx::query(sqlx::AssertSqlSafe(ddl.as_str())).execute(&admin).await.unwrap();
    }
    let pool = sqlx::PgPool::connect(&format!("{prefix}/{CTOR_SCRATCH_DB}{query}"))
        .await
        .unwrap();
    // Every capability this build has that provisions a table: `[session_state]` is a
    // section only of a build with `auth`.
    let mut config = serde_json::json!({
        "cors_enabled": false,
        "async_operations": { "operations": ["largeExport"] },
    });
    let mut expected = vec!["_system.async_operations"];
    if cfg!(feature = "auth") {
        config["session_state"] = serde_json::json!({ "backend": "postgres" });
        expected.push("_system.session_state");
    }
    let config: ServerConfig = serde_json::from_value(config).unwrap();

    let mut server = Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        Some(pool.clone()),
    ))
    .await
    .unwrap();
    let constructed = user_tables(&pool).await;
    let provisioned = server.provisioned_app_state().await.map(|_| ());
    let served = user_tables(&pool).await;

    drop(server);
    pool.close().await;
    // Reason: test SQL: the test's scratch-database constants, or the crate's own DDL.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {CTOR_SCRATCH_DB} WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();
    assert_eq!(constructed, Vec::<String>::new(), "the constructor ran DDL");
    provisioned.unwrap();
    for table in expected {
        assert!(
            served.iter().any(|t| t == table),
            "provisioning did not create {table}: {served:?}"
        );
    }
}

/// The steps `server` plans, by name.
fn planned(server: &Server) -> Vec<(&'static str, Vec<&'static str>)> {
    server
        .provision_steps()
        .into_iter()
        .map(|step| (step.name, step.scripts))
        .collect()
}

async fn server_over(artifact: impl Into<crate::Artifact>) -> Server {
    Box::pin(Server::new(
        ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        },
        artifact,
        Arc::new(FailingAdapter::new()),
        crate::ServerPools::one_for_tests(unreachable_pool()),
    ))
    .await
    .unwrap()
}

/// Each configured capability plans its own tables. A shared test database already holds
/// them, created by whichever suite ran first, so a step that went missing would still
/// boot there: the plan is what can be checked.
#[tokio::test]
async fn each_configured_capability_plans_its_own_tables() {
    let nothing = planned(&server_over(CompiledSchema::new()).await);
    assert_eq!(nothing, Vec::new(), "nothing configured, nothing planned");

    #[cfg(feature = "inbound")]
    {
        let mut server = server_over(CompiledSchema::new()).await;
        server.config.webhooks = serde_json::from_value(serde_json::json!({
            "stripe": { "provider": "stripe", "secret_env": "STRIPE_SECRET" }
        }))
        .unwrap();
        assert_eq!(
            planned(&server),
            vec![(
                "inbound webhook",
                vec![fraiseql_functions::migrations::inbound_migration_sql()]
            )]
        );
    }

    #[cfg(feature = "inbound-email")]
    {
        let mut server = server_over(CompiledSchema::new()).await;
        server.config.mailbox = serde_json::from_value(serde_json::json!({
            "support": { "imap": {
                "host": "imap.example.com", "username": "support", "password_env": "IMAP_PASSWORD"
            } }
        }))
        .unwrap();
        assert_eq!(
            planned(&server),
            vec![(
                "inbound email",
                vec![
                    fraiseql_functions::migrations::inbound_migration_sql(),
                    fraiseql_observers::migrations::source_cursor_sql(),
                    fraiseql_functions::migrations::send_tracking_migration_sql(),
                ]
            )]
        );
    }

    // #1710: the observer runtime's own tables. The change log it reads belongs to the
    // application (`fraiseql setup` installs it), so it is checked at start, not created.
    #[cfg(feature = "observers")]
    {
        let mut schema = CompiledSchema::new();
        schema.observers_config = Some(fraiseql_core::schema::ObserversConfig {
            enabled: true,
            ..Default::default()
        });
        let server = server_over(schema).await;
        assert_eq!(
            planned(&server),
            vec![(
                "observers",
                vec![
                    fraiseql_observers::migrations::observer_management_sql(),
                    fraiseql_observers::migrations::observer_dispatch_sql(),
                    fraiseql_observers::checkpoint::migration_sql(),
                ]
            )]
        );
    }

    #[cfg(feature = "sources")]
    {
        let mut schema = CompiledSchema::new();
        schema.sources = vec![
            serde_json::from_value(serde_json::json!({
                "name": "orders", "schedule": "*/5 * * * *", "function": "pullOrders"
            }))
            .unwrap(),
        ];
        assert_eq!(
            planned(&server_over(schema).await),
            vec![
                ("source cursor", vec![fraiseql_observers::migrations::source_cursor_sql()]),
                (
                    "source window state",
                    vec![fraiseql_functions::migrations::cron_migration_sql()]
                ),
            ]
        );
    }

    #[cfg(feature = "functions-runtime")]
    {
        let functions: crate::schema::loader::FunctionsConfig =
            serde_json::from_value(serde_json::json!({
                "module_dir": "functions",
                "definitions": [
                    { "name": "nightly", "trigger": "cron:0 3 * * *", "runtime": "Wasm" }
                ]
            }))
            .unwrap();
        let server = server_over(crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions),
        })
        .await;
        assert_eq!(
            planned(&server),
            vec![("cron state", vec![fraiseql_functions::migrations::cron_migration_sql()])]
        );
    }

    #[cfg(feature = "cdc-outbound")]
    {
        let mut server = server_over(CompiledSchema::new()).await;
        server.config.cdc_outbound = Some(crate::server_config::CdcOutboundConfig::default());
        assert_eq!(
            planned(&server),
            vec![("cdc outbound", vec![fraiseql_cdc_sinks::outbox_sink_state_migration_sql()])]
        );
    }
}

/// #1628: a function triggered after a write or a captured change needs the dispatch ledger,
/// and the server still knows it once the functions runtime has taken its section (the first
/// thing `prepare_functions_runtime` does): the boot provisions the ledger, and the sweep
/// starts, after that step ran.
#[cfg(feature = "functions-runtime")]
#[tokio::test]
async fn an_after_write_function_provisions_the_dispatch_ledger_and_keeps_it_after_the_runtime_loads()
 {
    for trigger in ["after:mutation:Order", "after:capture:Order"] {
        let modules = tempfile::tempdir().unwrap();
        std::fs::write(modules.path().join("onOrder.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let functions: crate::schema::loader::FunctionsConfig =
            serde_json::from_value(serde_json::json!({
                "module_dir": modules.path(),
                "definitions": [{ "name": "onOrder", "trigger": trigger, "runtime": "Wasm" }]
            }))
            .unwrap();
        let mut server = server_over(crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions),
        })
        .await;
        let ledger = (
            "function dispatch ledger (_fraiseql_function_dispatch)",
            vec![fraiseql_core::db::FUNCTION_DISPATCH_LEDGER_DDL],
        );
        assert_eq!(planned(&server), vec![ledger.clone()], "{trigger}");

        let taken = server.functions_config.take();
        assert!(taken.is_some(), "{trigger}: the section was there to take");

        assert!(server.records_function_dispatches(), "{trigger}: the sweep still starts");
        assert_eq!(planned(&server), vec![ledger], "{trigger}: still provisioned");
    }
}

/// #1628: no `after:` function, no ledger: a deployment that never dispatches after a write
/// boots without the table and starts no sweep. A server without a database records nothing.
#[cfg(feature = "functions-runtime")]
#[tokio::test]
async fn without_an_after_write_function_or_a_database_nothing_is_recorded() {
    let functions = |trigger: &str| -> crate::schema::loader::FunctionsConfig {
        serde_json::from_value(serde_json::json!({
            "module_dir": "functions",
            "definitions": [{ "name": "f", "trigger": trigger, "runtime": "Wasm" }]
        }))
        .unwrap()
    };
    for trigger in ["cron:0 3 * * *", "before:mutation:Order"] {
        let server = server_over(crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions(trigger)),
        })
        .await;
        assert!(!server.records_function_dispatches(), "{trigger}");
        assert!(
            planned(&server).iter().all(|(_, scripts)| {
                !scripts.contains(&fraiseql_core::db::FUNCTION_DISPATCH_LEDGER_DDL)
            }),
            "{trigger}"
        );
    }
    let without_database = Box::pin(Server::new(
        ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        },
        crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions("after:mutation:Order")),
        },
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .unwrap();
    assert!(!without_database.records_function_dispatches());
}

/// A pool on `database` that never connects: told apart from another by the database it
/// names.
#[cfg(any(feature = "observers", feature = "secrets"))]
fn pool_on(database: &str) -> sqlx::PgPool {
    PgPoolOptions::new()
        .connect_lazy(&format!("postgres://fraiseql@127.0.0.1:1/{database}"))
        .unwrap()
}

/// The pool each step runs on, by step name.
#[cfg(all(feature = "observers", feature = "auth"))]
fn step_databases(server: &Server) -> std::collections::HashMap<&'static str, String> {
    server
        .provision_steps()
        .into_iter()
        .map(|step| {
            let database = step.pool.connect_options().get_database().unwrap_or("").to_string();
            (step.name, database)
        })
        .collect()
}

/// The observer runtime's tables go to the observer pool, the control tables to the control
/// pool, and everything else to the application pool. Swapping two at any read site moves a
/// step to another database.
#[cfg(all(feature = "observers", feature = "auth"))]
#[tokio::test]
async fn each_pool_backs_the_steps_of_its_own_role() {
    let mut schema = CompiledSchema::new();
    schema.observers_config = Some(fraiseql_core::schema::ObserversConfig {
        enabled: true,
        ..fraiseql_core::schema::ObserversConfig::default()
    });
    let config = ServerConfig {
        admin_token: Some("a".repeat(32)),
        cors_enabled: false,
        // A step on the application pool.
        session_state: Some(crate::server_config::SessionStateServerConfig {
            backend: "postgres".to_string(),
            ..crate::server_config::SessionStateServerConfig::default()
        }),
        ..ServerConfig::default()
    };
    let server = Box::pin(Server::new(
        config,
        schema,
        Arc::new(FailingAdapter::new()),
        crate::ServerPools::new(
            Some(crate::ApplicationPool::new(pool_on("application_db"))),
            Some(crate::ObserverPool::new(pool_on("observer_db"))),
        )
        .with_control(Some(crate::ControlPool::new(pool_on("control_db")))),
    ))
    .await
    .unwrap();

    let databases = step_databases(&server);
    assert_eq!(
        databases.get("observers").map(String::as_str),
        Some("observer_db"),
        "{databases:?}"
    );
    for control in ["admin-token", "RBAC"] {
        assert_eq!(
            databases.get(control).map(String::as_str),
            Some("control_db"),
            "step {control} runs on the control pool: {databases:?}"
        );
    }
    let application_steps: Vec<_> = databases
        .iter()
        .filter(|(name, _)| !["observers", "admin-token", "RBAC"].contains(*name))
        .collect();
    assert!(!application_steps.is_empty(), "{databases:?}");
    for (name, database) in application_steps {
        assert_eq!(database, "application_db", "step {name} runs on the application pool");
    }
}

/// One `Option<PgPool>` serves both roles, as every constructor took it before the
/// split.
#[cfg(feature = "observers")]
#[tokio::test]
async fn one_pool_given_to_a_constructor_serves_both_roles() {
    let pools = crate::ServerPools::from(Some(pool_on("shared_db")));
    let database = |pool: &sqlx::PgPool| pool.connect_options().get_database().map(str::to_string);
    assert_eq!(database(pools.application().unwrap().pool()).as_deref(), Some("shared_db"));
    assert_eq!(database(pools.observer().unwrap().pool()).as_deref(), Some("shared_db"));
    assert!(crate::ServerPools::from(None).application().is_none());
}

/// `[tenancy.runtime]` and `[tenancy.persistence]` on, with a secret prefix.
#[cfg(feature = "secrets")]
fn persistent_tenancy() -> ServerConfig {
    let mut config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    config.tenancy.runtime.enabled = true;
    config.tenancy.persistence = crate::server_config::TenancyPersistenceConfig {
        enabled: true,
        secret_ref_prefix: Some("fraiseql/tenants".to_string()),
        ..crate::server_config::TenancyPersistenceConfig::default()
    };
    config
}

/// #1637: the tenant registry's tables are created on the control pool, by one step, and
/// on no other pool.
#[cfg(feature = "secrets")]
#[tokio::test]
async fn the_tenant_registry_is_provisioned_on_the_control_pool() {
    let server = Box::pin(Server::new(
        persistent_tenancy(),
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        crate::ServerPools::new(Some(crate::ApplicationPool::new(pool_on("application_db"))), None)
            .with_control(Some(crate::ControlPool::new(pool_on("control_db")))),
    ))
    .await
    .unwrap();

    let registry: Vec<(&'static str, String)> = server
        .provision_steps()
        .into_iter()
        .filter(|step| step.scripts.contains(&crate::tenancy::pg_store::TENANT_REGISTRY_SCHEMA_SQL))
        .map(|step| {
            let database = step.pool.connect_options().get_database().unwrap_or("").to_string();
            (step.name, database)
        })
        .collect();
    assert_eq!(registry, [("tenant registry", "control_db".to_string())]);
}

/// #1637: kept tenants with no control pool refuse the construction, naming the section
/// that keeps them and the one that is missing.
#[cfg(feature = "secrets")]
#[tokio::test]
async fn kept_tenants_without_a_control_pool_are_refused_at_construction() {
    let error = Box::pin(Server::new(
        persistent_tenancy(),
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        crate::ServerPools::from(Some(unreachable_pool())),
    ))
    .await
    .err();
    assert!(error.is_some(), "construction must refuse");
    let message = error.map_or_else(String::new, |e| e.to_string());
    assert!(message.contains("[tenancy.persistence]"), "{message}");
    assert!(message.contains("[control.database]"), "{message}");
}
