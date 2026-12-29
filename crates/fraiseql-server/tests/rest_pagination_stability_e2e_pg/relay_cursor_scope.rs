//! A relay connection's cursor carries the value of the column it pages by on every edge,
//! whatever the client selects, so the field that reads that column cannot be restricted:
//! the server refuses to boot on a schema that restricts it, whichever way the schema
//! reaches it (an artifact read from JSON, or a schema built in memory). With the field
//! unrestricted, the connection pages as before.
//!
//! An `orderBy` key ranks rows by a field's value, under either spelling a sort key takes:
//! the field's declared name or the storage key a mapped column is read under. A caller
//! without the field's scope is refused under both, on a relay connection and on a list.
//!
//! **Parallelism:** creates and drops its own `p_relay_cursor_scope` schema.

use std::collections::HashMap;

use base64::Engine as _;
use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    schema::{
        CompiledSchema, FieldDefinition, FieldDenyPolicy, FieldType, NativeColumn, QueryDefinition,
        RoleDefinition, SecurityConfig, TypeDefinition,
    },
};
use fraiseql_server::{Artifact, build_server, server_config::ServerConfig};
use fraiseql_test_support::{issuer::TestIssuer, try_database_url};
use serde_json::{Value, json};

use crate::common::{server_harness::TestServer, test_issuer::oidc_config};

const SCHEMA: &str = "p_relay_cursor_scope";

/// `tb_item`: three rows keyed `1001`…`1003`, `v_item` documents carrying `pk_item`.
/// `tb_order`: three rows owned by different owners, `v_order` exposing `owner_id` as a
/// column and in the document.
async fn seed(adapter: &PostgresAdapter) {
    let stmts = [
        format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"),
        format!("CREATE SCHEMA {SCHEMA}"),
        format!("CREATE TABLE {SCHEMA}.tb_item (pk_item bigint PRIMARY KEY, name text)"),
        format!(
            "INSERT INTO {SCHEMA}.tb_item VALUES (1001, 'one'), (1002, 'two'), (1003, 'three')"
        ),
        format!(
            "CREATE VIEW {SCHEMA}.v_item AS SELECT pk_item, jsonb_build_object('pk_item', \
             pk_item, 'name', name) AS data FROM {SCHEMA}.tb_item"
        ),
        format!(
            "CREATE TABLE {SCHEMA}.tb_order (pk_order bigint PRIMARY KEY, owner_id text, label \
             text)"
        ),
        format!(
            "INSERT INTO {SCHEMA}.tb_order VALUES (1, 'owner-zed', 'a'), (2, 'owner-amy', 'b'), \
             (3, 'owner-max', 'c')"
        ),
        format!(
            "CREATE VIEW {SCHEMA}.v_order AS SELECT pk_order, owner_id, jsonb_build_object(\
             'pk_order', pk_order, 'owner_id', owner_id, 'label', label) AS data FROM \
             {SCHEMA}.tb_order"
        ),
    ];
    for stmt in stmts {
        let _: Vec<HashMap<String, Value>> =
            adapter.execute_raw_query(&stmt).await.expect("fixture setup");
    }
}

/// The schema's roles: `reader` grants `read:pk` and `read:owner`.
fn security() -> SecurityConfig {
    let mut security = SecurityConfig::default();
    security.add_role(RoleDefinition::new(
        "reader",
        vec!["read:pk".to_string(), "read:owner".to_string()],
    ));
    security
}

/// `Item`, a Relay type with `pk` as its key field, paged by the relay query `items` on
/// `pk_item`.
fn item_schema(pk: FieldDefinition) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut item = TypeDefinition::new("Item", format!("{SCHEMA}.v_item"));
    item.fields = vec![FieldDefinition::new("name", FieldType::String), pk];
    item.relay = true;
    schema.types.push(item);
    let mut items = QueryDefinition::new("items", "Item")
        .returning_list()
        .with_sql_source(format!("{SCHEMA}.v_item"));
    items.relay = true;
    items.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(items);
    schema.security = Some(security());
    schema
}

/// `Order`, a Relay type whose `ownerId` refuses a caller without `read:owner`, read by the
/// relay query `orders` (paged on `pk_order`) and the list `orderList`; both map the column
/// `owner_id`.
fn order_schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut order = TypeDefinition::new("Order", format!("{SCHEMA}.v_order"));
    let mut owner = FieldDefinition::new("ownerId", FieldType::String);
    owner.requires_scope = Some("read:owner".to_string());
    owner.on_deny = FieldDenyPolicy::Reject;
    order.fields = vec![
        FieldDefinition::new("pk_order", FieldType::Int),
        FieldDefinition::new("label", FieldType::String),
        owner,
    ];
    order.relay = true;
    schema.types.push(order);
    for (name, relay) in [("orders", true), ("orderList", false)] {
        let mut query = QueryDefinition::new(name, "Order")
            .returning_list()
            .with_sql_source(format!("{SCHEMA}.v_order"));
        query.relay = relay;
        query.relay_cursor_column = relay.then(|| "pk_order".to_string());
        query.auto_params.has_order_by = true;
        query
            .native_columns
            .insert("owner_id".to_string(), NativeColumn::nullable("text"));
        schema.queries.push(query);
    }
    schema.security = Some(security());
    schema
}

fn restricted_pk() -> FieldDefinition {
    let mut pk = FieldDefinition::new("pk_item", FieldType::Int);
    pk.requires_scope = Some("read:pk".to_string());
    pk.on_deny = FieldDenyPolicy::Mask;
    pk
}

async fn gql(base: &str, query: &str, token: &str) -> Value {
    reqwest::Client::new()
        .post(format!("{base}/graphql"))
        .bearer_auth(token)
        .json(&json!({ "query": query }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

fn error_codes(body: &Value) -> Vec<String> {
    body["errors"].as_array().map_or_default(|errors| {
        errors
            .iter()
            .filter_map(|e| e["extensions"]["code"].as_str().or(e["code"].as_str()))
            .map(ToString::to_string)
            .collect()
    })
}

/// An artifact whose relay connection is keyed on a restricted field is refused as it is
/// read. With the field unrestricted, the connection pages, its cursors positions.
#[tokio::test]
async fn an_artifact_keyed_on_a_restricted_field_is_refused_as_it_is_read() {
    let Some(url) = try_database_url() else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    seed(&adapter).await;

    let json = item_schema(restricted_pk()).to_json().unwrap();
    let refused = Artifact::from_json(&json).map(|_| ());
    let message = format!("{:?}", refused.expect_err("the artifact is refused as it is read"));
    assert!(message.contains("Item.pk_item"), "names the field: {message}");

    let open = item_schema(FieldDefinition::new("pk_item", FieldType::Int));
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let server = Box::pin(TestServer::start_with_config(&url, config, open)).await;
    let body = reqwest::Client::new()
        .post(format!("{}/graphql", server.url))
        .json(&json!({ "query": "{ items(first: 2) { edges { cursor node { name } } } }" }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let cursors: Vec<String> = body["data"]["items"]["edges"]
        .as_array()
        .unwrap_or_else(|| panic!("the connection pages: {body}"))
        .iter()
        .map(|edge| {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(edge["cursor"].as_str().unwrap())
                .unwrap();
            String::from_utf8(raw).unwrap()
        })
        .collect();
    assert_eq!(cursors, ["1001", "1002"], "an unrestricted key positions the page: {body}");
    drop(server);

    let _: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"))
        .await
        .unwrap();
}

/// A schema built in memory reaches the server without passing the loader: the server
/// refuses to boot on one whose relay connection is keyed on a restricted field.
#[tokio::test]
async fn a_schema_handed_over_in_memory_keyed_on_a_restricted_field_does_not_boot() {
    let Some(url) = try_database_url() else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    seed(&adapter).await;

    // Every other boot gate passes: the refusal is this rule's.
    let config = ServerConfig {
        database_url: url.clone(),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let refused = Box::pin(build_server(config, item_schema(restricted_pk()).into()))
        .await
        .map(|_| ());
    let message = format!("{:#}", refused.expect_err("the server refuses to boot on it"));
    assert!(message.contains("Item.pk_item"), "names the field: {message}");

    let _: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"))
        .await
        .unwrap();
}

/// Ordering by `owner_id`, the storage key of `ownerId`, is refused to a caller without
/// `read:owner` as ordering by `ownerId` is, on the connection and on the list; a caller
/// holding it is served both.
#[tokio::test]
async fn ordering_by_a_restricted_fields_storage_key_needs_its_scope() {
    let Some(url) = try_database_url() else {
        eprintln!("skipped: DATABASE_URL not set");
        return;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    seed(&adapter).await;

    let issuer = TestIssuer::start().await;
    let config = ServerConfig {
        auth: Some(oidc_config(&issuer, true)),
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let server = Box::pin(TestServer::start_with_config(&url, config, order_schema())).await;
    let unscoped = issuer.mint(&issuer.claims().set("sub", "owner-amy").set("roles", json!([])));
    let reader = issuer.mint(&issuer.claims().set("sub", "reader").set("roles", json!(["reader"])));

    for key in ["ownerId", "owner_id"] {
        for query in [
            format!(
                "{{ orders(orderBy: [{{ field: {key} }}]) {{ edges {{ node {{ label }} }} }} }}"
            ),
            format!("{{ orderList(orderBy: [{{ field: {key} }}]) {{ label }} }}"),
        ] {
            let body = gql(&server.url, &query, &unscoped).await;
            assert!(
                error_codes(&body).iter().any(|c| c == "FORBIDDEN"),
                "{query} without `read:owner` is refused: {body}"
            );
            let body = gql(&server.url, &query, &reader).await;
            assert!(body.get("errors").is_none(), "{query} with `read:owner` is served: {body}");
        }
    }
    drop(server);

    let _: Vec<HashMap<String, Value>> = adapter
        .execute_raw_query(&format!("DROP SCHEMA IF EXISTS {SCHEMA} CASCADE"))
        .await
        .unwrap();
}
