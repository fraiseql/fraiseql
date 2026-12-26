//! A list read without a page argument is read one default page at a time, at the root and
//! at every nested list, and a nested list's own `limit`/`offset` are honoured — against
//! **real PostgreSQL**.
//!
//! The default page is `max_page_size` (1,000 unless the key sets it). Every fixture holds
//! more rows than that, so a page that is not applied returns a count that differs from the
//! one asserted: 1,003 users and 3,004 orders at the root, and 2,500 orders and tags stored in
//! one customer's document.
//!
//! # Running
//!
//! ```bash
//! DATABASE_URL=postgres://…  cargo test -p fraiseql-core --test default_page_size_postgres
//! ```
//!
//! Runs in the Dagger `integration: postgres` leg via its `--test '*'` sweep.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable
#![allow(clippy::print_stderr)] // Reason: skip diagnostic when no backing Postgres

use std::sync::Arc;

use fraiseql_core::{
    db::{postgres::PostgresAdapter, traits::DatabaseAdapter},
    error::FraiseQLError,
    runtime::{Executor, RuntimeConfig},
    schema::{AutoParams, CompiledSchema, FieldType},
    security::{FieldAuthorizer, FieldAuthzDecision, FieldAuthzRequest, SecurityContext},
};
use fraiseql_test_utils::schema_builder::{TestQueryBuilder, TestSchemaBuilder, TestTypeBuilder};
use serde_json::Value;
use tokio::sync::OnceCell;

const USERS: usize = 1_003;
const ORDERS: usize = 3_004;
const EMBEDDED: usize = 2_500;
const DEFAULT_PAGE: usize = 1_000;

/// Response ceilings between the bytes of a cut read and of an uncut one, so a list
/// that leaves the database uncut is refused whatever the shaper cuts after it. Measured
/// on this fixture: a cut owned read is about 29 kB (uncut, 2.5 times that); a cut
/// projected read about 123 kB; a full-row read about 210 kB, its list inside a list's
/// elements arriving whole, which the shaper cuts (each of its other lists uncut adds
/// about 35 kB). A list of scalars alone weighs little beside them, so it has its own: its
/// cut read is about 9 kB, uncut about 21 kB.
const OWNED_PAGE_BYTES: u64 = 40_000;
const SCALAR_LIST_BYTES: u64 = 15_000;
const PROJECTED_BYTES: u64 = 150_000;
const FULL_ROW_BYTES: u64 = 250_000;

/// Named for this suite, so no other suite sharing the database reads or drops them.
const FIXTURE: &str = "
DROP TABLE IF EXISTS v_default_page_user;
DROP TABLE IF EXISTS v_default_page_order;
DROP TABLE IF EXISTS v_default_page_customer;
DROP TABLE IF EXISTS v_default_page_owned;
DROP TABLE IF EXISTS v_default_page_plain;
CREATE TABLE v_default_page_user (pk bigint, data jsonb, id bigint GENERATED ALWAYS AS ((data->>'id')::bigint) STORED);
INSERT INTO v_default_page_user SELECT n, jsonb_build_object('id', n) FROM generate_series(1003, 1, -1) n;
CREATE TABLE v_default_page_order (pk bigint, data jsonb, id bigint GENERATED ALWAYS AS ((data->>'id')::bigint) STORED);
INSERT INTO v_default_page_order SELECT n, jsonb_build_object('id', n) FROM generate_series(1, 3004) n;
CREATE TABLE v_default_page_customer (pk bigint, data jsonb, id bigint GENERATED ALWAYS AS ((data->>'id')::bigint) STORED);
INSERT INTO v_default_page_customer SELECT 1, jsonb_build_object('id', 1, 'note', 'n', 'orders', (SELECT jsonb_agg(jsonb_build_object('id', n) ORDER BY n) FROM generate_series(1, 2500) n), 'tags', (SELECT jsonb_agg('t' || n ORDER BY n) FROM generate_series(1, 2500) n), 'profile', jsonb_build_object('history', (SELECT jsonb_agg(jsonb_build_object('id', n) ORDER BY n) FROM generate_series(1, 2500) n)), 'groups', (SELECT jsonb_agg(jsonb_build_object('id', g, 'items', (SELECT jsonb_agg(jsonb_build_object('id', n) ORDER BY n) FROM generate_series(1, 2500) n)) ORDER BY g) FROM generate_series(1, 2) g));
CREATE TABLE v_default_page_owned (pk bigint, data jsonb, id bigint GENERATED ALWAYS AS ((data->>'id')::bigint) STORED);
CREATE TABLE v_default_page_plain (data jsonb);
INSERT INTO v_default_page_plain SELECT jsonb_build_object('id', n) FROM generate_series(1, 1003) n;
INSERT INTO v_default_page_owned SELECT 1, jsonb_build_object('id', 1, 'owner', 'caller', 'orders', (SELECT jsonb_agg(jsonb_build_object('id', n, 'owner', CASE WHEN n % 2 = 0 THEN 'caller' ELSE 'someone' END) ORDER BY n) FROM generate_series(1, 5000) n));
";

/// The schema, with `PageCustomer.note` gated by the field authorizer when `gated`: a
/// document selecting it is then read as a full stored row and shaped after the fetch, where
/// otherwise the same document is projected in SQL.
fn schema_with(gated: bool) -> CompiledSchema {
    let user = TestTypeBuilder::new("PageUser", "v_default_page_user")
        .with_simple_field("id", FieldType::Int)
        .build();
    let order = TestTypeBuilder::new("PageOrder", "v_default_page_order")
        .with_simple_field("id", FieldType::Int)
        .build();
    let customer = TestTypeBuilder::new("PageCustomer", "v_default_page_customer")
        .with_simple_field("id", FieldType::Int)
        .with_simple_field("orders", FieldType::list(FieldType::Object("PageOrder".to_string())))
        .with_simple_field("tags", FieldType::list(FieldType::String))
        .with_simple_field("note", FieldType::String)
        .with_simple_field("profile", FieldType::Object("PageProfile".to_string()))
        .with_simple_field("groups", FieldType::list(FieldType::Object("PageGroup".to_string())))
        .build();
    let mut customer = customer;
    for field in &mut customer.fields {
        if field.name == "note" {
            field.authorize = gated;
        }
    }
    let profile = TestTypeBuilder::new("PageProfile", "v_default_page_customer")
        .with_simple_field("history", FieldType::list(FieldType::Object("PageOrder".to_string())))
        .build();
    // A relation of `data` alone: no identity column for a declared order to name.
    let plain = TestTypeBuilder::new("PagePlain", "v_default_page_plain")
        .with_simple_field("id", FieldType::Int)
        .build();
    let group = TestTypeBuilder::new("PageGroup", "v_default_page_customer")
        .with_simple_field("id", FieldType::Int)
        .with_simple_field("items", FieldType::list(FieldType::Object("PageOrder".to_string())))
        .build();
    let list = |name: &str, ty: &str, view: &str| {
        TestQueryBuilder::new(name, ty)
            .returns_list(true)
            .with_sql_source(view)
            .auto_params(AutoParams::all())
            .build()
    };
    TestSchemaBuilder::new()
        .with_type(user)
        .with_type(order)
        .with_type(customer)
        .with_type(profile)
        .with_type(group)
        .with_type(plain)
        .with_query(list("plains", "PagePlain", "v_default_page_plain"))
        .with_query(list("users", "PageUser", "v_default_page_user"))
        .with_query(list("orders", "PageOrder", "v_default_page_order"))
        .with_query(list("customers", "PageCustomer", "v_default_page_customer"))
        .build()
}

fn schema() -> CompiledSchema {
    schema_with(false)
}

static PROVISIONED: OnceCell<()> = OnceCell::const_new();

async fn executor_with(config: Option<RuntimeConfig>) -> Option<Executor> {
    executor_over(schema(), config).await
}

async fn executor_over(schema: CompiledSchema, config: Option<RuntimeConfig>) -> Option<Executor> {
    let pg = fraiseql_test_support::postgres().await?;
    let adapter = PostgresAdapter::new(pg.url()).await.expect("connect to the bound PostgreSQL");
    PROVISIONED
        .get_or_init(|| async {
            for stmt in FIXTURE.split(";\n") {
                if !stmt.trim().is_empty() {
                    adapter.execute_raw_query(stmt).await.expect("provision the fixture");
                }
            }
        })
        .await;
    let adapter = Arc::new(adapter);
    Some(match config {
        Some(config) => Executor::with_config(schema, adapter, config),
        None => Executor::new(schema, adapter),
    })
}

async fn executor() -> Option<Executor> {
    executor_with(None).await
}

async fn data(exec: &Executor, doc: &str) -> Value {
    let response = exec.execute(doc, None).await.unwrap_or_else(|e| panic!("{doc}: {e:?}"));
    response["data"].clone()
}

fn len(value: &Value) -> usize {
    value.as_array().unwrap_or_else(|| panic!("not a list: {value}")).len()
}

fn ids(value: &Value) -> Vec<i64> {
    value.as_array().unwrap().iter().map(|o| o["id"].as_i64().unwrap()).collect()
}

async fn refused(exec: &Executor, doc: &str) -> String {
    match exec.execute(doc, None).await {
        Err(FraiseQLError::Validation { message, .. }) => message,
        other => panic!("{doc} must be refused at validation, got {other:?}"),
    }
}

macro_rules! require_pg {
    ($exec:expr) => {{
        let Some(exec) = $exec else {
            eprintln!("skipping: no PostgreSQL bound (DATABASE_URL)");
            return;
        };
        exec
    }};
}

#[tokio::test]
async fn a_root_list_without_a_page_argument_reads_the_default_page() {
    let exec = require_pg!(executor().await);
    assert_eq!(
        len(&data(&exec, "{ users { id } }").await["users"]),
        DEFAULT_PAGE,
        "{USERS} rows"
    );
    assert_eq!(
        len(&data(&exec, "{ orders { id } }").await["orders"]),
        DEFAULT_PAGE,
        "{ORDERS} rows"
    );
}

/// A read cut to the default page keeps its own order, so a relation without the identity
/// column a declared order names is read, cut to the default page, as it was read whole.
#[tokio::test]
async fn a_relation_without_its_identity_column_reads_the_default_page() {
    let exec = require_pg!(executor().await);
    assert_eq!(
        len(&data(&exec, "{ plains { id } }").await["plains"]),
        DEFAULT_PAGE,
        "1003 rows"
    );
}

/// A page the client writes reads in the declared order. The users are stored last first,
/// so a page read in storage order would start at 1,003.
#[tokio::test]
async fn a_written_page_reads_in_its_declared_order() {
    let exec = require_pg!(executor().await);
    let users = &data(&exec, "{ users(limit: 3) { id } }").await["users"];
    assert_eq!(ids(users), [1, 2, 3], "the declared pagination order");
}

#[tokio::test]
async fn a_root_list_still_reads_the_page_it_asks_for() {
    let exec = require_pg!(executor().await);
    assert_eq!(len(&data(&exec, "{ users(limit: 7) { id } }").await["users"]), 7);
    let message = refused(&exec, "{ users(limit: 1001) { id } }").await;
    assert!(message.contains("maximum page size"), "{message}");
}

#[tokio::test]
async fn an_unset_key_reads_the_default_page_and_an_opt_out_reads_every_row() {
    let exec = require_pg!(executor_with(Some(RuntimeConfig::default())).await);
    assert_eq!(len(&data(&exec, "{ users { id } }").await["users"]), DEFAULT_PAGE);

    let opt_out = RuntimeConfig {
        max_page_size: None,
        ..RuntimeConfig::default()
    };
    let exec = require_pg!(executor_with(Some(opt_out)).await);
    assert_eq!(len(&data(&exec, "{ users { id } }").await["users"]), USERS);
}

#[tokio::test]
async fn a_nested_list_without_a_page_argument_reads_the_default_page() {
    let exec = require_pg!(executor().await);
    let customers = &data(&exec, "{ customers { id orders { id } tags } }").await["customers"];
    let orders = &customers[0]["orders"];
    assert_eq!(len(orders), DEFAULT_PAGE, "{EMBEDDED} stored");
    assert_eq!(ids(orders)[..3], [1, 2, 3], "the page starts at the first stored element");
    assert_eq!(len(&customers[0]["tags"]), DEFAULT_PAGE, "{EMBEDDED} stored");
}

#[tokio::test]
async fn a_nested_list_reads_the_page_its_arguments_ask_for() {
    let exec = require_pg!(executor().await);
    let customers = &data(&exec, "{ customers { orders(limit: 5) { id } } }").await["customers"];
    assert_eq!(ids(&customers[0]["orders"]), [1, 2, 3, 4, 5]);

    let customers =
        &data(&exec, "{ customers { orders(limit: 2, offset: 3) { id } } }").await["customers"];
    assert_eq!(ids(&customers[0]["orders"]), [4, 5]);

    let customers =
        &data(&exec, "{ customers { orders(offset: 2400) { id } } }").await["customers"];
    assert_eq!(len(&customers[0]["orders"]), EMBEDDED - 2400);
}

#[tokio::test]
async fn a_nested_page_argument_out_of_range_is_refused() {
    let exec = require_pg!(executor().await);
    for doc in [
        "{ customers { orders(limit: 1001) { id } } }",
        "{ customers { orders(limit: -1) { id } } }",
        "{ customers { orders(offset: -1) { id } } }",
    ] {
        refused(&exec, doc).await;
    }
}

/// Allows every field it is asked about: `note` is gated only so a document selecting it is
/// read as a full stored row.
struct AllowAll;

impl FieldAuthorizer for AllowAll {
    fn authorize_field(
        &self,
        _req: &FieldAuthzRequest<'_>,
    ) -> fraiseql_core::error::Result<FieldAuthzDecision> {
        Ok(FieldAuthzDecision::Allow)
    }
}

fn caller() -> SecurityContext {
    SecurityContext {
        user_id:          fraiseql_core::prelude::UserId::new("caller"),
        tenant_id:        None,
        roles:            vec![],
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-default-page".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_time::Timestamp::now()
            + fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

/// The same document, read once projected in SQL and once as a full stored row shaped after
/// the fetch: `note` ungated, then gated.
async fn both_paths(doc: &str) -> Option<(Value, Value)> {
    let config = || RuntimeConfig {
        field_authorizer: Some(Arc::new(AllowAll) as Arc<dyn FieldAuthorizer>),
        ..RuntimeConfig::default()
    };
    let projected = executor_over(schema_with(false), Some(config())).await?;
    let full_row = executor_over(schema_with(true), Some(config())).await?;
    let read = |exec: Executor| async move {
        let response = exec
            .execute_with_security(
                doc,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(caller().clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("{doc}: {e:?}"));
        response["data"].clone()
    };
    Some((read(projected).await, read(full_row).await))
}

const EVERY_LIST: &str = "{ customers { note orders { id } tags profile { history { id } } \
                          groups { id items { id } } } }";

#[tokio::test]
async fn every_nested_list_reads_the_default_page_on_both_read_paths() {
    let Some((projected, full_row)) = both_paths(EVERY_LIST).await else {
        eprintln!("skipping: no PostgreSQL bound (DATABASE_URL)");
        return;
    };
    for (path, data) in [("projected", &projected), ("full row", &full_row)] {
        let customer = &data["customers"][0];
        assert_eq!(len(&customer["orders"]), DEFAULT_PAGE, "{path}: orders");
        assert_eq!(len(&customer["tags"]), DEFAULT_PAGE, "{path}: tags");
        assert_eq!(len(&customer["profile"]["history"]), DEFAULT_PAGE, "{path}: history");
        assert_eq!(len(&customer["groups"]), 2, "{path}: groups");
        for group in customer["groups"].as_array().unwrap() {
            // A list inside a list's elements: cut after the fetch on the full-row path.
            assert_eq!(len(&group["items"]), DEFAULT_PAGE, "{path}: a group's items");
        }
    }
    assert_eq!(projected, full_row, "both read paths answer the same document alike");
}

#[tokio::test]
async fn nested_page_arguments_read_the_same_window_on_both_read_paths() {
    let doc = "{ customers { note orders(limit: 2, offset: 3) { id } tags(limit: 1) \
               profile { history(offset: 2498) { id } } groups(limit: 1) { id \
               items(limit: 3, offset: 1) { id } } } }";
    let Some((projected, full_row)) = both_paths(doc).await else {
        eprintln!("skipping: no PostgreSQL bound (DATABASE_URL)");
        return;
    };
    for (path, data) in [("projected", &projected), ("full row", &full_row)] {
        let customer = &data["customers"][0];
        assert_eq!(ids(&customer["orders"]), [4, 5], "{path}: orders");
        assert_eq!(customer["tags"], serde_json::json!(["t1"]), "{path}: tags");
        assert_eq!(ids(&customer["profile"]["history"]), [2499, 2500], "{path}: history");
        assert_eq!(ids(&customer["groups"]), [1], "{path}: groups");
        assert_eq!(ids(&customer["groups"][0]["items"]), [2, 3, 4], "{path}: items");
    }
    assert_eq!(projected, full_row, "both read paths answer the same document alike");
}

/// `PageOwned`, whose `orders` are row-gated by an owner policy: the level is read as a
/// level of a composed statement, its rows the caller owns (every second one).
fn owned_schema() -> CompiledSchema {
    let owned = TestTypeBuilder::new("PageOwned", "v_default_page_owned")
        .with_simple_field("id", FieldType::Int)
        .with_simple_field("owner", FieldType::String)
        .with_simple_field("orders", FieldType::list(FieldType::Object("OwnedOrder".to_string())))
        .build();
    let order = TestTypeBuilder::new("OwnedOrder", "v_default_page_owned")
        .with_simple_field("id", FieldType::Int)
        .with_simple_field("owner", FieldType::String)
        .build();
    TestSchemaBuilder::new()
        .with_type(owned)
        .with_type(order)
        .with_query(
            TestQueryBuilder::new("owned", "PageOwned")
                .returns_list(true)
                .with_sql_source("v_default_page_owned")
                .auto_params(AutoParams::all())
                .build(),
        )
        // The type's own read, whose row security the nested level is read under.
        .with_query(
            TestQueryBuilder::new("ownedOrders", "OwnedOrder")
                .returns_list(true)
                .with_sql_source("v_default_page_owned")
                .build(),
        )
        .build()
}

#[allow(clippy::disallowed_types)] // Reason: the test builds the policy it passes in, which is the assertion, not a production construction
async fn owned_executor(max_response_bytes: Option<u64>) -> Option<Executor> {
    let schema = owned_schema();
    let config = RuntimeConfig {
        max_response_bytes,
        ..RuntimeConfig::from_compiled_schema(&schema).expect("runtime config")
    }
    .with_rls_policy(Arc::new(
        fraiseql_core::security::DefaultRLSPolicy::new()
            .with_single_tenant()
            .with_owner_field("owner".to_string()),
    ));
    executor_over(schema, Some(config)).await
}

async fn owned_orders(exec: &Executor, doc: &str) -> Value {
    let response = exec
        .execute_with_security(
            doc,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller().clone()),
        )
        .await
        .unwrap_or_else(|e| panic!("{doc}: {e:?}"));
    response["data"]["owned"][0]["orders"].clone()
}

#[tokio::test]
async fn a_row_gated_nested_list_reads_its_page_of_the_rows_it_may_read() {
    let exec = require_pg!(owned_executor(None).await);
    let orders = owned_orders(&exec, "{ owned { orders { id } } }").await;
    assert_eq!(len(&orders), DEFAULT_PAGE, "2,500 of the 5,000 stored are the caller's");
    assert_eq!(ids(&orders)[..3], [2, 4, 6], "the page is of the rows the caller may read");

    let orders = owned_orders(&exec, "{ owned { orders(limit: 2, offset: 3) { id } } }").await;
    assert_eq!(ids(&orders), [8, 10]);

    let doc = "{ owned { a: orders(limit: 1) { id } b: orders(limit: 2, offset: 1) { id } } }";
    let response = exec
        .execute_with_security(
            doc,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(caller().clone()),
        )
        .await
        .unwrap();
    let owned = &response["data"]["owned"][0];
    assert_eq!(ids(&owned["a"]), [2], "each selection of one level reads its own page");
    assert_eq!(ids(&owned["b"]), [4, 6]);
}

/// Bytes that hold the rows of a page and not the rows of every element: a read whose
/// list is not cut before it leaves the database is refused by the response ceiling,
/// whatever the shaper cuts after it.
#[tokio::test]
async fn a_row_gated_nested_list_is_cut_before_it_leaves_the_database() {
    let exec = require_pg!(owned_executor(Some(OWNED_PAGE_BYTES)).await);
    let orders = owned_orders(&exec, "{ owned { orders { id } } }").await;
    assert_eq!(len(&orders), DEFAULT_PAGE);
}

#[tokio::test]
async fn every_nested_list_is_cut_before_it_leaves_the_database_on_both_read_paths() {
    let config = |gated: bool| RuntimeConfig {
        field_authorizer: Some(Arc::new(AllowAll) as Arc<dyn FieldAuthorizer>),
        max_response_bytes: Some(if gated {
            FULL_ROW_BYTES
        } else {
            PROJECTED_BYTES
        }),
        ..RuntimeConfig::default()
    };
    for gated in [false, true] {
        let exec = require_pg!(executor_over(schema_with(gated), Some(config(gated))).await);
        let response = exec
            .execute_with_security(
                EVERY_LIST,
                None,
                &fraiseql_core::security::AdmittedCaller::for_test(caller().clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("gated={gated}: {e:?}"));
        assert_eq!(len(&response["data"]["customers"][0]["orders"]), DEFAULT_PAGE);
    }
}

/// A list of scalars is taken whole from the stored document rather than element by
/// element, and is cut there too.
#[tokio::test]
async fn a_list_of_scalars_is_cut_before_it_leaves_the_database() {
    let config = RuntimeConfig {
        max_response_bytes: Some(SCALAR_LIST_BYTES),
        ..RuntimeConfig::default()
    };
    let exec = require_pg!(executor_with(Some(config)).await);
    let customers = &data(&exec, "{ customers { tags } }").await["customers"];
    assert_eq!(len(&customers[0]["tags"]), DEFAULT_PAGE);
}

/// A direct read (REST, gRPC, an export) reads the page its transport gives it, and its
/// stored lists whole: the default page is a GraphQL document's.
#[tokio::test]
async fn a_direct_read_takes_its_stored_lists_whole() {
    let exec = require_pg!(executor().await);
    let direct = fraiseql_core::runtime::QueryMatcher::new(schema())
        .match_query("{ customers { id orders { id } tags } }", None)
        .unwrap();
    let customers = exec.execute_query_direct(&direct, None, None, None).await.unwrap();
    let customer = &customers["data"]["customers"][0];
    assert_eq!(len(&customer["orders"]), EMBEDDED);
    assert_eq!(len(&customer["tags"]), EMBEDDED);
}
