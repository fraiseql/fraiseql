#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
//! Boot proof for the change-log + cascade composition (#665): a schema that turns on
//! `[observers]`, `[changelog] expose = true`, AND a `cascade = true` mutation together
//! compiles, and a server built from it the way the binary builds one boots and serves.
//!
//! `SchemaConverter::convert` runs the full compile pipeline (the #665 unblock),
//! `build_server` loads the combined compiled schema over PostgreSQL and mounts every
//! subsystem on it, and the always-on `/health` liveness probe confirms the process is
//! serving. The database is a fresh one holding only the change log `[observers]` reads,
//! as `fraiseql setup` installs it: the DB round-trip halves (cascade delivery,
//! `entityChangeLogs` pagination) run in the existing changelog/cascade suites.

mod common;

use fraiseql_cli::schema::{IntermediateSchema, converter::SchemaConverter};
use fraiseql_test_support::{
    boot_locks::fresh_database, changelog::entity_change_log_provision_sql,
};

use crate::common::server_harness::{TestServer, base_config};

/// SDK-shaped `schema.json` with all three features on at once. Observers must be enabled
/// or the converter rejects an exposed change-log.
const SDK_SCHEMA_CHANGELOG_PLUS_CASCADE: &str = r#"
{
  "version": "2.0.0",
  "types": [
    {
      "name": "Post",
      "fields": [
        {"name": "id", "type": "ID", "nullable": false},
        {"name": "title", "type": "String", "nullable": false}
      ],
      "sql_source": "v_post",
      "is_input": false
    }
  ],
  "queries": [],
  "mutations": [
    {
      "name": "createPost",
      "return_type": "Post",
      "cascade": true,
      "sql_source": "fn_create_post",
      "operation": "CREATE"
    }
  ],
  "subscriptions": [],
  "observers_config": {"enabled": true},
  "changelog_config": {"expose": true}
}
"#;

#[tokio::test]
async fn changelog_cascade_schema_loads_and_boots() {
    // Compile the combined surface (the #665 unblock — this returned Err before the fix).
    let intermediate: IntermediateSchema =
        serde_json::from_str(SDK_SCHEMA_CHANGELOG_PLUS_CASCADE).expect("parse SDK schema.json");
    let schema = SchemaConverter::convert(intermediate)
        .expect("#665: changelog + observers + cascade must compile together");

    // `build_server` (inside the harness) must load the combined compiled schema and
    // mount every subsystem without panicking: the "loads and boots" proof.
    let Some(database) = fresh_database("changelog_cascade").await else {
        return;
    };
    let pool = database.pool().await;
    // Reason: the change-log contract DDL, as `fraiseql setup` installs it.
    sqlx::raw_sql(sqlx::AssertSqlSafe(entity_change_log_provision_sql()))
        .execute(&pool)
        .await
        .expect("install the change log");
    pool.close().await;
    let server =
        Box::pin(TestServer::start_with_config(&database.url(), base_config(), schema)).await;
    let resp = reqwest::Client::new()
        .get(format!("{}/health", server.url))
        .send()
        .await
        .expect("GET /health");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::OK,
        "server must boot on the combined changelog+cascade schema and serve /health"
    );
}
