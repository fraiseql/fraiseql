//! Schema `fraiseql_control`: the tables that decide who the server lets in, owned by a
//! control role the engine's role cannot act as.
//!
//! Each test boots through `build_server` on a database of its own whose engine role owns
//! the database and whose control role logs in through `[control.database]`, then serves
//! on a local listener. A boot the separation check refuses ends the serve with the
//! refusal.
//!
//! Self-skips when no `DATABASE_URL` is set.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test creates and drops its own database and roles; it sets the
//! process environment, so run `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use fraiseql_core::schema::CompiledSchema;
use fraiseql_server::server_config::{
    ControlDatabaseConfig, ControlServerConfig, ServerConfig, StorageSectionConfig,
};
use fraiseql_test_support::separated::{SeparatedDatabase, separated_database};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

/// The variable `[control.database]` names in this suite.
const CONTROL_URL_ENV: &str = "FRAISEQL_TEST_CONTROL_DATABASE_URL";
const ADMIN_TOKEN: &str = "control-database-admin-token-at-least-32-chars";
const TENANT: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";

/// The tables a server with `admin_token` keeps in schema `fraiseql_control`.
const CONTROL_TABLES: [&str; 10] = [
    "_fraiseql_storage_policies",
    "fraiseql_permission_audit",
    "fraiseql_permissions",
    "fraiseql_revoked_tokens",
    "fraiseql_revoked_users",
    "fraiseql_role_permissions",
    "fraiseql_roles",
    "fraiseql_user_roles",
    "tb_admin_token",
    "tb_api_key",
];

/// PostgreSQL's SQLSTATE for a privilege the role does not hold.
const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// A schema that keeps its API keys and its token revocations in PostgreSQL, which puts
/// them in the control schema.
fn schema() -> CompiledSchema {
    serde_json::from_value(json!({
        "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
        "types": [],
        "queries": [],
        "mutations": [],
        "security": {
            "api_keys": { "enabled": true, "storage": "postgres" },
            "token_revocation": { "enabled": true, "backend": "postgres" },
        },
    }))
    .unwrap()
}

/// A schema that keeps nothing in the control schema.
fn bare_schema() -> CompiledSchema {
    let mut schema = schema();
    schema.security = None;
    schema
}

#[test]
fn the_document_loads_without_a_database() {
    let security = schema().security.unwrap();
    assert!(security.api_keys.is_some_and(|k| k.storage == "postgres"));
    assert!(security.token_revocation.is_some_and(|r| r.backend == "postgres"));
    assert!(bare_schema().security.is_none());
}

/// A server with an admin token and local object storage on `db`, its control tables
/// reached as `control_url`.
fn config(db: &SeparatedDatabase, control_url: &str) -> ServerConfig {
    // The suite runs single-threaded, and every test sets the variable it reads.
    std::env::set_var(CONTROL_URL_ENV, control_url);
    ServerConfig {
        cors_enabled: false,
        database_url: db.engine_url(),
        admin_token: Some(ADMIN_TOKEN.to_string()),
        storage: local_storage(),
        control: ControlServerConfig {
            database: Some(ControlDatabaseConfig::new(CONTROL_URL_ENV)),
        },
        ..ServerConfig::default()
    }
}

/// A server on the binary's boot path, serving on a local port.
struct Rig {
    base:   String,
    client: reqwest::Client,
    stop:   tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), fraiseql_server::ServerError>>,
}

impl Rig {
    /// Build and serve `config`; `Err` carries the refusal of a boot that does not serve.
    async fn boot(config: ServerConfig) -> Result<Self, String> {
        Box::pin(Self::boot_over(config, schema())).await
    }

    /// [`Self::boot`], serving `schema`.
    async fn boot_over(config: ServerConfig, schema: CompiledSchema) -> Result<Self, String> {
        let server = Box::pin(fraiseql_server::build_server(config, schema.into()))
            .await
            .map_err(|e| format!("{e:#}"))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            server
                .serve_on_listener(listener, async {
                    let _ = rx.await;
                })
                .await
        });
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();
        for _ in 0..200 {
            if handle.is_finished() {
                return Err(match handle.await.unwrap() {
                    Err(e) => e.to_string(),
                    Ok(()) => "the server stopped without an error".to_string(),
                });
            }
            if client.get(format!("{base}/health")).send().await.is_ok() {
                return Ok(Self {
                    base,
                    client,
                    stop,
                    handle,
                });
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the server neither served nor stopped");
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let response = self
            .client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(ADMIN_TOKEN)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.handle.await;
    }
}

async fn separated_or_skip(tag: &str) -> Option<SeparatedDatabase> {
    let db = separated_database(tag).await;
    if db.is_none() {
        eprintln!("skipping {tag}: DATABASE_URL not set");
    }
    db
}

/// Boot a server on `db` that creates its control tables, then stop it.
async fn provision(db: &SeparatedDatabase) {
    Rig::boot(config(db, &db.control_url())).await.unwrap().shutdown().await;
}

/// The SQLSTATE of `sql` run as the engine role on `db`, or `None` when it succeeds.
async fn as_engine(db: &SeparatedDatabase, sql: &str) -> Option<String> {
    let pool = db.engine_pool().await;
    // Reason: test SQL built from the names this suite defines.
    let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string())).execute(&pool).await;
    pool.close().await;
    result.err().map(|e| {
        e.as_database_error()
            .and_then(|d| d.code())
            .map_or_else(|| e.to_string(), |code| code.into_owned())
    })
}

#[tokio::test]
async fn the_control_tables_are_the_control_roles_and_serve_the_admin_api() {
    let Some(db) = separated_or_skip("ctl_serves").await else {
        return;
    };
    let rig = Rig::boot(config(&db, &db.control_url())).await.unwrap();
    let (status, body) = rig
        .call(Method::POST, "/api/admin-tokens", json!({ "tenant_id": TENANT }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "the platform mints a tenant admin token: {body}");
    let (status, body) = rig
        .call(Method::POST, "/api/roles", json!({ "name": "editor", "permissions": [] }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "the RBAC API writes a role: {body}");
    let (status, body) = rig
        .call(Method::POST, "/api/v1/admin/api-keys", json!({ "name": "ci", "scopes": [] }))
        .await;
    assert_eq!(status, StatusCode::CREATED, "the platform mints an API key: {body}");
    rig.shutdown().await;

    let admin = db.admin_pool().await;
    let owned: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'fraiseql_control' AND c.relkind = 'r' \
         ORDER BY c.relname::text COLLATE \"C\"",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    admin.close().await;
    let names: Vec<&str> = owned.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, CONTROL_TABLES, "the control tables, all in schema fraiseql_control");
    for (table, owner) in &owned {
        assert_eq!(owner, db.control_role(), "{table} belongs to the control role");
    }
}

/// Every statement the engine's role could write a control table with is refused, and so
/// is reading one.
#[tokio::test]
async fn the_engine_role_can_neither_read_nor_write_a_control_table() {
    let Some(db) = separated_or_skip("ctl_engine_dml").await else {
        return;
    };
    provision(&db).await;
    let mut allowed = Vec::new();
    for table in CONTROL_TABLES {
        let qualified = format!("fraiseql_control.{table}");
        for sql in [
            format!("SELECT * FROM {qualified}"),
            format!("INSERT INTO {qualified} DEFAULT VALUES"),
            format!("UPDATE {qualified} SET {} = {0}", first_column(&db, table).await),
            format!("DELETE FROM {qualified}"),
            format!("TRUNCATE {qualified}"),
        ] {
            match as_engine(&db, &sql).await {
                Some(code) if code == INSUFFICIENT_PRIVILEGE => {},
                other => allowed.push(format!("{sql}: {other:?}")),
            }
        }
    }
    assert!(
        allowed.is_empty(),
        "the engine's role reached a control table:\n{}",
        allowed.join("\n")
    );
}

/// A column of `table`, for an `UPDATE` that names one.
async fn first_column(db: &SeparatedDatabase, table: &str) -> String {
    let admin = db.admin_pool().await;
    let column: String = sqlx::query_scalar(
        "SELECT attname::text FROM pg_attribute \
         WHERE attrelid = ('fraiseql_control.' || $1)::regclass AND attnum = 1",
    )
    .bind(table)
    .fetch_one(&admin)
    .await
    .unwrap();
    admin.close().await;
    column
}

#[tokio::test]
async fn one_role_for_both_pools_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_one_role").await else {
        return;
    };
    let refusal = Rig::boot(config(&db, &db.engine_url())).await.err().unwrap();
    assert!(refusal.contains("the role database_url connects as"), "{refusal}");
}

#[tokio::test]
async fn a_grant_to_the_engine_on_a_control_table_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_grant").await else {
        return;
    };
    provision(&db).await;
    let control = db.control_pool().await;
    // Reason: test SQL built from the role name the harness created.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "GRANT USAGE ON SCHEMA fraiseql_control TO {engine}; \
         GRANT INSERT ON fraiseql_control.fraiseql_user_roles TO {engine}",
        engine = db.engine_role()
    )))
    .execute(&control)
    .await
    .unwrap();
    control.close().await;
    let refusal = Rig::boot(config(&db, &db.control_url())).await.err().unwrap();
    assert!(refusal.contains("USAGE on schema `fraiseql_control`"), "{refusal}");
    assert!(
        refusal.contains("INSERT on `fraiseql_control.fraiseql_user_roles`"),
        "every path is named, not only the first: {refusal}"
    );
}

#[tokio::test]
async fn an_engine_that_can_become_the_control_role_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_member").await else {
        return;
    };
    let admin = db.admin_pool().await;
    // Reason: test SQL built from the role names the harness created.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "GRANT {} TO {}",
        db.control_role(),
        db.engine_role()
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
    let refusal = Rig::boot(config(&db, &db.control_url())).await.err().unwrap();
    assert!(refusal.contains("is a member of"), "{refusal}");
}

#[tokio::test]
async fn an_admin_token_without_a_control_database_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_missing").await else {
        return;
    };
    let refusal = Rig::boot(ServerConfig {
        control: ControlServerConfig::default(),
        ..config(&db, &db.control_url())
    })
    .await
    .err()
    .unwrap();
    assert!(refusal.contains("admin_token"), "{refusal}");
    assert!(refusal.contains("[control.database]"), "{refusal}");
}

/// API keys kept in PostgreSQL, with no admin token, need the control role all the same:
/// every request reads them.
#[tokio::test]
async fn postgres_api_keys_without_a_control_database_refuse_the_boot() {
    let Some(db) = separated_or_skip("ctl_keys_missing").await else {
        return;
    };
    let refusal = Rig::boot(ServerConfig {
        cors_enabled: false,
        database_url: db.engine_url(),
        ..ServerConfig::default()
    })
    .await
    .err()
    .unwrap();
    assert!(refusal.contains("[security.api_keys] storage = \"postgres\""), "{refusal}");
    assert!(refusal.contains("[control.database]"), "{refusal}");
}

/// A local `[storage.files]` section, under a directory of this process's own.
fn local_storage() -> std::collections::HashMap<String, StorageSectionConfig> {
    let dir = std::env::temp_dir().join(format!("fq_ctl_storage_{}", std::process::id()));
    serde_json::from_value(json!({
        "files": { "backend": "local", "path": dir.to_string_lossy() },
    }))
    .unwrap()
}

/// Object storage alone needs the control role: its stored bucket policies decide who may
/// read and write.
#[tokio::test]
async fn storage_without_a_control_database_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_storage_missing").await else {
        return;
    };
    let refusal = Rig::boot_over(
        ServerConfig {
            cors_enabled: false,
            database_url: db.engine_url(),
            storage: local_storage(),
            ..ServerConfig::default()
        },
        bare_schema(),
    )
    .await
    .err()
    .unwrap();
    assert!(refusal.contains("[storage.<name>]"), "{refusal}");
    assert!(refusal.contains("[control.database]"), "{refusal}");
}

/// Token revocations kept in PostgreSQL, alone, need the control role: every request
/// checks them.
#[tokio::test]
async fn postgres_revocation_without_a_control_database_refuses_the_boot() {
    let Some(db) = separated_or_skip("ctl_revocation_missing").await else {
        return;
    };
    let mut schema = bare_schema();
    schema.security = schema_with_only_revocation();
    let refusal = Rig::boot_over(
        ServerConfig {
            cors_enabled: false,
            database_url: db.engine_url(),
            ..ServerConfig::default()
        },
        schema,
    )
    .await
    .err()
    .unwrap();
    assert!(
        refusal.contains("[security.token_revocation] backend = \"postgres\""),
        "{refusal}"
    );
    assert!(refusal.contains("[control.database]"), "{refusal}");
}

/// `[security]` with Postgres token revocation and nothing else.
fn schema_with_only_revocation() -> Option<fraiseql_core::schema::SecurityConfig> {
    let mut security = schema().security.unwrap();
    security.api_keys = None;
    Some(security)
}

/// A deployment that keeps nothing in schema `fraiseql_control` boots as it always has: no
/// control role, no `[control.database]`, and an engine that may be the superuser. Nothing
/// creates the schema.
#[tokio::test]
async fn a_server_with_no_control_store_boots_without_a_control_role() {
    let Some(db) = separated_or_skip("ctl_no_store").await else {
        return;
    };
    let rig = Rig::boot_over(
        ServerConfig {
            cors_enabled: false,
            database_url: db.admin_url(),
            ..ServerConfig::default()
        },
        bare_schema(),
    )
    .await
    .expect("a server with no control store boots on a superuser engine");
    let health = rig.client.get(format!("{}/health", rig.base)).send().await.unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    rig.shutdown().await;

    let admin = db.admin_pool().await;
    let schema: Option<String> =
        sqlx::query_scalar("SELECT to_regnamespace('fraiseql_control')::text")
            .fetch_one(&admin)
            .await
            .unwrap();
    admin.close().await;
    assert_eq!(schema, None, "a server with no control store created schema fraiseql_control");
}
