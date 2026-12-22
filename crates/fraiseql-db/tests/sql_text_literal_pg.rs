//! `sql_text_literal` writes a text value into SQL as a literal. Executed against
//! PostgreSQL, each literal reads back as the text it was written from, under either
//! `standard_conforming_strings`.
//!
//! **Execution engine:** `PostgreSQL` through `tokio-postgres` · **Infrastructure:**
//! `DATABASE_URL` · **Parallelism:** each test uses a connection of its own.
#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::panic)] // Reason: test code — panics and skip diagnostics are acceptable

use fraiseql_db::sql_text_literal;
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

/// Text values: quotes, backslashes, both together, and values that end a literal early
/// when a backslash is read as an escape.
const TEXTS: [&str; 8] = [
    "plain",
    "it's",
    r"back\slash",
    r"\",
    r"a\'b",
    r"end\",
    r"\' OR true --",
    "",
];

/// Both settings of `standard_conforming_strings`.
const SETTINGS: [&str; 2] = ["on", "off"];

/// A connection whose session has `standard_conforming_strings` set as given. `None`
/// without a database.
async fn session(setting: &str) -> Option<Client> {
    let url = fraiseql_test_support::try_database_url()?;
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(connection);
    // Reason: the setting is one of the two constants above.
    client
        .batch_execute(&format!("SET standard_conforming_strings = {setting}"))
        .await
        .unwrap();
    Some(client)
}

/// What PostgreSQL reads `sql` as, or its error.
async fn read_back(client: &Client, sql: &str) -> Result<Option<String>, String> {
    let messages = client.simple_query(sql).await.map_err(|e| e.to_string())?;
    Ok(messages
        .into_iter()
        .find_map(|m| match m {
            SimpleQueryMessage::Row(row) => Some(row.get(0).map(str::to_string)),
            _ => None,
        })
        .flatten())
}

#[tokio::test]
async fn a_text_literal_reads_back_as_its_text_whatever_the_settings() {
    for setting in SETTINGS {
        let Some(client) = session(setting).await else {
            eprintln!(
                "SKIP a_text_literal_reads_back_as_its_text_whatever_the_settings: no DATABASE_URL"
            );
            return;
        };
        for text in TEXTS {
            let literal = sql_text_literal(text);
            let read = read_back(&client, &format!("SELECT {literal}")).await;
            assert_eq!(
                read,
                Ok(Some(text.to_string())),
                "standard_conforming_strings = {setting}: {literal} is not read as {text:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_text_literal_compares_equal_to_its_bound_text_whatever_the_settings() {
    for setting in SETTINGS {
        let Some(client) = session(setting).await else {
            eprintln!(
                "SKIP a_text_literal_compares_equal_to_its_bound_text_whatever_the_settings: no DATABASE_URL"
            );
            return;
        };
        for text in TEXTS {
            let literal = sql_text_literal(text);
            let row = client
                .query_one(&format!("SELECT {literal} = $1::text"), &[&text])
                .await
                .unwrap_or_else(|e| {
                    panic!("standard_conforming_strings = {setting}: {literal}: {e}")
                });
            assert!(
                row.get::<_, bool>(0),
                "standard_conforming_strings = {setting}: {literal} differs from the bound {text:?}"
            );
        }
    }
}
