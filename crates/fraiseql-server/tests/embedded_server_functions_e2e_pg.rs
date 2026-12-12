//! A server embedded in another program serves what its artifact declares, functions included.
//!
//! The artifact here is written by the real compiler: a `createOrder` mutation and a
//! `before:mutation` function that refuses it. An embedder builds a server from that file and
//! posts the mutation over HTTP. The function's refusal is the answer, and no order is written.
//! A server built without the functions runtime would run the write instead.
//!
//! **Execution engine:** PostgreSQL · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns a scratch database, and boots one server holding a V8 isolate:
//! one booted test per file.
#![cfg(feature = "functions-runtime-deno")]
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use std::{path::Path, sync::Arc, time::Duration};

use fraiseql_cli::schema::{
    ConvertOptions, SchemaConverter,
    intermediate::{IntermediateFunctionsConfig, IntermediateSchema},
};
use fraiseql_core::{db::postgres::PostgresAdapter, schema::CompiledSchema};
use fraiseql_server::{Server, schema::loader::CompiledSchemaLoader, server_config::ServerConfig};
use fraiseql_test_support::try_database_url;
use serde_json::{Value, json};
use sqlx::PgPool;

const DB: &str = "fraiseql_embedded_functions";

/// What the function answers instead of letting the write through.
const REFUSAL: &str = "orders are closed for the day";

/// Compile a project declaring `createOrder` and a `before:mutation` function refusing it, and
/// write the artifact to `dir/schema.compiled.json`.
fn compile_artifact(dir: &Path) -> std::path::PathBuf {
    let modules = dir.join("functions");
    std::fs::create_dir(&modules).unwrap();
    std::fs::write(
        modules.join("closed.ts"),
        format!("export default async () => ({{ abort: {REFUSAL:?} }});\n"),
    )
    .unwrap();
    let mut intermediate: IntermediateSchema = serde_json::from_value(json!({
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
        "functions": [{
            "name": "closed", "trigger": "before:mutation:createOrder", "runtime": "Deno"
        }]
    }))
    .unwrap();
    intermediate.functions_config = Some(IntermediateFunctionsConfig {
        module_dir: Some(modules),
        ..IntermediateFunctionsConfig::default()
    });
    let artifact =
        SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default()).unwrap();
    assert!(artifact.functions.is_some(), "the compiler wrote a functions section");
    let path = dir.join("schema.compiled.json");
    std::fs::write(&path, artifact.to_json_value().unwrap().to_string()).unwrap();
    path
}

/// The artifact this suite serves loads, checked with no database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = CompiledSchemaLoader::new(compile_artifact(dir.path()))
        .load_extended()
        .await
        .unwrap();
    assert!(loaded.functions.is_some(), "the loaded artifact carries its functions");
}

/// Build a server from the artifact at `path` the way an embedding program does.
async fn embed(path: &Path, database_url: &str) -> Server {
    let config = ServerConfig {
        cors_enabled: false,
        database_url: database_url.to_string(),
        ..ServerConfig::default()
    };
    let schema = CompiledSchema::from_json(&std::fs::read_to_string(path).unwrap(), false).unwrap();
    let adapter = Arc::new(PostgresAdapter::new(database_url).await.unwrap());
    Box::pin(Server::new(config, schema, adapter, None))
        .await
        .expect("the embedded server builds")
}

fn with_database(url: &str, db: &str) -> String {
    let (base, _old) = url.rsplit_once('/').expect("database URL has a path component");
    format!("{base}/{db}")
}

/// A fresh scratch database holding the order table, its view and its write function.
async fn scratch_pool(admin_url: &str) -> PgPool {
    let admin = PgPool::connect(admin_url).await.expect("connect to admin database");
    // One statement each: `DROP DATABASE` refuses to run in a transaction block.
    for statement in [
        format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)"),
        format!("CREATE DATABASE {DB}"),
    ] {
        // Reason: test SQL built from names this test defines.
        sqlx::raw_sql(sqlx::AssertSqlSafe(statement)).execute(&admin).await.unwrap();
    }
    admin.close().await;
    let pool = PgPool::connect(&with_database(admin_url, DB)).await.unwrap();
    for helper in [
        include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"),
        include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"),
    ] {
        sqlx::raw_sql(helper).execute(&pool).await.unwrap();
    }
    sqlx::raw_sql(
        "CREATE TABLE tb_order (id uuid PRIMARY KEY, label text NOT NULL);
         CREATE VIEW v_order AS SELECT id, jsonb_build_object('id', id, 'label', label) AS data
             FROM tb_order;
         CREATE FUNCTION fn_create_order(p text) RETURNS TABLE(succeeded boolean,
             state_changed boolean, error_class text, status_detail text, http_status smallint,
             message text, entity_id uuid, entity_type text, entity jsonb,
             updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb)
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO tb_order VALUES (v, p);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'label', p), v, 'Order');
         END $$;",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

#[tokio::test]
async fn an_embedded_server_runs_the_before_mutation_function_its_artifact_declares() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let pool = scratch_pool(&url).await;
    let dir = tempfile::tempdir().unwrap();
    let server = embed(&compile_artifact(dir.path()), &with_database(&url, DB)).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = stopped.await;
            })
            .await
    });
    let client = reqwest::Client::new();
    let mut up = false;
    for _ in 0..100 {
        if client.get(format!("{base}/health")).send().await.is_ok() {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "the embedded server answers /health");

    let answer: Value = client
        .post(format!("{base}/graphql"))
        .json(&json!({ "query": r#"mutation { createOrder(label: "A-1") { id } }"# }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _ = stop.send(());
    let _ = serving.await;
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM tb_order")
        .fetch_one(&pool)
        .await
        .unwrap();

    let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(REFUSAL),
        "the function declared before createOrder answers the write: {answer}"
    );
    assert_eq!(written, 0, "the refused order is not written");
}
