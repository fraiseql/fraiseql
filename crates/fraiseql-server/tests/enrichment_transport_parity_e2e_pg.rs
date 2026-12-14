//! #1336: `[identity.enrichment]`'s contract is "when enrichment is enabled, *every*
//! authenticated request resolves and fail-closes". Only `/graphql` honours it.
//!
//! This suite drives the **same deployment** through three transports and asserts they
//! answer the same question the same way. (gRPC's producer is covered by
//! `routes::grpc::tests::principal_production` rather than here: reaching it end to end
//! needs a live JWKS endpoint, and the producer is the whole of what changed.) The GraphQL cases
//! are the control: they pass today, which is what makes the REST cases evidence of a transport gap
//! rather than a broken fixture. If a GraphQL case ever reddens, the fixture is wrong and the REST
//! verdicts mean nothing.
//!
//! Two independent halves, because they fail for different reasons and a suite that
//! asserted only one of them would pass while the other stayed open:
//!
//! * **the refusal half** — a route whose query reads *no* enriched field. An unknown subject must
//!   be refused (403) because the deployment enabled enrichment, not because the operation happened
//!   to need an enriched value. Today REST serves it.
//! * **the read half** — a route whose query injects an enriched field. A *known* subject must get
//!   its own rows. Today REST errors for every caller, because `resolve_session_variables`
//!   hard-fails the `Enrichment` arm when nothing resolved.
//!
//! The token carries **only** `sub`; `org_id` exists in the actor table and nowhere in
//! the JWT. So a row set scoped to `tenant-a` can only have come from the database
//! resolve — a raw-claim fallback would produce no rows at all.
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`), so it is inert in the
//! database-free `test` leg and runs in the Dagger `integration: server` suite.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `tf_p36_*` fixtures → run
//! `--test-threads=1`.
#![cfg(all(feature = "rest", feature = "mcp"))]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

mod common;

use std::sync::Arc;

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    runtime::Executor,
    schema::{CompiledSchema, FieldType, InjectedParamSource, McpConfig, RestConfig},
    security::OidcValidator,
};
use fraiseql_server::{
    identity::{EnrichmentQueryConfig, IdentityResolver},
    mcp::handler::{FraiseQLMcpService, McpTokenValidator},
    routes::graphql::AppState,
    server_config::{AsyncOperationsConfig, ServerConfig},
};
use fraiseql_test_support::{issuer::TestIssuer, try_database_url};
use fraiseql_test_utils::schema_builder::{
    TestFieldBuilder, TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder,
};
use serde_json::{Value, json};

/// The actor table the enrichment query resolves against.
const ACTOR_TABLE: &str = "tf_p36_actor";
/// The order fixture and the view the enriched query reads.
const ORDER_TABLE: &str = "tf_p36_order";
const ORDER_VIEW: &str = "v_p36_order";
/// The view the *unenriched* query reads — same rows, no enriched predicate.
const AUDIT_VIEW: &str = "v_p36_audit";
/// [`AUDIT_VIEW`], 400 ms per row.
const SLOW_AUDIT_VIEW: &str = "v_p36_slow_audit";

/// The subject the actor table knows, and the org the *database* says it belongs to.
const KNOWN_SUB: &str = "p36-known-subject";
const KNOWN_ORG: &str = "tenant-a";
/// A subject that authenticates (the token is validly signed) but that the actor
/// table has never heard of. This is the one the contract says must be refused.
const UNKNOWN_SUB: &str = "p36-unknown-subject";

/// Rows per tenant, deliberately distinct so "saw everyone's rows" and "saw the wrong
/// tenant's rows" both fail on length alone.
const ROWS_A: usize = 2;
const ROWS_B: usize = 3;

// ---------------------------------------------------------------------------
// Fixture
// ---------------------------------------------------------------------------

async fn seed(adapter: &PostgresAdapter) {
    let mut stmts = vec![
        format!("DROP VIEW IF EXISTS {ORDER_VIEW}"),
        format!("DROP VIEW IF EXISTS {AUDIT_VIEW}"),
        format!("DROP VIEW IF EXISTS {SLOW_AUDIT_VIEW}"),
        format!("DROP TABLE IF EXISTS {ORDER_TABLE}"),
        format!("DROP TABLE IF EXISTS {ACTOR_TABLE}"),
        format!("CREATE TABLE {ACTOR_TABLE} (sub text PRIMARY KEY, org_id text NOT NULL)"),
        format!("INSERT INTO {ACTOR_TABLE} VALUES ('{KNOWN_SUB}', '{KNOWN_ORG}')"),
        format!("CREATE TABLE {ORDER_TABLE} (id bigint PRIMARY KEY, data jsonb NOT NULL)"),
    ];

    let mut id = 1;
    for (tenant, count) in [(KNOWN_ORG, ROWS_A), ("tenant-b", ROWS_B)] {
        for n in 1..=count {
            let data = json!({"id": id, "tenant_id": tenant, "label": format!("{tenant}-{n}")});
            stmts.push(format!("INSERT INTO {ORDER_TABLE} VALUES ({id}, '{data}'::jsonb)"));
            id += 1;
        }
    }
    stmts.push(format!("CREATE VIEW {ORDER_VIEW} AS SELECT id, data FROM {ORDER_TABLE}"));
    stmts.push(format!("CREATE VIEW {AUDIT_VIEW} AS SELECT id, data FROM {ORDER_TABLE}"));
    // Every row's projection sleeps, so a one-row-per-batch delivery lasts ~2 s and a
    // change made mid-delivery lands between two batches.
    stmts.push(format!(
        "CREATE VIEW {SLOW_AUDIT_VIEW} AS SELECT id, data || jsonb_build_object('nap', \
         (pg_sleep(0.4))::text) AS data FROM {ORDER_TABLE}"
    ));

    for stmt in stmts {
        let _: Vec<std::collections::HashMap<String, Value>> =
            adapter.execute_raw_query(&stmt).await.expect("fixture setup");
    }
}

/// Two resources, because REST derives one route group per **return type**:
///
/// * `P36Order` / `orders` — injects `enrichment:org_id`, so it *reads* the resolved identity;
/// * `P36Audit` / `audits` — injects nothing, so it reads no enriched field at all.
///
/// The second is the one that makes the refusal half meaningful: it answers 200 whether
/// or not anything resolved, so only an explicit fail-closed gate can refuse it.
fn build_schema() -> CompiledSchema {
    let mut orders = TestQueryBuilder::new("orders", "P36Order")
        .returns_list(true)
        .with_sql_source(ORDER_VIEW)
        .build();
    orders
        .inject_params
        .insert("tenant_id".to_string(), InjectedParamSource::Enrichment("org_id".to_string()));

    let audits = TestQueryBuilder::new("audits", "P36Audit")
        .returns_list(true)
        .with_sql_source(AUDIT_VIEW)
        .build();

    let mut schema = TestSchemaBuilder::new()
        .with_type(
            TestTypeBuilder::new("P36Order", ORDER_VIEW)
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("tenant_id", FieldType::String).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        )
        .with_type(
            TestTypeBuilder::new("P36Audit", AUDIT_VIEW)
                .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
                .with_field(TestFieldBuilder::new("tenant_id", FieldType::String).build())
                .with_field(TestFieldBuilder::new("label", FieldType::String).build())
                .build(),
        )
        .with_query(orders)
        .with_query(audits)
        .build();

    schema.rest_config = Some(RestConfig {
        enabled: true,
        require_auth: true,
        ..RestConfig::default()
    });
    schema.build_indexes();
    schema
}

/// Shorten [`server_config`]'s positive identity cache to one second: a removed subject
/// stops resolving at most a second after its removal, as a new `/graphql` request would
/// see it.
fn short_identity_cache(config: &mut ServerConfig) {
    config.identity = serde_json::from_value(json!({
        "enrichment": {
            "enabled": true,
            "query": format!("SELECT org_id FROM {ACTOR_TABLE} WHERE sub = $sub"),
            "map": {"org_id": "org_id"},
            "cache_ttl_secs": 1,
        }
    }))
    .expect("[identity.enrichment] config");
}

/// `[auth]` trusting `issuer`, plus `[identity.enrichment]`, wired the way an operator
/// would.
///
/// `identity` is populated through serde rather than a struct literal: the field's type
/// lives behind a `pub(crate)` re-export, so an integration test cannot name it — but it
/// can let inference do so.
fn server_config(issuer: &TestIssuer) -> ServerConfig {
    let mut config = ServerConfig {
        auth: Some(common::test_issuer::oidc_config(issuer, true)),
        // #874: production validate() refuses cors_enabled = true with no origins.
        cors_enabled: false,
        // GHSA-h22c-5xf9-g5vw: the `@stream` cases below reach the SSE handler.
        enable_graphql_incremental: true,
        ..ServerConfig::default()
    };
    config.identity = serde_json::from_value(json!({
        "enrichment": {
            "enabled": true,
            "query": format!("SELECT org_id FROM {ACTOR_TABLE} WHERE sub = $sub"),
            "map": {"org_id": "org_id"},
        }
    }))
    .expect("[identity.enrichment] config");
    config
}

/// Mint a token carrying `sub` and no `org_id`.
///
/// The absent `org_id` is load-bearing: the enriched predicate can only be satisfied
/// from the actor table, so a row set scoped to `tenant-a` proves a database resolve
/// happened rather than a claim being read.
fn token_for(issuer: &TestIssuer, sub: &str) -> String {
    issuer.mint(&issuer.claims().set("sub", sub))
}

/// Mint a token for `sub` bound to `tenant` under the default tenant claim. An
/// authenticated request is served its token's tenant and a header may only agree with
/// it, so a tenant-keyed request is made by a caller of that tenant.
fn token_for_tenant(issuer: &TestIssuer, sub: &str, tenant: &str) -> String {
    issuer.mint(&issuer.claims().set("sub", sub).set("tenant_id", tenant))
}

/// The MCP validator of a deployment whose `[auth]` trusts `issuer`: the same issuer and
/// audience the HTTP cases' server trusts, so one token shape drives all three
/// transports.
async fn mcp_validator(issuer: &TestIssuer) -> McpTokenValidator {
    McpTokenValidator::Oidc(Arc::new(
        OidcValidator::new(common::test_issuer::oidc_config(issuer, true))
            .await
            .expect("the issuer's discovery document is accepted"),
    ))
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Answer {
    status: u16,
    body:   Value,
}

impl Answer {
    /// Every row's `tenant_id`, for a REST envelope.
    fn rest_tenants(&self) -> Vec<String> {
        self.body.get("data").and_then(Value::as_array).map_or_default(|rows| {
            rows.iter()
                .filter_map(|r| r.get("tenant_id"))
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
    }
}

async fn rest_get(base: &str, resource: &str, token: &str) -> Answer {
    let response = reqwest::Client::new()
        .get(format!("{base}/rest/v1/{resource}"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("REST GET");
    let status = response.status().as_u16();
    let text = response.text().await.expect("response body");
    Answer {
        status,
        body: serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text })),
    }
}

async fn graphql_post(base: &str, query: &str, token: &str) -> Answer {
    let response = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({ "query": query }))
        .send()
        .await
        .expect("GraphQL POST");
    let status = response.status().as_u16();
    let text = response.text().await.expect("response body");
    Answer {
        status,
        body: serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text })),
    }
}

/// A served mount's base URL, its shutdown handle, and the issuer its `[auth]` trusts.
/// The issuer outlives the server: the validator fetches its key set on first use.
type Mount = (String, tokio::sync::oneshot::Sender<()>, TestIssuer);

/// Stand the fixture and a real `Server::serve_on_listener` mount up.
async fn start() -> Option<Mount> {
    start_with(build_schema()).await
}

/// [`start`], serving `schema`.
async fn start_with(schema: CompiledSchema) -> Option<Mount> {
    Box::pin(start_over(schema, |_| {})).await
}

/// [`start_with`], under [`server_config`] adjusted by `adjust`.
async fn start_over(
    schema: CompiledSchema,
    adjust: impl FnOnce(&mut ServerConfig),
) -> Option<Mount> {
    Box::pin(start_over_on(None, schema, adjust)).await
}

/// [`start_over`], on `separated` when given: its engine role serves, and its control role
/// holds the control tables.
async fn start_over_on(
    separated: Option<&common::control::SeparatedDatabase>,
    schema: CompiledSchema,
    adjust: impl FnOnce(&mut ServerConfig),
) -> Option<Mount> {
    let url = match separated {
        Some(db) => db.engine_url(),
        None => try_database_url()?,
    };
    let adapter = Arc::new(PostgresAdapter::new(&url).await.expect("connect to the test database"));
    seed(&adapter).await;

    let issuer = TestIssuer::start().await;
    let mut config = server_config(&issuer);
    adjust(&mut config);
    config.database_url = url;
    if let Some(db) = separated {
        config = common::control::on(db, config);
    }

    // The application pool `build_server` opens on `database_url` is what makes
    // `[identity.enrichment]` live: without one the resolver is never constructed, the
    // server logs "enrichment cannot run" and serves every subject. That is a fixture
    // failure mode the control cases below exist to catch.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let server = Box::pin(fraiseql_server::build_server(config, schema.into()))
        .await
        .expect("the server builds with [auth] and [identity.enrichment]");

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Some((format!("http://127.0.0.1:{port}"), tx, issuer))
}

/// Submit `{ audits { id } }` as an async operation, as `sub`.
///
/// The submission snapshots the security context the background worker executes as, so it
/// is admitted, and its subject resolved, now, at the door.
async fn async_submit(sub: &str) -> Option<(Answer, tokio::sync::oneshot::Sender<()>)> {
    let (base, shutdown, issuer) = Box::pin(start_over(build_schema(), |config| {
        config.async_operations = Some(AsyncOperationsConfig {
            operations: vec!["audits".to_string()],
            workers: 1,
            poll_interval_ms: 100,
            ..AsyncOperationsConfig::default()
        });
    }))
    .await?;
    let token = token_for(&issuer, sub);
    let response = reqwest::Client::new()
        .post(format!("{base}/operations/v1/audits"))
        .header("authorization", format!("Bearer {token}"))
        .json(&json!({ "query": "{ audits { id } }" }))
        .send()
        .await
        .expect("async submission");
    let status = response.status().as_u16();
    let text = response.text().await.expect("response body");
    let answer = Answer {
        status,
        body: serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text })),
    };
    Some((answer, shutdown))
}

#[tokio::test]
async fn async_operations_refuse_a_subject_the_actor_table_does_not_know() {
    let Some((answer, shutdown)) = Box::pin(async_submit(UNKNOWN_SUB)).await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };
    assert_eq!(answer.status, 403, "refused at submission, never queued: {}", answer.body);
    let _ = shutdown.send(());
}

#[tokio::test]
async fn async_operations_accept_a_subject_the_actor_table_knows() {
    let Some((answer, shutdown)) = Box::pin(async_submit(KNOWN_SUB)).await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };
    assert_eq!(
        answer.status, 202,
        "control: the fixture accepts a known subject, so the refusal above is enrichment's: {}",
        answer.body
    );
    let _ = shutdown.send(());
}

// ---------------------------------------------------------------------------
// The control: /graphql already honours the contract
// ---------------------------------------------------------------------------

#[tokio::test]
async fn graphql_refuses_a_subject_the_actor_table_does_not_know() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let answer = graphql_post(&base, "{ audits { id } }", &token_for(&issuer, UNKNOWN_SUB)).await;

    assert_eq!(
        answer.status, 403,
        "control: /graphql already fail-closes an unresolved subject on an operation that \
         reads no enriched field. If this reddens the fixture is wrong — the resolver is not \
         wired, or the actor table is not the one it queries — and every REST verdict in this \
         file is meaningless. Body: {}",
        answer.body
    );

    let _ = shutdown.send(());
}

#[tokio::test]
async fn graphql_serves_the_resolved_subject_its_own_rows() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let answer =
        graphql_post(&base, "{ orders { id tenant_id } }", &token_for(&issuer, KNOWN_SUB)).await;

    assert_eq!(
        answer.status, 200,
        "control: a known subject reading an enrichment-injected query must succeed on \
         /graphql. Body: {}",
        answer.body
    );
    let rows = answer
        .body
        .get("data")
        .and_then(|d| d.get("orders"))
        .and_then(Value::as_array)
        .map(Vec::len);
    assert_eq!(
        rows,
        Some(ROWS_A),
        "control: the enriched predicate must scope to the org the *database* holds for \
         this subject ({KNOWN_ORG}, {ROWS_A} rows). The token carries no org_id, so any \
         other count means the predicate did not come from the resolve. Body: {}",
        answer.body
    );

    let _ = shutdown.send(());
}

// ---------------------------------------------------------------------------
// GHSA-h22c-5xf9-g5vw: a root `@stream` is the same request as `/graphql`
// ---------------------------------------------------------------------------

/// `POST /graphql` negotiated to `text/event-stream`: the status, and the whole event
/// stream as text.
async fn graphql_stream(base: &str, query: &str, token: &str) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .header("authorization", format!("Bearer {token}"))
        .header("accept", "text/event-stream")
        .json(&json!({ "query": query }))
        .send()
        .await
        .expect("GraphQL POST negotiated to SSE");
    let status = response.status().as_u16();
    (status, response.text().await.expect("event stream"))
}

/// [`build_schema`] with no enriched-identity consumer: `[identity.enrichment]` is the
/// deployment's admission gate (the actor must exist) and nothing reads what it resolves.
/// The engine's #1336 backstop fires only when the schema declares a consumer, so this
/// is the deployment shape where the transport's own enrichment is the only gate.
fn build_schema_without_consumer() -> CompiledSchema {
    let mut schema = build_schema();
    for query in &mut schema.queries {
        query.inject_params.clear();
    }
    schema.build_indexes();
    schema
}

/// **Reproduction (GHSA-h22c-5xf9-g5vw).** The SSE handler ran its own copy of the
/// admission prefix, without identity enrichment, so a root `@stream` served a subject
/// `/graphql` refuses (the control above) wherever enrichment is the admission gate.
#[tokio::test]
async fn graphql_stream_refuses_a_subject_the_actor_table_does_not_know() {
    let Some((base, shutdown, issuer)) = start_with(build_schema_without_consumer()).await else {
        eprintln!("skipping GHSA-h22c stream parity: DATABASE_URL not set");
        return;
    };

    let (status, body) = graphql_stream(
        &base,
        "{ audits @stream(initialCount: 1) { id } }",
        &token_for(&issuer, UNKNOWN_SUB),
    )
    .await;

    assert_eq!(status, 403, "refused before any event, as /graphql refuses. Body: {body}");
    assert!(!body.contains("\"audits\""), "no row is delivered. Body: {body}");

    let _ = shutdown.send(());
}

/// **Reproduction (GHSA-h22c-5xf9-g5vw), availability half.** Where the schema reads the
/// enriched identity, the engine's backstop refused the unresolved principal the SSE
/// handler dispatched: every authenticated root `@stream` answered 403. Resolved at
/// admission, a known subject streams its own tenant's rows, which the token alone
/// cannot select.
#[tokio::test]
async fn graphql_stream_serves_the_resolved_subject_its_own_rows() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping GHSA-h22c stream parity: DATABASE_URL not set");
        return;
    };

    let (status, body) = graphql_stream(
        &base,
        "{ orders @stream(initialCount: 1) { id tenant_id } }",
        &token_for(&issuer, KNOWN_SUB),
    )
    .await;

    assert_eq!(status, 200, "Body: {body}");
    assert_eq!(
        body.matches(KNOWN_ORG).count(),
        ROWS_A,
        "every row of {KNOWN_ORG}, streamed. Body: {body}"
    );
    assert!(!body.contains("tenant-b"), "no other tenant's row. Body: {body}");

    let _ = shutdown.send(());
}

// ---------------------------------------------------------------------------
// The gap: REST runs the same deployment and answers differently
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rest_refuses_a_subject_the_actor_table_does_not_know() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let answer = rest_get(&base, "audits", &token_for(&issuer, UNKNOWN_SUB)).await;

    assert_eq!(
        answer.status, 403,
        "#1336: with [identity.enrichment] enabled, *every* authenticated request resolves \
         and fail-closes — not only those that read an enriched field. This route reads \
         none, which is exactly why it is the discriminating case: it answers 200 whether \
         or not anything resolved. /graphql refuses this token; REST served it. Body: {}",
        answer.body
    );

    let _ = shutdown.send(());
}

#[tokio::test]
async fn rest_admits_a_subject_the_actor_table_knows() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let answer = rest_get(&base, "audits", &token_for(&issuer, KNOWN_SUB)).await;

    assert_eq!(
        answer.status, 200,
        "the positive twin: fail-closed must refuse the *unresolved* subject, not every \
         subject. With this case absent, a gate that denied unconditionally would pass the \
         refusal test above. Body: {}",
        answer.body
    );

    let _ = shutdown.send(());
}

#[tokio::test]
async fn rest_serves_the_resolved_subject_its_own_rows() {
    let Some((base, shutdown, issuer)) = start().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let answer = rest_get(&base, "orders", &token_for(&issuer, KNOWN_SUB)).await;

    assert_eq!(
        answer.status, 200,
        "#1336: a REST read over a query injecting an enriched field fails for *every* \
         caller today — `resolve_session_variables` hard-fails the Enrichment arm because \
         nothing resolved. Enriched-identity scoping is therefore unusable over REST. \
         Body: {}",
        answer.body
    );
    assert_eq!(
        answer.rest_tenants(),
        vec![KNOWN_ORG.to_string(); ROWS_A],
        "the read half: the rows must be scoped to the org the database holds for this \
         subject. The token carries no org_id, so this predicate can only have come from \
         the resolve. Body: {}",
        answer.body
    );

    let _ = shutdown.send(());
}

// ---------------------------------------------------------------------------
// MCP: the same deployment, the third door
// ---------------------------------------------------------------------------

/// The enrichment profile the server builds its resolver from, built here directly so
/// the MCP cases configure the same resolve the HTTP cases get through `ServerConfig`.
fn enrichment_config() -> EnrichmentQueryConfig {
    serde_json::from_value(json!({
        "enabled": true,
        "query": format!("SELECT org_id FROM {ACTOR_TABLE} WHERE sub = $sub"),
        "map": {"org_id": "org_id"},
    }))
    .expect("[identity.enrichment] profile")
}

/// An MCP service over the same schema, actor table and issuer as the HTTP cases —
/// driven through `call_tool_authenticated`, the documented testable seam under
/// `ServerHandler::call_tool` — and the issuer it trusts.
async fn mcp_service() -> Option<(FraiseQLMcpService, TestIssuer)> {
    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed(&adapter).await;

    let pool = sqlx::PgPool::connect(&url).await.expect("enrichment pool");
    let state = AppState::new(Arc::new(Executor::new(build_schema(), Arc::new(adapter))))
        .with_identity_resolver(Arc::new(IdentityResolver::postgres(
            enrichment_config(),
            pool,
            "tenant_id",
        )));

    // A validator trusting another issuer or audience would refuse every token, and
    // every MCP refusal case would pass for the wrong reason — which is what the
    // positive twin below exists to catch.
    let issuer = TestIssuer::start().await;
    let service = FraiseQLMcpService::new(
        state,
        McpConfig {
            enabled: true,
            require_auth: true,
            ..McpConfig::default()
        },
    )
    .with_token_validator(Some(mcp_validator(&issuer).await));
    Some((service, issuer))
}

async fn mcp_call(
    (service, issuer): &(FraiseQLMcpService, TestIssuer),
    tool: &str,
    sub: &str,
) -> rmcp::model::CallToolResult {
    service
        .call_tool_authenticated(
            tool,
            None,
            Some(token_for(issuer, sub)),
            format!("mcp-p36-{sub}"),
            &axum::http::HeaderMap::new(),
        )
        .await
}

#[tokio::test]
async fn mcp_refuses_a_subject_the_actor_table_does_not_know() {
    let Some(mcp) = mcp_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = mcp_call(&mcp, "audits", UNKNOWN_SUB).await;

    assert_eq!(
        result.is_error,
        Some(true),
        "#1336: MCP built a SecurityContext and never resolved it, so an unknown \
         subject was served the rows /graphql refuses it. This tool reads no enriched \
         field, which is what makes it the discriminating case. Content: {:?}",
        result.content
    );
}

#[tokio::test]
async fn mcp_admits_a_subject_the_actor_table_knows() {
    let Some(mcp) = mcp_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = mcp_call(&mcp, "audits", KNOWN_SUB).await;

    assert_ne!(
        result.is_error,
        Some(true),
        "the positive twin: a gate that refused every MCP call would satisfy the \
         refusal case above. Content: {:?}",
        result.content
    );
}

#[tokio::test]
async fn mcp_serves_the_resolved_subject_its_own_rows() {
    let Some(mcp) = mcp_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = mcp_call(&mcp, "orders", KNOWN_SUB).await;

    assert_ne!(
        result.is_error,
        Some(true),
        "#1336: an MCP tool call over a query injecting an enriched field failed for \
         every caller — the transport reached the engine's authenticated dispatch, so \
         it consumed enriched fields correctly and simply never produced any. \
         Content: {:?}",
        result.content
    );
    let text = result
        .content
        .first()
        .and_then(|c| c.as_text().map(|t| t.text.clone()))
        .unwrap_or_default();
    assert!(
        text.contains(KNOWN_ORG) && !text.contains("tenant-b"),
        "the rows must be scoped to the org the database holds for this subject; the \
         token carries no org_id, so the predicate can only have come from the \
         resolve. Got: {text}"
    );
}

// ---------------------------------------------------------------------------
// The boot check that makes the engine's backstop sound
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_schema_that_reads_enriched_identity_refuses_to_boot_without_a_resolver() {
    let Some(url) = try_database_url() else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    // The same schema the cases above serve — it injects `enrichment:org_id` — but a
    // deployment that never enabled `[identity.enrichment]`.
    let config = ServerConfig {
        cors_enabled: false,
        database_url: url,
        ..ServerConfig::default()
    };

    let outcome = Box::pin(fraiseql_server::build_server(config, build_schema().into())).await;

    let Err(error) = outcome else {
        panic!(
            "#1336: a schema whose reads are scoped by a DB-derived identity, in a \
             deployment that resolves none, must not boot. Every request reading an \
             enriched field answers \"enrichment did not run\", and every other request \
             is served without the fail-closed check the schema implies — a 100% failure \
             rate whose only previous symptom was in production."
        );
    };
    let message = error.to_string();
    assert!(
        message.contains("identity.enrichment"),
        "the refusal must name the config block an operator has to change, not just \
         fail: {message}"
    );
}

#[tokio::test]
async fn the_same_schema_boots_once_a_resolver_is_configured() {
    // The positive twin. Without it, a check that refused every boot would satisfy the
    // case above — and the seven cases before it never construct a `Server` at all.
    let Some(url) = try_database_url() else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };
    // Boot validates `[auth]` by discovery, so the issuer it names must be serving.
    let issuer = TestIssuer::start().await;

    let mut config = server_config(&issuer);
    config.database_url = url.clone();

    Box::pin(fraiseql_server::build_server(config, build_schema().into()))
        .await
        .expect("the identical schema must boot when [identity.enrichment] is enabled");
}

// ---------------------------------------------------------------------------
// The tenant arm (#1333's shape)
// ---------------------------------------------------------------------------

/// A tenant-keyed request resolves identity too.
///
/// This is the arm the plan for #1336 expected to fail. It would have, had the seam
/// gone where the issue suggested: a gate registered on `RuntimeConfig` is absent from
/// every per-tenant executor, because `create_tenant_executor` ends in
/// `Executor::new(...)` → `RuntimeConfig::default()` (#1333) — so the `Authorizer`, the
/// RLS policy and the `before:mutation` gate are all missing there today.
///
/// The producer seam is not on `RuntimeConfig`. It runs on the way in, from the
/// server's own state, before a tenant key is even resolved — so the tenant arm is
/// covered by construction rather than by remembering to wire a fourth constructor.
///
/// The registry entry here is built with `Executor::new` deliberately: that is exactly
/// what the tenant factory produces, `RuntimeConfig::default()` and all. A test that
/// registered a fully-configured executor would prove nothing about the real path.
async fn tenant_keyed_service() -> Option<(FraiseQLMcpService, TestIssuer)> {
    use fraiseql_server::tenancy::registry::TenantExecutorRegistry;

    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed(&adapter).await;

    let pool = sqlx::PgPool::connect(&url).await.expect("enrichment pool");
    let default_executor = Arc::new(Executor::new(build_schema(), Arc::new(adapter.clone())));
    let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(
        Arc::clone(&default_executor),
    ))));
    registry.upsert(TENANT_KEY, Arc::new(Executor::new(build_schema(), Arc::new(adapter))));

    let state = AppState::new(default_executor)
        .with_identity_resolver(Arc::new(IdentityResolver::postgres(
            enrichment_config(),
            pool,
            "tenant_id",
        )))
        .with_tenant_registry(registry);

    let issuer = TestIssuer::start().await;
    let service = FraiseQLMcpService::new(
        state,
        McpConfig {
            enabled: true,
            require_auth: true,
            ..McpConfig::default()
        },
    )
    .with_token_validator(Some(mcp_validator(&issuer).await));
    Some((service, issuer))
}

/// The registered tenant these two cases dispatch to.
const TENANT_KEY: &str = "p36tenant";

async fn tenant_keyed_call(
    mcp: &(FraiseQLMcpService, TestIssuer),
    sub: &str,
) -> rmcp::model::CallToolResult {
    tenant_keyed_call_as(mcp, sub, TENANT_KEY).await
}

async fn tenant_keyed_call_as(
    (service, issuer): &(FraiseQLMcpService, TestIssuer),
    sub: &str,
    tenant: &str,
) -> rmcp::model::CallToolResult {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("X-Tenant-ID", tenant.parse().expect("valid header value"));
    service
        .call_tool_authenticated(
            "audits",
            None,
            Some(token_for_tenant(issuer, sub, tenant)),
            format!("mcp-p36-tenant-{sub}"),
            &headers,
        )
        .await
}

#[tokio::test]
async fn a_tenant_keyed_request_is_refused_when_its_subject_does_not_resolve() {
    let Some(mcp) = tenant_keyed_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = tenant_keyed_call(&mcp, UNKNOWN_SUB).await;

    assert_eq!(
        result.is_error,
        Some(true),
        "a tenant-keyed request must fail closed on an unresolved subject exactly as a \\
         default-executor request does. Content: {:?}",
        result.content
    );
}

#[tokio::test]
async fn a_tenant_keyed_request_is_served_when_its_subject_resolves() {
    // The twin that makes the case above mean something: without it, a tenant key that
    // simply failed to dispatch — an unregistered key is an `Authorization` error —
    // would satisfy the refusal assertion while proving nothing about enrichment.
    let Some(mcp) = tenant_keyed_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = tenant_keyed_call(&mcp, KNOWN_SUB).await;

    assert_ne!(
        result.is_error,
        Some(true),
        "the tenant key is registered and the subject resolves, so this must be served \\
         — the refusal above has to come from enrichment, not from dispatch. \\
         Content: {:?}",
        result.content
    );
}

#[tokio::test]
async fn the_tenant_key_is_actually_honoured_by_these_cases() {
    // Without this the two cases above cannot tell "dispatched to the registered
    // tenant" from "the header was ignored and the default executor answered" — both
    // succeed. An *unregistered* key is refused rather than silently defaulted, so a
    // refusal here is proof the key reaches dispatch, which is what makes the pair
    // above a statement about tenant-keyed requests at all.
    let Some(mcp) = tenant_keyed_service().await else {
        eprintln!("skipping #1336 enrichment parity: DATABASE_URL not set");
        return;
    };

    let result = tenant_keyed_call_as(&mcp, KNOWN_SUB, "p36neverregistered").await;

    assert_eq!(
        result.is_error,
        Some(true),
        "an unregistered tenant key must be refused — if this is served, the header is \
         not reaching dispatch and the tenant cases prove nothing. Content: {:?}",
        result.content
    );
}

// ── /ws: a subscription is admitted through the same identity step ──────────────

/// [`build_schema`] plus `auditAdded`, a subscription with no row policy: what a
/// subscriber is admitted to rests on the identity step alone.
fn build_schema_with_subscription() -> CompiledSchema {
    let mut schema = build_schema();
    schema
        .subscriptions
        .push(fraiseql_core::schema::SubscriptionDefinition::new("auditAdded", "P36Audit"));
    schema.build_indexes();
    schema
}

/// Open `/ws` as the subject `token` names. `Err` carries the HTTP status of a refused
/// upgrade.
async fn ws_connect(
    base: &str,
    token: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    u16,
> {
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    let url = format!("{}/ws", base.replacen("http", "ws", 1));
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert(
        "Sec-WebSocket-Protocol",
        tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
    );
    headers.insert(
        "Authorization",
        tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    match tokio_tungstenite::connect_async(request).await {
        Ok((ws, _)) => Ok(ws),
        Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
        Err(e) => panic!("/ws connect failed for a reason other than a refusal: {e}"),
    }
}

/// Send `value` as a text frame and read text frames until one arrives.
async fn ws_exchange(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    value: Value,
) -> Value {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    ws.send(Message::Text(value.to_string().into())).await.unwrap();
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("an answer within 5s")
            .expect("the socket is open")
            .unwrap();
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

/// The control: a subject the actor table knows is admitted to `/ws` and its subscription
/// runs. If this ever reddens, the fixture is wrong and the refusal below means nothing.
#[tokio::test]
async fn ws_admits_a_subject_the_actor_table_knows() {
    let Some((base, _stop, issuer)) = start_with(build_schema_with_subscription()).await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let mut ws = ws_connect(&base, &token_for(&issuer, KNOWN_SUB)).await.expect("admitted");
    let ack = ws_exchange(&mut ws, json!({ "type": "connection_init" })).await;
    assert_eq!(ack["type"], "connection_ack", "{ack}");
    ws_exchange_subscribe_then_ping(&mut ws).await;
}

/// Subscribe to `auditAdded`, then ping: a refused subscription answers `error` (or
/// `complete`) before the `pong`.
async fn ws_exchange_subscribe_then_ping(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    use futures::SinkExt as _;
    use tokio_tungstenite::tungstenite::Message;

    let subscribe = json!({
        "type": "subscribe",
        "id": "op-1",
        "payload": { "query": "subscription { auditAdded { id } }" }
    });
    ws.send(Message::Text(subscribe.to_string().into())).await.unwrap();
    let mut answer = ws_exchange(ws, json!({ "type": "ping" })).await;
    // The server's own keep-alive pings are not the answer to ours.
    while answer["type"] == "ping" {
        answer = ws_exchange(ws, json!({ "type": "pong" })).await;
    }
    assert_eq!(answer["type"], "pong", "the subscription must run, not be refused: {answer}");
}

/// The refusal: a subject the actor table does not know is refused at the upgrade, as
/// `/graphql` refuses it, even for a subscription that declares no row policy.
#[tokio::test]
async fn ws_refuses_a_subject_the_actor_table_does_not_know() {
    let Some((base, _stop, issuer)) = start_with(build_schema_with_subscription()).await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    match ws_connect(&base, &token_for(&issuer, UNKNOWN_SUB)).await {
        Err(status) => assert_eq!(status, 403, "refused as /graphql refuses it"),
        Ok(mut ws) => {
            let ack = ws_exchange(&mut ws, json!({ "type": "connection_init" })).await;
            panic!("an unknown subject was admitted to /ws and answered {ack}");
        },
    }
}

/// A live subscription is admitted only while its subject is: once the actor table no
/// longer knows the subject, the next periodic re-check closes the connection with 4403,
/// the close code of the refusal its upgrade would now get.
#[tokio::test]
async fn ws_closes_a_subject_removed_from_the_actor_table_at_the_next_recheck() {
    use futures::StreamExt as _;
    use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

    let Some((base, _stop, issuer)) =
        Box::pin(start_over(build_schema_with_subscription(), |config| {
            short_identity_cache(config);
            config.subscription_auth_recheck_secs = 1;
        }))
        .await
    else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let mut ws = ws_connect(&base, &token_for(&issuer, KNOWN_SUB)).await.expect("admitted");
    let ack = ws_exchange(&mut ws, json!({ "type": "connection_init" })).await;
    assert_eq!(ack["type"], "connection_ack", "{ack}");
    ws_exchange_subscribe_then_ping(&mut ws).await;

    let url = try_database_url().unwrap();
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    let _: Vec<std::collections::HashMap<String, Value>> = adapter
        .execute_raw_query(&format!("DELETE FROM {ACTOR_TABLE} WHERE sub = '{KNOWN_SUB}'"))
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next())
            .await
            .expect("the connection outlived its subject's removal by more than 5 re-checks");
        match frame {
            Some(Ok(Message::Close(Some(close)))) => {
                assert_eq!(close.code, CloseCode::from(4403), "{close:?}");
                break;
            },
            Some(Ok(Message::Close(None))) | None => panic!("closed without a 4403 close frame"),
            Some(Ok(_)) => {},
            Some(Err(e)) => panic!("the socket failed instead of closing with 4403: {e}"),
        }
    }
}

/// A long `@stream` delivery is served only while its subject is admitted: once the actor
/// table no longer knows the subject, the next batch's re-check ends the delivery with a
/// `FORBIDDEN` error, the refusal `/graphql` would now give it.
#[tokio::test]
async fn graphql_stream_ends_when_its_subject_leaves_the_actor_table() {
    let mut schema = build_schema_without_consumer();
    schema.queries.push(
        TestQueryBuilder::new("slowAudits", "P36Audit")
            .returns_list(true)
            .with_sql_source(SLOW_AUDIT_VIEW)
            .build(),
    );
    schema.build_indexes();
    let Some((base, shutdown, issuer)) = Box::pin(start_over(schema, |config| {
        short_identity_cache(config);
        config.graphql_incremental_batch_size = Some(1);
    }))
    .await
    else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };

    // Remove the subject ~600 ms into a ~2 s delivery (5 rows, one per batch).
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let adapter = PostgresAdapter::new(&try_database_url().unwrap()).await.unwrap();
        let _: Vec<std::collections::HashMap<String, Value>> = adapter
            .execute_raw_query(&format!("DELETE FROM {ACTOR_TABLE} WHERE sub = '{KNOWN_SUB}'"))
            .await
            .unwrap();
    });

    let (status, body) = graphql_stream(
        &base,
        "{ slowAudits @stream(initialCount: 1) { id } }",
        &token_for(&issuer, KNOWN_SUB),
    )
    .await;
    assert_eq!(status, 200, "the delivery starts while the subject is known. Body: {body}");
    assert!(
        body.contains("FORBIDDEN"),
        "the delivery must end with the refusal /graphql now gives the subject. Body: {body}"
    );
    let delivered = body.matches("\"id\":").count();
    assert!(delivered < ROWS_A + ROWS_B, "it ends before every row. Body: {body}");

    let _ = shutdown.send(());
}

// ---------------------------------------------------------------------------
// A long `@stream` delivery is served as its subject is identified at each batch
// ---------------------------------------------------------------------------

/// The actor table of the role cases: [`KNOWN_SUB`] holds the role its `role` column names.
const ROLE_ACTOR_TABLE: &str = "tf_p36_role_actor";
const SECRET_TABLE: &str = "tf_p36_secret";
const SECRET_VIEW: &str = "v_p36_secret";
/// Numbers each read of the role, so the test can hold each one apart.
const GATE_CALLS: &str = "p36_gate_calls";
/// The first advisory lock key: read `n` of the role waits on `GATE_BASE + n`.
const GATE_BASE: i64 = 7_000;
/// The keys the test holds, more than the reads one delivery makes.
const GATE_KEYS: i64 = 40;
const SECRET_ROWS: usize = 5;

/// The role fixture: an actor table with a role, the rows whose `secret` only `auditor`
/// reads, and the function `[identity.enrichment]` reads the role through. Each call of
/// it takes the next number and waits on that number's advisory lock, so a test holding
/// the locks releases the reads one at a time.
async fn seed_roles(adapter: &PostgresAdapter, role: &str) {
    let mut stmts = vec![
        format!("DROP VIEW IF EXISTS {SECRET_VIEW}"),
        format!("DROP TABLE IF EXISTS {SECRET_TABLE}"),
        "DROP FUNCTION IF EXISTS p36_gated_actor(text)".to_string(),
        format!("DROP TABLE IF EXISTS {ROLE_ACTOR_TABLE}"),
        format!("DROP SEQUENCE IF EXISTS {GATE_CALLS}"),
        format!("CREATE SEQUENCE {GATE_CALLS}"),
        format!(
            "CREATE TABLE {ROLE_ACTOR_TABLE} (sub text PRIMARY KEY, org_id text NOT NULL, \
             role text NOT NULL)"
        ),
        format!("INSERT INTO {ROLE_ACTOR_TABLE} VALUES ('{KNOWN_SUB}', '{KNOWN_ORG}', '{role}')"),
        format!(
            "CREATE FUNCTION p36_gated_actor(s text) RETURNS TABLE (org_id text, role text) \
             LANGUAGE plpgsql AS $$ BEGIN \
             PERFORM pg_advisory_xact_lock_shared({GATE_BASE} + nextval('{GATE_CALLS}')); \
             RETURN QUERY SELECT a.org_id, a.role FROM {ROLE_ACTOR_TABLE} a WHERE a.sub = s; \
             END $$"
        ),
        format!("CREATE TABLE {SECRET_TABLE} (id bigint PRIMARY KEY, data jsonb NOT NULL)"),
    ];
    for n in 1..=SECRET_ROWS {
        let data = json!({"id": n, "label": format!("row-{n}"), "secret": format!("secret-{n}")});
        stmts.push(format!("INSERT INTO {SECRET_TABLE} VALUES ({n}, '{data}'::jsonb)"));
    }
    stmts.push(format!("CREATE VIEW {SECRET_VIEW} AS SELECT id, data FROM {SECRET_TABLE}"));
    for stmt in stmts {
        let _: Vec<std::collections::HashMap<String, Value>> =
            adapter.execute_raw_query(&stmt).await.expect("role fixture setup");
    }
}

/// [`build_schema_without_consumer`], plus `secrets`: `secret` is read only with
/// `read:secret`, which `auditor` grants, and is masked otherwise.
fn build_schema_with_secrets() -> CompiledSchema {
    let mut schema = build_schema_without_consumer();
    let mut secret = TestFieldBuilder::new("secret", FieldType::String).build();
    secret.nullable = true;
    let secret = secret
        .with_requires_scope("read:secret")
        .with_on_deny(fraiseql_core::schema::FieldDenyPolicy::Mask);
    let mut item = TestTypeBuilder::new("P36Secret", SECRET_VIEW)
        .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
        .with_field(TestFieldBuilder::new("label", FieldType::String).build())
        .build();
    item.fields.push(secret);
    schema.types.push(item);
    schema.queries.push(
        TestQueryBuilder::new("secrets", "P36Secret")
            .returns_list(true)
            .with_sql_source(SECRET_VIEW)
            .build(),
    );
    let mut security = fraiseql_core::schema::SecurityConfig::default();
    security.add_role(fraiseql_core::schema::RoleDefinition::new(
        "auditor",
        vec!["read:secret".to_string()],
    ));
    schema.security = Some(security);
    schema.build_indexes();
    schema
}

/// A mount whose `[identity.enrichment]` grants the role through `p36_gated_actor`, never
/// cached, streaming one row per batch.
async fn start_with_roles(role: &str) -> Option<Mount> {
    let url = try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.expect("connect to the test database");
    seed_roles(&adapter, role).await;
    Box::pin(start_over(build_schema_with_secrets(), |config| {
        config.identity = serde_json::from_value(json!({
            "enrichment": {
                "enabled": true,
                "query": "SELECT org_id, role FROM p36_gated_actor($sub)",
                "map": {"org_id": "org_id"},
                "roles": "role",
                "cache_ttl_secs": 0,
            }
        }))
        .expect("[identity.enrichment] config");
        config.graphql_incremental_batch_size = Some(1);
    }))
    .await
}

/// The lowest gate key a read of the role is waiting on, once one is.
async fn next_gated_read(pool: &sqlx::PgPool) -> i64 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let waiting: Option<i64> = sqlx::query_scalar(
            "SELECT min(objid)::bigint FROM pg_locks WHERE locktype = 'advisory' AND NOT granted",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if let Some(key) = waiting {
            return key;
        }
        assert!(std::time::Instant::now() < deadline, "no read of the role came to wait");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// `POST /graphql` negotiated to `text/event-stream`, read as it arrives into `buffer`.
fn graphql_stream_into(
    base: &str,
    query: &'static str,
    token: String,
    buffer: Arc<std::sync::Mutex<String>>,
) -> tokio::task::JoinHandle<u16> {
    let url = format!("{base}/graphql");
    tokio::spawn(async move {
        let mut response = reqwest::Client::new()
            .post(url)
            .header("authorization", format!("Bearer {token}"))
            .header("accept", "text/event-stream")
            .json(&json!({ "query": query }))
            .send()
            .await
            .expect("GraphQL POST negotiated to SSE");
        let status = response.status().as_u16();
        while let Some(chunk) = response.chunk().await.expect("event stream") {
            buffer.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk));
        }
        status
    })
}

/// Which rows a delivery carried, in order, and whether each carried its secret.
fn secrets_delivered(body: &str) -> Vec<(usize, bool)> {
    (1..=SECRET_ROWS)
        .filter(|n| body.contains(&format!("row-{n}")))
        .map(|n| (n, body.contains(&format!("secret-{n}"))))
        .collect()
}

const SECRETS_STREAM: &str = "{ secrets @stream(initialCount: 1) { id label secret } }";

/// A long `@stream` delivery is served as its subject is identified at each batch, not as
/// it was when it started: once the subject loses the role that unmasks a field, the
/// following batches come masked, in the same delivery.
#[tokio::test]
async fn graphql_stream_narrows_once_its_subject_loses_a_role() {
    let Some((base, shutdown, issuer)) = start_with_roles("auditor").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let pool = sqlx::PgPool::connect(&try_database_url().unwrap()).await.unwrap();
    let mut held = pool.acquire().await.unwrap();
    for key in GATE_BASE + 1..=GATE_BASE + GATE_KEYS {
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut *held)
            .await
            .unwrap();
    }

    let buffer = Arc::new(std::sync::Mutex::new(String::new()));
    let delivery = graphql_stream_into(
        &base,
        SECRETS_STREAM,
        token_for(&issuer, KNOWN_SUB),
        Arc::clone(&buffer),
    );
    // Release reads of the role one at a time until the first rows have arrived: the read
    // waiting then is a batch's re-check, and the role is withdrawn before it runs.
    let key = loop {
        let key = next_gated_read(&pool).await;
        if buffer.lock().unwrap().contains("secret-1") {
            break key;
        }
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .execute(&mut *held)
            .await
            .unwrap();
    };
    sqlx::query("UPDATE tf_p36_role_actor SET role = 'viewer'")
        .execute(&pool)
        .await
        .unwrap();
    for key in key..=GATE_BASE + GATE_KEYS {
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .execute(&mut *held)
            .await
            .unwrap();
    }
    let status = delivery.await.unwrap();
    let body = buffer.lock().unwrap().clone();
    let _ = shutdown.send(());

    assert_eq!(status, 200, "Body: {body}");
    let delivered = secrets_delivered(&body);
    assert_eq!(delivered.len(), SECRET_ROWS, "every row, in one delivery. Body: {body}");
    assert!(delivered[0].1, "the granted role unmasks the first row. Body: {body}");
    let first_masked = delivered
        .iter()
        .position(|(_, secret)| !secret)
        .unwrap_or_else(|| panic!("the batches after the role is withdrawn are masked: {body}"));
    assert!(
        delivered[first_masked..].iter().all(|(_, secret)| !secret),
        "every batch after the withdrawal is masked. Body: {body}"
    );
    assert!(!body.contains("\"errors\""), "the delivery goes on. Body: {body}");
}

/// Re-checks that find the subject as it was are invisible: each row arrives once, as the
/// first did, and the delivery completes once.
#[tokio::test]
async fn graphql_stream_rechecks_of_an_unchanged_subject_change_nothing() {
    let Some((base, shutdown, issuer)) = start_with_roles("auditor").await else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let (status, body) =
        graphql_stream(&base, SECRETS_STREAM, &token_for(&issuer, KNOWN_SUB)).await;
    let _ = shutdown.send(());

    assert_eq!(status, 200, "Body: {body}");
    assert_eq!(
        secrets_delivered(&body),
        (1..=SECRET_ROWS).map(|n| (n, true)).collect::<Vec<_>>(),
        "every row once, unmasked. Body: {body}"
    );
    for n in 1..=SECRET_ROWS {
        assert_eq!(body.matches(&format!("\"row-{n}\"")).count(), 1, "row {n} once: {body}");
    }
    assert_eq!(body.matches("\"hasNext\":false").count(), 1, "one completion. Body: {body}");
    assert!(!body.contains("\"errors\""), "Body: {body}");
}

// ---------------------------------------------------------------------------
// A long `@stream` delivery admitted by an API key is served while the key is
// ---------------------------------------------------------------------------

const KEYED_TABLE: &str = "tf_p36_keyed";
const KEYED_VIEW: &str = "v_p36_keyed";
/// Numbers each row the keyed view reads, so the test can hold each one apart.
const KEYED_CALLS: &str = "p36_keyed_calls";
/// The first advisory lock key: row read `n` waits on `KEYED_BASE + n`.
const KEYED_BASE: i64 = 8_000;
const KEYED_KEYS: i64 = 60;
const KEYED_ROWS: usize = 5;

/// Rows whose every read takes the next number and waits on that number's advisory
/// lock, so a test holding the locks releases the reads one at a time.
async fn seed_keyed(adapter: &PostgresAdapter) {
    let mut stmts = vec![
        format!("DROP VIEW IF EXISTS {KEYED_VIEW}"),
        "DROP FUNCTION IF EXISTS p36_keyed_gate()".to_string(),
        format!("DROP TABLE IF EXISTS {KEYED_TABLE}"),
        format!("DROP SEQUENCE IF EXISTS {KEYED_CALLS}"),
        format!("CREATE SEQUENCE {KEYED_CALLS}"),
        format!(
            "CREATE FUNCTION p36_keyed_gate() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ \
             BEGIN PERFORM pg_advisory_xact_lock_shared({KEYED_BASE} + nextval('{KEYED_CALLS}')); \
             RETURN true; END $$"
        ),
        format!("CREATE TABLE {KEYED_TABLE} (id bigint PRIMARY KEY, data jsonb NOT NULL)"),
    ];
    for n in 1..=KEYED_ROWS {
        let data = json!({"id": n, "label": format!("keyed-{n}")});
        stmts.push(format!("INSERT INTO {KEYED_TABLE} VALUES ({n}, '{data}'::jsonb)"));
    }
    stmts.push(format!(
        "CREATE VIEW {KEYED_VIEW} AS SELECT id, data FROM {KEYED_TABLE} WHERE p36_keyed_gate()"
    ));
    for stmt in stmts {
        let _: Vec<std::collections::HashMap<String, Value>> =
            adapter.execute_raw_query(&stmt).await.expect("keyed fixture setup");
    }
}

/// A mount admitting by the Postgres-stored API keys, looked up again at every re-check,
/// streaming `keyedRows` one row per batch; a key it admits, with its selector; and the
/// database it runs on, whose control role holds the keys.
async fn start_with_api_keys() -> Option<(Mount, String, String, common::control::SeparatedDatabase)>
{
    let db = common::control::database_or_skip("enrichment_api_keys").await?;
    let adapter = PostgresAdapter::new(&db.engine_url())
        .await
        .expect("connect to the test database");
    seed_keyed(&adapter).await;
    let store = fraiseql_server::api_key::postgres::PgApiKeyStore::new(db.control_pool().await);
    store.ensure_schema().await.expect("the key table");
    let (key, record) = store
        .create_key(&format!("p36-keyed-{}", std::process::id()), &["read:*".to_string()], None)
        .await
        .expect("create key");

    let mut schema = build_schema_without_consumer();
    schema.types.push(
        TestTypeBuilder::new("P36Keyed", KEYED_VIEW)
            .with_field(TestFieldBuilder::new("id", FieldType::Int).build())
            .with_field(TestFieldBuilder::new("label", FieldType::String).build())
            .build(),
    );
    schema.queries.push(
        TestQueryBuilder::new("keyedRows", "P36Keyed")
            .returns_list(true)
            .with_sql_source(KEYED_VIEW)
            .build(),
    );
    let security = fraiseql_core::schema::SecurityConfig {
        api_keys: Some(fraiseql_core::schema::ApiKeySecurityConfig {
            enabled:        true,
            header:         "x-api-key".into(),
            hash_algorithm: "sha256".into(),
            storage:        "postgres".into(),
            static_keys:    vec![],
        }),
        ..fraiseql_core::schema::SecurityConfig::default()
    };
    schema.security = Some(security);
    schema.build_indexes();
    let mount = Box::pin(start_over_on(Some(&db), schema, |config| {
        // The key is the principal: no bearer is required and no actor table admits it.
        config.auth = config.auth.take().map(|mut auth| {
            auth.required = false;
            auth
        });
        config.identity = serde_json::from_value(json!({})).expect("no enrichment");
        config.graphql_incremental_batch_size = Some(1);
        config.subscription_auth_recheck_secs = 0;
    }))
    .await?;
    Some((mount, key, record.selector, db))
}

/// A long `@stream` delivery admitted by an API key ends once the key no longer
/// authenticates: the next batch's re-check looks the key up again and the delivery ends
/// with `UNAUTHENTICATED`, before every row.
#[tokio::test]
async fn graphql_stream_admitted_by_a_key_ends_once_the_key_is_revoked() {
    let Some(((base, shutdown, _issuer), key, selector, db)) = start_with_api_keys().await else {
        return;
    };
    // The gates are locks held per database: taken on the one the server runs on.
    let pool = db.admin_pool().await;
    let mut held = pool.acquire().await.unwrap();
    for gate in KEYED_BASE + 1..=KEYED_BASE + KEYED_KEYS {
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(gate)
            .execute(&mut *held)
            .await
            .unwrap();
    }

    let buffer = Arc::new(std::sync::Mutex::new(String::new()));
    let url = format!("{base}/graphql");
    let delivery = {
        let buffer = Arc::clone(&buffer);
        tokio::spawn(async move {
            let mut response = reqwest::Client::new()
                .post(url)
                .header("x-api-key", key)
                .header("accept", "text/event-stream")
                .json(&json!({ "query": "{ keyedRows @stream(initialCount: 1) { id label } }" }))
                .send()
                .await
                .expect("GraphQL POST negotiated to SSE");
            let status = response.status().as_u16();
            while let Some(chunk) = response.chunk().await.expect("event stream") {
                buffer.lock().unwrap().push_str(&String::from_utf8_lossy(&chunk));
            }
            status
        })
    };
    // Release row reads one at a time until the first row has arrived: the read waiting
    // then belongs to a batch whose re-check ran before the key is revoked; the batch
    // after it re-checks after.
    let gate = loop {
        let gate = next_gated_read(&pool).await;
        if buffer.lock().unwrap().contains("keyed-1") {
            break gate;
        }
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(gate)
            .execute(&mut *held)
            .await
            .unwrap();
    };
    let store = fraiseql_server::api_key::postgres::PgApiKeyStore::new(db.control_pool().await);
    store.revoke(&selector).await.expect("revoke the key");
    for gate in gate..=KEYED_BASE + KEYED_KEYS {
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(gate)
            .execute(&mut *held)
            .await
            .unwrap();
    }
    let status = delivery.await.unwrap();
    let body = buffer.lock().unwrap().clone();
    let _ = shutdown.send(());

    assert_eq!(status, 200, "the delivery starts while the key authenticates. Body: {body}");
    assert!(body.contains("UNAUTHENTICATED"), "it ends unauthenticated. Body: {body}");
    let delivered = (1..=KEYED_ROWS).filter(|n| body.contains(&format!("keyed-{n}\""))).count();
    assert!(delivered < KEYED_ROWS, "it ends before every row. Body: {body}");
}
