//! Federation integration tests — FraiseQL as a real Apollo Federation subgraph.
//!
//! These tests exercise the full HTTP stack. The in-process tests (SDL, `_entities` by
//! id) start a live FraiseQL server via `TestServer` against the harness Postgres
//! (`DATABASE_URL`, gated by `FEDERATION_TESTS`). The service-backed tests drive an
//! Apollo Router (`ROUTER_URL`) and two FraiseQL subgraphs (`SUBGRAPH_A_URL` /
//! `SUBGRAPH_B_URL`) that the Dagger `federation` suite provisions as bound services;
//! each skips cleanly when its env var is unset.
//!
//! ```sh
//! dagger call test-integration --suite=federation
//! ```
//!
//! **Execution engine:** real FraiseQL executor
//! **Infrastructure:** PostgreSQL + Apollo Router
//! **Parallelism:** safe

#![allow(clippy::print_stdout, clippy::print_stderr)] // Reason: CLI / test / example / bench code prints to stdout/stderr by design
mod common;

use fraiseql_core::schema::CompiledSchema;
use fraiseql_server::server_config::ServerConfig;
use fraiseql_test_support::boot_locks::fresh_database;
use reqwest::Client;
use serde_json::{Value, json};

use crate::common::server_harness::{TestServer, base_config};

/// Read an env var, returning `None` (so the caller skips) when unset or blank.
fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// POST a GraphQL body to `{base}/graphql` and parse the JSON response.
async fn post_gql(http: &Client, base: &str, body: Value) -> Value {
    http.post(format!("{base}/graphql"))
        .json(&body)
        .send()
        .await
        .expect("graphql request failed")
        .json::<Value>()
        .await
        .expect("json parse failed")
}

/// The environment variable the federation fixtures' `gateway` service account reads its
/// secret from.
const GATEWAY_SECRET_ENV: &str = "FRAISEQL_FEDERATION_GATEWAY_SECRET";

/// POST `{ _service { sdl } }` to `{base}/graphql` as a gateway does: presenting its service
/// account's secret on `x-api-key`.
async fn gateway_sdl(http: &Client, base: &str, secret: &str) -> Value {
    http.post(format!("{base}/graphql"))
        .header("x-api-key", secret)
        .json(&json!({"query": "{ _service { sdl } }"}))
        .send()
        .await
        .expect("graphql request failed")
        .json::<Value>()
        .await
        .expect("json parse failed")
}

// ─── Schema helpers ─────────────────────────────────────────────────────────

/// Compiled schema representing a federation-enabled `User` subgraph (id, name).
///
/// Shared with the Dagger `federation` suite's subgraph-A service via the same
/// fixture file, so the in-process test and the bound subgraph run identical schemas.
fn user_schema_with_federation() -> CompiledSchema {
    let json = include_str!("fixtures/federation/schema_users.json");
    CompiledSchema::from_json(json, false).expect("test schema must be valid")
}

// ─── #507 fast guards: _entities backing-source derivation ───────────────────
// These need neither Postgres nor HTTP (no env gate), so the fast `test` leg
// catches a mis-derived federation backing source — the regression class that
// otherwise surfaces only in the slow, service-backed integration leg below.

/// Subgraph A *owns* User: its relation rides on the `user(id)` query reading the
/// `v_user` jsonb-`data` view, so the `_entities` resolver is query-sourced.
#[test]
fn users_subgraph_sources_owned_entity_from_query() {
    let schema = user_schema_with_federation();
    let sources = schema.entity_sources();
    let user = sources.get("User").expect("owned User sourced from its backing query");
    assert_eq!(user.relation, "v_user");
    assert_eq!(user.jsonb_column.as_deref(), Some("data"));
}

/// Subgraph B *extends* User with no backing query, so the `_entities` resolver
/// sources its relation from the type-level `sql_source` (#507). The `user` table
/// is flat-column (no `data`), so the explicit empty `jsonb_column` selects flat
/// mode: the resolver SELECTs bare columns and `quote_relation` quotes the bare
/// identifier (a pre-quoted `sql_source` would be rejected as unsafe).
#[test]
fn reviews_subgraph_sources_extends_entity_from_type_level_sql_source() {
    let json = include_str!("fixtures/federation/schema_reviews.json");
    let schema = CompiledSchema::from_json(json, false).expect("reviews schema must be valid");
    let sources = schema.entity_sources();
    let user = sources.get("User").expect("extends User sourced from type-level sql_source");
    assert_eq!(user.relation, "user", "unquoted identifier; quote_relation adds the quotes");
    assert!(
        user.jsonb_column.is_none(),
        "flat-column extends entity: empty jsonb_column → flat projection, got {:?}",
        user.jsonb_column
    );
}

// ─── PostgreSQL helpers ──────────────────────────────────────────────────────

async fn setup_users_table(db_url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(db_url, tokio_postgres::NoTls)
        .await
        .expect("connect to harness postgres");
    tokio::spawn(async move { conn.await.ok() });

    client
        .batch_execute(
            r#"CREATE TABLE IF NOT EXISTS "user" (
               id TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               __typename TEXT DEFAULT 'User'
            );"#,
        )
        .await
        .expect("create user table");

    client
}

// ─── Test 1: _service { sdl } ────────────────────────────────────────────────

/// `_service { sdl }` returns SDL with proper inline `@key` directives.
///
/// Built on a database of its own, which the SDL never reads. The server serves the SDL to anyone
/// (`service_sdl_require_auth = false`): this test asks as a gateway with no credential would.
#[tokio::test]
async fn service_sdl_contains_federation_directives() {
    let schema = user_schema_with_federation();
    // #1427: what `fraiseql federation sdl` prints from the same artifact.
    let offline = schema.federation_service_sdl().expect("a federated schema renders its SDL");
    let config = ServerConfig {
        service_sdl_require_auth: Some(false),
        ..base_config()
    };
    let Some(server) =
        Box::pin(TestServer::on_database(fresh_database("federation_sdl").await, config, schema))
            .await
    else {
        return;
    };

    let client = Client::new();
    let resp = client
        .post(format!("{}/graphql", server.url))
        .json(&json!({"query": "{ _service { sdl } }"}))
        .send()
        .await
        .expect("request failed")
        .json::<Value>()
        .await
        .expect("json parse failed");

    assert!(resp["errors"].is_null(), "unexpected errors: {}", resp["errors"]);

    let sdl = resp["data"]["_service"]["sdl"].as_str().expect("_service.sdl must be a string");

    assert!(
        sdl.contains("@key(fields: \"id\")"),
        "SDL must contain inline @key directive, got:\n{sdl}"
    );
    assert!(sdl.contains("type User"), "SDL must define User type");
    assert!(sdl.contains("_entities"), "SDL must declare _entities query");
    assert!(sdl.contains("_service"), "SDL must declare _service query");
    assert!(!sdl.contains("# @key"), "SDL must not contain commented @key: {sdl}");
    assert_eq!(sdl, offline, "the HTTP `_service` serves exactly the offline rendering");
}

/// #1717: a server left at the default refuses the SDL to a caller with no credential,
/// through the whole HTTP stack.
#[tokio::test]
async fn the_service_sdl_is_refused_to_an_anonymous_caller_by_default() {
    let Some(server) = Box::pin(TestServer::on_database(
        fresh_database("federation_sdl_default").await,
        base_config(),
        user_schema_with_federation(),
    ))
    .await
    else {
        return;
    };

    let resp =
        post_gql(&Client::new(), &server.url, json!({"query": "{ _service { sdl } }"})).await;

    assert!(resp["data"]["_service"]["sdl"].is_null(), "the SDL was served: {resp}");
    let message = resp["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("requires authentication"), "{resp}");
}

/// A gateway composing the subgraph authenticates as its service account on `x-api-key` and
/// is served the SDL a server left at the default refuses to an anonymous caller.
#[tokio::test]
async fn a_gateway_presenting_its_service_account_is_served_the_sdl() {
    const SECRET: &str = "in-process-gateway";
    Box::pin(temp_env::async_with_vars([(GATEWAY_SECRET_ENV, Some(SECRET))], async {
        let schema = user_schema_with_federation();
        let offline = schema.federation_service_sdl().expect("a federated schema renders its SDL");
        let Some(server) = Box::pin(TestServer::on_database(
            fresh_database("federation_gateway").await,
            base_config(),
            schema,
        ))
        .await
        else {
            return;
        };
        let http = Client::new();

        let anonymous =
            post_gql(&http, &server.url, json!({"query": "{ _service { sdl } }"})).await;
        assert!(
            anonymous["data"]["_service"]["sdl"].is_null(),
            "served anonymously: {anonymous}"
        );

        let wrong = gateway_sdl(&http, &server.url, "not-the-secret").await;
        assert!(wrong["data"]["_service"]["sdl"].is_null(), "served on a wrong secret: {wrong}");

        let gateway = gateway_sdl(&http, &server.url, SECRET).await;
        assert_eq!(gateway["data"]["_service"]["sdl"], json!(offline), "{gateway}");
    }))
    .await;
}

/// #1801: a federated server whose trusted documents are strict, by `mode = "strict"` or by
/// `persisted_queries_only`, refuses to boot: its gateway's planned fetches, `_service` and
/// `_entities` carry no registered `documentId`, so every one would be refused. A permissive
/// store still boots, and so does a strict one without federation.
#[tokio::test]
async fn a_federated_server_with_strict_trusted_documents_refuses_to_boot() {
    use fraiseql_core::schema::{SecurityConfig, TrustedDocumentMode, TrustedDocumentsConfig};

    let manifest = tempfile::NamedTempFile::new().expect("temp manifest");
    std::fs::write(manifest.path(), r#"{"version": 1, "documents": {}}"#)
        .expect("write the manifest");
    let schema_with = |mode, persisted_queries_only| {
        let mut schema = user_schema_with_federation();
        schema.security = Some(SecurityConfig {
            trusted_documents: Some(TrustedDocumentsConfig {
                enabled: true,
                mode,
                manifest_path: Some(manifest.path().display().to_string()),
                ..TrustedDocumentsConfig::default()
            }),
            persisted_queries_only,
            ..SecurityConfig::default()
        });
        schema
    };
    let Some(database) = fresh_database("federation_strict_docs").await else {
        return;
    };
    let boot = |schema: CompiledSchema| async {
        let config = ServerConfig {
            database_url: database.url(),
            ..base_config()
        };
        Box::pin(fraiseql_server::build_server(config, schema.into())).await.map(drop)
    };

    for (mode, persisted_queries_only) in [
        (TrustedDocumentMode::Strict, false),
        (TrustedDocumentMode::Permissive, true),
    ] {
        let err = boot(schema_with(mode, persisted_queries_only))
            .await
            .expect_err("a strict store under federation must refuse the boot");
        assert!(err.to_string().contains("at the gateway"), "{err}");
    }
    boot(schema_with(TrustedDocumentMode::Permissive, false))
        .await
        .expect("a permissive store under federation boots");
    let mut unfederated = schema_with(TrustedDocumentMode::Strict, false);
    unfederated.federation = None;
    boot(unfederated).await.expect("a strict store without federation boots");
}

// ─── Test 2: _entities resolves User from PostgreSQL ─────────────────────────

/// `_entities` resolves a `User` entity by ID from a real PostgreSQL database.
#[tokio::test]
async fn entities_resolves_user_by_id() {
    if std::env::var("FEDERATION_TESTS").is_err() {
        eprintln!("Skipping: FEDERATION_TESTS not set");
        return;
    }
    let Some(pg) = fraiseql_test_support::postgres().await else {
        eprintln!("Skipping: no DATABASE_URL (or local-testcontainers)");
        return;
    };
    let db_url = pg.url();

    let pg_client = setup_users_table(db_url).await;
    pg_client
        .execute(
            r#"INSERT INTO "user" (id, name) VALUES ($1, $2) ON CONFLICT DO NOTHING"#,
            &[&"user-alice", &"Alice"],
        )
        .await
        .expect("insert test user");

    let schema = user_schema_with_federation();
    let server = TestServer::start(db_url, schema).await;

    let http = Client::new();
    let resp = http
        .post(format!("{}/graphql", server.url))
        .json(&json!({
            "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { id name } } }",
            "variables": {
                "representations": [{"__typename": "User", "id": "user-alice"}]
            }
        }))
        .send()
        .await
        .expect("request failed")
        .json::<Value>()
        .await
        .expect("json parse failed");

    assert!(resp["errors"].is_null(), "unexpected errors: {}", resp["errors"]);
    assert_eq!(resp["data"]["_entities"][0]["name"], "Alice", "full response: {resp}");
}

// ─── _entities: an extending subgraph answers every key ──────────────────────

/// An orders subgraph extending `User { id @external, orders: [ID!]! }`, flat-column over
/// `fed_stub_user`, which holds rows only for users with orders.
fn orders_subgraph_extending_user() -> CompiledSchema {
    let schema = json!({
        "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
        "types": [{
            "name": "User",
            "sql_source": "fed_stub_user",
            "jsonb_column": "",
            "fields": [
                {"name": "id", "field_type": "ID", "nullable": false},
                {"name": "orders", "field_type": {"List": {"item": "ID"}}, "nullable": false}
            ]
        }],
        "queries": [], "mutations": [], "subscriptions": [],
        "federation": {
            "enabled": true, "version": "v2", "service_name": "orders",
            "entities": [
                {"name": "User", "key_fields": ["id"], "extends": true, "external_fields": ["id"]}
            ]
        }
    });
    CompiledSchema::from_json(&schema.to_string(), false).expect("orders schema must be valid")
}

/// The owning subgraph sends every user's key; this one holds orders for `user-with-orders`
/// alone. A user it has no row for is answered with the key and no orders: a `null` here
/// is carried by the router up through the non-null `orders` to the whole `users` list.
#[tokio::test]
async fn an_extending_subgraph_answers_a_key_it_holds_no_row_for_with_the_key_and_empty_lists() {
    if std::env::var("FEDERATION_TESTS").is_err() {
        eprintln!("Skipping: FEDERATION_TESTS not set");
        return;
    }
    let Some(pg) = fraiseql_test_support::postgres().await else {
        eprintln!("Skipping: no DATABASE_URL (or local-testcontainers)");
        return;
    };
    let db_url = pg.url();

    let (pg_client, conn) = tokio_postgres::connect(db_url, tokio_postgres::NoTls)
        .await
        .expect("connect to harness postgres");
    tokio::spawn(async move { conn.await.ok() });
    pg_client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS fed_stub_user (id TEXT PRIMARY KEY, orders JSONB NOT NULL);
             INSERT INTO fed_stub_user (id, orders) VALUES ('user-with-orders', '[\"order-1\"]')
             ON CONFLICT DO NOTHING;",
        )
        .await
        .expect("create fed_stub_user");

    let server = TestServer::start(db_url, orders_subgraph_extending_user()).await;

    let resp = post_gql(
        &Client::new(),
        &server.url,
        json!({
            "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { id orders } } }",
            "variables": {"representations": [
                {"__typename": "User", "id": "user-without-orders"},
                {"__typename": "User", "id": "user-with-orders"}
            ]}
        }),
    )
    .await;

    assert!(resp["errors"].is_null(), "unexpected errors: {resp}");
    assert_eq!(
        resp["data"]["_entities"],
        json!([
            {"id": "user-without-orders", "orders": [], "__typename": "User"},
            {"id": "user-with-orders", "orders": ["order-1"], "__typename": "User"}
        ]),
        "full response: {resp}"
    );
}

// ─── Test 3: Apollo Router routes through FraiseQL ───────────────────────────

/// Apollo Router, configured with a supergraph pointing at a FraiseQL subgraph,
/// routes a `user(id)` query through to PostgreSQL.
///
/// The Router and the FraiseQL subgraph are provisioned by Dagger as bound services
/// (see the `federation` integration suite); this test drives the Router over HTTP via
/// `ROUTER_URL`. It skips cleanly when that is unset.
#[tokio::test]
async fn apollo_router_routes_query_to_fraiseql_subgraph() {
    let Some(router_url) = env_opt("ROUTER_URL") else {
        eprintln!("Skipping: ROUTER_URL not set (Apollo Router endpoint)");
        return;
    };

    let http = Client::new();
    let resp = http
        .post(format!("{router_url}/graphql"))
        .json(&json!({"query": "{ user(id: \"user-bob\") { id name } }"}))
        .send()
        .await
        .expect("gateway request failed")
        .json::<Value>()
        .await
        .expect("json parse failed");

    assert!(resp["errors"].is_null(), "gateway errors: {}", resp["errors"]);
    assert_eq!(resp["data"]["user"]["name"], "Bob");
}

// ─── Test 4: Cross-subgraph entity resolution (E2E) ────────────────────────

/// Cross-subgraph entity resolution: two FraiseQL subgraphs (provisioned by Dagger as
/// bound services) resolve User data from different perspectives and an internal fan-out
/// validates the plan.
///
/// - Subgraph A owns `User { id, name }` with `@key(fields: "id")`
/// - Subgraph B extends `User { id (external), reviewcount }` with `extend type User @key(fields:
///   "id")`
///
/// This test validates:
/// - Both subgraphs refuse `_service { sdl }` to an anonymous caller and serve it to the gateway's
///   service account (`FEDERATION_GATEWAY_SECRET`, on `x-api-key`)
/// - Subgraph A resolves `_entities` for User by ID (returns name)
/// - Subgraph B resolves `_entities` for User by ID (returns reviewcount)
/// - The two responses can be merged on the `id` key (mini gateway fan-out)
///
/// Drives `SUBGRAPH_A_URL` / `SUBGRAPH_B_URL` over HTTP; skips cleanly when unset.
#[tokio::test]
async fn cross_subgraph_entity_resolution_e2e() {
    let (Some(subgraph_a), Some(subgraph_b)) =
        (env_opt("SUBGRAPH_A_URL"), env_opt("SUBGRAPH_B_URL"))
    else {
        eprintln!("Skipping: SUBGRAPH_A_URL / SUBGRAPH_B_URL not set");
        return;
    };

    let secret = env_opt("FEDERATION_GATEWAY_SECRET")
        .expect("the federation suite sets FEDERATION_GATEWAY_SECRET with the subgraph URLs");
    let http = Client::new();

    // ── Validate both subgraphs serve federation SDL to the gateway only ────

    for subgraph in [&subgraph_a, &subgraph_b] {
        let anonymous = post_gql(&http, subgraph, json!({"query": "{ _service { sdl } }"})).await;
        assert!(
            anonymous["data"]["_service"]["sdl"].is_null(),
            "{subgraph} served its SDL anonymously: {anonymous}"
        );
    }
    let sdl_a = gateway_sdl(&http, &subgraph_a, &secret).await;
    assert!(
        sdl_a["data"]["_service"]["sdl"].is_string(),
        "Subgraph A should serve SDL: {sdl_a}"
    );
    let sdl_b = gateway_sdl(&http, &subgraph_b, &secret).await;
    assert!(
        sdl_b["data"]["_service"]["sdl"].is_string(),
        "Subgraph B should serve SDL: {sdl_b}"
    );

    // ── Cross-subgraph fan-out: resolve User from both subgraphs ────────────

    // Step 1: Fetch User name from Subgraph A via _entities
    let entities_a = post_gql(
        &http,
        &subgraph_a,
        json!({
            "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { id name } } }",
            "variables": {"representations": [{"__typename": "User", "id": "user-1"}]}
        }),
    )
    .await;
    assert!(
        entities_a["errors"].is_null(),
        "Subgraph A entity errors: {}",
        entities_a["errors"]
    );
    assert_eq!(entities_a["data"]["_entities"][0]["name"], "Alice");
    assert_eq!(entities_a["data"]["_entities"][0]["id"], "user-1");

    // Step 2: Fetch User reviewcount from Subgraph B via _entities
    let entities_b = post_gql(
        &http,
        &subgraph_b,
        json!({
            "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { id reviewcount } } }",
            "variables": {"representations": [{"__typename": "User", "id": "user-1"}]}
        }),
    )
    .await;
    assert!(
        entities_b["errors"].is_null(),
        "Subgraph B entity errors: {}",
        entities_b["errors"]
    );
    assert_eq!(entities_b["data"]["_entities"][0]["reviewcount"], 42);
    assert_eq!(entities_b["data"]["_entities"][0]["id"], "user-1");

    // Step 3: Merge on `id` key — simulates gateway merge
    let user_a = &entities_a["data"]["_entities"][0];
    let user_b = &entities_b["data"]["_entities"][0];
    assert_eq!(user_a["id"], user_b["id"], "merge key must match");

    let merged = json!({
        "id": user_a["id"],
        "name": user_a["name"],
        "reviewcount": user_b["reviewcount"],
    });
    assert_eq!(merged["name"], "Alice");
    assert_eq!(merged["reviewcount"], 42);
    eprintln!("Cross-subgraph merge successful: {merged}");
}

// ─── Test 5: _entities returns null for missing entity ───────────────────────

/// `_entities` returns `null` (not an error) when an entity is not found.
///
/// `v_user` exists and holds no row for the key, so the lookup returns an empty result set, which
/// the resolver maps to `null` for the missing entity.
#[tokio::test]
async fn entities_returns_null_for_missing_entity() {
    let Some(database) = fresh_database("federation_missing").await else {
        return;
    };
    // The seed the federation leg applies to its database: `v_user`, which `_entities` reads.
    let (pg_client, conn) = tokio_postgres::connect(&database.url(), tokio_postgres::NoTls)
        .await
        .expect("connect to the fresh database");
    tokio::spawn(async move { conn.await.ok() });
    pg_client
        .batch_execute(include_str!("fixtures/federation/init_users.sql"))
        .await
        .expect("seed the users subgraph");
    let schema = user_schema_with_federation();
    let server = TestServer::start(&database.url(), schema).await;

    let http = Client::new();
    let resp = http
        .post(format!("{}/graphql", server.url))
        .json(&json!({
            "query": "query($representations: [_Any!]!) { _entities(representations: $representations) { ... on User { id } } }",
            "variables": {
                "representations": [{"__typename": "User", "id": "00000000-0000-0000-0000-000000000000"}]
            }
        }))
        .send()
        .await
        .expect("request failed")
        .json::<Value>()
        .await
        .expect("json parse failed");

    assert!(resp["errors"].is_null(), "unexpected errors: {}", resp["errors"]);
    assert!(
        resp["data"]["_entities"][0].is_null(),
        "missing entity should be null, got: {}",
        resp["data"]["_entities"][0]
    );
}

/// The document this suite serves loads, checked with no database.
///
/// Every other test here reaches the document only after it has found a database, so in
/// a run without one they skip before it is built and a load-time refusal of it reports
/// as a pass (`2b843cd27`: 12 tests red for a session under a green preflight).
/// This one needs nothing but the loader, so that refusal cannot hide.
#[test]
fn the_document_loads_without_a_database() {
    user_schema_with_federation();
    CompiledSchema::from_json(include_str!("fixtures/federation/schema_reviews.json"), false)
        .expect("reviews schema must be valid");
}
