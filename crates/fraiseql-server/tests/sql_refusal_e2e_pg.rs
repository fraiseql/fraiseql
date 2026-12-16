//! A read refused by a rule written in SQL answers 403 with the rule's identifier.
//!
//! A schema whose access rules live in the database refuses a read by raising
//! `insufficient_privilege` (SQLSTATE `42501`) with the message `forbidden:<identifier>`.
//! Before, every SQLSTATE outside classes `22` and `23` was a server fault: the client got
//! `DATABASE_ERROR` and 500, and the sanitizer replaced the message, so a refusal could not be
//! told from a broken server. Only that exact shape is the rule's answer. Any other `42501`, and
//! the same text under another SQLSTATE, stay a sanitized server fault, and neither the
//! error's `DETAIL` nor its `HINT` reaches the client.
//!
//! Each case serves its own database with the sanitizer on, the shape production runs.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** safe (a fresh database per case).
#![cfg(feature = "rest")]
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code — panics are acceptable

mod common;

use fraiseql_core::{
    db::postgres::PostgresAdapter,
    prelude::DatabaseAdapter as _,
    schema::{
        ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, MutationDefinition,
        MutationOperation, QueryDefinition, RestConfig, SecurityConfig, TypeDefinition,
    },
};
use fraiseql_server::config::error_sanitization::ErrorSanitizationConfig;
use fraiseql_test_support::boot_locks::fresh_database;
use serde_json::{Value, json};

use crate::common::server_harness::{TestServer, base_config};

const SCHEMA: &str = "p3173_refusal";

/// What the error carries beside its message. Neither may reach a client.
const DETAIL: &str = "detail_kept_on_the_server";
const HINT: &str = "hint_kept_on_the_server";

/// `v_order` raises what `tb_refusal` holds, when it holds a row; `fn_order_totals` refuses
/// every region but `north`; `fn_close_order` refuses every call. With the change log a
/// mutation writes to.
fn fixture() -> Vec<String> {
    let mut statements = vec![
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
        format!("CREATE SCHEMA {SCHEMA}"),
        format!("CREATE TABLE {SCHEMA}.tb_refusal (message text NOT NULL, errcode text NOT NULL)"),
        format!("CREATE TABLE {SCHEMA}.tb_order (id bigint PRIMARY KEY)"),
        format!("INSERT INTO {SCHEMA}.tb_order VALUES (1)"),
        format!(
            "CREATE FUNCTION {SCHEMA}.gate() RETURNS boolean LANGUAGE plpgsql AS $$ \
             DECLARE r record; BEGIN \
             SELECT message, errcode INTO r FROM {SCHEMA}.tb_refusal LIMIT 1; \
             IF FOUND THEN RAISE EXCEPTION USING MESSAGE = r.message, ERRCODE = r.errcode, \
             DETAIL = '{DETAIL}', HINT = '{HINT}'; END IF; \
             RETURN true; END $$"
        ),
        format!(
            "CREATE VIEW {SCHEMA}.v_order AS SELECT id, jsonb_build_object('id', id) AS data \
             FROM {SCHEMA}.tb_order WHERE {SCHEMA}.gate()"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_order_totals(p_region text) RETURNS TABLE (data jsonb) \
             LANGUAGE plpgsql STABLE AS $$ BEGIN \
             IF p_region <> 'north' THEN RAISE EXCEPTION 'forbidden:region' \
             USING ERRCODE = '42501', DETAIL = '{DETAIL}', HINT = '{HINT}'; END IF; \
             RETURN QUERY SELECT jsonb_build_object('total', 1); END $$"
        ),
        format!(
            "CREATE FUNCTION {SCHEMA}.fn_close_order(p_id int) RETURNS app.mutation_response \
             LANGUAGE plpgsql AS $$ BEGIN \
             RAISE EXCEPTION 'forbidden:order_close' USING ERRCODE = '42501', \
             DETAIL = '{DETAIL}', HINT = '{HINT}'; END $$"
        ),
    ];
    statements.extend(fraiseql_test_support::changelog::entity_change_log_provision_statements());
    statements
}

/// `orders` (a view root, also `GET /rest/v1/orders`), `orderTotals(region)` (a function
/// root) and `closeOrder(id)` (a mutation), under an enabled sanitizer.
fn schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut order = TypeDefinition::new("Order", format!("{SCHEMA}.v_order"));
    order.fields = vec![FieldDefinition::nullable("id", FieldType::Int)];
    let mut totals = TypeDefinition::new("Totals", format!("{SCHEMA}.fn_order_totals"));
    totals.fields = vec![FieldDefinition::nullable("total", FieldType::Int)];
    schema.types.extend([order, totals]);

    let mut orders = QueryDefinition::new("orders", "Order")
        .returning_list()
        .with_sql_source(format!("{SCHEMA}.v_order"));
    orders.rest_path = Some("/orders".to_string());
    let mut order_totals = QueryDefinition::new("orderTotals", "Totals")
        .returning_list()
        .with_sql_source_function(format!("{SCHEMA}.fn_order_totals"));
    order_totals.arguments = vec![ArgumentDefinition::new("region", FieldType::String)];
    schema.queries.extend([orders, order_totals]);

    let mut close = MutationDefinition::new("closeOrder", "Order");
    close.sql_source = Some(format!("{SCHEMA}.fn_close_order"));
    close.operation = MutationOperation::Insert {
        table: "tb_order".to_string(),
    };
    close.arguments = vec![ArgumentDefinition::new("id", FieldType::Int)];
    schema.mutations.push(close);

    schema.rest_config = Some(RestConfig {
        enabled: true,
        ..RestConfig::default()
    });
    schema.security = Some(SecurityConfig {
        error_sanitization: Some(ErrorSanitizationConfig {
            enabled: true,
            ..ErrorSanitizationConfig::default()
        }),
        ..SecurityConfig::default()
    });
    schema.build_indexes();
    schema
}

/// A server on a database of `tag`'s own, whose `v_order` raises `refusal` (message,
/// SQLSTATE) when there is one. `None` without PostgreSQL.
async fn serve(tag: &str, refusal: Option<(&str, &str)>) -> Option<TestServer> {
    let database = fresh_database(tag).await?;
    let adapter = PostgresAdapter::new(&database.url()).await.unwrap();
    let mut statements = fixture();
    if let Some((message, errcode)) = refusal {
        statements
            .push(format!("INSERT INTO {SCHEMA}.tb_refusal VALUES ('{message}', '{errcode}')"));
    }
    for statement in statements {
        adapter
            .execute_raw_query(&statement)
            .await
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
    }
    TestServer::on_database(Some(database), base_config(), schema()).await
}

/// `/graphql`: the status and the body.
async fn graphql(server: &TestServer, query: &str) -> (u16, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/graphql", server.url))
        .json(&json!({ "query": query }))
        .send()
        .await
        .unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

/// `GET /rest/v1/orders`: the status and the body.
async fn rest_orders(server: &TestServer) -> (u16, Value) {
    let response = reqwest::get(format!("{}/rest/v1/orders", server.url)).await.unwrap();
    (response.status().as_u16(), response.json().await.unwrap())
}

/// Nothing the SQL author kept on the server is in `body`: not the error's `DETAIL` or
/// `HINT`, and not the raised message itself.
fn assert_keeps_the_database_text(body: &Value) {
    let text = body.to_string();
    for kept in [DETAIL, HINT, "forbidden:", "Order_list"] {
        assert!(!text.contains(kept), "`{kept}` reached the client: {body}");
    }
}

/// The rule's refusal, as `/graphql` answers it: 403, `FORBIDDEN`, the generic message and
/// the identifier.
fn assert_graphql_refusal(status: u16, body: &Value, identifier: &str) {
    assert_eq!(status, 403, "a refusal by rule is the caller's, not a server fault: {body}");
    assert_eq!(body.pointer("/errors/0/code"), Some(&json!("FORBIDDEN")), "{body}");
    assert_eq!(body.pointer("/errors/0/message"), Some(&json!("Access denied")), "{body}");
    assert_eq!(
        body.pointer("/errors/0/extensions/identifier"),
        Some(&json!(identifier)),
        "the client maps the identifier to its own message: {body}"
    );
    assert_keeps_the_database_text(body);
}

/// A server fault, as `/graphql` answers it under the sanitizer: 500, `DATABASE_ERROR`, no
/// identifier.
fn assert_graphql_server_fault(status: u16, body: &Value) {
    assert_eq!(status, 500, "{body}");
    assert_eq!(body.pointer("/errors/0/code"), Some(&json!("DATABASE_ERROR")), "{body}");
    assert!(body.pointer("/errors/0/extensions/identifier").is_none(), "{body}");
    assert_keeps_the_database_text(body);
}

#[tokio::test]
async fn a_view_root_refused_by_rule_answers_403_with_its_identifier() {
    let Some(server) = serve("p3173_view", Some(("forbidden:order_list", "42501"))).await else {
        return;
    };
    let (status, body) = graphql(&server, "{ orders { id } }").await;
    assert!(body.pointer("/data/orders/0").is_none(), "the read must be refused: {body}");
    assert_graphql_refusal(status, &body, "order_list");
}

#[tokio::test]
async fn a_function_root_refused_by_rule_answers_403_with_its_identifier() {
    let Some(server) = serve("p3173_function", None).await else {
        return;
    };
    let (status, body) = graphql(&server, r#"{ orderTotals(region: "south") { total } }"#).await;
    assert_graphql_refusal(status, &body, "region");

    // The same root, for a region the rule admits: the refusal is the rule's, not the root's.
    let (status, body) = graphql(&server, r#"{ orderTotals(region: "north") { total } }"#).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body.pointer("/data/orderTotals/0/total"), Some(&json!(1)), "{body}");
}

#[tokio::test]
async fn a_mutation_function_refused_by_rule_answers_403_with_its_identifier() {
    let Some(server) = serve("p3173_mutation", None).await else {
        return;
    };
    let (status, body) = graphql(&server, "mutation { closeOrder(id: 1) { id } }").await;
    assert_graphql_refusal(status, &body, "order_close");
}

/// The identifier is a translation key: `Order_list` is not one, so the error is not the
/// rule's answer, and stays the sanitized server fault it was.
#[tokio::test]
async fn an_insufficient_privilege_of_another_shape_stays_a_sanitized_server_fault() {
    let Some(server) = serve("p3173_shape", Some(("forbidden:Order_list", "42501"))).await else {
        return;
    };
    let (status, body) = graphql(&server, "{ orders { id } }").await;
    assert_graphql_server_fault(status, &body);
}

/// Only `insufficient_privilege` is a refusal: the same message raised as `P0001` is a fault.
#[tokio::test]
async fn the_refusal_shape_under_another_sqlstate_stays_a_sanitized_server_fault() {
    let Some(server) = serve("p3173_state", Some(("forbidden:order_list", "P0001"))).await else {
        return;
    };
    let (status, body) = graphql(&server, "{ orders { id } }").await;
    assert_graphql_server_fault(status, &body);
}

#[tokio::test]
async fn rest_answers_a_refusal_by_rule_with_403_and_its_identifier() {
    let Some(server) = serve("p3173_rest", Some(("forbidden:order_list", "42501"))).await else {
        return;
    };
    let (status, body) = rest_orders(&server).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        body,
        json!({ "error": {
            "code": "FORBIDDEN",
            "message": "Access denied",
            "details": { "identifier": "order_list" },
        }}),
    );
}

#[tokio::test]
async fn rest_answers_an_insufficient_privilege_of_another_shape_as_a_server_fault() {
    let Some(server) = serve("p3173_rest_shape", Some(("forbidden:Order_list", "42501"))).await
    else {
        return;
    };
    let (status, body) = rest_orders(&server).await;
    assert_eq!(status, 500, "{body}");
    assert!(body.pointer("/error/details/identifier").is_none(), "{body}");
    assert_keeps_the_database_text(&body);
}

/// The document every case serves declares its three roots and the REST route, and turns
/// the sanitizer on, without a database.
#[tokio::test]
async fn the_document_loads_without_a_database() {
    let schema = schema();
    assert!(schema.find_query("orders").is_some());
    assert!(schema.find_query("orderTotals").is_some());
    assert!(schema.find_mutation("closeOrder").is_some());
    assert_eq!(
        schema
            .security
            .as_ref()
            .and_then(|s| s.error_sanitization.as_ref())
            .map(|e| e.enabled),
        Some(true)
    );
}

/// The `orders` MCP tool on a database of `tag`'s own, under an enabled sanitizer: whether
/// the result is an error, and its text. `None` without PostgreSQL.
#[cfg(feature = "mcp")]
async fn mcp_orders(tag: &str, refusal: (&str, &str)) -> Option<(bool, Value)> {
    use std::sync::Arc;

    use fraiseql_core::runtime::{Executor, RuntimeConfig};
    use fraiseql_server::{
        config::error_sanitization::ErrorSanitizer,
        mcp::{McpConfig, handler::FraiseQLMcpService},
        routes::graphql::AppState,
    };

    let database = fresh_database(tag).await?;
    let adapter = Arc::new(PostgresAdapter::new(&database.url()).await.unwrap());
    let (message, errcode) = refusal;
    for statement in fixture().into_iter().chain([format!(
        "INSERT INTO {SCHEMA}.tb_refusal VALUES ('{message}', '{errcode}')"
    )]) {
        adapter
            .execute_raw_query(&statement)
            .await
            .unwrap_or_else(|e| panic!("{statement}: {e}"));
    }
    let schema = schema();
    let runtime = RuntimeConfig::from_compiled_schema(&schema).unwrap();
    let state = AppState::new(Arc::new(Executor::with_config(schema, adapter, runtime)))
        .with_error_sanitizer(Arc::new(ErrorSanitizer::new(ErrorSanitizationConfig {
            enabled: true,
            ..ErrorSanitizationConfig::default()
        })));
    let service = FraiseQLMcpService::new(
        state,
        McpConfig {
            enabled: true,
            require_auth: false,
            ..McpConfig::default()
        },
    );
    let result = service
        .call_tool_authenticated("orders", None, None, tag.to_string(), &http::HeaderMap::new())
        .await;
    let text = result
        .content
        .first()
        .and_then(|c| c.as_text().map(|t| t.text.clone()))
        .unwrap_or_default();
    let body = serde_json::from_str(&text).unwrap_or_else(|e| {
        panic!("an MCP error is the GraphQL errors array, as JSON ({e}): {text}")
    });
    Some((result.is_error == Some(true), body))
}

/// MCP renders an engine error as `/graphql` renders it, an `errors` array, so the
/// identifier reaches an agent.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_answers_a_refusal_by_rule_with_its_identifier() {
    let Some((is_error, body)) = mcp_orders("p3173_mcp", ("forbidden:order_list", "42501")).await
    else {
        return;
    };
    assert!(is_error, "{body}");
    assert_eq!(body.pointer("/errors/0/code"), Some(&json!("FORBIDDEN")), "{body}");
    assert_eq!(body.pointer("/errors/0/message"), Some(&json!("Access denied")), "{body}");
    assert_eq!(body.pointer("/errors/0/extensions/identifier"), Some(&json!("order_list")));
    assert_keeps_the_database_text(&body);
}

/// The same shape for a server fault, and still none of the database's text in it.
#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_renders_a_server_fault_without_the_database_text() {
    let Some((is_error, body)) =
        mcp_orders("p3173_mcp_fault", ("forbidden:Order_list", "42501")).await
    else {
        return;
    };
    assert!(is_error, "{body}");
    assert_eq!(body.pointer("/errors/0/code"), Some(&json!("DATABASE_ERROR")), "{body}");
    assert!(body.pointer("/errors/0/extensions/identifier").is_none(), "{body}");
    assert_keeps_the_database_text(&body);
}
