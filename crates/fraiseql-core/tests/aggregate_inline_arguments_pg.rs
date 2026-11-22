#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

//! #1609: an aggregate or window root field reads its arguments as a regular query does,
//! written inline or passed as variables, through `Executor::execute` with a document.
//!
//! It read the request's variables alone, and refused any argument written on the root
//! (#1532), so the obvious GraphQL form `sales_aggregate(limit: 2)` was refused. Each case
//! asks for an answer that differs from the unfiltered, unordered, unlimited one.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** creates and drops its own `tf_inline_sale` table.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    compiler::fact_table::{
        DimensionColumn, DimensionPath, FactRowScope, FactTableMetadata, MeasureColumn, SqlType,
    },
    db::{DatabaseAdapter, postgres::PostgresAdapter},
    runtime::Executor,
    schema::CompiledSchema,
};
use serde_json::{Value, json};

const TABLE: &str = "tf_inline_sale";

fn fact_table() -> FactTableMetadata {
    FactTableMetadata {
        table_name:               TABLE.to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![MeasureColumn {
            name:       "qty".to_string(),
            sql_type:   SqlType::BigInt,
            nullable:   false,
            additivity: fraiseql_core::compiler::fact_table::Additivity::Additive,
            column:     None,
        }],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![DimensionPath {
                name:      "region".to_string(),
                json_path: "data->>'region'".to_string(),
                data_type: "string".to_string(),
            }],
        },
        denormalized_filters:     vec![],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: HashMap::new(),
    }
}

/// Regions `r1` (qty 5), `r2` (qty 5), `r3` (qty 1), `r4` (qty 2).
/// Provisioned once per process: the tests run in parallel against one table.
static PROVISIONED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

async fn executor() -> Option<Executor> {
    let url = fraiseql_test_support::try_database_url()?;
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    PROVISIONED.get_or_init(|| provision(&adapter)).await;
    let mut schema = CompiledSchema::new();
    schema.fact_tables.insert(TABLE.to_string(), fact_table());
    // The roots and their row types are published, as in a loaded schema: rows are projected.
    schema.build_indexes();
    Some(Executor::new(schema, Arc::new(adapter)))
}

async fn provision(adapter: &PostgresAdapter) {
    for ddl in [
        format!("DROP TABLE IF EXISTS {TABLE}"),
        format!("CREATE TABLE {TABLE} (id bigint, qty bigint, data jsonb)"),
        format!(
            "INSERT INTO {TABLE} VALUES (1, 5, '{{\"region\": \"r1\"}}'), \
             (2, 5, '{{\"region\": \"r2\"}}'), (3, 1, '{{\"region\": \"r3\"}}'), \
             (4, 2, '{{\"region\": \"r4\"}}')"
        ),
    ] {
        adapter.execute_raw_query(&ddl).await.unwrap();
    }
}

fn regions(response: &Value, key: &str) -> Vec<String> {
    response["data"][key]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|g| g["region"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn an_aggregate_takes_its_arguments_inline_or_as_variables_alike() {
    let Some(executor) = executor().await else {
        eprintln!("skipping #1609: DATABASE_URL not set");
        return;
    };

    let inline = executor
        .execute(
            r"{ inline_sale_aggregate(groupBy: {region: true},
                 aggregates: [{qty_sum: true}], having: {qty_sum_gt: 1},
                 orderBy: [{field: qty_sum, direction: DESC}, {field: region, direction: DESC}], limit: 2) { region qty_sum } }",
            None,
        )
        .await
        .unwrap();
    let variables = executor
        .execute(
            "query($groupBy: JSON, $aggregates: JSON, $having: JSON, $orderBy: JSON, $limit: \
             Int) { inline_sale_aggregate(groupBy: $groupBy, aggregates: $aggregates, having: \
             $having, orderBy: $orderBy, limit: $limit) { region qty_sum } }",
            Some(&json!({
                "groupBy": {"region": true}, "aggregates": [{"qty_sum": true}],
                "having": {"qty_sum_gt": 1}, "orderBy": [{ "field": "qty_sum", "direction": "DESC" }, { "field": "region", "direction": "DESC" }],
                "limit": 2
            })),
        )
        .await
        .unwrap();
    // The written key order decides: region first sorts the groups by region alone.
    let region_first = executor
        .execute(
            r"{ inline_sale_aggregate(groupBy: {region: true},
                 aggregates: [{qty_sum: true}], orderBy: [{field: region, direction: ASC}, {field: qty_sum, direction: DESC}]) { region } }",
            None,
        )
        .await
        .unwrap();

    assert_eq!(regions(&inline, "inline_sale_aggregate"), ["r2", "r1"], "{inline}");
    assert_eq!(regions(&variables, "inline_sale_aggregate"), ["r2", "r1"], "{variables}");
    assert_eq!(
        regions(&region_first, "inline_sale_aggregate"),
        ["r1", "r2", "r3", "r4"],
        "{region_first}"
    );
    // A row holds what its selection set selects: the `qty_sum` it computed is not selected.
    assert_eq!(
        region_first["data"]["inline_sale_aggregate"][0],
        json!({"region": "r1"}),
        "{region_first}"
    );
}

/// The rule for every root field: its arguments are the ones the document writes. A variable
/// the operation does not declare, named like an argument written inline, binds nothing.
#[tokio::test]
async fn a_variable_the_operation_does_not_declare_binds_nothing() {
    let Some(executor) = executor().await else {
        return;
    };

    let response = executor
        .execute(
            r"{ inline_sale_aggregate(groupBy: {region: true},
                 aggregates: [{count: true}], orderBy: [{field: region, direction: ASC}], limit: 3) { region } }",
            Some(&json!({ "limit": 1 })),
        )
        .await
        .unwrap();

    assert_eq!(regions(&response, "inline_sale_aggregate"), ["r1", "r2", "r3"], "{response}");
}

#[tokio::test]
async fn an_argument_no_parser_reads_is_refused_naming_it() {
    let Some(executor) = executor().await else {
        return;
    };

    let err = executor
        .execute(
            r"{ inline_sale_aggregate(aggregates: [{count: true}],
                 limt: 1) { count } }",
            None,
        )
        .await
        .expect_err("an unread argument is refused, never ignored")
        .to_string();

    assert!(err.contains("limt") && err.contains("limit"), "{err}");
}

#[tokio::test]
async fn a_window_takes_its_arguments_inline_or_as_variables_alike() {
    let Some(executor) = executor().await else {
        return;
    };

    let inline = executor
        .execute(
            r#"{ inline_sale_window(                 select: [{type: "dimension", path: "region", alias: "region"}],
                 windows: [{function: {type: "row_number"}, alias: "position"}],
                 orderBy: [{field: "region", direction: "DESC"}], limit: 2) }"#,
            None,
        )
        .await
        .unwrap();
    let variables = executor
        .execute(
            "query($select: JSON, $windows: JSON, $orderBy: JSON, $limit: Int) { \
             inline_sale_window(select: $select, windows: $windows, orderBy: $orderBy, \
             limit: $limit) }",
            Some(&json!({
                "select": [{"type": "dimension", "path": "region", "alias": "region"}],
                "windows": [{"function": {"type": "row_number"}, "alias": "position"}],
                "orderBy": [{"field": "region", "direction": "DESC"}],
                "limit": 2
            })),
        )
        .await
        .unwrap();

    assert_eq!(regions(&inline, "inline_sale_window"), ["r4", "r3"], "{inline}");
    assert_eq!(regions(&variables, "inline_sale_window"), ["r4", "r3"], "{variables}");
}

/// #1745: an explicit `null` is the argument's absence here too, inline or as a variable.
#[tokio::test]
async fn a_null_where_or_order_by_reads_as_absent_on_an_aggregate_and_a_window() {
    let Some(executor) = executor().await else {
        return;
    };

    let sorted = |response: &Value, key: &str| {
        let mut regions = regions(response, key);
        regions.sort();
        regions
    };
    for nulls in [
        "where: null",
        "orderBy: null",
        "where: null, orderBy: null, limit: null",
    ] {
        let aggregate = executor
            .execute(
                &format!(
                    "{{ inline_sale_aggregate(groupBy: {{region: true}}, aggregates: [{{count: \
                     true}}], {nulls}) {{ region }} }}"
                ),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("aggregate, {nulls}: {e}"));
        assert_eq!(
            sorted(&aggregate, "inline_sale_aggregate"),
            ["r1", "r2", "r3", "r4"],
            "{nulls}"
        );

        let window = executor
            .execute(
                &format!(
                    r#"{{ inline_sale_window(select: [{{type: "dimension", path: "region", alias: "region"}}],
                         windows: [{{function: {{type: "row_number"}}, alias: "position"}}], {nulls}) }}"#
                ),
                None,
            )
            .await
            .unwrap_or_else(|e| panic!("window, {nulls}: {e}"));
        assert_eq!(sorted(&window, "inline_sale_window"), ["r1", "r2", "r3", "r4"], "{nulls}");
    }

    let by_variable = executor
        .execute(
            "query($groupBy: JSON, $aggregates: JSON, $where: JSON, $orderBy: JSON) { \
             inline_sale_aggregate(groupBy: $groupBy, aggregates: $aggregates, where: $where, \
             orderBy: $orderBy) { region } }",
            Some(&json!({
                "groupBy": {"region": true}, "aggregates": [{"count": true}],
                "where": null, "orderBy": null
            })),
        )
        .await
        .unwrap();
    assert_eq!(sorted(&by_variable, "inline_sale_aggregate"), ["r1", "r2", "r3", "r4"]);
}

/// #1997: a `where`, `having` or `orderBy` that is neither `null` nor its published shape is
/// refused naming the argument. It answered every group or row, unfiltered or unordered.
#[tokio::test]
async fn an_argument_of_another_shape_is_refused_where_it_answered_unfiltered() {
    let Some(executor) = executor().await else {
        return;
    };

    // The controls: each argument, of its published shape, changes the answer.
    let filtered = executor
        .execute(
            r#"{ inline_sale_aggregate(groupBy: {region: true}, aggregates: [{qty_sum: true}],
                 where: {region_eq: "r1"}) { region } }"#,
            None,
        )
        .await
        .unwrap();
    assert_eq!(regions(&filtered, "inline_sale_aggregate"), ["r1"], "{filtered}");
    let kept = executor
        .execute(
            r"{ inline_sale_aggregate(groupBy: {region: true}, aggregates: [{qty_sum: true}],
                 having: {qty_sum_gt: 4}, orderBy: [{field: region, direction: ASC}]) { region } }",
            None,
        )
        .await
        .unwrap();
    assert_eq!(regions(&kept, "inline_sale_aggregate"), ["r1", "r2"], "{kept}");

    let aggregate = |argument: &str| {
        format!(
            "{{ inline_sale_aggregate(groupBy: {{region: true}}, aggregates: [{{qty_sum: \
             true}}], {argument}) {{ region }} }}"
        )
    };
    let window = |argument: &str| {
        format!(
            r#"{{ inline_sale_window(select: [{{type: "dimension", path: "region", alias: "region"}}],
                 windows: [{{function: {{type: "row_number"}}, alias: "position"}}], {argument}) }}"#
        )
    };
    let mut documents = Vec::new();
    for (argument, named) in [
        (r#"where: "region_eq""#, "where"),
        ("where: []", "where"),
        ("where: 7", "where"),
        (r#"orderBy: "region""#, "orderBy"),
        ("orderBy: 7", "orderBy"),
    ] {
        documents.push((aggregate(argument), named));
        documents.push((window(argument), named));
    }
    for (argument, named) in [
        (r#"having: "qty_sum_gt""#, "having"),
        ("having: 7", "having"),
        ("having: {bogus: 4}", "bogus"),
    ] {
        documents.push((aggregate(argument), named));
    }
    for (document, named) in documents {
        let err = executor
            .execute(&document, None)
            .await
            .expect_err(&format!("refused, not answered unfiltered: {document}"))
            .to_string();
        assert!(err.contains(named), "{document}: does not name `{named}`: {err}");
    }
}

/// #1997: a window `orderBy` given one object is its one-item list (GraphQL input coercion),
/// and orders the rows; it was read as no order.
#[tokio::test]
async fn a_window_order_by_of_one_object_orders_the_rows() {
    let Some(executor) = executor().await else {
        return;
    };

    let response = executor
        .execute(
            r#"{ inline_sale_window(select: [{type: "dimension", path: "region", alias: "region"}],
                 windows: [{function: {type: "row_number"}, alias: "position"}],
                 orderBy: {field: "region", direction: DESC}) }"#,
            None,
        )
        .await
        .unwrap();

    assert_eq!(regions(&response, "inline_sale_window"), ["r4", "r3", "r2", "r1"], "{response}");
}
