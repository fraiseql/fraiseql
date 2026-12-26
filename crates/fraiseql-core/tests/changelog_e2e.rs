#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(missing_docs)]

//! End-to-end tests for changelog GraphQL exposure (issue #149).
//!
//! Drives the FULL stack against a real PostgreSQL container: the shipped
//! migration installs the views + upsert function, [`inject_changelog`] builds
//! the GraphQL surface, and the [`Executor`] runs cursor pagination, the
//! checkpoint round-trip, and RBAC denial exactly as in production.
//!
//! Uses a dedicated schema (`changelog_e2e`) so it is isolated from other tests
//! sharing the container, and substitutes that schema into the real migration
//! text so the actual shipped SQL is exercised.

#[path = "common/documents.rs"]
mod documents;

mod common;

use std::sync::Arc;

use fraiseql_core::{
    cache::{CacheConfig, CachedDatabaseAdapter, QueryResultCache},
    db::{DatabaseAdapter, postgres::PostgresAdapter},
    runtime::Executor,
    schema::{ChangelogConfig, CompiledSchema, inject_changelog},
    security::SecurityContext,
    types::UserId,
};
use serde_json::json;

const SCHEMA: &str = "changelog_e2e";
const READ_ROLE: &str = "changelog_reader";
const WRITE_ROLE: &str = "changelog_writer";
/// Mutations read their arguments from GraphQL variables (keyed by argument name),
/// so the document needs only the selection set.
const UPSERT_DOC: &str = "mutation { upsert_transport_checkpoint { transport_name last_pk } }";

fn ctx(roles: &[&str]) -> SecurityContext {
    SecurityContext {
        user_id:          UserId::new("sidecar"),
        tenant_id:        None,
        roles:            roles.iter().map(ToString::to_string).collect(),
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-e2e".to_string(),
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

/// Provision the isolated schema: prerequisites + the real migration SQL.
async fn provision(adapter: &PostgresAdapter, schema: &str) {
    // app.mutation_response contract (shared, idempotent).
    adapter.execute_raw_query("CREATE SCHEMA IF NOT EXISTS app").await.unwrap();
    adapter
        .execute_raw_query(
            "DO $$ BEGIN CREATE TYPE app.mutation_error_class AS ENUM ('validation','conflict',\
             'not_found','unauthorized','forbidden','internal','transaction_failed','timeout',\
             'rate_limited','service_unavailable'); EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
        )
        .await
        .unwrap();
    adapter
        .execute_raw_query(
            "DO $$ BEGIN CREATE TYPE app.mutation_response AS (succeeded BOOLEAN, \
             state_changed BOOLEAN, error_class app.mutation_error_class, status_detail TEXT, \
             http_status SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB, \
             updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB); \
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;",
        )
        .await
        .unwrap();

    // #942/#982: the ONE shared provisioner (migration-08 contract), one
    // statement per call (execute_raw_query is single-statement).
    for stmt in fraiseql_test_support::changelog::entity_change_log_provision_statements() {
        adapter.execute_raw_query(&stmt).await.unwrap();
    }

    // Fresh isolated schema with the source tables (observer/install convention).
    adapter
        .execute_raw_query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    adapter.execute_raw_query(&format!("CREATE SCHEMA {schema}")).await.unwrap();
    adapter
        .execute_raw_query(&format!(
            "CREATE TABLE {schema}.tb_entity_change_log (\
             pk_entity_change_log BIGSERIAL PRIMARY KEY, id UUID NOT NULL DEFAULT gen_random_uuid(), \
             fk_customer_org TEXT, fk_contact TEXT, object_type TEXT NOT NULL, object_id TEXT NOT NULL, \
             modification_type TEXT NOT NULL, change_status TEXT, object_data JSONB NOT NULL, \
             extra_metadata JSONB, created_at TIMESTAMPTZ NOT NULL DEFAULT NOW())"
        ))
        .await
        .unwrap();
    adapter
        .execute_raw_query(&format!(
            "CREATE TABLE {schema}.tb_transport_checkpoint (transport_name TEXT PRIMARY KEY, \
             last_pk BIGINT NOT NULL, updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW())"
        ))
        .await
        .unwrap();

    // Install the changelog objects. The shipped migration file is verified
    // verbatim by the observers crate's `changelog_views` test (which applies it
    // via sqlx multi-statement); here the adapter's `execute_raw_query` runs one
    // statement per call, so each object is applied separately (schema-substituted).
    for stmt in migration_statements(schema) {
        adapter.execute_raw_query(&stmt).await.unwrap();
    }
}

/// The migration's three objects, re-targeted to the isolated schema, one
/// statement per entry (single-statement constraint of `execute_raw_query`).
fn migration_statements(schema: &str) -> Vec<String> {
    vec![
        format!(
            "CREATE OR REPLACE VIEW {schema}.v_entity_change_log AS SELECT \
             pk_entity_change_log, object_type, modification_type, created_at, \
             jsonb_build_object('id', id, 'pk_entity_change_log', pk_entity_change_log, \
             'fk_customer_org', fk_customer_org, 'fk_contact', fk_contact, 'object_type', object_type, \
             'object_id', object_id, 'modification_type', modification_type, 'change_status', change_status, \
             'object_data', object_data, 'extra_metadata', extra_metadata, 'created_at', created_at) AS data \
             FROM {schema}.tb_entity_change_log"
        ),
        format!(
            "CREATE OR REPLACE VIEW {schema}.v_transport_checkpoint AS SELECT \
             transport_name, last_pk, updated_at, jsonb_build_object('transport_name', transport_name, \
             'last_pk', last_pk, 'updated_at', updated_at) AS data FROM {schema}.tb_transport_checkpoint"
        ),
        format!(
            "CREATE OR REPLACE FUNCTION {schema}.fn_upsert_transport_checkpoint(p_transport_name text, \
             p_last_pk bigint) RETURNS app.mutation_response LANGUAGE plpgsql AS $$ \
             DECLARE v_row {schema}.tb_transport_checkpoint%ROWTYPE; v_existing bigint; \
             v_response app.mutation_response; BEGIN \
             SELECT last_pk INTO v_existing FROM {schema}.tb_transport_checkpoint WHERE transport_name = p_transport_name; \
             INSERT INTO {schema}.tb_transport_checkpoint (transport_name, last_pk, updated_at) \
             VALUES (p_transport_name, p_last_pk, NOW()) \
             ON CONFLICT (transport_name) DO UPDATE SET last_pk = EXCLUDED.last_pk, updated_at = NOW() \
             RETURNING * INTO v_row; \
             v_response.succeeded := true; \
             v_response.state_changed := v_existing IS DISTINCT FROM v_row.last_pk; \
             v_response.message := 'checkpoint upserted'; \
             v_response.entity_type := 'TransportCheckpoint'; \
             v_response.entity := jsonb_build_object('transport_name', v_row.transport_name, \
             'last_pk', v_row.last_pk, 'updated_at', v_row.updated_at); \
             v_response.updated_fields := ARRAY['last_pk', 'updated_at']; \
             RETURN v_response; END; $$"
        ),
    ]
}

/// Insert `count` change-log rows of `object_type`, returning nothing.
async fn insert_rows(adapter: &PostgresAdapter, schema: &str, object_type: &str, count: usize) {
    for _ in 0..count {
        adapter
            .execute_raw_query(&format!(
                "INSERT INTO {schema}.tb_entity_change_log \
                 (object_type, object_id, modification_type, object_data) \
                 VALUES ('{object_type}', gen_random_uuid()::text, 'INSERT', '{{}}'::jsonb)"
            ))
            .await
            .unwrap();
    }
}

fn changelog_schema(schema: &str) -> CompiledSchema {
    let mut compiled = CompiledSchema::new();
    compiled.changelog = Some(ChangelogConfig {
        expose:        true,
        schema:        schema.to_string(),
        read_role:     Some(READ_ROLE.to_string()),
        write_role:    Some(WRITE_ROLE.to_string()),
        max_limit:     1_000,
        write_enabled: true,
    });
    inject_changelog(&mut compiled);
    compiled
}

/// Extract the `entity_change_logs` pk list from an executor result envelope.
fn pks(result: &serde_json::Value) -> Vec<i64> {
    let data = result.get("data").unwrap_or(result);
    data["entity_change_logs"]
        .as_array()
        .expect("entity_change_logs array")
        .iter()
        .map(|row| row["pk_entity_change_log"].as_i64().expect("pk is a number"))
        .collect()
}

fn page_query(cursor: i64, limit: i64) -> String {
    format!(
        "{{ entity_change_logs(\
           where: {{ pk_entity_change_log: {{ gt: {cursor} }} }}, \
           orderBy: [{{field: pk_entity_change_log, direction: \"ASC\"}}], \
           limit: {limit}) {{ pk_entity_change_log object_type }} }}"
    )
}

#[tokio::test]
async fn changelog_e2e_full_stack() {
    let container = common::testcontainer::get_test_container().await;
    let adapter = Arc::new(PostgresAdapter::new(&container.connection_string()).await.unwrap());
    provision(&adapter, SCHEMA).await;

    insert_rows(&adapter, SCHEMA, "User", 50).await; // pk 1..50

    let executor = Executor::new(changelog_schema(SCHEMA), Arc::clone(&adapter));
    let reader = ctx(&[READ_ROLE]);
    let writer = ctx(&[READ_ROLE, WRITE_ROLE]);

    // ── Cursor pagination: gap-free, numeric (not lexicographic) ordering ──
    let page1 = executor
        .execute_with_security(
            &page_query(0, 20),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&page1), (1..=20).collect::<Vec<_>>(), "page 1");

    let page2 = executor
        .execute_with_security(
            &page_query(20, 20),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&page2), (21..=40).collect::<Vec<_>>(), "page 2");

    // Concurrent insert mid-pagination — the cursor must still advance gap-free.
    insert_rows(&adapter, SCHEMA, "Order", 10).await; // pk 51..60

    let page3 = executor
        .execute_with_security(
            &page_query(40, 20),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        pks(&page3),
        (41..=60).collect::<Vec<_>>(),
        "page 3 includes rows inserted mid-scan"
    );

    // Numeric keyset proof: a cursor of 9 must NOT lexicographically exclude 10..60.
    let after9 = executor
        .execute_with_security(
            &page_query(9, 1000),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&after9), (10..=60).collect::<Vec<_>>(), "gt is numeric, not text");

    // Equality filter on a native-ish JSONB field combines with the cursor.
    let only_orders = executor
        .execute_with_security(
            "{ entity_change_logs(where: { object_type: { eq: \"Order\" } }, \
               orderBy: [{field: pk_entity_change_log, direction: \"ASC\"}], limit: 100) \
               { pk_entity_change_log object_type } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&only_orders), (51..=60).collect::<Vec<_>>(), "object_type filter applied");

    // ── Checkpoint upsert + read round-trip (insert path then update path) ──
    // Mutations read their arguments from GraphQL variables, keyed by argument name.
    let upsert_vars = |pk: i64| json!({ "transport_name": "sidecar-1", "last_pk": pk });

    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                UPSERT_DOC,
                &upsert_vars(42),
            ),
            Some(&upsert_vars(42)),
            &fraiseql_core::security::AdmittedCaller::for_test(writer.clone()),
        )
        .await
        .unwrap();
    let read = executor
        .execute_with_security(
            "{ transport_checkpoint(transport_name: \"sidecar-1\") { last_pk } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    let read_data = read.get("data").unwrap_or(&read);
    assert_eq!(read_data["transport_checkpoint"]["last_pk"].as_i64(), Some(42));

    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                UPSERT_DOC,
                &upsert_vars(100),
            ),
            Some(&upsert_vars(100)),
            &fraiseql_core::security::AdmittedCaller::for_test(writer.clone()),
        )
        .await
        .unwrap();
    let read2 = executor
        .execute_with_security(
            "{ transport_checkpoint(transport_name: \"sidecar-1\") { last_pk } }",
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    let read2_data = read2.get("data").unwrap_or(&read2);
    assert_eq!(read2_data["transport_checkpoint"]["last_pk"].as_i64(), Some(100));

    // ── RBAC: missing read role → "not found" (enumeration prevention) ──
    let outsider = ctx(&["unrelated"]);
    let denied = executor
        .execute_with_security(
            &page_query(0, 5),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(outsider.clone()),
        )
        .await;
    let derr = denied.unwrap_err().to_string();
    assert!(derr.contains("not found in schema"), "read denied without role, got: {derr}");

    // ── RBAC: writer role required for the upsert mutation ──
    let write_denied = executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                UPSERT_DOC,
                &upsert_vars(7),
            ),
            Some(&upsert_vars(7)),
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await;
    let werr = write_denied.unwrap_err().to_string();
    assert!(
        werr.contains("not found in schema"),
        "upsert denied without write role, got: {werr}"
    );
}

/// A poller must see rows written after its last poll, through the cache the server runs
/// (#1590). Nothing a server does evicts the change-log's view: its rows come from triggers,
/// other servers and the outbox, never from a mutation that names the view. So a cached page
/// at a caught-up cursor stays empty for the process's lifetime.
#[tokio::test]
async fn changelog_polls_see_new_rows_through_the_result_cache() {
    const CACHED: &str = "changelog_e2e_cached";
    let container = common::testcontainer::get_test_container().await;
    // Another writer (a capture trigger, another server), on its own connection.
    let elsewhere = PostgresAdapter::new(&container.connection_string()).await.unwrap();
    provision(&elsewhere, CACHED).await;
    insert_rows(&elsewhere, CACHED, "User", 3).await; // pk 1..3

    // Built as the server builds it: the cache enabled, the schema's cache declarations read.
    let schema = changelog_schema(CACHED);
    let cached = CachedDatabaseAdapter::new(
        PostgresAdapter::new(&container.connection_string()).await.unwrap(),
        QueryResultCache::new(CacheConfig::enabled()),
        "test-v1".to_string(),
    )
    .with_cache_metadata_from_schema(&schema);
    let executor = Executor::new(schema, Arc::new(cached));
    let reader = ctx(&[READ_ROLE]);
    let writer = ctx(&[READ_ROLE, WRITE_ROLE]);

    let caught_up = executor
        .execute_with_security(
            &page_query(3, 20),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&caught_up), Vec::<i64>::new(), "nothing after pk 3 yet");

    elsewhere
        .execute_raw_query(&format!(
            "INSERT INTO {CACHED}.tb_entity_change_log \
             (object_type, object_id, modification_type, object_data) \
             VALUES ('User', gen_random_uuid()::text, 'INSERT', '{{}}'::jsonb)"
        ))
        .await
        .unwrap();
    let next = executor
        .execute_with_security(
            &page_query(3, 20),
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(pks(&next), vec![4], "the same cursor sees the row written after the last poll");

    // A checkpoint another server advanced is read as it is now, not as this one cached it.
    let checkpoint = "{ transport_checkpoint(transport_name: \"sidecar-1\") { last_pk } }";
    executor
        .execute_with_security(
            &documents::writing_each_variable(
                executor.public_schema(),
                UPSERT_DOC,
                &json!({ "transport_name": "sidecar-1", "last_pk": 3 }),
            ),
            Some(&json!({ "transport_name": "sidecar-1", "last_pk": 3 })),
            &fraiseql_core::security::AdmittedCaller::for_test(writer.clone()),
        )
        .await
        .unwrap();
    let before = executor
        .execute_with_security(
            checkpoint,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(before["data"]["transport_checkpoint"]["last_pk"].as_i64(), Some(3));
    elsewhere
        .execute_raw_query(&format!(
            "UPDATE {CACHED}.tb_transport_checkpoint SET last_pk = 4 \
             WHERE transport_name = 'sidecar-1'"
        ))
        .await
        .unwrap();
    let after = executor
        .execute_with_security(
            checkpoint,
            None,
            &fraiseql_core::security::AdmittedCaller::for_test(reader.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        after["data"]["transport_checkpoint"]["last_pk"].as_i64(),
        Some(4),
        "a checkpoint advanced elsewhere is read fresh"
    );
}
