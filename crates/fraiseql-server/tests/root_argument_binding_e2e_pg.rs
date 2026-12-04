//! A root field's arguments resolve only from the document and the variables it declares.
//!
//! GraphQL binds a field's arguments from the arguments the document writes on it
//! (§ 6.4.1 `CoerceArgumentValues`); a request variable reaches an argument only where the
//! document writes `$name` there, and an operation may reference only the variables it
//! declares (§ 5.8.3). Each case here sends a request whose `variables` also hold a value
//! named like one of the root field's arguments, a variable the operation does not declare,
//! and asserts that what the database receives is what the document says: the arguments a
//! real function records for a write, the rows a real view returns for a read.
//!
//! Every case goes through the server's request path, `/graphql` on a booted [`Server`],
//! with a raw document and with a trusted document named by its id under strict mode. The
//! transports that hold structured arguments (REST, MCP, gRPC) are pinned binding as they
//! always have.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `root_argument_binding` schema → run
//! `--test-threads=1`.
#![cfg(all(feature = "rest", feature = "mcp", feature = "grpc"))]
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

use std::sync::Arc;

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    runtime::Executor,
    schema::{
        ArgumentDefinition, AutoParams, CompiledSchema, FieldDefinition, FieldType,
        InputFieldDefinition, InputObjectDefinition, McpConfig, MutationDefinition,
        MutationOperation, QueryDefinition, RestConfig, SecurityConfig, TrustedDocumentMode,
        TrustedDocumentsConfig, TypeDefinition,
    },
};
use fraiseql_server::{
    Server, mcp::handler::FraiseQLMcpService, routes::graphql::AppState,
    server_config::ServerConfig,
};
use fraiseql_test_support::try_database_url;
use prost_reflect::{
    DescriptorPool, DynamicMessage,
    prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        field_descriptor_proto,
    },
};
use serde_json::{Value, json};
use tempfile::TempDir;

const SCHEMA: &str = "root_argument_binding";

/// The note every write names in its document.
const WRITTEN: &str = "3f2504e0-4f89-11d3-9a0c-0305e82c3301";
/// The note a variable the operation does not declare names.
const STRAY: &str = "9a0c4f89-3f25-11d3-04e0-0305e82c3302";

/// `tb_call` logs every call either function receives; `v_note` is the return type's view,
/// over two notes of `alice` and two of `bob`.
async fn provision(adapter: &PostgresAdapter) {
    let mut stmts = vec![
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
        format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
        format!("CREATE SCHEMA {SCHEMA}"),
        format!("CREATE TABLE {SCHEMA}.tb_call (via text, args jsonb)"),
        format!("CREATE TABLE {SCHEMA}.tb_note (id uuid PRIMARY KEY, owner text, body text)"),
        format!(
            "INSERT INTO {SCHEMA}.tb_note VALUES \
             ('00000000-0000-0000-0000-00000000000a', 'alice', 'a1'), \
             ('00000000-0000-0000-0000-00000000000b', 'alice', 'a2'), \
             ('00000000-0000-0000-0000-00000000000c', 'bob', 'b1'), \
             ('00000000-0000-0000-0000-00000000000d', 'bob', 'b2')"
        ),
        format!(
            "CREATE VIEW {SCHEMA}.v_note AS SELECT id, jsonb_build_object('id', id, 'owner', \
             owner, 'body', body) AS data FROM {SCHEMA}.tb_note"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_create_note(p_owner text, p_body text) \
             RETURNS app.mutation_response LANGUAGE plpgsql AS $$ \
             DECLARE v app.mutation_response; n uuid := gen_random_uuid(); BEGIN \
             INSERT INTO {SCHEMA}.tb_call VALUES ('create', jsonb_build_array(p_owner, p_body)); \
             v.succeeded := true; v.state_changed := true; v.entity_type := 'Note'; \
             v.entity_id := n; \
             v.entity := jsonb_build_object('id', n, 'owner', p_owner, 'body', p_body); \
             RETURN v; END; $$"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_save_note(p_input jsonb) \
             RETURNS app.mutation_response LANGUAGE plpgsql AS $$ \
             DECLARE v app.mutation_response; i uuid := (p_input->>'id')::uuid; BEGIN \
             INSERT INTO {SCHEMA}.tb_call \
             VALUES ('save', jsonb_build_array(i, p_input->>'body')); \
             v.succeeded := true; v.state_changed := true; v.entity_type := 'Note'; \
             v.entity_id := i; \
             v.entity := jsonb_build_object('id', i, 'owner', 'alice', 'body', p_input->>'body'); \
             RETURN v; END; $$"
        ),
    ];
    stmts.extend(fraiseql_test_support::changelog::entity_change_log_provision_statements());
    for stmt in stmts {
        adapter.execute_raw_query(&stmt).await.unwrap_or_else(|e| panic!("{stmt}: {e}"));
    }
}

/// `notes` (a list, filtered and paged by the client), `createNote(owner: String,
/// body: String)` flat, and `saveNote(input: NoteInput!)` with
/// `NoteInput { id: UUID!, body: String! }`, an update, whose function takes the input whole.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut note = TypeDefinition::new("Note", format!("{SCHEMA}.v_note"));
    note.fields = vec![
        FieldDefinition::new("id", FieldType::Id),
        FieldDefinition::nullable("owner", FieldType::String),
        FieldDefinition::nullable("body", FieldType::String),
    ];
    schema.types.push(note);
    let mut notes = QueryDefinition::new("notes", "Note")
        .returning_list()
        .with_sql_source(format!("{SCHEMA}.v_note"));
    notes.auto_params = AutoParams {
        has_where:    true,
        has_order_by: false,
        has_limit:    true,
        has_offset:   true,
    };
    schema.queries.push(notes);

    let mut input = InputObjectDefinition::new("NoteInput");
    input.fields = vec![
        InputFieldDefinition::new("id", "UUID!"),
        InputFieldDefinition::new("body", "String!"),
    ];
    schema.input_types.push(input);

    let mut create = MutationDefinition::new("createNote", "Note");
    create.sql_source = Some(format!("{SCHEMA}.fn_create_note"));
    create.operation = MutationOperation::Insert {
        table: "tb_note".to_string(),
    };
    create.arguments = vec![
        ArgumentDefinition::optional("owner", FieldType::String),
        ArgumentDefinition::optional("body", FieldType::String),
    ];
    let mut save = MutationDefinition::new("saveNote", "Note");
    save.sql_source = Some(format!("{SCHEMA}.fn_save_note"));
    save.operation = MutationOperation::Update {
        table: "tb_note".to_string(),
    };
    save.arguments = vec![ArgumentDefinition::new(
        "input",
        FieldType::Object("NoteInput".to_string()),
    )];
    schema.mutations.extend([create, save]);
    schema.rest_config = Some(RestConfig {
        enabled: true,
        ..RestConfig::default()
    });
    schema.build_indexes();
    schema
}

/// The documents a client may run under strict mode, by id.
const SAVE_LITERAL: &str = "mutation { saveNote(input: {id: \"3f2504e0-4f89-11d3-9a0c-0305e82c3301\", body: \"doc\"}) \
     { id } }";
const SAVE_DECLARED: &str = "mutation($i: NoteInput!) { saveNote(input: $i) { id } }";
const CREATE_ONE_ARGUMENT: &str = "mutation { createNote(body: \"doc\") { id } }";
const ALICE_ONE: &str = "query { notes(where: {owner: {eq: \"alice\"}}, limit: 1) { owner body } }";
const NOTES_DECLARED: &str =
    "query($w: JSON, $l: Int) { notes(where: $w, limit: $l) { owner body } }";

fn manifest(dir: &TempDir) -> String {
    let path = dir.path().join("trusted.json");
    let documents = json!({
        "save_literal": SAVE_LITERAL,
        "save_declared": SAVE_DECLARED,
        "create_one_argument": CREATE_ONE_ARGUMENT,
        "alice_one": ALICE_ONE,
        "notes_declared": NOTES_DECLARED,
    });
    std::fs::write(&path, json!({"version": 1, "documents": documents}).to_string()).unwrap();
    path.display().to_string()
}

/// Every call the functions received, in order: `[via, args]`.
async fn calls(url: &str) -> Vec<Value> {
    let adapter = PostgresAdapter::new(url).await.unwrap();
    adapter
        .execute_raw_query(&format!("SELECT via, args FROM {SCHEMA}.tb_call"))
        .await
        .unwrap()
        .into_iter()
        .map(|row| json!([row["via"], row["args"]]))
        .collect()
}

/// [`calls`], emptying the log.
async fn take_calls(url: &str) -> Vec<Value> {
    let taken = calls(url).await;
    let adapter = PostgresAdapter::new(url).await.unwrap();
    adapter.execute_raw_query(&format!("TRUNCATE {SCHEMA}.tb_call")).await.unwrap();
    taken
}

/// A running server; dropping it shuts the server down.
struct Running {
    base:      String,
    _manifest: Option<TempDir>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

/// The server over a freshly provisioned schema; under strict trusted documents when
/// `strict`, so only the manifest's documents run.
async fn serve(url: &str, strict: bool) -> Running {
    let adapter = Arc::new(PostgresAdapter::new(url).await.unwrap());
    provision(&adapter).await;
    let mut schema = schema();
    let manifest_dir = strict.then(|| TempDir::new().unwrap());
    if let Some(dir) = manifest_dir.as_ref() {
        schema.security = Some(SecurityConfig {
            trusted_documents: Some(TrustedDocumentsConfig {
                enabled: true,
                mode: TrustedDocumentMode::Strict,
                manifest_path: Some(manifest(dir)),
                ..TrustedDocumentsConfig::default()
            }),
            ..SecurityConfig::default()
        });
    }
    let config = ServerConfig {
        database_url: url.to_string(),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = Box::pin(Server::new(config, schema, adapter, None))
        .await
        .unwrap()
        .with_rest_write_surface();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        server
            .serve_on_listener(listener, async {
                let _ = rx.await;
            })
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    Running {
        base:      format!("http://127.0.0.1:{port}"),
        _manifest: manifest_dir,
        _shutdown: tx,
    }
}

async fn post(server: &Running, body: &Value) -> Value {
    reqwest::Client::new()
        .post(format!("{}/graphql", server.base))
        .json(body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// `query` run with `variables`.
async fn graphql(server: &Running, query: &str, variables: &Value) -> Value {
    post(server, &json!({ "query": query, "variables": variables })).await
}

/// The trusted document `id` run with `variables`.
async fn trusted(server: &Running, id: &str, variables: &Value) -> Value {
    post(server, &json!({ "documentId": format!("sha256:{id}"), "variables": variables })).await
}

/// The owners of the `notes` a response served, in order; the response itself when it
/// served none.
fn owners(body: &Value) -> Vec<String> {
    body["data"]["notes"].as_array().map_or_else(
        || vec![body.to_string()],
        |notes| notes.iter().map(|n| n["owner"].as_str().unwrap_or("?").to_string()).collect(),
    )
}

/// A variable the operation does not declare, named like the root field's argument.
fn stray_input() -> Value {
    json!({ "id": STRAY, "body": "sent" })
}

/// Every case of a test is asked; the ones that did not bind as the document says are
/// reported together.
#[derive(Default)]
struct Misses(Vec<String>);

impl Misses {
    fn check<T: PartialEq + std::fmt::Debug>(&mut self, case: &str, got: &T, expected: &T) {
        if got != expected {
            self.0.push(format!("{case}: got {got:?}, expected {expected:?}"));
        }
    }

    fn assert_none(self) {
        assert!(self.0.is_empty(), "{} case(s):\n{}", self.0.len(), self.0.join("\n"));
    }
}

/// The write a document names is the write the function receives: its literal input, or
/// the declared variable it writes, never a variable the operation does not declare named
/// like the argument. A raw document and a trusted one bind alike.
#[tokio::test]
async fn a_write_binds_the_arguments_its_document_writes() {
    let Some(url) = try_database_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return;
    };
    let written = vec![json!(["save", [WRITTEN, "doc"]])];
    let unwritten = vec![json!(["create", [null, "doc"]])];
    let declared = json!({ "id": WRITTEN, "body": "doc" });
    let mut misses = Misses::default();

    let raw = serve(&url, false).await;
    graphql(&raw, SAVE_LITERAL, &json!({ "input": stray_input() })).await;
    misses.check("a literal input", &take_calls(&url).await, &written);
    graphql(&raw, SAVE_DECLARED, &json!({ "i": declared, "input": stray_input() })).await;
    misses.check("a declared input", &take_calls(&url).await, &written);
    // An argument the document does not write is not written.
    graphql(&raw, CREATE_ONE_ARGUMENT, &json!({ "owner": "mallory" })).await;
    misses.check("an argument left unwritten", &take_calls(&url).await, &unwritten);
    // Two roots, run in order: each binds what it writes.
    graphql(
        &raw,
        "mutation { a: saveNote(input: {id: \"3f2504e0-4f89-11d3-9a0c-0305e82c3301\", \
         body: \"doc\"}) { id } b: createNote(body: \"doc\") { id } }",
        &json!({ "input": stray_input(), "owner": "mallory" }),
    )
    .await;
    misses.check(
        "two roots",
        &take_calls(&url).await,
        &[written.clone(), unwritten.clone()].concat(),
    );
    // The control: a declared variable written as the argument is bound.
    graphql(&raw, SAVE_DECLARED, &json!({ "i": stray_input() })).await;
    misses.check(
        "the declared variable",
        &take_calls(&url).await,
        &vec![json!(["save", [STRAY, "sent"]])],
    );
    drop(raw);

    let strict = serve(&url, true).await;
    let refused = graphql(&strict, SAVE_LITERAL, &json!({})).await;
    assert!(refused.get("errors").is_some(), "strict mode refuses a raw document: {refused}");
    assert_eq!(take_calls(&url).await, Vec::<Value>::new());
    trusted(&strict, "save_literal", &json!({ "input": stray_input() })).await;
    misses.check("a trusted literal input", &take_calls(&url).await, &written);
    trusted(&strict, "save_declared", &json!({ "i": declared, "input": stray_input() })).await;
    misses.check("a trusted declared input", &take_calls(&url).await, &written);
    trusted(&strict, "create_one_argument", &json!({ "owner": "mallory" })).await;
    misses.check("a trusted argument left unwritten", &take_calls(&url).await, &unwritten);
    misses.assert_none();
}

/// The rows a document's filter and page select are the rows served, whatever variable the
/// operation does not declare is named `where` or `limit`. A raw document and a trusted one
/// read alike; a declared variable written as the argument is read (the control).
#[tokio::test]
async fn a_read_binds_the_arguments_its_document_writes() {
    let Some(url) = try_database_url() else {
        return;
    };
    let stray = json!({ "where": { "owner": { "eq": "bob" } }, "limit": 50 });
    let bob = json!({ "owner": { "eq": "bob" } });
    let mut misses = Misses::default();

    let raw = serve(&url, false).await;
    let body = graphql(&raw, ALICE_ONE, &stray).await;
    misses.check("a literal filter and page", &owners(&body), &vec!["alice".to_string()]);
    // Two roots, each matched on its own: each reads what it writes.
    let body = graphql(
        &raw,
        "query { a: notes(where: {owner: {eq: \"alice\"}}) { owner } b: notes(limit: 1) { owner } }",
        &stray,
    )
    .await;
    let roots = |body: &Value| {
        ["a", "b"].map(|key| {
            body["data"][key].as_array().map_or_else(
                || vec![body.to_string()],
                |n| n.iter().map(|n| n["owner"].as_str().unwrap_or("?").to_string()).collect(),
            )
        })
    };
    let read = roots(&body);
    misses.check("two roots' filter", &read[0], &vec!["alice".to_string(), "alice".to_string()]);
    misses.check("two roots' page", &read[1].len(), &1);
    let body = graphql(&raw, NOTES_DECLARED, &json!({ "w": bob, "l": 2 })).await;
    misses.check(
        "declared variables written as the arguments",
        &owners(&body),
        &vec!["bob".to_string(), "bob".to_string()],
    );
    drop(raw);

    let strict = serve(&url, true).await;
    let body = trusted(&strict, "alice_one", &stray).await;
    misses.check("a trusted literal filter and page", &owners(&body), &vec!["alice".to_string()]);
    let body = trusted(
        &strict,
        "notes_declared",
        &json!({ "w": bob, "l": 1, "where": null, "limit": 50 }),
    )
    .await;
    misses.check(
        "a trusted document's declared variables",
        &owners(&body),
        &vec!["bob".to_string()],
    );
    assert_eq!(take_calls(&url).await, Vec::<Value>::new(), "a read calls no function");
    misses.assert_none();
}

/// REST, MCP and gRPC hold structured arguments, not a document: each binds them by name,
/// as before.
#[tokio::test]
async fn a_transport_with_structured_arguments_binds_them_by_name() {
    let Some(url) = try_database_url() else {
        return;
    };
    let server = serve(&url, false).await;

    // REST: the body's fields, and a read's query parameters.
    let response = reqwest::Client::new()
        .post(format!("{}/rest/v1/notes", server.base))
        .json(&json!({ "owner": "carol", "body": "rest" }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "REST write: {status} {text}");
    assert_eq!(
        take_calls(&url).await,
        vec![json!(["create", ["carol", "rest"]])],
        "REST: {text}"
    );
    let response = reqwest::get(format!("{}/rest/v1/notes?owner[eq]=bob&limit=1", server.base))
        .await
        .unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    assert!(status.is_success(), "REST read: {status} {text}");
    assert!(
        text.contains("\"bob\"")
            && !text.contains("\"alice\"")
            && text.matches("\"bob\"").count() == 1,
        "REST read: one of bob's notes: {text}"
    );

    // MCP: the tool's arguments, a write and a read.
    let adapter = Arc::new(PostgresAdapter::new(&url).await.unwrap());
    let executor = Arc::new(Executor::new(schema(), adapter));
    let service = FraiseQLMcpService::new(
        AppState::new(Arc::clone(&executor)),
        McpConfig {
            enabled: true,
            require_auth: false,
            read_only: false,
            ..McpConfig::default()
        },
    );
    let mcp = |tool: &'static str, arguments: Value| {
        let service = &service;
        async move {
            let result = service
                .call_tool_authenticated(
                    tool,
                    arguments.as_object(),
                    None,
                    "mcp-binding".to_string(),
                    &axum::http::HeaderMap::new(),
                )
                .await;
            let text = result
                .content
                .first()
                .and_then(|c| c.as_text().map(|t| t.text.clone()))
                .unwrap_or_default();
            assert_ne!(result.is_error, Some(true), "MCP {tool}: {text}");
            text
        }
    };
    let text = mcp("createNote", json!({ "owner": "dave", "body": "mcp" })).await;
    assert_eq!(take_calls(&url).await, vec![json!(["create", ["dave", "mcp"]])], "MCP: {text}");
    let text = mcp("notes", json!({ "where": { "owner": { "eq": "bob" } }, "limit": 1 })).await;
    assert!(
        text.matches("bob").count() == 1 && !text.contains("alice"),
        "MCP read: one of bob's notes: {text}"
    );

    // gRPC: the request message's fields.
    let message = create_note_request(&[("owner", "erin"), ("body", "grpc")]);
    let result = fraiseql_server::routes::grpc::handler::execute_grpc_mutation(
        &executor,
        "createNote",
        &message,
        false,
        None,
        &executor.request_budget(),
    )
    .await
    .unwrap_or_else(|e| panic!("gRPC write: {e}"));
    assert!(result.success, "gRPC write: {result:?}");
    assert_eq!(take_calls(&url).await, vec![json!(["create", ["erin", "grpc"]])], "gRPC");
}

/// A `CreateNoteRequest { owner, body }` message with `fields` set.
fn create_note_request(fields: &[(&str, &str)]) -> DynamicMessage {
    let string = |name: &str, number: i32| FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        r#type: Some(field_descriptor_proto::Type::String.into()),
        label: Some(field_descriptor_proto::Label::Optional.into()),
        ..Default::default()
    };
    let file = FileDescriptorProto {
        name: Some("binding.proto".into()),
        package: Some("binding.v1".into()),
        syntax: Some("proto3".into()),
        message_type: vec![DescriptorProto {
            name: Some("CreateNoteRequest".into()),
            field: vec![string("owner", 1), string("body", 2)],
            ..Default::default()
        }],
        ..Default::default()
    };
    let pool =
        DescriptorPool::from_file_descriptor_set(FileDescriptorSet { file: vec![file] }).unwrap();
    let descriptor = pool.get_message_by_name("binding.v1.CreateNoteRequest").unwrap();
    let mut message = DynamicMessage::new(descriptor);
    for (name, value) in fields {
        message.set_field_by_name(name, prost_reflect::Value::String((*value).to_string()));
    }
    message
}
