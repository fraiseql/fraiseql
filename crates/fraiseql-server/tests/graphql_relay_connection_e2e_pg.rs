//! A Relay connection answers exactly what its selection names, through the real `/graphql`
//! handler, on a document compiled by the real compiler.
//!
//! The connection is `PostConnection { edges, pageInfo, totalCount }`, each edge
//! `PostEdge { cursor, node }`. Every field is answered under its response key, in the order
//! the selection writes it, with `__typename`, aliases, fragments and `@skip` / `@include` at
//! every level of the connection, and nothing it does not select. A field the connection does
//! not declare (`nodes`, or a misspelt name) is refused, at any level of it, as on every
//! other type.
//!
//! Each response body is compared whole, as the text the handler sends, so a key that is
//! answered but not selected, or answered out of order, fails here.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** drops and recreates its own `p_relay_conn` schema → run
//! `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use axum::{Router, body::Body, routing::post};
use fraiseql_cli::commands::compile::{CompileOptions, compile_to_schema};
use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    runtime::{Executor, RuntimeConfig},
    schema::CompiledSchema,
};
use fraiseql_server::routes::graphql::{AppState, graphql_handler};
use fraiseql_test_support::try_database_url;
use http::{Request, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt as _;

const SCHEMA: &str = "p_relay_conn";

/// `Post` is a Relay type; `posts` its connection, over eight rows.
fn document() -> Value {
    json!({
        "types": [{
            "name": "Post", "relay": true, "sql_source": format!("{SCHEMA}.v_post"),
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "title", "type": "String", "nullable": false}
            ]
        }],
        "queries": [{
            "name": "posts", "return_type": "Post", "returns_list": true, "relay": true,
            "sql_source": format!("{SCHEMA}.v_post")
        }],
        "mutations": []
    })
}

/// Compile the document and load it the way a served artifact is loaded.
async fn compile() -> (CompiledSchema, TempDir) {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path().join("schema.json");
    std::fs::write(&path, document().to_string()).unwrap();
    let (compiled, _) = compile_to_schema(CompileOptions {
        skip_hash: true,
        ..CompileOptions::new(path.to_str().unwrap())
    })
    .await
    .expect("the authored document must compile");
    let mut schema = CompiledSchema::from_json(&compiled.schema.to_json().unwrap(), false)
        .expect("the compiler's own output must survive load");
    schema.build_indexes();
    (schema, temp_dir)
}

async fn seed(adapter: &PostgresAdapter) {
    for stmt in [
        format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
        format!("CREATE SCHEMA {SCHEMA}"),
        format!("CREATE TABLE {SCHEMA}.tb_post (pk_post bigint PRIMARY KEY, title text NOT NULL)"),
        format!("INSERT INTO {SCHEMA}.tb_post SELECT k, 'post ' || k FROM generate_series(1, 8) k"),
        format!(
            "CREATE VIEW {SCHEMA}.v_post AS SELECT pk_post, jsonb_build_object('pk_post', \
             pk_post, 'id', pk_post::text, 'title', title) AS data FROM {SCHEMA}.tb_post"
        ),
    ] {
        adapter.execute_raw_query(&stmt).await.unwrap();
    }
}

/// The router the server mounts at `/graphql`, over an executor built as the server builds
/// one for PostgreSQL (with relay pagination).
async fn setup() -> Option<(Router, TempDir)> {
    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed(&adapter).await;
    let (schema, temp_dir) = compile().await;
    let config = RuntimeConfig::from_compiled_schema(&schema).unwrap();
    let executor = Executor::with_config_and_relay(schema, Arc::new(adapter), config);
    let state = AppState::new(Arc::new(executor));
    Some((
        Router::new().route("/graphql", post(graphql_handler)).with_state(state),
        temp_dir,
    ))
}

/// The status and body text `/graphql` answers `query` with.
async fn post_graphql(router: &Router, query: &str) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/graphql")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "query": query }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// Each selection, and the whole body it is answered with.
#[tokio::test]
async fn a_connection_answers_exactly_what_it_selects() {
    let Some((router, _temp_dir)) = setup().await else {
        return;
    };
    for (query, expected) in [
        ("{ posts(first: 2) { totalCount } }", json!({"posts": {"totalCount": 8}})),
        (
            "{ posts(first: 2) { pageInfo { hasNextPage } } }",
            json!({"posts": {"pageInfo": {"hasNextPage": true}}}),
        ),
        (
            "{ posts(first: 2) { edges { cursor } } }",
            json!({"posts": {"edges": [{"cursor": "MQ=="}, {"cursor": "Mg=="}]}}),
        ),
        (
            "{ posts(first: 2) { edges { node { title } } } }",
            json!({"posts": {"edges": [{"node": {"title": "post 1"}}, {"node": {"title": "post 2"}}]}}),
        ),
        (
            "{ posts(first: 2) { __typename edges { __typename } pageInfo { __typename } } }",
            json!({"posts": {
                "__typename": "PostConnection",
                "edges": [{"__typename": "PostEdge"}, {"__typename": "PostEdge"}],
                "pageInfo": {"__typename": "PageInfo"}
            }}),
        ),
        (
            "{ p: posts(first: 2) { n: totalCount e: edges { c: cursor } \
             i: pageInfo { last: endCursor more: hasNextPage } } }",
            json!({"p": {
                "n": 8,
                "e": [{"c": "MQ=="}, {"c": "Mg=="}],
                "i": {"last": "Mg==", "more": true}
            }}),
        ),
        (
            "{ posts(first: 2) { pageInfo { endCursor startCursor hasPreviousPage } \
             totalCount } }",
            json!({"posts": {
                "pageInfo": {"endCursor": "Mg==", "startCursor": "MQ==", "hasPreviousPage": false},
                "totalCount": 8
            }}),
        ),
        (
            "{ posts(first: 2) { ... on PostConnection { totalCount } } }",
            json!({"posts": {"totalCount": 8}}),
        ),
        (
            "query { posts(first: 2) { ...Page } } fragment Page on PostConnection { \
             pageInfo { hasNextPage } }",
            json!({"posts": {"pageInfo": {"hasNextPage": true}}}),
        ),
        (
            "{ posts(first: 2) { totalCount pageInfo @skip(if: true) { hasNextPage } \
             edges @include(if: false) { cursor } } }",
            json!({"posts": {"totalCount": 8}}),
        ),
    ] {
        let (status, body) = post_graphql(&router, query).await;
        assert_eq!(status, StatusCode::OK, "{query}: {body}");
        assert_eq!(body, json!({ "data": expected }).to_string(), "{query}");
    }
}

/// A field the connection does not declare is refused at each level of it, with nothing
/// answered.
#[tokio::test]
async fn a_field_the_connection_does_not_declare_is_refused() {
    let Some((router, _temp_dir)) = setup().await else {
        return;
    };
    for (query, object, field) in [
        ("{ posts { nodes { title } } }", "PostConnection", "nodes"),
        ("{ posts { edgez } }", "PostConnection", "edgez"),
        ("{ posts { edges { curser } } }", "PostEdge", "curser"),
        ("{ posts { pageInfo { hasMore } } }", "PageInfo", "hasMore"),
        ("{ posts { edges { node { titel } } } }", "Post", "titel"),
    ] {
        let (_, body) = post_graphql(&router, query).await;
        let body: Value = serde_json::from_str(&body).unwrap();
        assert!(body.get("data").is_none_or(Value::is_null), "{query}: {body}");
        let message = body["errors"][0]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("Cannot query field '{field}' on type '{object}'.")),
            "{query}: {body}"
        );
    }
}

/// The suite's document compiles and loads with no database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    compile().await;
}
