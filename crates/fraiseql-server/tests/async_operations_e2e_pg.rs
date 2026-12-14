//! #391 end to end against PostgreSQL: durable submit / status / cancel, with
//! each of P19's six saga-recovery failure modes pinned by its own test.
//!
//! The HTTP tests drive the production mount (`Server::serve_on_listener` with
//! a real pool, `[auth]` trusting the ES256 test issuer, and live workers); the claim/recovery
//! semantics drive `AsyncOperationStore` directly, with no server and so no worker — they are
//! about what the store's conditional UPDATEs allow, simulating a dead worker needs a hand on
//! `heartbeat_at`, and a live worker polls the same `claim` and takes the rows they plant.
//! Multi-tenant execution routing rides the same `tenancy::dispatch` seam as `/graphql` and MCP
//! (#858's two-tenant e2e pins that seam); here the recorded `tenant_key` is asserted through
//! submission and the single-tenant dispatch path, and the worker is driven under a tenant
//! registry to show it dispatches to the stored tenant.
//!
//! Self-skips when no `DATABASE_URL` is set (no `#[ignore]`), so it is inert in
//! the database-free `test` leg and runs in the Dagger `integration: server`
//! suite.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** owns `_system.async_operations` (`TRUNCATE`d per test) and a
//! `p29_async` schema → run `--test-threads=1`.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable
#![allow(clippy::future_not_send, clippy::cast_precision_loss)] // Reason: test code — single-runtime futures; small backdate values

mod common;

use std::{sync::Arc, time::Duration};

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::{DatabaseAdapter as _, UserId},
    runtime::Executor,
    schema::{
        ArgumentDefinition, CompiledSchema, ErrorSanitizationConfig, FieldDefinition, FieldType,
        MutationDefinition, MutationOperation, QueryDefinition, SecurityConfig, TypeDefinition,
    },
    security::SecurityContext,
};
use fraiseql_server::{
    async_operations::{AsyncOperationStore, AsyncOperationsRuntime, worker},
    request_scope::RequestScope,
    routes::graphql::AppState,
    server_config::{AsyncOperationsConfig, ServerConfig},
    tenancy::registry::TenantExecutorRegistry,
};
use fraiseql_test_support::{issuer::TestIssuer, try_database_url};
use serde_json::{Value, json};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};
use uuid::Uuid;

const SCHEMA: &str = "p29_async";

/// The audit records written in this process, kept: installed by every rig before it
/// serves or runs a worker, so it is the process's logger.
#[cfg(feature = "auth")]
mod ledger {
    use std::sync::{Arc, LazyLock, Mutex};

    use fraiseql_auth::audit::logger::{
        AuditEntry, AuditLogger, get_audit_logger, init_audit_logger,
    };

    pub struct Ledger(Mutex<Vec<AuditEntry>>);

    impl AuditLogger for Ledger {
        fn log_entry(&self, entry: AuditEntry) {
            self.0.lock().unwrap().push(entry);
        }
    }

    static LEDGER: LazyLock<Arc<Ledger>> = LazyLock::new(|| {
        let ledger = Arc::new(Ledger(Mutex::new(Vec::new())));
        init_audit_logger(ledger.clone());
        ledger
    });

    /// Install the ledger, and check it is the logger records are written to: a cell that
    /// asserts no record would otherwise pass on a logger that keeps none.
    pub fn install() {
        let ledger = Arc::clone(&LEDGER);
        let logger = get_audit_logger();
        assert!(
            std::ptr::addr_eq(Arc::as_ptr(&logger), Arc::as_ptr(&ledger)),
            "the ledger is the process's audit logger"
        );
    }

    /// The records naming `subject` written since the last call for it, taken.
    pub fn take_for(subject: &str) -> Vec<AuditEntry> {
        install();
        let mut entries = LEDGER.0.lock().unwrap();
        let (taken, kept) =
            entries.drain(..).partition(|entry| entry.subject.as_deref() == Some(subject));
        *entries = kept;
        taken
    }
}

async fn exec(adapter: &PostgresAdapter, sql: &str) {
    let _: Vec<std::collections::HashMap<String, Value>> = adapter
        .execute_raw_query(sql)
        .await
        .unwrap_or_else(|e| panic!("fixture `{sql}`: {e}"));
}

async fn provision(adapter: &PostgresAdapter) {
    let stmts = vec![
        "CREATE SCHEMA IF NOT EXISTS app".to_string(),
        "DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',\
         'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',\
         'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;"
            .to_string(),
        "DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, state_changed \
         BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, http_status \
         SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB, \
         updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$;"
            .to_string(),
        // This suite is about the operations table, not the change-log; give the
        // outbox a fresh compatible table so mutations write without ambient
        // interference (the #936 discipline: own what you assert on).
        format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
        format!("CREATE SCHEMA {SCHEMA}"),
        format!("CREATE TABLE {SCHEMA}.tb_item (id uuid PRIMARY KEY, label text NOT NULL)"),
        format!(
            "CREATE VIEW {SCHEMA}.v_item AS SELECT id, jsonb_build_object('id', id, 'label', \
             label) AS data FROM {SCHEMA}.tb_item"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_create_item(p_label text) \
             RETURNS app.mutation_response LANGUAGE plpgsql AS $$ \
             DECLARE v app.mutation_response; n uuid; BEGIN \
             n := gen_random_uuid(); \
             INSERT INTO {SCHEMA}.tb_item (id, label) VALUES (n, p_label); \
             v.succeeded := true; v.state_changed := true; v.message := 'created'; \
             v.entity_type := 'AsyncItem'; v.entity_id := n; \
             v.entity := jsonb_build_object('id', n, 'label', p_label); \
             RETURN v; END; $$"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_fail_item(p_label text) \
             RETURNS app.mutation_response LANGUAGE plpgsql AS $$ \
             BEGIN RAISE EXCEPTION 'deliberate failure for %', p_label; END; $$"
        ),
    ];
    // #942/#982: the change-log table comes from the ONE shared provisioner
    // (migration-08 contract), one statement per exec call.
    let mut stmts = stmts;
    stmts.extend(fraiseql_test_support::changelog::entity_change_log_provision_statements());

    for stmt in stmts {
        exec(adapter, stmt.as_str()).await;
    }
}

fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();

    let mut item = TypeDefinition::new("AsyncItem", format!("{SCHEMA}.v_item"));
    item.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::new("label", FieldType::String),
    ];
    schema.types.push(item);

    schema.queries.push(
        QueryDefinition::new("items", "AsyncItem")
            .returning_list()
            .with_sql_source(format!("{SCHEMA}.v_item")),
    );

    for (name, function) in [
        ("createItem", "fn_create_item"),
        ("failItem", "fn_fail_item"),
    ] {
        let mut m = MutationDefinition::new(name, "AsyncItem");
        m.sql_source = Some(format!("{SCHEMA}.{function}"));
        m.operation = MutationOperation::Insert {
            table: "tb_item".to_string(),
        };
        m.arguments = vec![ArgumentDefinition::new("label", FieldType::String)];
        schema.mutations.push(m);
    }
    schema.build_indexes();
    schema
}

/// How often the booted server's worker claims a queued operation.
const POLL_INTERVAL_MS: u64 = 100;

fn config(issuer: &TestIssuer) -> ServerConfig {
    ServerConfig {
        auth: Some(common::test_issuer::oidc_config(issuer, true)),
        async_operations: Some(AsyncOperationsConfig {
            operations: vec!["createItem".to_string(), "failItem".to_string()],
            workers: 1,
            poll_interval_ms: POLL_INTERVAL_MS,
            ..AsyncOperationsConfig::default()
        }),
        cors_enabled: false,
        ..ServerConfig::default()
    }
}

struct Rig {
    url:       String,
    pool:      PgPool,
    client:    reqwest::Client,
    _shutdown: tokio::sync::oneshot::Sender<()>,
    /// The issuer the server's `[auth]` trusts. It outlives the server: the validator
    /// fetches its key set on first use.
    issuer:    TestIssuer,
}

/// Boot the REAL server (auth layer, mounted routes, live workers) on an
/// ephemeral port, with a database pool so `[async_operations]` boots.
async fn boot() -> Option<Rig> {
    Box::pin(boot_over(schema())).await
}

/// `boot`, serving `schema`.
async fn boot_over(schema: CompiledSchema) -> Option<Rig> {
    let url = try_database_url()?;
    #[cfg(feature = "auth")]
    ledger::install();
    let adapter = PostgresAdapter::new(&url).await.expect("adapter");
    provision(&adapter).await;
    let pool = PgPoolOptions::new().max_connections(4).connect(&url).await.expect("pool");
    // The server runs no DDL: `_system.async_operations` is provisioned before it boots.
    AsyncOperationStore::new(pool.clone())
        .init()
        .await
        .expect("init _system.async_operations");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let issuer = TestIssuer::start().await;
    let config = ServerConfig {
        database_url: url.clone(),
        ..config(&issuer)
    };
    let server = Box::pin(fraiseql_server::build_server(config, schema.into()))
        .await
        .expect("the server builds");

    // Fresh slate for the assertions below.
    sqlx::query("TRUNCATE _system.async_operations")
        .execute(&pool)
        .await
        .expect("truncate");

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
            .expect("server task");
    });
    tokio::time::sleep(Duration::from_millis(80)).await;

    Some(Rig {
        url: format!("http://127.0.0.1:{port}"),
        pool,
        client: reqwest::Client::new(),
        _shutdown: tx,
        issuer,
    })
}

impl Rig {
    /// A bearer token for `sub`, from the issuer the server trusts.
    fn mint_token(&self, sub: &str) -> String {
        self.issuer.mint(&self.issuer.claims().set("sub", sub))
    }

    async fn submit(
        &self,
        operation: &str,
        query: &str,
        variables: Value,
        token: &str,
        idempotency_key: Option<&str>,
    ) -> (u16, Value) {
        let mut req = self
            .client
            .post(format!("{}/operations/v1/{operation}", self.url))
            .bearer_auth(token)
            .json(&json!({ "query": query, "variables": variables }));
        if let Some(k) = idempotency_key {
            req = req.header("idempotency-key", k);
        }
        let resp = req.send().await.expect("submit");
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn status(&self, op_id: &str, token: &str) -> (u16, Value) {
        let resp = self
            .client
            .get(format!("{}/operations/v1/{op_id}", self.url))
            .bearer_auth(token)
            .send()
            .await
            .expect("status");
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    /// Poll until the operation reaches a terminal state (or time out).
    async fn wait_terminal(&self, op_id: &str, token: &str) -> Value {
        for _ in 0..100 {
            let (code, body) = self.status(op_id, token).await;
            assert_eq!(code, 200, "status must stay readable: {body}");
            let s = body["status"].as_str().unwrap_or_default();
            if s == "succeeded" || s == "failed" || s == "cancelled" {
                return body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("operation {op_id} never reached a terminal state");
    }
}

/// The recovery tests' rig: the store over a pool, with no server and so no worker. A
/// booted server's worker polls the same `claim` the tests call and would take the rows
/// they plant, or hold one locked so the test's `SKIP LOCKED` passes it over.
struct StoreRig {
    pool:  PgPool,
    store: AsyncOperationStore,
}

/// A [`StoreRig`] over a fresh `_system.async_operations`.
async fn store_rig() -> Option<StoreRig> {
    let url = try_database_url()?;
    #[cfg(feature = "auth")]
    ledger::install();
    let pool = PgPoolOptions::new().max_connections(4).connect(&url).await.expect("pool");
    let rig = StoreRig::over(pool);
    rig.store.init().await.expect("init _system.async_operations");
    sqlx::query("TRUNCATE _system.async_operations")
        .execute(&rig.pool)
        .await
        .expect("truncate");
    Some(rig)
}

impl StoreRig {
    fn over(pool: PgPool) -> Self {
        Self {
            store: AsyncOperationStore::new(pool.clone()),
            pool,
        }
    }

    /// Insert a row directly in a given state (the recovery tests' fixture).
    async fn plant(&self, state: &str, heartbeat_age_secs: i64) -> Uuid {
        let row = sqlx::query(
            "INSERT INTO _system.async_operations
               (submitter, operation, document, security_context, state, max_attempts,
                claim_token, heartbeat_at, attempts)
             VALUES ('planter', 'createItem', 'mutation { createItem { id } }', '{}', $1, 3,
                     gen_random_uuid(), now() - make_interval(secs => $2), 1)
             RETURNING op_id",
        )
        .bind(state)
        .bind(heartbeat_age_secs as f64)
        .fetch_one(&self.pool)
        .await
        .expect("plant row");
        row.get("op_id")
    }

    async fn row_state(&self, op_id: Uuid) -> (String, i32) {
        sqlx::query("SELECT state, attempts FROM _system.async_operations WHERE op_id = $1")
            .bind(op_id)
            .fetch_one(&self.pool)
            .await
            .map(|r| (r.get::<String, _>("state"), r.get::<i32, _>("attempts")))
            .expect("row present")
    }
}

// ── The happy path, through the production mount ─────────────────────────────

#[tokio::test]
async fn submit_executes_through_the_real_pipeline_and_succeeds() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP submit_executes: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-user-1");

    let (code, body) = rig
        .submit(
            "createItem",
            "mutation Create($label: String!) { createItem(label: $label) { id label } }",
            json!({ "label": "made-async" }),
            &token,
            None,
        )
        .await;
    assert_eq!(code, 202, "submission returns immediately: {body}");
    assert_eq!(body["status"], "queued");
    let op_id = body["op_id"].as_str().expect("op_id returned").to_string();

    let terminal = rig.wait_terminal(&op_id, &token).await;
    assert_eq!(terminal["status"], "succeeded", "envelope: {terminal}");
    assert_eq!(
        terminal["result"]["data"]["createItem"]["label"], "made-async",
        "the stored result is the real GraphQL envelope"
    );

    // The write REALLY happened — same pipeline as /graphql, against the DB.
    // Reason: test SQL built from names and values this test defines.
    let n: i64 = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) AS n FROM {SCHEMA}.tb_item WHERE label = 'made-async'"
    )))
    .fetch_one(&rig.pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(n, 1, "the mutation executed exactly once");
}

/// A declared input rule holds a submitted operation as it holds a `/graphql` write:
/// `createItem` takes `input: LabelInput`, whose `label` declares `email`. `"x"` fails
/// the operation and writes no row; an address succeeds (the control).
#[tokio::test]
async fn a_declared_input_rule_refuses_an_async_write_before_sql() {
    let mut schema = schema();
    schema.input_types.push(
        fraiseql_core::schema::InputObjectDefinition::new("LabelInput").with_field(
            fraiseql_core::schema::InputFieldDefinition::new("label", "String")
                .with_validation_rule(fraiseql_core::validation::ValidationRule::Email),
        ),
    );
    let create = schema.mutations.iter_mut().find(|m| m.name == "createItem").unwrap();
    create.arguments = vec![ArgumentDefinition::new(
        "input",
        FieldType::Object("LabelInput".to_string()),
    )];
    schema.build_indexes();
    let Some(rig) = Box::pin(boot_over(schema)).await else {
        eprintln!("SKIP a_declared_input_rule: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-rules");
    let document = "mutation Label($input: LabelInput!) { createItem(input: $input) { id } }";
    let rows = |label: &'static str| {
        let pool = rig.pool.clone();
        async move {
            // Reason: test SQL built from names and values this test defines.
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT count(*) AS n FROM {SCHEMA}.tb_item WHERE label = '{label}'"
            )))
            .fetch_one(&pool)
            .await
            .unwrap()
            .get::<i64, _>("n")
        }
    };

    for (label, refused) in [("x", true), ("ada@example.org", false)] {
        let (code, body) = rig
            .submit("createItem", document, json!({ "input": { "label": label } }), &token, None)
            .await;
        assert_eq!(code, 202, "{body}");
        let op_id = body["op_id"].as_str().unwrap().to_string();
        let terminal = rig.wait_terminal(&op_id, &token).await;
        if refused {
            assert_eq!(terminal["status"], "failed", "{terminal}");
            let error = terminal["error"].as_str().unwrap_or_default();
            assert!(error.contains("input.label") && error.contains("`email`"), "{terminal}");
            assert_eq!(rows(label).await, 0, "the function never ran");
        } else {
            assert_eq!(terminal["status"], "succeeded", "the control runs: {terminal}");
            assert_eq!(rows(label).await, 1, "the control's row is written");
        }
    }
}

/// P19 mode 4: the same `Idempotency-Key` + body replays the same `op_id`; the
/// operation is stored and executed once.
#[tokio::test]
async fn idempotent_submission_returns_the_same_op_id_once() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP idempotent_submission: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-user-2");
    let q = "mutation Create($label: String!) { createItem(label: $label) { id } }";

    let (c1, b1) = rig
        .submit("createItem", q, json!({"label": "idem"}), &token, Some("key-1"))
        .await;
    let (c2, b2) = rig
        .submit("createItem", q, json!({"label": "idem"}), &token, Some("key-1"))
        .await;
    assert_eq!((c1, c2), (202, 202));
    assert_eq!(b1["op_id"], b2["op_id"], "replayed submission returns the SAME op_id");

    let rows: i64 = sqlx::query("SELECT count(*) AS n FROM _system.async_operations")
        .fetch_one(&rig.pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(rows, 1, "one stored operation, not a duplicate");

    // Same key, DIFFERENT body → conflict, not a second operation.
    let (c3, _) = rig
        .submit("createItem", q, json!({"label": "other"}), &token, Some("key-1"))
        .await;
    assert_eq!(c3, 422, "a reused key with a different body is refused");
}

/// P19 mode 6: status is read from the stored row — flip the row by hand and
/// the API reports exactly that, nothing inferred.
#[tokio::test]
async fn status_reads_the_stored_row() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP status_reads_stored: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-user-3");
    let (_, body) = rig
        .submit(
            "createItem",
            "mutation { createItem(label: \"probe\") { id } }",
            json!({}),
            &token,
            None,
        )
        .await;
    let op_id = body["op_id"].as_str().unwrap().to_string();
    rig.wait_terminal(&op_id, &token).await;

    sqlx::query(
        "UPDATE _system.async_operations SET state = 'failed', error = 'planted-by-test' \
         WHERE op_id = $1::uuid",
    )
    .bind(&op_id)
    .execute(&rig.pool)
    .await
    .unwrap();

    let (_, status) = rig.status(&op_id, &token).await;
    assert_eq!(status["status"], "failed", "the API reports the ROW: {status}");
    assert_eq!(status["error"], "planted-by-test");
}

/// A failing execution records its error terminally (P19 mode 3: results are
/// never discarded) and respects `max_attempts = 1` (no silent retry).
#[tokio::test]
async fn failed_execution_records_the_error() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP failed_execution: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-user-4");
    let (_, body) = rig
        .submit(
            "failItem",
            "mutation { failItem(label: \"boom\") { id } }",
            json!({}),
            &token,
            None,
        )
        .await;
    let op_id = body["op_id"].as_str().unwrap().to_string();

    let terminal = rig.wait_terminal(&op_id, &token).await;
    assert_eq!(terminal["status"], "failed");
    // Recorded as `/graphql` renders it: under the default (production) sanitiser, the
    // generic message, not the database's text —
    // `a_failed_operations_error_is_sanitised_as_graphql_sanitises_it`.
    assert!(
        !terminal["error"].as_str().unwrap_or_default().is_empty(),
        "the execution error is recorded, not discarded: {terminal}"
    );
    assert_eq!(terminal["attempts"], 1, "max_attempts = 1 means exactly one attempt");
}

/// `schema()` with `[security.error_sanitization]` enabled — as every production deployment
/// without the section runs.
fn sanitised_schema() -> CompiledSchema {
    let mut schema = schema();
    schema.security = Some(SecurityConfig {
        error_sanitization: Some(ErrorSanitizationConfig {
            enabled: true,
            ..ErrorSanitizationConfig::default()
        }),
        ..SecurityConfig::default()
    });
    schema
}

/// **Reproduction.** Under error sanitisation `/graphql` answers a failed write with a
/// generic message, never the database's text; a status read of the same write run as an
/// async operation must not hand that text over either.
#[tokio::test]
async fn a_failed_operations_error_is_sanitised_as_graphql_sanitises_it() {
    let Some(rig) = Box::pin(boot_over(sanitised_schema())).await else {
        eprintln!("SKIP sanitised_failure: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("async-user-5");
    let document = "mutation { failItem(label: \"boom\") { id } }";

    // Control: the same write through /graphql is sanitised.
    let graphql: Value = rig
        .client
        .post(format!("{}/graphql", rig.url))
        .bearer_auth(&token)
        .json(&json!({ "query": document }))
        .send()
        .await
        .expect("graphql")
        .json()
        .await
        .expect("graphql body");
    assert!(graphql["errors"].is_array(), "the write fails: {graphql}");
    assert!(!graphql.to_string().contains("deliberate failure"), "/graphql: {graphql}");

    let (_, body) = rig.submit("failItem", document, json!({}), &token, None).await;
    let op_id = body["op_id"].as_str().unwrap().to_string();
    let terminal = rig.wait_terminal(&op_id, &token).await;
    assert_eq!(terminal["status"], "failed", "{terminal}");
    assert!(
        !terminal.to_string().contains("deliberate failure"),
        "the status read served the database's text: {terminal}"
    );
}

// ── Recovery semantics, at the store's conditional UPDATEs ───────────────────

/// P19 mode 1: terminal states are never claimable — recovery cannot re-run
/// completed (or failed, or cancelled) work, however stale the row looks.
#[tokio::test]
async fn terminal_states_are_never_reclaimed() {
    let Some(rig) = store_rig().await else {
        eprintln!("SKIP terminal_never_reclaimed: no DATABASE_URL");
        return;
    };
    for terminal in ["succeeded", "failed", "cancelled"] {
        let op_id = rig.plant(terminal, 10_000).await;
        let claimed = rig.store.claim(10, 1).await.expect("claim");
        assert!(
            claimed.iter().all(|c| c.op.op_id != op_id),
            "a `{terminal}` operation must never be claimed"
        );
        let (state, attempts) = rig.row_state(op_id).await;
        assert_eq!((state.as_str(), attempts), (terminal, 1), "row untouched");
    }
}

/// P19 mode 2: a `running` row is claimable ONLY when its heartbeat is stale —
/// a live long execution is never stolen.
#[tokio::test]
async fn running_is_reclaimable_only_when_stale() {
    let Some(rig) = store_rig().await else {
        eprintln!("SKIP running_stale_claim: no DATABASE_URL");
        return;
    };
    let fresh = rig.plant("running", 0).await;
    let stale = rig.plant("running", 10_000).await;

    let claimed = rig.store.claim(10, 300).await.expect("claim");
    let ids: Vec<Uuid> = claimed.iter().map(|c| c.op.op_id).collect();
    assert!(!ids.contains(&fresh), "a fresh heartbeat protects the running claim");
    assert!(ids.contains(&stale), "a stale heartbeat makes the row recoverable");
    let (_, attempts) = rig.row_state(stale).await;
    assert_eq!(attempts, 2, "reclaiming counts a real attempt");
}

/// P19 mode 3 (supersession half): after a stale row is reclaimed, the original
/// worker's late completion is a claim-guarded NO-OP — the retry's outcome
/// cannot be clobbered.
#[tokio::test]
async fn late_completion_after_supersession_is_a_noop() {
    let Some(rig) = store_rig().await else {
        eprintln!("SKIP late_completion: no DATABASE_URL");
        return;
    };
    let op_id = rig.plant("queued", 0).await;

    // First claim (worker A), then backdate its heartbeat and reclaim (worker B).
    let a = rig.store.claim(1, 300).await.expect("claim A");
    let a_token = a.first().expect("claimed").claim_token;
    sqlx::query(
        "UPDATE _system.async_operations SET heartbeat_at = now() - interval '1 hour' \
         WHERE op_id = $1",
    )
    .bind(op_id)
    .execute(&rig.pool)
    .await
    .unwrap();
    let b = rig.store.claim(1, 300).await.expect("claim B");
    let b_token = b.first().expect("reclaimed").claim_token;
    assert_ne!(a_token, b_token);

    // Worker A finishes late: refused. Worker B's outcome stands.
    let late = rig.store.complete(op_id, a_token, &json!({"data": "late"})).await.unwrap();
    assert!(!late, "a superseded claim cannot complete the operation");
    let ok = rig.store.complete(op_id, b_token, &json!({"data": "current"})).await.unwrap();
    assert!(ok, "the live claim completes normally");
    let (state, _) = rig.row_state(op_id).await;
    assert_eq!(state, "succeeded");
}

/// #746 (P19 mode 3, cancellation half): cancelling a `queued` operation is
/// truthful and outright; cancelling a `running` one is a REQUEST and is
/// reported as exactly that — never as an accomplished cancellation.
#[tokio::test]
async fn cancellation_is_reported_truthfully() {
    let Some(rig) = store_rig().await else {
        eprintln!("SKIP cancellation_truthful: no DATABASE_URL");
        return;
    };
    // Queued → cancelled outright.
    let queued = rig.plant("queued", 0).await;
    assert!(rig.store.cancel_queued(queued, "planter", None).await.unwrap());
    let (state, _) = rig.row_state(queued).await;
    assert_eq!(state, "cancelled");

    // Running → only a request; the state is untouched until the worker's next
    // safe point, and the store refuses to pretend otherwise.
    let running = rig.plant("running", 0).await;
    assert!(
        !rig.store.cancel_queued(running, "planter", None).await.unwrap(),
        "a running operation cannot be cancelled outright"
    );
    assert!(rig.store.request_cancel(running, "planter", None).await.unwrap());
    let row = rig
        .store
        .get_scoped(running, "planter", None)
        .await
        .unwrap()
        .expect("row visible to its submitter");
    assert_eq!(row.state, "running", "still running — the request is not a cancellation");
    assert!(row.cancellation_requested);
}

/// A cancellation is scoped to the operation's tenant as well as its submitter: the same
/// submitter name under another tenant cancels nothing and requests nothing.
#[tokio::test]
async fn another_tenant_cannot_cancel_an_operation() {
    let Some(rig) = store_rig().await else {
        eprintln!("SKIP another_tenant_cannot_cancel_an_operation: no DATABASE_URL");
        return;
    };
    let in_tenant = |state: &'static str| {
        let rig = &rig;
        async move {
            let op_id = rig.plant(state, 0).await;
            sqlx::query(
                "UPDATE _system.async_operations SET tenant_key = 'tenant-a' WHERE op_id = $1",
            )
            .bind(op_id)
            .execute(&rig.pool)
            .await
            .expect("scope the planted row");
            op_id
        }
    };
    let queued = in_tenant("queued").await;
    let running = in_tenant("running").await;

    assert!(!rig.store.cancel_queued(queued, "planter", Some("tenant-b")).await.unwrap());
    assert_eq!(rig.row_state(queued).await.0, "queued", "another tenant cancelled nothing");
    assert!(!rig.store.request_cancel(running, "planter", Some("tenant-b")).await.unwrap());
    let row = rig
        .store
        .get_scoped(running, "planter", Some("tenant-a"))
        .await
        .unwrap()
        .expect("row visible in its own tenant");
    assert!(!row.cancellation_requested, "another tenant requested nothing");

    // Its own tenant can.
    assert!(rig.store.cancel_queued(queued, "planter", Some("tenant-a")).await.unwrap());
    assert!(rig.store.request_cancel(running, "planter", Some("tenant-a")).await.unwrap());
}

/// The recovery tests' rows have no claimer but the test, whatever ran before them. A
/// server booted by an earlier test is shown claiming a planted row, then its runtime ends
/// as a `#[tokio::test]`'s does, its shutdown never signalled; a row planted after it
/// through [`store_rig`] is still `queued` after three of that worker's polls.
/// The worker runs an operation in the tenant it was submitted under, never the default
/// one. Under a tenant registry, an operation whose stored tenant is no longer registered
/// fails at dispatch; one submitted with no tenant runs on the default executor.
#[tokio::test]
async fn the_worker_runs_an_operation_in_its_stored_tenant() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP the_worker_runs_an_operation_in_its_stored_tenant: no DATABASE_URL");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.expect("adapter");
    provision(&adapter).await;
    let Some(rig) = store_rig().await else { return };

    let principal = SecurityContext {
        user_id:          UserId::from("submitter"),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-stored-tenant".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    };
    let context = stored_bearer(principal);
    let submit = |tenant: Option<&'static str>| {
        let (store, context) = (&rig.store, &context);
        async move {
            store
                .submit(
                    tenant,
                    "submitter",
                    "createItem",
                    r#"mutation { createItem(label: "x") { id } }"#,
                    None,
                    context,
                    &RequestScope::default(),
                    1,
                )
                .await
                .unwrap()
        }
    };
    let unregistered = submit(Some("tenant-never-registered")).await;
    let untenanted = submit(None).await;

    let default = Arc::new(Executor::new(schema(), Arc::new(adapter)));
    let registry =
        Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(default.clone()))));
    let state = AppState::new(default).with_tenant_registry(registry);
    let runtime = AsyncOperationsRuntime {
        store:  Arc::new(AsyncOperationStore::new(rig.pool.clone())),
        config: Arc::new(AsyncOperationsConfig {
            operations: vec!["createItem".to_string()],
            poll_interval_ms: 20,
            ..AsyncOperationsConfig::default()
        }),
    };
    let worker = tokio::spawn(worker::run(runtime, state));

    let mut states = (String::new(), String::new());
    for _ in 0..250 {
        states = (rig.row_state(unregistered).await.0, rig.row_state(untenanted).await.0);
        if states.0 != "queued"
            && states.0 != "running"
            && states.1 != "queued"
            && states.1 != "running"
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    worker.abort();

    assert_eq!(
        states.1, "succeeded",
        "an operation with no tenant runs on the default executor"
    );
    assert_eq!(states.0, "failed", "an operation is never run outside its stored tenant");
    let error: Option<String> =
        sqlx::query_scalar("SELECT error FROM _system.async_operations WHERE op_id = $1")
            .bind(unregistered)
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("tenant dispatch:")),
        "refused at dispatch, got {error:?}"
    );
}

/// An operation whose stored tenant is suspended when the worker runs it fails at dispatch,
/// and the refusal is recorded once, as admission records a request's: from the worker,
/// naming the submitter and the tenant it asked for. The operation submitted with no tenant
/// beside it runs and writes no record.
#[cfg(feature = "auth")]
#[tokio::test]
async fn a_tenant_suspended_before_the_worker_runs_its_operation_is_recorded_at_dispatch() {
    const PAUSED: &str = "submitter-paused";
    const SERVED: &str = "submitter-served";
    let Some(url) = try_database_url() else {
        eprintln!("SKIP a_tenant_suspended_before_the_worker_runs: no DATABASE_URL");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.expect("adapter");
    provision(&adapter).await;
    let Some(rig) = store_rig().await else { return };

    let caller = |subject: &str| {
        stored_bearer(SecurityContext {
            user_id:          UserId::from(subject),
            roles:            vec![],
            tenant_id:        None,
            scopes:           vec![],
            attributes:       std::collections::HashMap::new(),
            request_id:       format!("req-{subject}"),
            ip_address:       None,
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            issuer:           None,
            audience:         None,
            email:            None,
            display_name:     None,
        })
    };
    let submit = |tenant: Option<&'static str>, subject: &'static str| {
        let (store, caller) = (&rig.store, caller(subject));
        async move {
            store
                .submit(
                    tenant,
                    subject,
                    "createItem",
                    r#"mutation { createItem(label: "x") { id } }"#,
                    None,
                    &caller,
                    &RequestScope::default(),
                    1,
                )
                .await
                .unwrap()
        }
    };
    let paused = submit(Some("t_paused"), PAUSED).await;
    let served = submit(None, SERVED).await;

    let default = Arc::new(Executor::new(schema(), Arc::new(adapter)));
    let registry =
        Arc::new(TenantExecutorRegistry::new(Arc::new(arc_swap::ArcSwap::from(default.clone()))));
    registry.upsert("t_paused", default.clone());
    registry.suspend("t_paused").expect("suspend");
    let state = AppState::new(default).with_tenant_registry(registry);
    let runtime = AsyncOperationsRuntime {
        store:  Arc::new(AsyncOperationStore::new(rig.pool.clone())),
        config: Arc::new(AsyncOperationsConfig {
            operations: vec!["createItem".to_string()],
            poll_interval_ms: 20,
            ..AsyncOperationsConfig::default()
        }),
    };
    ledger::take_for(PAUSED);
    ledger::take_for(SERVED);
    let worker = tokio::spawn(worker::run(runtime, state));
    let (paused_state, error) = row_outcome(&rig.pool, paused).await;
    let (served_state, _) = row_outcome(&rig.pool, served).await;
    worker.abort();

    assert_eq!((paused_state.as_str(), served_state.as_str()), ("failed", "succeeded"));
    assert!(
        error.as_deref().is_some_and(|e| e.starts_with("tenant dispatch:")),
        "refused at dispatch, got {error:?}"
    );
    let records = ledger::take_for(PAUSED);
    assert_eq!(records.len(), 1, "one record: {records:?}");
    let record = &records[0];
    assert_eq!(
        (
            record.event_type.as_str(),
            record.operation.as_str(),
            record.error_message.as_deref(),
            record.context.as_deref(),
        ),
        (
            "admission_refused",
            "dispatch",
            Some("tenant suspended"),
            Some(r#"peer_ip="(async worker)"; tenant="(default)"; requested_tenant="t_paused""#),
        ),
    );
    let served_records = ledger::take_for(SERVED);
    assert!(served_records.is_empty(), "{served_records:?}");
}

/// `principal` recorded as a submission records its caller: the principal as a bearer
/// token authenticated it, and no service-account credential.
fn stored_bearer(mut principal: SecurityContext) -> Value {
    principal
        .attributes
        .insert(SecurityContext::PROVENANCE_ATTRIBUTE.to_string(), json!("bearer_token"));
    json!({ "principal": principal, "credential": null })
}

/// A row stored before the caller was recorded with its authenticator holds the bare
/// principal. Its token cannot be checked against revocation, so the worker refuses it
/// with that reason, and never runs it.
#[tokio::test]
async fn an_operation_stored_with_a_bare_principal_is_refused_as_uncheckable() {
    let Some(url) = try_database_url() else {
        eprintln!("SKIP an_operation_stored_with_a_bare_principal: no DATABASE_URL");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.expect("adapter");
    provision(&adapter).await;
    let Some(rig) = store_rig().await else { return };

    let mut principal = SecurityContext::from_user(
        &fraiseql_core::security::AuthenticatedUser {
            user_id:      UserId::from("submitter"),
            scopes:       vec![],
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            email:        None,
            display_name: None,
            extra_claims: std::collections::HashMap::new(),
            provenance:   fraiseql_core::security::Provenance::BearerToken,
        },
        "req-bare".to_string(),
    );
    principal.attributes.insert("jti".to_string(), json!("j-bare"));
    let op_id = rig
        .store
        .submit(
            None,
            "submitter",
            "createItem",
            r#"mutation { createItem(label: "bare") { id } }"#,
            None,
            &serde_json::to_value(&principal).unwrap(),
            &RequestScope::default(),
            1,
        )
        .await
        .unwrap();

    let state = AppState::new(Arc::new(Executor::new(schema(), Arc::new(adapter))));
    let runtime = AsyncOperationsRuntime {
        store:  Arc::new(AsyncOperationStore::new(rig.pool.clone())),
        config: Arc::new(AsyncOperationsConfig {
            operations: vec!["createItem".to_string()],
            poll_interval_ms: 20,
            ..AsyncOperationsConfig::default()
        }),
    };
    let worker = tokio::spawn(worker::run(runtime, state));
    let (state, error) = row_outcome(&rig.pool, op_id).await;
    worker.abort();

    assert_eq!(state, "failed", "{error:?}");
    assert!(
        error
            .as_deref()
            .is_some_and(|e| e.contains("cannot be checked against token revocation")),
        "{error:?}"
    );
    // Reason: test SQL built from names and values this test defines.
    let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {SCHEMA}.tb_item WHERE label = 'bare'"
    )))
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(n, 0, "the operation never ran");
}

/// The state and error of `op_id` once it leaves `queued` and `running`, read from the
/// table (a revoked token can no longer poll it).
async fn row_outcome(pool: &PgPool, op_id: Uuid) -> (String, Option<String>) {
    for _ in 0..250 {
        let row = sqlx::query("SELECT state, error FROM _system.async_operations WHERE op_id = $1")
            .bind(op_id)
            .fetch_one(pool)
            .await
            .unwrap();
        let state: String = row.get("state");
        if state != "queued" && state != "running" {
            return (state, row.get("error"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("operation {op_id} never left queued/running");
}

/// What a queued operation runs as, when its submitter's standing changed after it was
/// submitted: the worker admits the submitter as `/graphql` would admit them then.
///
/// Each case submits through one server whose worker has already made its first claim
/// and waits a minute for the next, changes the submitter's standing, checks the row is
/// still `queued`, then boots a second server over the same database, whose worker runs
/// it. `guardedItem` requires the `writer` role, which only the actor row grants.
#[cfg(feature = "auth")]
mod standing_changed_after_submission {
    use fraiseql_auth::audit::logger::AuditEntry;
    use fraiseql_core::schema::RoleDefinition;
    use fraiseql_server::token_revocation::{
        InMemoryRevocationStore, RevocationStore, TokenRevocationManager,
    };

    use super::*;

    const ACTOR: &str = "p29_async.tb_actor";
    const WRITER: &str = "writer-1";

    fn guarded_schema() -> CompiledSchema {
        let mut schema = schema();
        let mut guarded = MutationDefinition::new("guardedItem", "AsyncItem");
        guarded.sql_source = Some(format!("{SCHEMA}.fn_create_item"));
        guarded.operation = MutationOperation::Insert {
            table: "tb_item".to_string(),
        };
        guarded.arguments = vec![ArgumentDefinition::new("label", FieldType::String)];
        guarded.requires_role = Some("writer".to_string());
        schema.mutations.push(guarded);
        let mut security = SecurityConfig::new();
        security.add_role(RoleDefinition::new("writer", vec![]));
        schema.security = Some(security);
        schema.build_indexes();
        schema
    }

    /// A server over the provisioned database, its worker polling every `poll_ms`, with
    /// `[identity.enrichment]` taking roles from the actor row and `revoked` as its
    /// revocation store. It provisions nothing and truncates nothing.
    async fn serve(
        url: &str,
        issuer: &TestIssuer,
        revoked: &Arc<InMemoryRevocationStore>,
        poll_ms: u64,
    ) -> (String, tokio::sync::oneshot::Sender<()>) {
        let mut config = config(issuer);
        if let Some(operations) = config.async_operations.as_mut() {
            operations.operations.push("guardedItem".to_string());
            operations.poll_interval_ms = poll_ms;
        }
        config.database_url = url.to_string();
        config.identity = serde_json::from_value(json!({
            "enrichment": {
                "enabled": true,
                "query": format!("SELECT role FROM {ACTOR} WHERE sub = $sub"),
                "roles": "role",
                "cache_ttl_secs": 0,
            }
        }))
        .expect("[identity.enrichment] config");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = Box::pin(fraiseql_server::build_server(config, guarded_schema().into()))
            .await
            .expect("the server builds")
            .with_revocation_manager(Arc::new(TokenRevocationManager::new(
                Arc::clone(revoked) as Arc<dyn RevocationStore>,
                false,
                false,
                3600,
            )));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            server
                .serve_on_listener(listener, async {
                    let _ = rx.await;
                })
                .await
                .expect("server task");
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        (format!("http://127.0.0.1:{port}"), tx)
    }

    /// Submit `guardedItem` as the writer through a server that will not run it, apply
    /// `change` (to the database, and to the revocation store), and run it on a second
    /// server. The row's final state and error, whether the item was written, what
    /// `/graphql` on the second server now answers the same token, and the records the
    /// worker wrote naming the submitter, none of which holds the token.
    async fn run_after(
        label: &str,
        change: impl AsyncFnOnce(&PgPool, &InMemoryRevocationStore),
    ) -> Option<(String, Option<String>, i64, Value, Vec<AuditEntry>)> {
        let url = try_database_url()?;
        super::ledger::install();
        let adapter = PostgresAdapter::new(&url).await.expect("adapter");
        provision(&adapter).await;
        exec(&adapter, &format!("CREATE TABLE {ACTOR} (sub text PRIMARY KEY, role text[])")).await;
        exec(&adapter, &format!("INSERT INTO {ACTOR} VALUES ('{WRITER}', ARRAY['writer'])")).await;
        let pool = PgPoolOptions::new().max_connections(4).connect(&url).await.expect("pool");
        AsyncOperationStore::new(pool.clone()).init().await.expect("init");
        sqlx::query("TRUNCATE _system.async_operations")
            .execute(&pool)
            .await
            .expect("truncate");

        let issuer = TestIssuer::start().await;
        let revoked = Arc::new(InMemoryRevocationStore::new());
        let token =
            issuer.mint(&issuer.claims().set("sub", WRITER).set("jti", format!("j-{label}")));
        let client = reqwest::Client::new();
        let mutation = format!(r#"mutation {{ guardedItem(label: "{label}") {{ id }} }}"#);

        let (holding, _hold) = serve(&url, &issuer, &revoked, 60_000).await;
        let submitted: Value = client
            .post(format!("{holding}/operations/v1/guardedItem"))
            .bearer_auth(&token)
            .json(&json!({ "query": mutation }))
            .send()
            .await
            .expect("submit")
            .json()
            .await
            .expect("submit body");
        assert_eq!(submitted["status"], "queued", "{submitted}");
        let op_id: Uuid = submitted["op_id"].as_str().unwrap().parse().unwrap();

        change(&pool, &revoked).await;
        let (queued, _) = sqlx::query_as::<_, (String, i32)>(
            "SELECT state, attempts FROM _system.async_operations WHERE op_id = $1",
        )
        .bind(op_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(queued, "queued", "the operation waited for the change");

        super::ledger::take_for(WRITER);
        let (running, _run) = serve(&url, &issuer, &revoked, POLL_INTERVAL_MS).await;
        let (state, error) = row_outcome(&pool, op_id).await;
        let records = super::ledger::take_for(WRITER);
        for record in &records {
            assert!(!format!("{record:?}").contains(&token), "no record holds the token");
        }
        // Reason: test SQL built from names and values this test defines.
        let written: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM {SCHEMA}.tb_item WHERE label = '{label}'"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        let graphql = client
            .post(format!("{running}/graphql"))
            .bearer_auth(&token)
            .json(&json!({ "query": mutation }))
            .send()
            .await
            .expect("graphql");
        let graphql = json!({ "status": graphql.status().as_u16(), "body": graphql.json::<Value>().await.unwrap_or(Value::Null) });
        Some((state, error, written, graphql, records))
    }

    /// The one record in `records`, as `(event, step, reason, context)`.
    fn the_record(records: &[AuditEntry]) -> (&str, &str, Option<&str>, Option<&str>) {
        assert_eq!(records.len(), 1, "one record: {records:?}");
        let record = &records[0];
        (
            record.event_type.as_str(),
            record.operation.as_str(),
            record.error_message.as_deref(),
            record.context.as_deref(),
        )
    }

    /// A refusal of the writer's credential when the worker admits it again, as recorded.
    const fn credential_refused(reason: &str) -> (&str, &str, Option<&str>, Option<&str>) {
        ("auth_failure", "check_revocation", Some(reason), Some(FROM_THE_WORKER))
    }

    /// The context of a record the worker writes for the writer, in the default tenant.
    const FROM_THE_WORKER: &str =
        r#"peer_ip="(async worker)"; tenant="(default)"; requested_tenant="(default)""#;

    /// The control: nothing changed, the operation runs as the writer.
    #[tokio::test]
    async fn an_unchanged_submitter_runs_the_operation() {
        let Some((state, error, written, _, records)) =
            run_after("unchanged", async |_: &PgPool, _: &InMemoryRevocationStore| {}).await
        else {
            eprintln!("SKIP an_unchanged_submitter_runs_the_operation: no DATABASE_URL");
            return;
        };
        assert_eq!((state.as_str(), written), ("succeeded", 1), "{error:?}");
        assert!(records.is_empty(), "an admitted submitter writes no record: {records:?}");
    }

    #[tokio::test]
    async fn a_role_withdrawn_after_submission_is_not_held_by_the_operation() {
        let Some((state, error, written, graphql, _)) =
            run_after("withdrawn", async |pool: &PgPool, _: &InMemoryRevocationStore| {
                // Reason: test SQL built from names and values this test defines.
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE {ACTOR} SET role = ARRAY[]::text[] WHERE sub = '{WRITER}'"
                )))
                .execute(pool)
                .await
                .unwrap();
            })
            .await
        else {
            eprintln!("SKIP a_role_withdrawn_after_submission: no DATABASE_URL");
            return;
        };
        assert!(graphql["body"]["errors"].is_array(), "/graphql refuses it now: {graphql}");
        assert_eq!((state.as_str(), written), ("failed", 0), "as /graphql: {error:?}");
    }

    #[tokio::test]
    async fn a_subject_deprovisioned_after_submission_is_not_admitted() {
        let Some((state, error, written, _, records)) =
            run_after("deprovisioned", async |pool: &PgPool, _: &InMemoryRevocationStore| {
                // Reason: test SQL built from names and values this test defines.
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "DELETE FROM {ACTOR} WHERE sub = '{WRITER}'"
                )))
                .execute(pool)
                .await
                .unwrap();
            })
            .await
        else {
            eprintln!("SKIP a_subject_deprovisioned_after_submission: no DATABASE_URL");
            return;
        };
        assert_eq!((state.as_str(), written), ("failed", 0), "{error:?}");
        assert!(error.as_deref().is_some_and(|e| e.contains("Access denied")), "{error:?}");
        assert_eq!(
            the_record(&records),
            ("auth_failure", "identify", Some("Access denied"), Some(FROM_THE_WORKER)),
        );
    }

    #[tokio::test]
    async fn a_token_revoked_after_submission_is_not_admitted() {
        let Some((state, error, written, _, records)) =
            run_after("revoked", async |_: &PgPool, revoked: &InMemoryRevocationStore| {
                revoked.revoke("j-revoked", 3600).await.unwrap();
            })
            .await
        else {
            eprintln!("SKIP a_token_revoked_after_submission: no DATABASE_URL");
            return;
        };
        assert_eq!((state.as_str(), written), ("failed", 0), "{error:?}");
        assert!(error.as_deref().is_some_and(|e| e.contains("revocation")), "{error:?}");
        assert_eq!(the_record(&records), credential_refused("Token has been revoked"));
    }

    #[tokio::test]
    async fn a_subject_wide_revocation_after_submission_is_honoured() {
        let Some((state, error, written, _, records)) = run_after(
            "subject-wide revocation",
            async |_: &PgPool, revoked: &InMemoryRevocationStore| {
                revoked.revoke_all_for_user(WRITER, 3600).await.unwrap();
            },
        )
        .await
        else {
            eprintln!("SKIP a_subject_wide_revocation_after_submission: no DATABASE_URL");
            return;
        };
        assert_eq!((state.as_str(), written), ("failed", 0), "{error:?}");
        assert!(error.as_deref().is_some_and(|e| e.contains("revocation")), "{error:?}");
        assert_eq!(the_record(&records), credential_refused("Token has been revoked"));
    }
}

#[test]
fn a_store_rig_row_has_no_claimer_but_the_test() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    };
    let booted = runtime();
    let Some(server) = booted.block_on(async {
        let rig = boot().await?;
        let planted = StoreRig::over(rig.pool.clone());
        let op_id = planted.plant("queued", 0).await;
        for _ in 0..50 {
            if planted.row_state(op_id).await.0 != "queued" {
                return Some(rig);
            }
            tokio::time::sleep(Duration::from_millis(POLL_INTERVAL_MS)).await;
        }
        panic!("the booted server's worker never claimed the planted row");
    }) else {
        eprintln!("SKIP no_claimer_but_the_test: no DATABASE_URL");
        return;
    };
    drop(booted);

    runtime().block_on(async {
        let rig = store_rig().await.expect("DATABASE_URL is set");
        let op_id = rig.plant("queued", 0).await;
        tokio::time::sleep(Duration::from_millis(3 * POLL_INTERVAL_MS)).await;
        assert_eq!(
            rig.row_state(op_id).await,
            ("queued".to_string(), 1),
            "a row the recovery tests plant is theirs alone"
        );
    });
    drop(server);
}

// ── Scoping and refusals ─────────────────────────────────────────────────────

/// Another principal's `op_id` reads as absent — status is not an existence
/// oracle, and cancel cannot cross submitters.
#[tokio::test]
async fn operations_are_scoped_to_their_submitter() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP submitter_scoping: no DATABASE_URL");
        return;
    };
    let owner = rig.mint_token("owner-user");
    let intruder = rig.mint_token("intruder-user");

    let (_, body) = rig
        .submit(
            "createItem",
            "mutation { createItem(label: \"scoped\") { id } }",
            json!({}),
            &owner,
            None,
        )
        .await;
    let op_id = body["op_id"].as_str().unwrap().to_string();

    let (code, _) = rig.status(&op_id, &intruder).await;
    assert_eq!(code, 404, "another submitter's operation reads as absent");

    let resp = rig
        .client
        .delete(format!("{}/operations/v1/{op_id}", rig.url))
        .bearer_auth(&intruder)
        .send()
        .await
        .expect("delete");
    assert_eq!(resp.status().as_u16(), 404, "and cannot be cancelled cross-submitter");
}

/// **Reproduction (ruling AM).** An `Idempotency-Key` is its submitter's own: another
/// principal submitting the same key and body gets an operation of its own — one it can read
/// — not the first submitter's `op_id`, which reads as absent to it, while its own
/// submission is silently dropped.
#[tokio::test]
async fn another_submitter_under_the_same_key_gets_its_own_operation() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP key_owner: no DATABASE_URL");
        return;
    };
    let owner = rig.mint_token("key-owner");
    let other = rig.mint_token("key-other");
    let q = "mutation Create($label: String!) { createItem(label: $label) { id } }";

    let (_, first) = rig
        .submit("createItem", q, json!({"label": "shared-key"}), &owner, Some("order-42"))
        .await;
    let (code, second) = rig
        .submit("createItem", q, json!({"label": "shared-key"}), &other, Some("order-42"))
        .await;
    assert_eq!(code, 202, "{second}");
    assert_ne!(second["op_id"], first["op_id"], "replayed another submitter's op_id");
    let (code, _) = rig.status(second["op_id"].as_str().unwrap(), &other).await;
    assert_eq!(code, 200, "the operation it was given is its own");
}

/// The submission gate: anonymous refused; a non-allowlisted operation refused;
/// a root-field/path mismatch refused.
#[tokio::test]
async fn submission_gates_refuse_loudly() {
    let Some(rig) = boot().await else {
        eprintln!("SKIP submission_gates: no DATABASE_URL");
        return;
    };
    let token = rig.mint_token("gate-user");

    let resp = rig
        .client
        .post(format!("{}/operations/v1/createItem", rig.url))
        .json(&json!({ "query": "mutation { createItem(label: \"x\") { id } }" }))
        .send()
        .await
        .expect("anon submit");
    assert_eq!(resp.status().as_u16(), 401, "anonymous submission refused");

    let (code, _) = rig.submit("items", "query { items { id } }", json!({}), &token, None).await;
    assert_eq!(code, 404, "an operation outside the allowlist is refused");

    let (code, _) = rig
        .submit(
            "createItem",
            "mutation { failItem(label: \"x\") { id } }",
            json!({}),
            &token,
            None,
        )
        .await;
    assert_eq!(code, 400, "the document's root field must match the path operation");
}
