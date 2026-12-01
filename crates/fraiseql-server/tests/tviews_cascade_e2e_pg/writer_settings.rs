//! A TVIEW row a FraiseQL mutation refreshes is computed with the database's settings, not
//! the session variables the server set for that mutation.
//!
//! `tv_item` reads `app.region`. The database sets it to `database`; the server sets it per
//! request from `x-region`, as `[session_variables]` declares. `shout` is computed from the
//! name, so renaming the item makes `pg_tviews` evaluate the whole row again rather than copy
//! the new name into it. After `renameItem` runs with `x-region: writer`, the stored row must
//! still read `database`: what a TVIEW row holds may not depend on which writer last touched
//! it.
//!
//! **Parallelism:** drops and recreates its own `pwriter` schema and sets, then resets,
//! `app.region` on the database.

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use fraiseql_core::schema::{
    CompiledSchema, SessionVariableMapping, SessionVariableSource, SessionVariablesConfig,
};
use serde_json::{Value, json};

use super::{provision, serve_schema, tviews_database_url};

const ITEM: &str = "00000000-0000-0000-0000-00000000a001";

async fn connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.unwrap();
    tokio::spawn(connection);
    client
}

/// The `pwriter` schema, with `app.region` set on the database first, so the session that
/// creates the TVIEW (a new one) and every later refresh see the database's value.
async fn provision_item(url: &str) {
    let admin = connect(url).await;
    let db: String = admin.query_one("SELECT current_database()", &[]).await.unwrap().get(0);
    admin
        .batch_execute(&format!("ALTER DATABASE \"{db}\" SET app.region = 'database'"))
        .await
        .unwrap();
    drop(admin);
    connect(url)
        .await
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS pwriter CASCADE;
             CREATE SCHEMA pwriter;
             SET search_path = pwriter, public;
             CREATE TYPE mutation_response AS (succeeded boolean, state_changed boolean,
               error_class text, status_detail text, http_status smallint, message text,
               entity_id uuid, entity_type text, entity jsonb, updated_fields text[],
               cascade jsonb, error_detail jsonb, metadata jsonb);
             CREATE TABLE tb_item (pk_item bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
               id uuid NOT NULL UNIQUE, name text NOT NULL);
             INSERT INTO tb_item (id, name) VALUES ('{ITEM}', 'first');
             CREATE TABLE tv_item AS SELECT i.pk_item, i.id, jsonb_build_object('id', i.id,
               'name', i.name, 'shout', upper(i.name),
               'region', current_setting('app.region', true)) AS data
               FROM tb_item i;
             CREATE VIEW v_item AS SELECT id, data FROM tv_item;
             CREATE FUNCTION fn_rename_item(p_id uuid, p_name text)
               RETURNS SETOF pwriter.mutation_response LANGUAGE plpgsql AS $$
             BEGIN
               UPDATE pwriter.tb_item SET name = p_name WHERE id = p_id;
               RETURN QUERY SELECT * FROM fraiseql.mutation_ok(
                 jsonb_build_object('id', p_id, 'name', p_name), p_id, 'Item');
             END $$;
             RESET search_path;"
        ))
        .await
        .unwrap();
}

async fn reset_region(url: &str) {
    let admin = connect(url).await;
    let db: String = admin.query_one("SELECT current_database()", &[]).await.unwrap().get(0);
    admin
        .batch_execute(&format!(
            "ALTER DATABASE \"{db}\" RESET app.region; DROP SCHEMA IF EXISTS pwriter CASCADE;"
        ))
        .await
        .unwrap();
}

/// `Item`, read from `v_item`, and `renameItem`, with `app.region` set from `x-region`.
fn item_schema() -> CompiledSchema {
    let intermediate: IntermediateSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Item", "sql_source": "pwriter.v_item", "is_input": false,
            "fields": [{ "name": "id", "type": "ID", "nullable": false },
                       { "name": "name", "type": "String", "nullable": false }]
        }],
        "queries": [{ "name": "items", "return_type": "Item", "returns_list": true,
                      "nullable": false, "sql_source": "pwriter.v_item", "arguments": [] }],
        "mutations": [{
            "name": "renameItem", "return_type": "Item", "operation": "update",
            "sql_source": "pwriter.fn_rename_item",
            "arguments": [{ "name": "id", "type": "ID", "nullable": false },
                          { "name": "name", "type": "String", "nullable": false }]
        }]
    }))
    .unwrap();
    let mut schema = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .unwrap()
        .schema;
    schema.session_variables = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.region".to_string(),
            source: SessionVariableSource::Header {
                header: "x-region".to_string(),
            },
        }],
        inject_started_at: false,
    };
    schema.build_indexes();
    schema
}

#[tokio::test]
async fn a_refreshed_tview_row_reads_the_databases_settings_not_the_writers() {
    let Some(url) = tviews_database_url() else {
        eprintln!(
            "SKIP a_refreshed_tview_row_reads_the_databases_settings: no TVIEWS_DATABASE_URL"
        );
        return;
    };
    provision(&url).await;
    provision_item(&url).await;
    let server = serve_schema(url.clone(), item_schema()).await;

    let body: Value = reqwest::Client::new()
        .post(format!("{}/graphql", server.base))
        .header("x-region", "writer")
        .json(&json!({
            "query": format!("mutation {{ renameItem(id: \"{ITEM}\", name: \"second\") {{ ... on Item {{ id name }} }} }}")
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stored = connect(&url)
        .await
        .query_one("SELECT data FROM pwriter.tv_item WHERE id = $1::text::uuid", &[&ITEM])
        .await
        .map(|row| row.get::<_, Value>(0));
    reset_region(&url).await;

    assert!(body.get("errors").is_none(), "renameItem must succeed: {body}");
    let stored = stored.unwrap();
    assert_eq!(stored["name"], "second", "the write must have refreshed the row: {stored}");
    assert_eq!(
        stored["region"], "database",
        "a refreshed row must read the database's app.region, not the writer's: {stored}"
    );
}
