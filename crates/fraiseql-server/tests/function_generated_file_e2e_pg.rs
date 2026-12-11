//! A file a function generates for the user whose write triggered it is that user's to
//! download, and no one else's.
//!
//! A user calls a mutation; the `after:mutation` function it triggers renders a file and
//! stores it with `storage_put`. The function's storage acts as the caller whose write
//! triggered it, so the object is the caller's: they download it through the storage API,
//! another user is answered as for a key that does not exist, and an anonymous request is
//! refused. The function's own `run_as` identity, which its queries run under, never owns
//! the file. A function cannot name another owner: `storage_put` takes no owner, and an
//! `owner` option is refused.
//!
//! Driven on a booted server, over HTTP, with real `TypeScript` functions, against
//! PostgreSQL and the local storage backend.
//!
//! **Execution engine:** PostgreSQL · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns a scratch database, and boots one server with one V8 isolate, so
//! this file holds one booted test.
#![cfg(all(feature = "functions-runtime-deno", feature = "auth"))]
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics/skips are fine

mod common;

use std::{collections::HashMap, sync::Arc, time::Duration};

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::{db::postgres::PostgresAdapter, schema::CompiledSchema};
use fraiseql_server::{
    Server,
    server_config::{ServerConfig, StorageSectionConfig, build_storage_state},
};
use fraiseql_test_support::{issuer::TestIssuer, try_database_url};
use reqwest::{RequestBuilder, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;

const DB: &str = "fraiseql_function_generated_file";
const BUCKET: &str = "reports";
/// The user who asks for the report.
const ADA: &str = "u-ada";
/// Another user of the same deployment.
const BOB: &str = "u-bob";
/// The identity the functions' queries run under. It must never own the file.
const JOB: &str = "7d3e8f10-2a4b-4c5d-9e6f-1a2b3c4d5e6f";

fn schema() -> CompiledSchema {
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Report", "sql_source": "v_report", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "label", "type": "String", "nullable": false }]
        }],
        "queries": [{
            "name": "reports", "return_type": "Report", "returns_list": true, "nullable": false,
            "sql_source": "v_report", "arguments": []
        }],
        "mutations": [{
            "name": "requestReport", "return_type": "Report", "operation": "insert",
            "sql_source": "fn_request_report",
            "arguments": [{ "name": "label", "type": "String", "nullable": false }]
        }]
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    schema.build_indexes();
    schema
}

/// The document this suite serves loads, checked with no database.
///
/// The booted test needs a database before it builds the document, so without this one a
/// refusal of it would show only in a run that has one.
#[test]
fn the_document_loads_without_a_database() {
    let schema = schema();
    assert!(schema.mutations.iter().any(|m| m.name == "requestReport"));
}

const OBJECTS: &str = "
    CREATE TABLE tb_report (id uuid PRIMARY KEY, label text NOT NULL);
    CREATE VIEW v_report AS
        SELECT id, jsonb_build_object('id', id, 'label', label) AS data FROM tb_report;
    CREATE FUNCTION fn_request_report(p_label text) RETURNS TABLE(succeeded boolean,
        state_changed boolean, error_class text, status_detail text, http_status smallint,
        message text, entity_id uuid, entity_type text, entity jsonb, updated_fields text[],
        cascade jsonb, error_detail jsonb, metadata jsonb)
    LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
        INSERT INTO tb_report VALUES (v, p_label);
        RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
            jsonb_build_object('id', v, 'label', p_label), v, 'Report');
    END $$;";

/// Renders the report the write asked for and stores it.
const RENDER_REPORT: &str = r"const bytes = (s) => new Uint8Array(Array.from(s, (c) => c.charCodeAt(0)));
export default async (event) => {
  const label = event.new.label;
  await Deno.core.ops.fraiseql_storage_put(
    'reports', `exports/${label}.csv`, bytes(`report for ${label}`), 'text/csv');
  return { stored: true };
};
";

/// Tries to store a file owned by someone else, then stores what it was answered, as its
/// caller, where the test can read it.
const NAME_AN_OWNER: &str = r"const bytes = (s) => new Uint8Array(Array.from(s, (c) => c.charCodeAt(0)));
export default async (event) => {
  const label = event.new.label;
  let outcome;
  try {
    await Deno.core.ops.fraiseql_storage_put(
      'reports', `planted/${label}.csv`, bytes('planted'), 'text/csv', { owner: 'u-bob' });
    outcome = 'stored';
  } catch (e) {
    outcome = `refused: ${e.message ?? e}`;
  }
  await Deno.core.ops.fraiseql_storage_put(
    'reports', `outcome/${label}.txt`, bytes(outcome), 'text/plain');
  return { outcome };
};
";

/// A private local bucket: its read rule is the owner's, or the storage admin's.
fn storage(dir: &std::path::Path) -> HashMap<String, StorageSectionConfig> {
    HashMap::from([(
        BUCKET.to_string(),
        StorageSectionConfig {
            backend:             "local".to_string(),
            path:                Some(dir.to_string_lossy().into_owned()),
            bucket:              None,
            region:              None,
            endpoint:            None,
            project_id:          None,
            account_name:        None,
            access:              Some("private".to_string()),
            max_object_bytes:    Some(4096),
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
    )])
}

fn with_database(url: &str, db: &str) -> String {
    let (base, _old) = url.rsplit_once('/').expect("database URL has a path component");
    format!("{base}/{db}")
}

async fn scratch_pool(admin_url: &str) -> PgPool {
    let admin = PgPool::connect(admin_url).await.expect("connect to admin database");
    // Reason: test SQL: names and values this test defines.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {DB} WITH (FORCE)")))
        .execute(&admin)
        .await
        .expect("drop scratch database");
    // Reason: test SQL: names and values this test defines.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {DB}")))
        .execute(&admin)
        .await
        .expect("create scratch database");
    admin.close().await;
    PgPool::connect(&with_database(admin_url, DB))
        .await
        .expect("connect to scratch database")
}

/// Every stored object in the bucket: `(key, owner)`.
async fn objects(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT key, owner_id FROM _fraiseql_storage_objects WHERE bucket = $1 ORDER BY key",
    )
    .bind(BUCKET)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
}

/// One storage answer: status and body.
async fn answer(request: RequestBuilder) -> (StatusCode, String) {
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap_or_default())
}

#[tokio::test]
async fn a_generated_file_is_its_callers_to_download_and_no_one_elses() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let pool = scratch_pool(&url).await;
    let scratch_url = with_database(&url, DB);
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"))
        .execute(&pool)
        .await
        .unwrap();
    // Every mutation writes its change-log row in the same transaction.
    sqlx::raw_sql(include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(OBJECTS).execute(&pool).await.unwrap();

    let modules = tempfile::tempdir().unwrap();
    std::fs::write(modules.path().join("renderReport.ts"), RENDER_REPORT).unwrap();
    std::fs::write(modules.path().join("nameAnOwner.ts"), NAME_AN_OWNER).unwrap();
    // Each function runs its queries as the report job, a subject of its own: the file is
    // the caller's only if storage acts as the caller and not as this identity.
    let run_as = json!({ "roles": ["report_renderer"], "user_id": JOB });
    let functions = serde_json::from_value(json!({
        "module_dir": modules.path(),
        "definitions": [{
            "name": "renderReport", "trigger": "after:mutation:Report", "runtime": "Deno",
            "run_as": run_as
        }, {
            "name": "nameAnOwner", "trigger": "after:mutation:Report", "runtime": "Deno",
            "run_as": run_as
        }]
    }))
    .unwrap();

    let files = tempfile::tempdir().unwrap();
    let storage = storage(files.path());
    let storage_state = build_storage_state(&ServerConfig {
        database_url: scratch_url.clone(),
        storage: storage.clone(),
        ..ServerConfig::default()
    })
    .await
    .unwrap()
    .unwrap();
    let issuer = TestIssuer::start().await;
    let config = ServerConfig {
        cors_enabled: false,
        cache_enabled: false,
        database_url: scratch_url.clone(),
        auth: Some(common::test_issuer::oidc_config(&issuer, false)),
        storage,
        ..ServerConfig::default()
    };
    let adapter = Arc::new(PostgresAdapter::new(&scratch_url).await.expect("adapter"));
    let server = Box::pin(Server::new(config, schema(), adapter, Some(pool.clone())))
        .await
        .expect("server boots")
        .with_storage_state(storage_state)
        .with_functions_config(Some(functions));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let (_stop, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    let client = reqwest::Client::new();
    let mut serving = false;
    for _ in 0..100 {
        if client.get(format!("{base}/health")).send().await.is_ok() {
            serving = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(serving, "the server answers /health");

    let token = |sub: &str| issuer.mint(&issuer.claims().set("sub", sub));
    let (ada, bob) = (token(ADA), token(BOB));
    let object = |key: &str| format!("{base}/storage/v1/object/{BUCKET}/{key}");

    let written = client
        .post(format!("{base}/graphql"))
        .bearer_auth(&ada)
        .json(&json!({ "query": r#"mutation { requestReport(label: "q1") { id } }"# }))
        .send()
        .await
        .unwrap();
    let status = written.status();
    let body: Value = written.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "the request: {body}");
    assert!(body.get("errors").is_none(), "the request commits: {body}");

    // The functions run after the response: wait for both of their files.
    let mut stored = Vec::new();
    for _ in 0..150 {
        stored = objects(&pool).await;
        if stored.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Each file is the caller's, never the job's: and nothing was planted for anyone else.
    assert_eq!(
        stored,
        [
            ("exports/q1.csv".to_string(), Some(ADA.to_string())),
            ("outcome/q1.txt".to_string(), Some(ADA.to_string())),
        ],
        "the stored objects and their owners"
    );

    // The caller downloads the file their write generated.
    assert_eq!(
        answer(client.get(object("exports/q1.csv")).bearer_auth(&ada)).await,
        (StatusCode::OK, "report for q1".to_string()),
        "the caller downloads their file"
    );

    // Another user is answered exactly as for a key that does not exist.
    let theirs = answer(client.get(object("exports/q1.csv")).bearer_auth(&bob)).await;
    let missing = answer(client.get(object("exports/q9.csv")).bearer_auth(&bob)).await;
    assert_eq!(theirs.0, StatusCode::NOT_FOUND, "another user: {theirs:?}");
    assert_eq!(theirs, missing, "another user cannot tell the file from a missing one");

    // An anonymous request is refused, and reads nothing.
    let anonymous = answer(client.get(object("exports/q1.csv"))).await;
    assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "an anonymous request: {anonymous:?}");
    assert!(!anonymous.1.contains("report for q1"), "{anonymous:?}");

    // A function that names an owner is refused, naming the option.
    let (outcome_status, outcome) =
        answer(client.get(object("outcome/q1.txt")).bearer_auth(&ada)).await;
    assert_eq!(outcome_status, StatusCode::OK, "{outcome}");
    assert!(
        outcome.starts_with("refused:") && outcome.contains("unknown field `owner`"),
        "a function named an owner: {outcome}"
    );
}
