//! A stored tenant restored at boot records its function dispatches, as one registered on a
//! running server does.
//!
//! With `[tenancy.persistence]`, a tenant registered on one boot is restored on the next,
//! through the checks and pool build a registration takes. A server whose writes record
//! their `after:mutation` dispatches creates each tenant's dispatch ledger before the tenant
//! serves, or the tenant's first triggering write fails on a missing table (on a database of
//! its own) or records into another schema's ledger (in schema mode).
//!
//! The tenant is registered on a server with no recorded function, so its registration
//! creates no ledger; the server then boots again with one, and restores it.
//!
//! **Execution engine:** PostgreSQL · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns a scratch database and its roles, boots two servers one after the
//! other.
#![cfg(all(feature = "functions-runtime-deno", feature = "secrets"))]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use std::{sync::Arc, time::Duration};

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::schema::CompiledSchema;
use fraiseql_server::{
    secrets_manager::{FileBackend, SecretsManager},
    server_config::{ServerConfig, TenancyPersistenceConfig},
};
use serde_json::{Value, json};

mod common;

const TENANT: &str = "restored";
const ADMIN_TOKEN: &str = "tenant-restore-dispatch-admin-token-0123456789";

/// Orders, written through `fn_create_order`, in schema-mode tenancy.
fn schema() -> CompiledSchema {
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Order", "sql_source": "v_order", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "label", "type": "String", "nullable": false }]
        }],
        "queries": [{
            "name": "orders", "return_type": "Order", "returns_list": true, "nullable": false,
            "sql_source": "v_order", "arguments": []
        }],
        "mutations": [{
            "name": "createOrder", "return_type": "Order", "operation": "insert",
            "sql_source": "fn_create_order",
            "arguments": [{ "name": "label", "type": "String", "nullable": false }]
        }],
        "security": { "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } }
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    schema.build_indexes();
    schema
}

/// The document this suite serves loads, checked with no database.
#[test]
fn the_document_loads_without_a_database() {
    let schema = schema();
    assert!(schema.mutations.iter().any(|m| m.name == "createOrder"));
}

/// The relations and write function of one schema.
fn objects(schema: &str) -> String {
    let row = "succeeded boolean, state_changed boolean, error_class text, status_detail text, \
               http_status smallint, message text, entity_id uuid, entity_type text, entity \
               jsonb, updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb";
    format!(
        "CREATE SCHEMA IF NOT EXISTS {schema};
         CREATE TABLE {schema}.tb_order (id uuid PRIMARY KEY, label text NOT NULL);
         CREATE VIEW {schema}.v_order AS
             SELECT id, jsonb_build_object('id', id, 'label', label) AS data FROM {schema}.tb_order;
         CREATE FUNCTION {schema}.fn_create_order(p_label text) RETURNS TABLE({row})
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO {schema}.tb_order VALUES (v, p_label);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'label', p_label), v, 'Order');
         END $$;"
    )
}

/// A function every order triggers. It does nothing: only its dispatch matters here.
const NOTE_ORDER: &str = r"export default async () => ({ noted: true });
";

/// Persistent tenancy on `db`, the tenant's secrets in `secrets_dir`.
fn config(db: &common::control::SeparatedDatabase) -> ServerConfig {
    let config = ServerConfig {
        cors_enabled: false,
        // A schema-mode tenancy refuses a response cache it cannot key by tenant.
        cache_enabled: false,
        admin_api_enabled: true,
        admin_token: Some(ADMIN_TOKEN.to_string()),
        ..ServerConfig::default()
    };
    let mut config = common::control::on(db, config);
    config.tenancy.runtime.enabled = true;
    config.tenancy.runtime.default_hosts = vec!["127.0.0.1".to_string()];
    config.tenancy.persistence = TenancyPersistenceConfig {
        enabled: true,
        secret_ref_prefix: Some("fraiseql/tenants".to_string()),
        ..TenancyPersistenceConfig::default()
    };
    config
}

struct Server {
    base:   String,
    client: reqwest::Client,
    stop:   tokio::sync::oneshot::Sender<()>,
    handle: tokio::task::JoinHandle<Result<(), fraiseql_server::ServerError>>,
}

impl Server {
    async fn boot(
        config: ServerConfig,
        functions: Option<Value>,
        secrets: Arc<SecretsManager>,
    ) -> Self {
        let mut server = Box::pin(fraiseql_server::build_server(
            config,
            fraiseql_server::Artifact {
                schema:    schema(),
                functions: functions.map(|f| serde_json::from_value(f).unwrap()),
            },
        ))
        .await
        .expect("server boots");
        server.set_secrets_manager(secrets);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let (stop, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            server
                .serve_on_listener(listener, async {
                    let _ = rx.await;
                })
                .await
        });
        let client = reqwest::Client::new();
        for _ in 0..100 {
            if client.get(format!("{base}/health")).send().await.is_ok() {
                return Self {
                    base,
                    client,
                    stop,
                    handle,
                };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the server does not answer /health");
    }

    async fn shutdown(self) {
        let _ = self.stop.send(());
        let _ = self.handle.await;
    }
}

/// Whether `relation` exists, as the superuser sees it.
async fn exists(db: &common::control::SeparatedDatabase, relation: &str) -> bool {
    let admin = db.admin_pool().await;
    let (found,): (bool,) = sqlx::query_as("SELECT to_regclass($1) IS NOT NULL")
        .bind(relation)
        .fetch_one(&admin)
        .await
        .unwrap();
    admin.close().await;
    found
}

#[tokio::test]
async fn a_tenant_restored_at_boot_gets_its_dispatch_ledger() {
    let Some(db) = common::control::database_or_skip("tenant_restore_dispatch").await else {
        return;
    };
    let pool = db.engine_pool().await;
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"))
        .execute(&pool)
        .await
        .unwrap();
    for schema in ["public".to_string(), format!("tenant_{TENANT}")] {
        // Reason: test SQL: names this test defines.
        sqlx::raw_sql(sqlx::AssertSqlSafe(objects(&schema)))
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;

    let secrets_dir = tempfile::tempdir().unwrap();
    let slot = secrets_dir.path().join("fraiseql/tenants").join(TENANT);
    std::fs::create_dir_all(&slot).unwrap();
    std::fs::write(slot.join("primary"), db.engine_url()).unwrap();
    let secrets = Arc::new(SecretsManager::new(Arc::new(FileBackend::new(secrets_dir.path()))));

    // No recorded function: the registration creates no ledger.
    let first = Server::boot(config(&db), None, secrets.clone()).await;
    let registered = first
        .client
        .put(format!("{}/api/v1/admin/tenants/{TENANT}", first.base))
        .bearer_auth(ADMIN_TOKEN)
        .json(&json!({
            "schema": serde_json::to_value(schema()).unwrap(),
            "connection_ref": { "secret_ref": format!("fraiseql/tenants/{TENANT}/primary") },
        }))
        .send()
        .await
        .unwrap();
    let status = registered.status();
    assert!(
        status.is_success(),
        "registration: {status} {}",
        registered.text().await.unwrap()
    );
    first.shutdown().await;
    let ledger = format!("tenant_{TENANT}._fraiseql_function_dispatch");
    assert!(!exists(&db, &ledger).await, "no recorded function yet, so no ledger");

    let modules = tempfile::tempdir().unwrap();
    std::fs::write(modules.path().join("noteOrder.ts"), NOTE_ORDER).unwrap();
    let functions = json!({
        "module_dir": modules.path(),
        "definitions": [{
            "name": "noteOrder", "trigger": "after:mutation:Order", "runtime": "Deno"
        }]
    });
    let second = Server::boot(config(&db), Some(functions), secrets).await;
    let restored = exists(&db, &ledger).await;
    second.shutdown().await;
    assert!(restored, "the restored tenant serves without its dispatch ledger");
}
