//! The selection tree, pinned against the runners on **real PostgreSQL**: at each position a
//! runner answers, the response the executor gives a document is the one the tree gives the
//! rows the database stores.
//!
//! The tree's answer is `selection_tree::normalise`, over the schema's own types, of the
//! selection below the root field, then `selection_tree::shape` of each stored row. The
//! runner's is `Executor::execute` over `PostgresAdapter`, whose projection builds what the
//! response holds in SQL: a test double serves the row whole and ignores the projection, so it
//! cannot say what a runner answers. Each document writes its selection with aliases,
//! fragments, `@skip` / `@include` and one field under two response keys, so a runner that
//! walked the document another way would answer differently.
//!
//! The roots' own types are pinned beside the runtime
//! (`runtime/executor/selection_types_tests.rs`); a Relay connection answers through the tree
//! itself and is pinned end to end by `fraiseql-server/tests/graphql_relay_connection_e2e_pg.rs`.
//!
//! # Running
//!
//! ```bash
//! DATABASE_URL=postgres://…  cargo test -p fraiseql-core --features postgres --test selection_tree_pins_pg
//! ```
//!
//! Runs in the Dagger `integration: postgres` leg via its `--test '*'` sweep.
//!
//! **Parallelism:** the fixture is written in one transaction under the fixture's
//! transaction lock, and never dropped, so the tests run in parallel in one process or one
//! per process.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
#![allow(clippy::print_stderr)] // Reason: skip diagnostic when no backing Postgres

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    graphql::{parse_query_with_operation_name, selection_tree},
    runtime::{Executor, relay::encode_node_id},
    schema::{
        CompiledSchema, FieldDefinition, FieldType, InterfaceDefinition, QueryDefinition,
        TypeDefinition, UnionDefinition,
    },
};
use serde_json::{Value, json};

const POST_VIEW: &str = "v_tree_pin_post";
const USER_VIEW: &str = "v_tree_pin_user";

const USER_ID: &str = "aaaa0000-0000-0000-0000-00000000000a";

/// The one `Post` row: an `author` (a `User`), and `about`, a `Hit` that is a `User`.
fn post() -> Value {
    json!({
        "id": "p1", "title": "One", "name": "one",
        "author": {"id": USER_ID, "name": "Ada"},
        "about": {"__typename": "User", "id": USER_ID, "name": "Ada"}
    })
}

/// The one `User` row, with two `posts`.
fn user() -> Value {
    json!({
        "id": USER_ID, "name": "Ada",
        "posts": [{"id": "p1", "title": "One", "name": "one"}, {"id": "p2", "title": "Two"}]
    })
}

/// `Post` has an `author`, a `User`, and `about`, a `Hit`; a `User` has `posts`. Both
/// implement `Named`, `Hit` is their union, and `User` is a `Node` type. `posts` and `users`
/// are list roots, `post` a single one, `named` a list of `Named`, `hits` a list of `Hit`.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    for query in [
        QueryDefinition::new("posts", "Post")
            .returning_list()
            .with_sql_source(POST_VIEW),
        QueryDefinition::new("post", "Post").with_sql_source(POST_VIEW),
        QueryDefinition::new("users", "User")
            .returning_list()
            .with_sql_source(USER_VIEW),
        QueryDefinition::new("named", "Named")
            .returning_list()
            .with_sql_source(USER_VIEW),
        QueryDefinition::new("hits", "Hit").returning_list().with_sql_source(USER_VIEW),
    ] {
        schema.queries.push(query);
    }
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("title", FieldType::String),
            FieldDefinition::nullable("name", FieldType::String),
            FieldDefinition::nullable("author", FieldType::Object("User".to_string())),
            FieldDefinition::nullable("about", FieldType::Union("Hit".to_string())),
        ],
        implements: vec!["Named".to_string()],
        ..TypeDefinition::new("Post", POST_VIEW)
    });
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::nullable("name", FieldType::String),
            FieldDefinition::nullable(
                "posts",
                FieldType::list(FieldType::Object("Post".to_string())),
            ),
        ],
        implements: vec!["Named".to_string(), "Node".to_string()],
        ..TypeDefinition::new("User", USER_VIEW)
    });
    schema.interfaces.push(
        InterfaceDefinition::new("Named")
            .with_field(FieldDefinition::new("id", FieldType::Id))
            .with_field(FieldDefinition::nullable("name", FieldType::String)),
    );
    schema.interfaces.push(
        InterfaceDefinition::new("Node").with_field(FieldDefinition::new("id", FieldType::Id)),
    );
    let mut hit = UnionDefinition::new("Hit");
    hit.member_types = vec!["User".to_string(), "Post".to_string()];
    schema.unions.push(hit);
    schema.build_indexes();
    schema
}

static PROVISIONED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

/// Writes the two rows, replacing whatever the views held, in one transaction under the
/// fixture's transaction lock: a reader sees the rows before or after, never none.
async fn provision(url: &str) {
    let (mut client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("connect to provision");
    let connection = tokio::spawn(connection);
    let transaction = client.transaction().await.expect("begin provisioning");
    let mut statements = vec!["SELECT pg_advisory_xact_lock(hashtext('v_tree_pin'))".to_string()];
    for (view, row) in [(POST_VIEW, post()), (USER_VIEW, user())] {
        statements.push(format!("CREATE TABLE IF NOT EXISTS {view} (data jsonb NOT NULL)"));
        statements.push(format!("DELETE FROM {view}"));
        statements.push(format!("INSERT INTO {view} (data) VALUES ('{row}'::jsonb)"));
    }
    for stmt in &statements {
        transaction
            .batch_execute(stmt)
            .await
            .unwrap_or_else(|e| panic!("provision the fixture: {e}\n{stmt}"));
    }
    transaction.commit().await.expect("commit the fixture");
    drop(client);
    connection.await.unwrap().unwrap();
}

/// The response the executor gives `document`, or `None` with no database bound.
async fn runner(document: &str) -> Option<Value> {
    let pg = fraiseql_test_support::postgres().await?;
    PROVISIONED.get_or_init(|| provision(pg.url())).await;
    let adapter = PostgresAdapter::new(pg.url()).await.expect("connect to the bound PostgreSQL");
    let executor = Executor::new_with_relay(schema(), Arc::new(adapter));
    Some(executor.execute(document, None).await.expect("the document is answered"))
}

/// The response the tree gives `document`, whose one root field reads `rows` of the object
/// type `row_type`: a list of them when `list`, else the one.
fn tree(document: &str, row_type: &str, rows: &[Value], list: bool) -> Value {
    let schema = schema();
    let parsed = parse_query_with_operation_name(document, None).expect("document parses");
    let [root] = &parsed.selections[..] else {
        panic!("{document}: one root field");
    };
    let tree = selection_tree::normalise(
        &root.nested_fields,
        &parsed.fragments,
        row_type,
        &HashMap::new(),
        &schema,
    )
    .unwrap_or_else(|e| panic!("{document}: {e}"));
    let mut answers = rows
        .iter()
        .map(|row| selection_tree::shape(&tree, row).expect("the row answers").data);
    let value = if list {
        Value::Array(answers.collect())
    } else {
        answers.next().unwrap()
    };
    json!({"data": {root.response_key(): value}})
}

/// The runner and the tree answer `document` alike.
async fn pin(document: &str, row_type: &str, rows: &[Value], list: bool) {
    let Some(response) = runner(document).await else {
        eprintln!("skipping: no PostgreSQL bound (DATABASE_URL unset)");
        return;
    };
    assert_eq!(
        response,
        tree(document, row_type, rows, list),
        "{document}: the runner (left) and the tree (right) disagree"
    );
}

#[tokio::test]
async fn a_list_root_is_answered_as_the_tree_selects() {
    pin(
        "query { all: posts { key: id ...P title @skip(if: true) __typename id } }
         fragment P on Post { title ... on Post { name } }",
        "Post",
        &[post()],
        true,
    )
    .await;
}

#[tokio::test]
async fn a_single_root_is_answered_as_the_tree_selects() {
    pin(
        "{ post { title @include(if: false) id ... on Post { title } name @skip(if: true) } }",
        "Post",
        &[post()],
        false,
    )
    .await;
}

#[tokio::test]
async fn one_field_under_two_keys_is_answered_under_both() {
    pin("{ posts { title t: title } }", "Post", &[post()], true).await;
}

#[tokio::test]
async fn a_nested_object_is_answered_as_the_tree_selects() {
    pin(
        "{ posts { author { who: name ...A } } } fragment A on User { id name @skip(if: false) }",
        "Post",
        &[post()],
        true,
    )
    .await;
}

#[tokio::test]
async fn a_nested_list_is_answered_as_the_tree_selects() {
    pin("{ users { posts { title ... on Post { id } } name } }", "User", &[user()], true).await;
}

#[tokio::test]
async fn a_nested_union_is_answered_as_its_member_is() {
    for document in [
        "{ posts { about { __typename ... on User { name } ... on Post { title } } } }",
        "{ posts { about { ... on Hit { __typename } ... on Named { id } } } }",
    ] {
        pin(document, "Post", &[post()], true).await;
    }
}

/// A row of an interface or a union is answered as its object type: here every row is a
/// `User`, the one possible type whose view the query reads.
#[tokio::test]
async fn an_abstract_root_is_answered_as_its_rows_type() {
    for document in [
        "{ named { name ... on User { id } ... on Post { title } __typename } }",
        "{ hits { ... on User { name } ... on Named { id } __typename } }",
        "{ hits { ... on Hit { __typename name } } }",
    ] {
        pin(document, "User", &[user()], true).await;
    }
}

#[tokio::test]
async fn a_node_root_is_answered_as_the_tree_selects() {
    let id = encode_node_id("User", USER_ID);
    pin(
        &format!(r#"{{ n: node(id: "{id}") {{ __typename ... on User {{ name id }} }} }}"#),
        "User",
        &[user()],
        false,
    )
    .await;
}
