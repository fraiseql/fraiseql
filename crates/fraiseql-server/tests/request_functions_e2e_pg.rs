//! A function that answers a request reads the variables it declares, and a mutation a
//! function answers writes as its caller, through the mutation pipeline.
//!
//! Each project here is written by the real compiler and served by `build_server`, as an
//! embedding program serves it; each cell runs on a database of its own.
//!
//! - **Variables.** A function declares the environment variables it reads (`env`). The operator's
//!   `FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS` is the ceiling: a function reads a name only when it
//!   declares it **and** the operator grants it. That holds for a `request:query` function and for
//!   a background (`after:mutation`) one alike.
//! - **`request:mutation`.** A mutation field names the function that answers it. The function's
//!   writes run as the caller, so they meet the mutation's own gates (a `before:mutation` function
//!   among them), are recorded in the change log as the caller's, and fire `after:mutation`
//!   functions, once: a function's own write fires nothing further.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each cell creates its own database, but the variable cells set process
//! environment (under the `temp_env` lock) that the server reads per invocation → run
//! `--test-threads=1`.
#![cfg(all(feature = "functions-runtime-deno", feature = "auth"))]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code

mod common;

use std::{path::Path, time::Duration};

use fraiseql_cli::schema::{
    ConvertOptions, SchemaConverter,
    intermediate::{IntermediateFunctionsConfig, IntermediateSchema},
};
use fraiseql_server::{Artifact, build_server, server_config::ServerConfig};
use fraiseql_test_support::{
    boot_locks::{FreshDatabase, fresh_database},
    issuer::TestIssuer,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::common::{server_harness::TestServer, test_issuer::oidc_config};

/// The caller every request is made as.
const CALLER: &str = "p1653-caller";

/// The operator's grant: two of the three variables the functions here name.
const OPERATOR_GRANT: &str = "P1653_DECLARED,P1653_UNDECLARED";

/// The variables, with their values.
const VARIABLES: [(&str, &str); 3] = [
    ("P1653_DECLARED", "declared-value"),
    ("P1653_UNDECLARED", "undeclared-value"),
    ("P1653_UNGRANTED", "ungranted-value"),
];

/// What a `before:mutation` function answers in place of the write.
const REFUSAL: &str = "orders are closed for the day";

/// A guest helper reading a variable: its value, or `refused: <why>`.
const READ: &str = "const read = (name) => {\n  try { return Deno.core.ops.fraiseql_env_var(name); }\n  \
                    catch (e) { return `refused: ${e?.message ?? e}`; }\n};\n";

// ── The project ────────────────────────────────────────────────────────────────────

/// One function of a project: its definition, and its module's source.
struct Function {
    definition: Value,
    source:     String,
}

/// The `request:query` function answering `envProbe`: it reads each variable.
fn probe() -> Function {
    Function {
        definition: json!({
            "name": "probe", "trigger": "request:query", "runtime": "Deno",
            "env": ["P1653_DECLARED", "P1653_UNGRANTED"]
        }),
        source:     format!(
            "{READ}export default async () => ({{ id: '1', declared: read('P1653_DECLARED'), \
             undeclared: read('P1653_UNDECLARED'), ungranted: read('P1653_UNGRANTED') }});\n"
        ),
    }
}

/// An `after:mutation` function on an order: it records what it read as a note.
fn audit() -> Function {
    Function {
        definition: json!({
            "name": "audit", "trigger": "after:mutation:Order:insert", "runtime": "Deno",
            "env": ["P1653_DECLARED"]
        }),
        source:     format!(
            "{READ}export default async () => {{\n  const note = `${{read('P1653_DECLARED')}}|\
             ${{read('P1653_UNDECLARED')}}`;\n  await Deno.core.ops.fraiseql_query(\n    \
             'mutation ($n: String!) {{ recordNote(note: $n) {{ id }} }}', JSON.stringify({{ n: \
             note }}));\n  return {{}};\n}};\n"
        ),
    }
}

/// The `request:mutation` function answering `placeOrder`: it creates the order.
fn place() -> Function {
    Function {
        definition: json!({ "name": "place", "trigger": "request:mutation", "runtime": "Deno" }),
        source:     "export default async (event) => {\n  const raw = await \
                     Deno.core.ops.fraiseql_query(\n    'mutation ($l: String!) { createOrder(label: \
                     $l) { id label } }', JSON.stringify({ l: event.data.label }));\n  const \
                     answer = JSON.parse(raw);\n  if (answer.errors) throw new \
                     Error(answer.errors[0].message);\n  return answer.data.createOrder;\n};\n"
            .to_string(),
    }
}

/// A `before:mutation` function refusing `createOrder`.
fn closed() -> Function {
    Function {
        definition: json!({
            "name": "closed", "trigger": "before:mutation:createOrder", "runtime": "Deno"
        }),
        source:     format!("export default async () => ({{ abort: {REFUSAL:?} }});\n"),
    }
}

/// An `after:mutation` function on an order that creates another order: left unguarded,
/// each order it writes would fire it again.
fn echo() -> Function {
    Function {
        definition: json!({
            "name": "echo", "trigger": "after:mutation:Order:insert", "runtime": "Deno"
        }),
        source:     "export default async () => {\n  await Deno.core.ops.fraiseql_query(\n    \
                     'mutation { createOrder(label: \"echo\") { id } }', '{}');\n  return {};\n};\n"
            .to_string(),
    }
}

/// The project's types, queries and mutations: orders, notes, the probe, and, when `place`
/// is among `functions`, the `placeOrder` mutation it answers.
fn project(functions: &[Function]) -> Value {
    let mut project = json!({
        "types": [
            { "name": "Order", "sql_source": "v_order", "is_input": false,
              "fields": [{ "name": "id", "type": "ID", "nullable": false },
                         { "name": "label", "type": "String", "nullable": false }] },
            { "name": "Note", "sql_source": "v_note", "is_input": false,
              "fields": [{ "name": "id", "type": "ID", "nullable": false },
                         { "name": "note", "type": "String", "nullable": false }] },
            { "name": "Probe", "sql_source": "v_probe", "is_input": false,
              "fields": [{ "name": "id", "type": "ID", "nullable": false },
                         { "name": "declared", "type": "String", "nullable": true },
                         { "name": "undeclared", "type": "String", "nullable": true },
                         { "name": "ungranted", "type": "String", "nullable": true }] }
        ],
        "queries": [
            { "name": "orders", "return_type": "Order", "returns_list": true, "nullable": false,
              "sql_source": "v_order", "arguments": [] },
            { "name": "envProbe", "return_type": "Probe", "returns_list": false, "nullable": true,
              "function": "probe", "arguments": [] }
        ],
        "mutations": [
            { "name": "createOrder", "return_type": "Order", "operation": "insert",
              "sql_source": "fn_create_order",
              "arguments": [{ "name": "label", "type": "String", "nullable": false }] },
            { "name": "recordNote", "return_type": "Note", "operation": "insert",
              "sql_source": "fn_record_note",
              "arguments": [{ "name": "note", "type": "String", "nullable": false }] }
        ],
        "functions": functions.iter().map(|f| f.definition.clone()).collect::<Vec<_>>()
    });
    if functions.iter().any(|f| f.definition["name"] == "place") {
        project["mutations"].as_array_mut().unwrap().push(json!({
            "name": "placeOrder", "return_type": "Order", "function": "place",
            "arguments": [{ "name": "label", "type": "String", "nullable": false }]
        }));
    }
    project
}

/// Compile a project declaring `functions` and write the artifact to
/// `dir/schema.compiled.json`. `envProbe` is always declared, so `probe`, the function it
/// names, is added when `functions` lacks it.
fn compile(dir: &Path, functions: Vec<Function>) -> Result<std::path::PathBuf, String> {
    let mut functions = functions;
    if !functions.iter().any(|f| f.definition["name"] == "probe") {
        functions.push(probe());
    }
    let modules = dir.join("functions");
    std::fs::create_dir_all(&modules).unwrap();
    for function in &functions {
        let name = function.definition["name"].as_str().unwrap();
        std::fs::write(modules.join(format!("{name}.ts")), &function.source).unwrap();
    }
    let mut intermediate: IntermediateSchema =
        serde_json::from_value(project(&functions)).map_err(|e| e.to_string())?;
    intermediate.functions_config = Some(IntermediateFunctionsConfig {
        module_dir: Some(modules),
        ..IntermediateFunctionsConfig::default()
    });
    let artifact = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .map_err(|e| e.to_string())?;
    let path = dir.join("schema.compiled.json");
    std::fs::write(&path, artifact.to_json_value().unwrap().to_string()).unwrap();
    Ok(path)
}

/// Compile, or fail the cell naming why the project did not compile.
fn compiled(dir: &Path, functions: Vec<Function>) -> std::path::PathBuf {
    match compile(dir, functions) {
        Ok(path) => path,
        Err(why) => panic!("the project compiles: {why}"),
    }
}

/// The artifacts this suite serves load, checked with no database.
#[test]
fn the_document_loads_without_a_database() {
    for functions in [
        vec![audit()],
        vec![place(), closed()],
        vec![place(), echo()],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let artifact = Artifact::from_file(compiled(dir.path(), functions));
        assert!(artifact.is_ok(), "the artifact loads: {:?}", artifact.err());
    }
}

/// A `request:mutation` function may not run as another identity: it writes as its caller.
#[test]
fn a_request_mutation_function_with_run_as_does_not_compile() {
    let dir = tempfile::tempdir().unwrap();
    let mut elevated = place();
    elevated.definition["run_as"] = json!({ "roles": ["order_writer"] });
    let refusal = compile(dir.path(), vec![elevated]).expect_err("run_as is refused");
    assert!(
        refusal.contains("run_as") && refusal.contains("request:mutation"),
        "the refusal names the setting and the kind: {refusal}"
    );
}

// ── The rig ────────────────────────────────────────────────────────────────────────

/// A served project, its database, and the issuer its callers' tokens come from.
struct Rig {
    server:   TestServer,
    pool:     PgPool,
    issuer:   TestIssuer,
    _project: tempfile::TempDir,
}

impl Rig {
    /// Serve the project declaring `functions` on a database of its own (`tag`), or `None`
    /// without PostgreSQL.
    async fn start(tag: &str, functions: Vec<Function>) -> Option<Self> {
        let database: FreshDatabase = fresh_database(tag).await?;
        let pool = database.pool().await;
        seed(&pool).await;
        let project = tempfile::tempdir().unwrap();
        let artifact = Artifact::from_file(compiled(project.path(), functions)).unwrap();
        let issuer = TestIssuer::start().await;
        let config = ServerConfig {
            cors_enabled: false,
            database_url: database.url(),
            auth: Some(oidc_config(&issuer, true)),
            ..ServerConfig::default()
        };
        let built = Box::pin(build_server(config, artifact)).await.expect("the server builds");
        let mut server = TestServer::serve(built).await;
        server.database = Some(database);
        Some(Self {
            server,
            pool,
            issuer,
            _project: project,
        })
    }

    /// Post `query` as the caller; the response body.
    async fn graphql(&self, query: &str) -> Value {
        let token = self.issuer.mint(&self.issuer.claims().set("sub", CALLER));
        reqwest::Client::new()
            .post(format!("{}/graphql", self.server.url))
            .bearer_auth(token)
            .json(&json!({ "query": query }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn rows(&self, sql: &'static str) -> Vec<String> {
        sqlx::query_scalar(sql).fetch_all(&self.pool).await.unwrap()
    }

    /// The labels of the orders written, in order.
    async fn orders(&self) -> Vec<String> {
        self.rows("SELECT label FROM tb_order ORDER BY seq").await
    }

    /// Poll `read` until it returns at least `n` rows, for up to 20 s; what it last read.
    async fn settle(&self, n: usize, read: &'static str) -> Vec<String> {
        let mut last = Vec::new();
        for _ in 0..200 {
            last = self.rows(read).await;
            if last.len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        last
    }
}

/// The tables, views and write functions a project reads and calls.
async fn seed(pool: &PgPool) {
    for helper in [
        include_str!("../../fraiseql-cli/sql/helpers/mutation_response.sql"),
        include_str!("../../fraiseql-cli/sql/helpers/entity_change_log_contract.sql"),
    ] {
        sqlx::raw_sql(helper).execute(pool).await.unwrap();
    }
    sqlx::raw_sql(
        "CREATE TABLE tb_order (seq bigint GENERATED ALWAYS AS IDENTITY, id uuid PRIMARY KEY,
             label text NOT NULL);
         CREATE VIEW v_order AS SELECT id, jsonb_build_object('id', id, 'label', label) AS data
             FROM tb_order;
         CREATE FUNCTION fn_create_order(p text) RETURNS TABLE(succeeded boolean,
             state_changed boolean, error_class text, status_detail text, http_status smallint,
             message text, entity_id uuid, entity_type text, entity jsonb,
             updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb)
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO tb_order (id, label) VALUES (v, p);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'label', p), v, 'Order');
         END $$;
         CREATE TABLE tb_note (seq bigint GENERATED ALWAYS AS IDENTITY, id uuid PRIMARY KEY,
             note text NOT NULL);
         CREATE VIEW v_note AS SELECT id, jsonb_build_object('id', id, 'note', note) AS data
             FROM tb_note;
         CREATE FUNCTION fn_record_note(p text) RETURNS TABLE(succeeded boolean,
             state_changed boolean, error_class text, status_detail text, http_status smallint,
             message text, entity_id uuid, entity_type text, entity jsonb,
             updated_fields text[], cascade jsonb, error_detail jsonb, metadata jsonb)
         LANGUAGE plpgsql AS $$ DECLARE v uuid := gen_random_uuid(); BEGIN
             INSERT INTO tb_note (id, note) VALUES (v, p);
             RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', v, 'note', p), v, 'Note');
         END $$;
         CREATE VIEW v_probe AS SELECT '1'::text AS id, '{}'::jsonb AS data WHERE false;",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// The operator's grant and the three variables, for `temp_env` to set under its lock.
fn variables() -> Vec<(&'static str, Option<&'static str>)> {
    let mut vars: Vec<(&str, Option<&str>)> =
        VARIABLES.iter().map(|(name, value)| (*name, Some(*value))).collect();
    vars.push(("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS", Some(OPERATOR_GRANT)));
    vars
}

// ── Variables ──────────────────────────────────────────────────────────────────────

/// A `request:query` function reads a variable it declares and the operator grants. One it
/// does not declare is refused although the operator grants it, and one it declares is
/// refused when the operator does not: each refusal names what is missing.
#[tokio::test]
async fn a_request_query_function_reads_the_variables_it_declares_and_the_operator_grants() {
    temp_env::async_with_vars(
        variables(),
        Box::pin(async {
            let Some(rig) = Box::pin(Rig::start("p1653_query_env", vec![probe()])).await else {
                eprintln!("SKIP: DATABASE_URL not set");
                return;
            };
            let answer = rig.graphql("{ envProbe { declared undeclared ungranted } }").await;
            let probe = &answer["data"]["envProbe"];
            assert_eq!(probe["declared"], "declared-value", "a declared, granted read: {answer}");
            let undeclared = probe["undeclared"].as_str().unwrap_or_default();
            assert!(
                undeclared.starts_with("refused")
                    && undeclared.contains("P1653_UNDECLARED")
                    && undeclared.contains("`env`"),
                "a variable the function does not declare is refused, naming its `env`: {answer}"
            );
            let ungranted = probe["ungranted"].as_str().unwrap_or_default();
            assert!(
                ungranted.starts_with("refused")
                    && ungranted.contains("P1653_UNGRANTED")
                    && ungranted.contains("FRAISEQL_FUNCTIONS_ALLOWED_ENV_VARS"),
                "a declared variable the operator does not grant is refused, naming the grant: \
             {answer}"
            );
        }),
    )
    .await;
}

/// A background function reads by the same rule: the declared, granted variable, and not
/// one it does not declare, though the operator grants that one.
#[tokio::test]
async fn an_after_mutation_function_reads_only_the_variables_it_declares() {
    temp_env::async_with_vars(
        variables(),
        Box::pin(async {
            let Some(rig) = Box::pin(Rig::start("p1653_audit_env", vec![audit()])).await else {
                eprintln!("SKIP: DATABASE_URL not set");
                return;
            };
            let answer = rig.graphql(r#"mutation { createOrder(label: "A-1") { id } }"#).await;
            assert!(answer["errors"].is_null(), "the order is written: {answer}");
            let notes = rig.settle(1, "SELECT note FROM tb_note ORDER BY seq").await;
            let [note] = notes.as_slice() else {
                panic!("the after:mutation function records one note: {notes:?}");
            };
            let (declared, undeclared) = note.split_once('|').unwrap();
            assert_eq!(declared, "declared-value", "a declared, granted read: {note}");
            assert!(
                undeclared.starts_with("refused")
                    && undeclared.contains("P1653_UNDECLARED")
                    && undeclared.contains("`env`"),
                "a variable the function does not declare is refused, naming its `env`: {note}"
            );
        }),
    )
    .await;
}

// ── request:mutation ───────────────────────────────────────────────────────────────

/// A mutation a function answers: the function's write lands, is answered to the caller,
/// and is recorded in the change log as the caller's (a human's token), not a system job's.
#[tokio::test]
async fn a_request_mutation_writes_as_its_caller_and_the_change_log_records_it() {
    let Some(rig) = Box::pin(Rig::start("p1653_place", vec![place()])).await else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let answer = rig.graphql(r#"mutation { placeOrder(label: "A-1") { label } }"#).await;
    assert_eq!(answer["data"]["placeOrder"]["label"], "A-1", "the function's answer: {answer}");
    assert_eq!(rig.orders().await, ["A-1"], "the function's write lands");
    let actors = rig
        .rows(
            "SELECT coalesce(actor_type, 'none') FROM core.tb_entity_change_log \
             WHERE object_type = 'Order'",
        )
        .await;
    assert_eq!(actors, ["human_user"], "one change-log row, the caller's");
}

/// The function's write meets the written mutation's own gates: a `before:mutation`
/// function refusing `createOrder` refuses it, and nothing is written.
#[tokio::test]
async fn a_request_mutation_write_meets_the_before_mutation_gate() {
    let Some(rig) = Box::pin(Rig::start("p1653_gate", vec![place(), closed()])).await else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let answer = rig.graphql(r#"mutation { placeOrder(label: "A-1") { label } }"#).await;
    let message = answer["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains(REFUSAL), "the gate's refusal reaches the caller: {answer}");
    assert!(rig.orders().await.is_empty(), "the refused order is not written");
}

/// The function's write fires the `after:mutation` function on orders once. That function's
/// own write (another order) fires nothing: the loop stops at the depth guard.
#[tokio::test]
async fn a_request_mutation_write_fires_its_after_mutation_function_once() {
    let Some(rig) = Box::pin(Rig::start("p1653_echo", vec![place(), echo()])).await else {
        eprintln!("SKIP: DATABASE_URL not set");
        return;
    };
    let answer = rig.graphql(r#"mutation { placeOrder(label: "A-1") { label } }"#).await;
    assert_eq!(answer["data"]["placeOrder"]["label"], "A-1", "the function's answer: {answer}");
    let orders = rig.settle(2, "SELECT label FROM tb_order ORDER BY seq").await;
    assert_eq!(orders, ["A-1", "echo"], "the caller's order fires the function once");
    // Long enough for a second-generation dispatch to land, were the guard to let it.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.orders().await, ["A-1", "echo"], "the function's own write fires nothing");
}
