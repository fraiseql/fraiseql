#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable

//! An aggregate of a `Decimal` measure is answered as the digits PostgreSQL computed.
//!
//! `SUM`, `AVG`, `MIN`, `MAX`, `STDDEV` and `VARIANCE` over a `numeric` column are `numeric`
//! themselves; decoded to a JSON number they went through an `f64` and lost every digit
//! past the fifteenth. A `Decimal` is a string on every path, so these are too, as is `SUM`
//! of a `bigint`, a `numeric` as well. So is a `numeric` filter column, as a key, as a
//! window column and as a `where` operand. A count, and the other aggregates of a measure
//! that is not a `Decimal`, stay numbers, as does a column declared `Float`, and ordering
//! by an aggregate still sorts by its value, not by its text. A measure stored under another
//! column (`column`) is typed and read as any other: a `numeric` one is its digits too.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test creates and drops its own `tf_decimal_digits_*` table.

use std::{collections::HashMap, sync::Arc};

use fraiseql_core::{
    compiler::fact_table::{
        Additivity, DimensionColumn, DimensionPath, FactRowScope, FactTableMetadata, FilterColumn,
        MeasureColumn, SemiAdditiveReduction, SqlType,
    },
    db::{DatabaseAdapter, postgres::PostgresAdapter},
    runtime::Executor,
    schema::CompiledSchema,
};
use serde_json::{Value, json};

fn measure(name: &str, sql_type: SqlType) -> MeasureColumn {
    MeasureColumn {
        name: name.to_string(),
        sql_type,
        nullable: false,
        additivity: Additivity::Additive,
        column: None,
    }
}

fn fact_table(table: &str) -> FactTableMetadata {
    FactTableMetadata {
        table_name:               table.to_string(),
        type_name:                None,
        row_scope:                FactRowScope::Server,
        inject_params:            indexmap::IndexMap::default(),
        measures:                 vec![
            measure("amount", SqlType::Decimal),
            measure("qty", SqlType::BigInt),
            measure("score", SqlType::Float),
            // Published as `volume`, stored in `amount`: the table has no `volume` column.
            MeasureColumn {
                column: Some("amount".to_string()),
                ..measure("volume", SqlType::Decimal)
            },
        ],
        dimensions:               DimensionColumn {
            name:  "data".to_string(),
            paths: vec![DimensionPath {
                name:      "region".to_string(),
                json_path: "data->>'region'".to_string(),
                data_type: "string".to_string(),
            }],
        },
        denormalized_filters:     vec![
            FilterColumn {
                name:      "id".to_string(),
                sql_type:  SqlType::BigInt,
                indexed:   false,
                hierarchy: None,
            },
            FilterColumn {
                name:      "price".to_string(),
                sql_type:  SqlType::Decimal,
                indexed:   false,
                hierarchy: None,
            },
            FilterColumn {
                name:      "rate".to_string(),
                sql_type:  SqlType::Float,
                indexed:   false,
                hierarchy: None,
            },
        ],
        calendar_dimensions:      vec![],
        grain:                    None,
        native_dimension_mapping: std::collections::BTreeMap::from([(
            "list_price".to_string(),
            "price".to_string(),
        )]),
    }
}

/// The sales `table`, and an adapter on the database holding it; `None` without a database.
async fn seeded(table: &str) -> Option<PostgresAdapter> {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping: DATABASE_URL not set");
        return None;
    };
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    for ddl in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!(
            "CREATE TABLE {table} (id bigint, amount numeric(30, 10), qty bigint, score numeric, price numeric(30, 10), rate numeric, data jsonb)"
        ),
        format!(
            "INSERT INTO {table} VALUES \
             (1, 12345678901234567.89, 3, 1.5, 12345678901234567.89, 1.5, '{{\"region\": \"big\"}}'), \
             (2, 0.01, 4, 2.25, 0.1, 2.5, '{{\"region\": \"big\"}}'), \
             (3, 9, 1, 0, 0.1, 2.5, '{{\"region\": \"nine\"}}'), \
             (4, 10, 1, 0, 12345678901234567.88, 2.5, '{{\"region\": \"ten\"}}')"
        ),
    ] {
        adapter.execute_raw_query(&ddl).await.unwrap();
    }
    Some(adapter)
}

/// What PostgreSQL prints for `expr` over the `big` region.
async fn computed(adapter: &PostgresAdapter, table: &str, expr: &str) -> String {
    let rows = adapter
        .execute_raw_query(&format!(
            "SELECT ({expr})::text AS v FROM {table} WHERE data->>'region' = 'big'"
        ))
        .await
        .unwrap();
    rows[0]["v"].as_str().unwrap().to_string()
}

async fn groups(adapter: PostgresAdapter, table: &str, request: Value) -> Vec<Value> {
    let executor = Executor::new(CompiledSchema::new(), Arc::new(adapter));
    let response = executor
        .execute_aggregate_query(&request, "decimal_digits_sales_aggregate", &fact_table(table))
        .await
        .unwrap();
    response["data"]["decimal_digits_sales_aggregate"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .clone()
}

#[tokio::test]
async fn an_aggregate_of_a_decimal_measure_keeps_every_digit() {
    let table = "tf_decimal_digits_every";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let mut expected = HashMap::new();
    for function in ["sum", "avg", "min", "max", "stddev", "variance"] {
        let digits =
            computed(&adapter, table, &format!("{}(amount)", function.to_uppercase())).await;
        expected.insert(format!("amount_{function}"), digits);
    }

    let big = groups(
        adapter,
        table,
        json!({
            "groupBy": { "region": true },
            "aggregates": [
                { "amount_sum": true }, { "amount_avg": true }, { "amount_min": true },
                { "amount_max": true }, { "amount_stddev": true }, { "amount_variance": true },
                { "qty_sum": true }, { "score_sum": true }, { "count": true }
            ],
            "where": { "region_eq": "big" }
        }),
    )
    .await;

    let group = &big[0];
    assert_eq!(group["amount_sum"], json!("12345678901234567.9000000000"), "{group}");
    for (alias, digits) in &expected {
        assert_eq!(group[alias], json!(digits), "{alias}: {group}");
    }
    assert_eq!(
        group["qty_sum"],
        json!("7"),
        "a sum of a bigint is a numeric, kept as its digits"
    );
    assert_eq!(group["score_sum"], json!(3.75), "a Float stored as numeric stays a number");
    assert_eq!(group["count"], json!(2), "a count stays a number: {group}");
}

/// A `numeric` measure stored under another column is a `Decimal` measure: every aggregate
/// of it is the digits PostgreSQL computed over that column.
#[tokio::test]
async fn an_aggregate_of_a_decimal_measure_read_from_its_column_keeps_every_digit() {
    let table = "tf_decimal_digits_column";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let mut expected = HashMap::new();
    for function in ["sum", "avg", "min", "max", "stddev", "variance"] {
        let digits =
            computed(&adapter, table, &format!("{}(amount)", function.to_uppercase())).await;
        expected.insert(format!("volume_{function}"), digits);
    }

    let big = groups(
        adapter,
        table,
        json!({
            "groupBy": { "region": true },
            "aggregates": [
                { "volume_sum": true }, { "volume_avg": true }, { "volume_min": true },
                { "volume_max": true }, { "volume_stddev": true }, { "volume_variance": true }
            ],
            "having": { "volume_sum_gt": 1 },
            "where": { "region_eq": "big" }
        }),
    )
    .await;

    let group = &big[0];
    assert_eq!(group["volume_sum"], json!("12345678901234567.9000000000"), "{group}");
    for (alias, digits) in &expected {
        assert_eq!(group[alias], json!(digits), "{alias}: {group}");
    }
}

#[tokio::test]
async fn ordering_by_a_decimal_aggregate_sorts_its_value_not_its_text() {
    let table = "tf_decimal_digits_order";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let rows = groups(
        adapter,
        table,
        json!({
            "groupBy": { "region": true },
            "aggregates": [{ "amount_sum": true }],
            "having": { "amount_sum_lt": 100 },
            "orderBy": [{ "field": "amount_sum", "direction": "DESC" }]
        }),
    )
    .await;

    let sums: Vec<&Value> = rows.iter().map(|g| &g["amount_sum"]).collect();
    assert_eq!(sums, [&json!("10.0000000000"), &json!("9.0000000000")], "{rows:?}");
}

#[tokio::test]
async fn a_window_over_a_decimal_measure_keeps_every_digit() {
    let table = "tf_decimal_digits_window";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let window = |kind: &str, key: &str, alias: &str| {
        json!({
            "function": { "type": kind, key: "amount" },
            "alias": alias,
            "orderBy": [{ "field": "id", "direction": "ASC" }]
        })
    };
    let request = json!({
        "select": [
            { "type": "filter", "name": "id", "alias": "id" },
            { "type": "measure", "name": "amount", "alias": "amount" },
            { "type": "measure", "name": "qty", "alias": "qty" },
            { "type": "measure", "name": "score", "alias": "score" },
            { "type": "measure", "name": "volume", "alias": "volume" }
        ],
        "windows": [
            window("running_sum", "measure", "running"),
            json!({ "function": { "type": "running_sum", "measure": "volume" },
                    "alias": "running_volume",
                    "orderBy": [{ "field": "id", "direction": "ASC" }] }),
            json!({ "function": { "type": "lag", "field": "volume" }, "alias": "previous_volume",
                    "orderBy": [{ "field": "id", "direction": "ASC" }] }),
            window("running_max", "measure", "highest"),
            window("lag", "field", "previous"),
            window("first_value", "field", "first"),
            json!({ "function": { "type": "running_sum", "measure": "score" }, "alias": "scored",
                    "orderBy": [{ "field": "id", "direction": "ASC" }] }),
            { "function": { "type": "row_number" }, "alias": "n",
              "orderBy": [{ "field": "id", "direction": "ASC" }] }
        ],
        "where": { "region_eq": "big" },
        "orderBy": [{ "field": "id", "direction": "ASC" }]
    });
    let executor = Executor::new(CompiledSchema::new(), Arc::new(adapter));
    let response = executor
        .execute_window_query(&request, "decimal_digits_sales_window", &fact_table(table))
        .await
        .unwrap();
    let rows = response["data"]["decimal_digits_sales_window"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));

    let second = &rows[1];
    assert_eq!(second["amount"], json!("0.0100000000"), "{second}");
    assert_eq!(second["running"], json!("12345678901234567.9000000000"), "{second}");
    assert_eq!(second["highest"], json!("12345678901234567.8900000000"), "{second}");
    assert_eq!(second["previous"], json!("12345678901234567.8900000000"), "{second}");
    assert_eq!(second["first"], json!("12345678901234567.8900000000"), "{second}");
    assert_eq!(rows[0]["previous"], Value::Null, "{rows:?}");
    assert_eq!(second["qty"], json!(4), "a measure that is not a Decimal stays a number");
    assert_eq!(second["score"], json!(2.25), "a Float stored as numeric stays a number");
    assert_eq!(second["scored"], json!(3.75), "and so does its running sum");
    assert_eq!(second["n"], json!(2), "a rank stays a number");
    // A measure stored under another column is read from it, as its digits.
    assert_eq!(second["volume"], json!("0.0100000000"), "{second}");
    assert_eq!(second["running_volume"], json!("12345678901234567.9000000000"), "{second}");
    assert_eq!(second["previous_volume"], json!("12345678901234567.8900000000"), "{second}");
}

/// A balance carried forward per account is reduced in a common table expression first;
/// the digits survive it.
#[tokio::test]
async fn a_carried_forward_decimal_balance_keeps_every_digit() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        return;
    };
    let table = "tf_decimal_digits_balance";
    let adapter = PostgresAdapter::new(&url).await.unwrap();
    for ddl in [
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (account_id bigint, day date, balance numeric, data jsonb)"),
        format!(
            "INSERT INTO {table} VALUES \
             (1, '2026-01-03', 12345678901234567.89, '{{}}'), \
             (2, '2026-01-04', 0.01, '{{}}'), \
             (1, '2026-02-10', 1.000000000000000001, '{{}}')"
        ),
    ] {
        adapter.execute_raw_query(&ddl).await.unwrap();
    }
    let filter = |name: &str, sql_type| FilterColumn {
        name: name.to_string(),
        sql_type,
        indexed: false,
        hierarchy: None,
    };
    let carried = || Additivity::SemiAdditive {
        over:   "day".to_string(),
        using:  SemiAdditiveReduction::Last,
        entity: vec!["account_id".to_string()],
    };
    let metadata = FactTableMetadata {
        measures: vec![
            MeasureColumn {
                additivity: carried(),
                ..measure("balance", SqlType::Decimal)
            },
            // The same balance, published as `closing` and read from its column.
            MeasureColumn {
                additivity: carried(),
                column: Some("balance".to_string()),
                ..measure("closing", SqlType::Decimal)
            },
        ],
        denormalized_filters: vec![
            filter("account_id", SqlType::BigInt),
            filter("day", SqlType::Date),
        ],
        ..fact_table(table)
    };
    let executor = Executor::new(CompiledSchema::new(), Arc::new(adapter));
    let response = executor
        .execute_aggregate_query(
            &json!({
                "where": { "day_gte": "2026-01-01", "day_lt": "2026-03-01" },
                "groupBy": { "day_month": true },
                "aggregates": [{ "balance_sum": true }, { "closing_sum": true }],
                "orderBy": [{ "field": "day_month", "direction": "ASC" }]
            }),
            "decimal_digits_balances_aggregate",
            &metadata,
        )
        .await
        .unwrap();
    let groups = response["data"]["decimal_digits_balances_aggregate"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));
    for alias in ["balance_sum", "closing_sum"] {
        let sums: Vec<&Value> = groups.iter().map(|g| &g[alias]).collect();
        assert_eq!(
            sums,
            [
                &json!("12345678901234567.90"),
                &json!("1.010000000000000001")
            ],
            "{alias}: {response}"
        );
    }
}

/// A `numeric` filter column is a `Decimal` wherever a fact table publishes it: its group key
/// is its digits, and its `where` operand is the digits too, compared exactly. `price` holds
/// two values that differ past the fifteenth digit, which one `f64` cannot tell apart; a
/// dimension mapped to the column, `list_price`, is read the same way.
#[tokio::test]
async fn a_numeric_filter_column_is_its_digits_as_a_key_and_as_an_operand() {
    let table = "tf_decimal_digits_price";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let executor = Executor::new(CompiledSchema::new(), Arc::new(adapter));
    let run = |request: Value| {
        let executor = &executor;
        async move {
            executor
                .execute_aggregate_query(
                    &request,
                    "decimal_digits_sales_aggregate",
                    &fact_table(table),
                )
                .await
        }
    };
    let rows = |response: Value| response["data"]["decimal_digits_sales_aggregate"].clone();

    for key in ["price", "list_price"] {
        let grouped = run(json!({
            "groupBy": { key: true },
            "aggregates": [{ "count": true }],
            "orderBy": [{ "field": key, "direction": "ASC" }]
        }))
        .await
        .unwrap();
        assert_eq!(
            rows(grouped),
            json!([
                { key: "0.1000000000", "count": 2 },
                { key: "12345678901234567.8800000000", "count": 1 },
                { key: "12345678901234567.8900000000", "count": 1 }
            ]),
            "`{key}` groups by its digits"
        );
    }

    for (filter, count) in [
        (json!({ "price_eq": "12345678901234567.89" }), 1),
        (json!({ "list_price_neq": "12345678901234567.89" }), 3),
        (json!({ "price_in": ["0.1", "12345678901234567.88"] }), 3),
        (json!({ "price_gt": 1 }), 2),
        (json!({ "list_price_lte": "0.10" }), 2),
    ] {
        let counted = run(json!({ "aggregates": [{ "count": true }], "where": filter }))
            .await
            .unwrap_or_else(|e| panic!("{filter}: {e}"));
        assert_eq!(rows(counted), json!([{ "count": count }]), "{filter}");
    }

    // A column declared `Float` is published and read as a number, whatever it is stored as.
    let rated = run(json!({
        "groupBy": { "rate": true },
        "aggregates": [{ "count": true }],
        "orderBy": [{ "field": "rate", "direction": "ASC" }]
    }))
    .await
    .unwrap();
    assert_eq!(
        rows(rated),
        json!([{ "rate": 1.5, "count": 1 }, { "rate": 2.5, "count": 3 }]),
        "a Float stored as numeric stays a number"
    );

    // A JSON number with a fraction is a double already: it is not a `Decimal` operand.
    let refused = run(json!({ "aggregates": [{ "count": true }], "where": { "price_eq": 0.1 } }))
        .await
        .expect_err("a fractional JSON number is refused");
    assert!(refused.to_string().contains("`where.price_eq` has type `Decimal`"), "{refused}");
}

/// A window reads a `numeric` filter column as its digits too, selected or through a value
/// function, and filters on it exactly.
#[tokio::test]
async fn a_window_reads_a_numeric_filter_column_as_its_digits() {
    let table = "tf_decimal_digits_price_window";
    let Some(adapter) = seeded(table).await else {
        return;
    };
    let request = json!({
        "select": [
            { "type": "filter", "name": "id", "alias": "id" },
            { "type": "filter", "name": "price", "alias": "price" },
            { "type": "filter", "name": "rate", "alias": "rate" }
        ],
        "windows": [{
            "function": { "type": "lag", "field": "price" },
            "alias": "previous",
            "orderBy": [{ "field": "id", "direction": "ASC" }]
        }],
        "where": { "price_neq": "12345678901234567.88" },
        "orderBy": [{ "field": "id", "direction": "ASC" }]
    });
    let executor = Executor::new(CompiledSchema::new(), Arc::new(adapter));
    let response = executor
        .execute_window_query(&request, "decimal_digits_sales_window", &fact_table(table))
        .await
        .unwrap();
    let rows = response["data"]["decimal_digits_sales_window"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"));

    let prices: Vec<&Value> = rows.iter().map(|r| &r["price"]).collect();
    assert_eq!(
        prices,
        [
            &json!("12345678901234567.8900000000"),
            &json!("0.1000000000"),
            &json!("0.1000000000")
        ],
        "{rows:?}"
    );
    assert_eq!(rows[1]["previous"], json!("12345678901234567.8900000000"), "{rows:?}");
    assert_eq!(rows[1]["rate"], json!(2.5), "a Float stored as numeric stays a number");
}
