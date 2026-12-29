//! Arrow Flight `OptimizedView` serves exactly the views its operator declares in
//! `flight_views`, against a real PostgreSQL.
//!
//! The ticket reads a registered view whole — no row policy, field gate or authorizer
//! (#716) — so what the registry holds is what every Flight principal can read. The
//! library pre-fills its registry with four demo names for its own tests (`va_orders`,
//! `va_users`, `ta_orders`, `ta_users`); the server must serve none of them unless declared.
//!
//! `#[ignore]` — needs `DATABASE_URL`. Named explicitly by the Dagger `integration` leg
//! (the `observers` suite, which binds a Postgres), so it either runs or the leg fails. Run
//! with: `cargo test -p fraiseql-server --features arrow --test flight_views_pg --
//! --ignored --test-threads=1`.

#![cfg(feature = "arrow")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code, panics acceptable

use std::sync::Arc;

use fraiseql_core::db::{DatabaseAdapter as _, postgres::PostgresAdapter};
use fraiseql_server::arrow::FlightParts;

/// The key the factory requires; these tests open no session.
fn session_secret() -> fraiseql_arrow::FlightSessionSecret {
    fraiseql_arrow::FlightSessionSecret::new("flight-views-session-secret").expect("non-empty")
}

async fn adapter() -> Arc<PostgresAdapter> {
    let url = fraiseql_test_support::database_url();
    Arc::new(PostgresAdapter::with_pool_size(&url, 1).await.unwrap())
}

/// The server's Flight service over `pg`, serving the declared `views`, as the server builds
/// it when Flight starts.
async fn server_service(
    pg: Arc<PostgresAdapter>,
    views: &[&str],
) -> fraiseql_arrow::Result<fraiseql_arrow::FraiseQLFlightService> {
    let views = views.iter().map(ToString::to_string).collect();
    FlightParts::over_postgres(pg, session_secret(), Vec::new(), views)
        .into_service(Arc::new(fraiseql_core::security::ClaimsAdmission))
        .await
}

/// The server's Flight service registers no view its operator did not declare.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn the_server_serves_no_flight_view_its_operator_did_not_declare() {
    let service = server_service(adapter().await, &[]).await.unwrap();
    for view in ["va_orders", "va_users", "ta_orders", "ta_users"] {
        assert!(
            !service.schema_registry().contains(view),
            "`{view}` is served though no operator declared it"
        );
    }
}

/// A declared view that exists and has a row is served, and nothing else is; a declared
/// view that does not exist builds no service, and the refusal names it.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn the_server_serves_exactly_the_flight_views_its_operator_declared() {
    let pg = adapter().await;
    pg.execute_raw_query(
        "CREATE OR REPLACE VIEW p_flight_declared AS SELECT 1::bigint AS id, 'a'::text AS label",
    )
    .await
    .unwrap();
    let service = server_service(Arc::clone(&pg), &["p_flight_declared"]).await.unwrap();
    let absent = server_service(Arc::clone(&pg), &["p_flight_declared", "p_flight_absent"]).await;
    pg.execute_raw_query("DROP VIEW p_flight_declared").await.unwrap();

    let registry = service.schema_registry();
    assert!(registry.contains("p_flight_declared"));
    assert!(!registry.contains("va_users"));
    assert_eq!(registry.len(), 1, "exactly the declared, readable view");
    let refused = absent.err().expect("an unreadable declared view builds no service");
    assert!(refused.to_string().contains("p_flight_absent"), "names the view: {refused}");
}

/// The key the started server signs its sessions with, read from the environment by the
/// binary's entry.
const STARTED_SECRET: &str = "flight-views-started-session-secret";

/// A schema with one query, so the server has something to serve over HTTP.
fn started_schema() -> fraiseql_core::schema::CompiledSchema {
    use fraiseql_core::schema::{
        CompiledSchema, FieldDefinition, FieldType, QueryDefinition, TypeDefinition,
    };
    let mut schema = CompiledSchema::new();
    let mut note = TypeDefinition::new("Note", "p_flight_started_note");
    note.fields = vec![FieldDefinition::new("id", FieldType::Int)];
    schema.types.push(note);
    schema.queries.push(
        QueryDefinition::new("notes", "Note")
            .returning_list()
            .with_sql_source("p_flight_started_note"),
    );
    schema.build_indexes();
    schema
}

/// The server the binary builds, declaring `views`, and the addresses it binds.
async fn started_server(
    views: &[&str],
) -> (fraiseql_server::Server, fraiseql_server::BoundAddresses) {
    let pg = adapter().await;
    for statement in [
        "CREATE OR REPLACE VIEW p_flight_started_note AS \
         SELECT 1::bigint AS id, jsonb_build_object('id', 1) AS data",
        "CREATE OR REPLACE VIEW p_flight_started_row AS SELECT 1::bigint AS id",
        "CREATE OR REPLACE VIEW p_flight_started_empty AS \
         SELECT 1::bigint AS id WHERE false",
        // No rows, and a column of a type Flight does not decode.
        "CREATE OR REPLACE VIEW p_flight_started_undecodable AS \
         SELECT 1::bigint AS id, '1 day'::interval AS span WHERE false",
        // One row, and no column to type it by.
        "CREATE OR REPLACE VIEW p_flight_started_no_column AS SELECT",
        "DROP VIEW IF EXISTS p_flight_started_absent",
    ] {
        pg.execute_raw_query(statement).await.unwrap();
    }
    // Read by the binary's entry when it builds Flight.
    std::env::set_var("FLIGHT_SESSION_SECRET", STARTED_SECRET);
    let any_port: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let config = fraiseql_server::server_config::ServerConfig {
        cors_enabled: false,
        bind_addr: any_port,
        flight_bind_addr: any_port,
        database_url: fraiseql_test_support::database_url(),
        flight_views: views.iter().map(ToString::to_string).collect(),
        ..fraiseql_server::server_config::ServerConfig::default()
    };
    let server = Box::pin(fraiseql_server::build_server(config, started_schema().into()))
        .await
        .expect("a declared view is read when Flight starts, not when the server is built");
    let bound = server.bound_addresses();
    (server, bound)
}

/// What `serve_with_shutdown` returned within 20 seconds, or `None` while it still serves.
async fn start_outcome(server: fraiseql_server::Server) -> Option<String> {
    let serving = server.serve_with_shutdown(std::future::pending());
    match tokio::time::timeout(std::time::Duration::from_secs(20), serving).await {
        Ok(Ok(())) => Some(String::new()),
        Ok(Err(e)) => Some(e.to_string()),
        Err(_) => None,
    }
}

/// A declared view the server cannot read stops start, naming the view, before either
/// listener binds.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_declared_view_the_server_cannot_read_stops_start_before_anything_listens() {
    let (server, bound) =
        started_server(&["p_flight_started_row", "p_flight_started_absent"]).await;
    let refused = start_outcome(server).await.expect("start stops; it does not serve on");
    assert!(refused.contains("p_flight_started_absent"), "names the view: {refused}");
    assert!(bound.http().is_none(), "HTTP does not listen");
    assert!(bound.flight().is_none(), "Flight does not listen");
}

/// A declared view that cannot be typed (it has no column) stops start, naming the view,
/// before either listener binds.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_declared_view_that_cannot_be_typed_stops_start_before_anything_listens() {
    let (server, bound) = started_server(&["p_flight_started_no_column"]).await;
    let refused = start_outcome(server).await.expect("start stops; it does not serve on");
    assert!(refused.contains("p_flight_started_no_column"), "names the view: {refused}");
    assert!(bound.http().is_none(), "HTTP does not listen");
    assert!(bound.flight().is_none(), "Flight does not listen");
}

/// A declared view with a column of a type Flight does not decode stops start, though it has
/// no rows: the refusal names the view, the column and its type, before either listener
/// binds.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_declared_view_with_a_column_flight_does_not_decode_stops_start_though_empty() {
    let (server, bound) = started_server(&["p_flight_started_undecodable"]).await;
    let refused = start_outcome(server).await.expect("start stops; it does not serve on");
    assert!(refused.contains("p_flight_started_undecodable"), "names the view: {refused}");
    assert!(refused.contains("column `span`"), "names the column: {refused}");
    assert!(refused.contains("`interval`"), "names the type: {refused}");
    assert!(bound.http().is_none(), "HTTP does not listen");
    assert!(bound.flight().is_none(), "Flight does not listen");
}

/// The views Flight lists over the port it binds, asked as a session's user.
async fn listed_over(flight: std::net::SocketAddr) -> Vec<String> {
    use fraiseql_arrow::{
        FlightTicket,
        arrow_flight::{Criteria, flight_service_client::FlightServiceClient},
    };
    use futures::StreamExt as _;
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};

    let now = fraiseql_time::Timestamp::now().as_second();
    let token = encode(
        &Header::new(Algorithm::HS256),
        &serde_json::json!({
            "sub": "flight-views-started",
            "exp": now + 300,
            "iat": now,
            "scopes": ["user"],
            "session_type": "flight", "source": {"jti": null, "iat": null},
        }),
        &EncodingKey::from_secret(STARTED_SECRET.as_bytes()).expect("a non-empty test secret"),
    )
    .unwrap();
    let channel =
        fraiseql_arrow::tonic::transport::Endpoint::from_shared(format!("http://{flight}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
    let mut client = FlightServiceClient::new(channel);
    let mut request = tonic::Request::new(Criteria {
        expression: vec![].into(),
    });
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    let mut stream = client.list_flights(request).await.unwrap().into_inner();
    let mut names = Vec::new();
    while let Some(info) = stream.next().await {
        for path in info.unwrap().flight_descriptor.unwrap().path {
            if let FlightTicket::OptimizedView { view, .. } =
                FlightTicket::decode(path.as_bytes()).unwrap()
            {
                names.push(view);
            }
        }
    }
    names
}

/// The declared views are registered before Flight binds its port: its first answer lists
/// them, a declared view with no rows among them.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn flights_first_answer_lists_the_declared_views_an_empty_one_among_them() {
    let (server, bound) = started_server(&["p_flight_started_row", "p_flight_started_empty"]).await;
    let serving = tokio::spawn(server.serve_with_shutdown(std::future::pending()));
    let within = std::time::Duration::from_secs(20);
    let flight = bound.flight_within(within).await.expect("Flight binds its port");
    let mut listed = listed_over(flight).await;
    listed.sort_unstable();
    assert_eq!(listed, ["p_flight_started_empty", "p_flight_started_row"]);
    assert!(bound.http_within(within).await.is_some(), "HTTP listens");
    serving.abort();
}

/// The Arrow type of each field of `view`'s registered schema, by name.
fn registered_types(
    service: &fraiseql_arrow::FraiseQLFlightService,
    view: &str,
) -> Vec<(String, fraiseql_arrow::arrow::datatypes::DataType)> {
    let schema = service.schema_registry().get(view).expect("the view is registered");
    schema
        .fields()
        .iter()
        .map(|f| (f.name().clone(), f.data_type().clone()))
        .collect()
}

/// A declared view is typed by its columns' PostgreSQL types, never by its sampled row: a
/// view with no rows is registered with its columns, an integer and a `bool` that are null
/// in the sampled row keep their types, and a `jsonb` column whose sampled value is a
/// number is `Utf8`.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_declared_view_is_typed_by_its_columns_types_never_its_sampled_row() {
    use fraiseql_arrow::arrow::datatypes::DataType;
    let pg = adapter().await;
    for statement in [
        "CREATE OR REPLACE VIEW p_flight_typed_empty AS \
         SELECT 1::int4 AS id, 'a'::text AS label WHERE false",
        "CREATE OR REPLACE VIEW p_flight_typed_nulls AS \
         SELECT NULL::int4 AS n, NULL::bool AS b, '5'::jsonb AS doc, 47::float8 AS score",
    ] {
        pg.execute_raw_query(statement).await.unwrap();
    }
    let service =
        server_service(Arc::clone(&pg), &["p_flight_typed_empty", "p_flight_typed_nulls"])
            .await
            .unwrap();
    for statement in [
        "DROP VIEW p_flight_typed_empty",
        "DROP VIEW p_flight_typed_nulls",
    ] {
        pg.execute_raw_query(statement).await.unwrap();
    }
    assert_eq!(
        registered_types(&service, "p_flight_typed_empty"),
        [
            ("id".to_string(), DataType::Int64),
            ("label".to_string(), DataType::Utf8)
        ]
    );
    assert_eq!(
        registered_types(&service, "p_flight_typed_nulls"),
        [
            ("b".to_string(), DataType::Boolean),
            ("doc".to_string(), DataType::Utf8),
            ("n".to_string(), DataType::Int64),
            ("score".to_string(), DataType::Float64),
        ]
    );
}

/// A registered view that is emptied reloads: its columns still type it.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn an_emptied_view_reloads_by_its_columns() {
    let pg = adapter().await;
    pg.execute_raw_query("CREATE OR REPLACE VIEW p_flight_reload AS SELECT 1::int8 AS id")
        .await
        .unwrap();
    let service = server_service(Arc::clone(&pg), &["p_flight_reload"]).await.unwrap();
    pg.execute_raw_query(
        "CREATE OR REPLACE VIEW p_flight_reload AS SELECT 1::int8 AS id WHERE false",
    )
    .await
    .unwrap();
    let reader = fraiseql_server::arrow::FlightDatabaseAdapter::from_arc(Arc::clone(&pg));
    let reloaded = service.schema_registry().reload_schema("p_flight_reload", &reader).await;
    pg.execute_raw_query("DROP VIEW p_flight_reload").await.unwrap();
    reloaded.expect("an empty view reloads");
}

/// A `float4` and a `float8` column's `NaN`, `Infinity` and `-Infinity`, read from
/// PostgreSQL, are typed `Float64` by the description and converted as those floats.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_float_columns_nan_and_infinities_are_served_as_floats() {
    use fraiseql_arrow::{
        ArrowDatabaseAdapter as _, arrow::datatypes::DataType, convert::Value,
        db_convert::convert_db_rows_to_arrow, schema_gen::schema_for_read,
    };
    let reader = fraiseql_server::arrow::FlightDatabaseAdapter::from_arc(adapter().await);
    let read = reader
        .execute_described_query(
            "SELECT f4, f8 FROM (VALUES ('NaN'::float4, 'NaN'::float8), \
             ('Infinity', 'Infinity'), ('-Infinity', '-Infinity')) AS v (f4, f8)",
        )
        .await
        .unwrap();
    let schema = schema_for_read(&read).unwrap();
    for name in ["f4", "f8"] {
        assert_eq!(schema.field_with_name(name).unwrap().data_type(), &DataType::Float64);
    }
    let rows = convert_db_rows_to_arrow(&read.rows, &schema).unwrap();
    let floats: Vec<f64> = rows
        .iter()
        .flatten()
        .map(|cell| match cell {
            Some(Value::Float(v)) => *v,
            other => panic!("expected a float, got {other:?}"),
        })
        .collect();
    assert_eq!(floats.len(), 6);
    assert!(floats[0].is_nan() && floats[1].is_nan());
    assert!(floats[2..4].iter().all(|v| v.is_infinite() && v.is_sign_positive()));
    assert!(floats[4..6].iter().all(|v| v.is_infinite() && v.is_sign_negative()));
}

/// A `float8` column holding a whole value beyond an integer's exactness, read from
/// PostgreSQL, is typed `Float64` and converted to the same bits.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_large_whole_float8_is_served_with_the_same_bits() {
    use fraiseql_arrow::{
        ArrowDatabaseAdapter as _, arrow::datatypes::DataType, convert::Value,
        db_convert::convert_db_rows_to_arrow, schema_gen::schema_for_read,
    };
    let expected = [1e20, 9_007_199_254_740_994.0, f64::MAX];
    let reader = fraiseql_server::arrow::FlightDatabaseAdapter::from_arc(adapter().await);
    let read = reader
        .execute_described_query(
            "SELECT f8 FROM (VALUES (1, '1e20'::float8), (2, '9007199254740994'::float8), \
             (3, '1.7976931348623157e308'::float8)) AS v (n, f8) ORDER BY n",
        )
        .await
        .unwrap();
    let schema = schema_for_read(&read).unwrap();
    assert_eq!(schema.field_with_name("f8").unwrap().data_type(), &DataType::Float64);
    let rows = convert_db_rows_to_arrow(&read.rows, &schema).unwrap();
    for (row, v) in rows.iter().zip(expected) {
        match row[0] {
            Some(Value::Float(got)) => assert_eq!(got.to_bits(), v.to_bits(), "{v}"),
            ref other => panic!("{v}: expected a float, got {other:?}"),
        }
    }
    assert_eq!(rows.len(), expected.len());
}

/// A declared view with a column that is an array of a domain starts Flight, and its row is
/// read and converted as an array of the domain's base type is.
#[tokio::test]
#[ignore = "needs DATABASE_URL; run by the Dagger integration leg"]
async fn a_declared_view_with_an_array_of_a_domain_starts_and_serves_its_row() {
    use fraiseql_arrow::{
        ArrowDatabaseAdapter as _, db_convert::convert_db_rows_to_arrow,
        schema_gen::schema_for_read,
    };
    let pg = adapter().await;
    for statement in [
        "DO $$ BEGIN CREATE DOMAIN p_flight_posint AS int4 CHECK (VALUE > 0); \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$",
        "CREATE OR REPLACE VIEW p_flight_domain_array AS \
         SELECT 1::bigint AS id, ARRAY[5, 7]::p_flight_posint[] AS ns",
    ] {
        pg.execute_raw_query(statement).await.unwrap();
    }
    let service = server_service(Arc::clone(&pg), &["p_flight_domain_array"]).await;
    let reader = fraiseql_server::arrow::FlightDatabaseAdapter::from_arc(Arc::clone(&pg));
    let read = reader.execute_described_query("SELECT id, ns FROM p_flight_domain_array").await;
    pg.execute_raw_query("DROP VIEW p_flight_domain_array").await.unwrap();

    let service = service.expect("a view with an array of a domain starts Flight");
    let registered = registered_types(&service, "p_flight_domain_array");
    assert!(registered.iter().any(|(name, _)| name == "ns"), "{registered:?}");
    let read = read.expect("the row is read");
    assert_eq!(read.rows[0].get("ns"), Some(&serde_json::json!([5, 7])));
    let schema = schema_for_read(&read).unwrap();
    let rows = convert_db_rows_to_arrow(&read.rows, &schema).unwrap();
    assert_eq!(rows.len(), 1, "the row is served");
}
