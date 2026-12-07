//! Live-`PostgreSQL` integration test for `fraiseql setup` (#426).
//!
//! The embedded helper library (`sql/helpers/mutation_response.sql`) defines
//! dollar-quoted PL/pgSQL function bodies. The previous installer split the file
//! on `;` and executed fragments individually, which shredded those `$$…$$`
//! bodies and the trailing `DO`-block self-tests — so `fraiseql setup` failed on
//! a clean database and installed zero helpers. This test runs the real binary
//! against a database and asserts the helpers install and are callable.
//!
//! Self-skips when no `DATABASE_URL` is set, so it is inert in the database-free
//! test leg (even under `--all-features`).
//!
//! **Execution engine:** `PostgreSQL`
//! **Infrastructure:** `DATABASE_URL`
//! **Parallelism:** installs into the shared `fraiseql` schema via idempotent
//!   `CREATE OR REPLACE`; safe to repeat.
#![cfg(feature = "test-postgres")]
#![allow(clippy::unwrap_used, clippy::print_stderr)] // Reason: test code — panics and skip diagnostics are acceptable
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use std::process::Command;

use tokio_postgres::NoTls;

#[tokio::test]
async fn setup_installs_dollar_quoted_helpers() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #426 setup against-db test: DATABASE_URL not set");
        return;
    };

    // Run the real installer. Before the fix this exits non-zero because the
    // `split(';')` loop produces broken SQL fragments on the first `$$` body.
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["setup", "--database", &url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fraiseql setup must install dollar-quoted helpers and pass the file's \
         own DO-block self-tests; exit={:?}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    // Verify the three helpers exist and are callable.
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let version: String = client
        .query_one("SELECT fraiseql.library_version() AS v", &[])
        .await
        .unwrap()
        .get("v");
    assert_eq!(version, "2.4.0", "library_version() must report the installed version");

    // mutation_ok / mutation_err return the 13-column response and are callable.
    let ok_succeeded: bool = client
        .query_one("SELECT succeeded FROM fraiseql.mutation_ok('{\"id\":\"x\"}'::jsonb)", &[])
        .await
        .unwrap()
        .get("succeeded");
    assert!(ok_succeeded, "mutation_ok must return succeeded=true");

    let err_succeeded: bool = client
        .query_one("SELECT succeeded FROM fraiseql.mutation_err('not_found')", &[])
        .await
        .unwrap()
        .get("succeeded");
    assert!(!err_succeeded, "mutation_err must return succeeded=false");
}

/// #569: `fraiseql setup` must also install `core.tb_entity_change_log` — the table every
/// default mutation's transactional-outbox CTE writes. Without it, the first mutation on a
/// freshly authored stack fails at prepare with a bare
/// `relation "core.tb_entity_change_log" does not exist`. The contract DDL is idempotent,
/// so running setup here (which the sibling test also does) is safe to repeat.
#[tokio::test]
async fn setup_installs_change_log_contract() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #569 setup change-log against-db test: DATABASE_URL not set");
        return;
    };

    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["setup", "--database", &url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "fraiseql setup must install the change-log contract; exit={:?}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    // The contract table exists after setup.
    let present: bool = client
        .query_one("SELECT to_regclass('core.tb_entity_change_log') IS NOT NULL AS present", &[])
        .await
        .unwrap()
        .get("present");
    assert!(present, "setup must install core.tb_entity_change_log (#569)");

    // The NOT-NULL backbone columns the outbox CTE relies on are present.
    let backbone: i64 = client
        .query_one(
            "SELECT count(*) AS n FROM information_schema.columns \
             WHERE table_schema = 'core' AND table_name = 'tb_entity_change_log' \
               AND column_name IN ('object_type', 'modification_type')",
            &[],
        )
        .await
        .unwrap()
        .get("n");
    assert_eq!(backbone, 2, "the change-log contract backbone columns must be present");
}

/// Ruling AG 1: `fraiseql.mutation_err` can say which declared error it produced. The stamp
/// is its last parameter, so every call the four-argument helper accepted binds as before —
/// and none becomes ambiguous against a second overload.
#[tokio::test]
async fn mutation_err_stamps_the_error_type_it_produced() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping AG 1 setup against-db test: DATABASE_URL not set");
        return;
    };
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["setup", "--database", &url])
        .output()
        .unwrap();
    assert!(out.status.success(), "setup: {}", String::from_utf8_lossy(&out.stderr));
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let stamped: Option<String> = client
        .query_one(
            "SELECT entity_type FROM fraiseql.mutation_err('conflict', 'duplicate', \
             p_entity_type => 'DuplicateEmailError')",
            &[],
        )
        .await
        .unwrap()
        .get("entity_type");
    assert_eq!(stamped.as_deref(), Some("DuplicateEmailError"));

    for call in [
        "fraiseql.mutation_err('not_found')",
        "fraiseql.mutation_err('validation', 'bad')",
        "fraiseql.mutation_err('validation', 'bad', '{\"field\": \"email\"}'::jsonb)",
        "fraiseql.mutation_err('validation', 'bad', NULL, 422::smallint)",
    ] {
        let row = client.query_one(&format!("SELECT entity_type FROM {call}"), &[]).await;
        assert!(row.is_ok(), "{call} must still bind: {row:?}");
        let row = row.unwrap();
        let entity_type: Option<String> = row.get("entity_type");
        assert!(entity_type.is_none(), "{call} stamps nothing");
    }
}

/// The 2.2.0 `fraiseql.mutation_err`, verbatim: four arguments, no stamp.
const MUTATION_ERR_2_2_0: &str = r"
CREATE SCHEMA IF NOT EXISTS fraiseql;
DROP FUNCTION IF EXISTS fraiseql.mutation_err(TEXT, TEXT, JSONB, SMALLINT, TEXT);
CREATE OR REPLACE FUNCTION fraiseql.mutation_err(
    p_error_class TEXT,
    p_message TEXT DEFAULT '',
    p_error_detail JSONB DEFAULT NULL,
    p_http_status SMALLINT DEFAULT NULL
)
RETURNS TABLE(
    succeeded BOOLEAN, state_changed BOOLEAN, error_class TEXT, status_detail TEXT,
    http_status SMALLINT, message TEXT, entity_id UUID, entity_type TEXT, entity JSONB,
    updated_fields TEXT[], cascade JSONB, error_detail JSONB, metadata JSONB
) AS $$
BEGIN
    RETURN QUERY SELECT FALSE, FALSE, p_error_class, NULL::TEXT, p_http_status,
        COALESCE(p_message, ''), NULL::UUID, NULL::TEXT, NULL::JSONB, NULL::TEXT[],
        NULL::JSONB, p_error_detail, NULL::JSONB;
END;
$$ LANGUAGE plpgsql IMMUTABLE;
";

/// Ruling AG 1: a database still on the 2.2.0 helpers upgrades in place. Its four-argument
/// `mutation_err` is replaced, not overloaded — a five-argument overload beside it would
/// make every call that omits the stamp ambiguous ("function … is not unique").
///
/// Runs the SQL `fraiseql setup` embeds, over a 2.2.0 install, inside one transaction that
/// is rolled back: the shared `fraiseql` schema the sibling tests use never sees the old
/// signature.
#[tokio::test]
async fn the_helpers_replace_a_2_2_0_mutation_err() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping AG 1 upgrade test: DATABASE_URL not set");
        return;
    };
    let (mut client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let tx = client.transaction().await.unwrap();
    tx.batch_execute(MUTATION_ERR_2_2_0).await.unwrap();
    tx.batch_execute(include_str!("../sql/helpers/mutation_response.sql"))
        .await
        .unwrap();

    for call in [
        "fraiseql.mutation_err('not_found')",
        "fraiseql.mutation_err('validation', 'bad')",
        "fraiseql.mutation_err('validation', 'bad', NULL, 422::smallint)",
        "fraiseql.mutation_err('conflict', 'dup', p_entity_type => 'DuplicateEmailError')",
    ] {
        let row = tx.query_one(&format!("SELECT entity_type FROM {call}"), &[]).await;
        assert!(row.is_ok(), "{call} must bind after the upgrade: {row:?}");
    }
    let overloads: i64 = tx
        .query_one(
            "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'fraiseql' AND p.proname = 'mutation_err'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(overloads, 1, "the 2.2.0 signature must be replaced, not overloaded");
    tx.rollback().await.unwrap();
}

/// Connect and open a transaction over the helper SQL `fraiseql setup` embeds; the caller
/// rolls it back, so the shared `fraiseql` schema never sees an unreleased helper.
async fn helpers_in_rollback(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client.batch_execute("BEGIN").await.unwrap();
    client
        .batch_execute(include_str!("../sql/helpers/mutation_response.sql"))
        .await
        .unwrap();
    client
}

/// #1425: `fraiseql.error_entry` turns the identifier a mutation function passes into the
/// key a client translates (`t('errors.' + identifier)`): unaccented, camelCase split,
/// every run of other characters one `_`, matching `^[a-z][a-z0-9_]*$`. The corpus is the
/// issue's: identifiers built from a human label or a type name.
#[tokio::test]
async fn error_entry_normalises_the_identifier_into_a_translation_key() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1425 error_entry test: DATABASE_URL not set");
        return;
    };
    let client = helpers_in_rollback(&url).await;

    for (identifier, key) in [
        ("order line_not_found", "order_line_not_found"),
        ("Order line_not_found", "order_line_not_found"),
        ("PaymentTerm", "payment_term"),
        ("paymentTerm_not_found", "payment_term_not_found"),
        ("Événement", "evenement"),
        ("  déjà  vu!! ", "deja_vu"),
        ("HTTPServer_error", "http_server_error"),
        ("already_snake", "already_snake"),
        ("Straße", "strasse"),
    ] {
        let row = client
            .query_one("SELECT fraiseql.error_entry(1::smallint, $1, 'msg') AS e", &[&identifier])
            .await;
        assert!(row.is_ok(), "error_entry({identifier:?}) failed: {row:?}");
        let entry: serde_json::Value = row.unwrap().get("e");
        assert_eq!(entry["identifier"], key, "error_entry({identifier:?})");
    }

    let entry: serde_json::Value = client
        .query_one(
            "SELECT fraiseql.error_entry(404::smallint, 'NotFound', 'No such order', \
             '{\"id\": 7}'::jsonb) AS e",
            &[],
        )
        .await
        .unwrap()
        .get("e");
    assert_eq!(
        entry,
        serde_json::json!({
            "code": 404, "identifier": "not_found", "message": "No such order",
            "details": {"id": 7}
        }),
        "an entry carries code, identifier, message and details"
    );

    for nothing in ["--", "", "   ", "404"] {
        let refused = client
            .query_one("SELECT fraiseql.error_entry(1::smallint, $1, 'msg')", &[&nothing])
            .await;
        assert!(refused.is_err(), "{nothing:?} normalises to no valid key and must raise");
    }
    client.batch_execute("ROLLBACK").await.unwrap();
}

/// #1425: `fraiseql.mutation_err_entries` is `mutation_err` whose `error_detail` is the
/// `{"errors": [...]}` the given entries make.
#[tokio::test]
async fn mutation_err_entries_wraps_its_entries_as_errors() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1425 mutation_err_entries test: DATABASE_URL not set");
        return;
    };
    let client = helpers_in_rollback(&url).await;

    let row = client
        .query_one(
            "SELECT succeeded, error_class, message, error_detail FROM \
             fraiseql.mutation_err_entries('validation', 'Invalid order', \
               fraiseql.error_entry(422::smallint, 'Order line_not_found', 'No line'), \
               fraiseql.error_entry(422::smallint, 'quantityTooLow', 'Too low'))",
            &[],
        )
        .await
        .unwrap();
    let succeeded: bool = row.get("succeeded");
    let class: String = row.get("error_class");
    let detail: serde_json::Value = row.get("error_detail");
    assert!(!succeeded, "an error response");
    assert_eq!(class, "validation");
    assert_eq!(
        detail,
        serde_json::json!({"errors": [
            {"code": 422, "identifier": "order_line_not_found", "message": "No line"},
            {"code": 422, "identifier": "quantity_too_low", "message": "Too low"},
        ]})
    );
    client.batch_execute("ROLLBACK").await.unwrap();
}

/// The helper library 2.3.0 shipped, byte for byte: 13-column builders.
const HELPERS_2_3_0: &str = include_str!("fixtures/mutation_response_helpers_2_3_0.sql");

/// A 2.3.0 install, in the caller's transaction: the shared `fraiseql` schema may already
/// hold the current library (a sibling test installs it), whose 14-column forms 2.3.0 does not
/// have, so every builder is dropped before 2.3.0 is installed.
const INSTALL_2_3_0: &str = "DO $$ DECLARE f regprocedure; BEGIN FOR f IN SELECT p.oid::regprocedure \
     FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = 'fraiseql' \
     AND p.proname IN ('mutation_ok', 'mutation_err', 'mutation_err_entries', \
     'mutation_ok_result', 'mutation_err_result', 'mutation_err_entries_result') LOOP \
     EXECUTE format('DROP FUNCTION %s', f); END LOOP; END $$;";

/// #1397: helpers 2.4.0 are additive over 2.3.0. A mutation function written against 2.3.0,
/// returning its 13-column `mutation_response` through `mutation_ok`, runs unchanged after
/// the upgrade, with no `ALTER TYPE`; each 13-column builder is still one function returning
/// 13 columns, and the 14-column forms are new. Rolled back.
#[tokio::test]
async fn the_helpers_upgrade_a_2_3_0_install_without_touching_its_functions() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping #1397 upgrade test: DATABASE_URL not set");
        return;
    };
    let (mut client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let tx = client.transaction().await.unwrap();
    tx.batch_execute(INSTALL_2_3_0).await.unwrap();
    tx.batch_execute(HELPERS_2_3_0).await.unwrap();
    tx.batch_execute(
        "CREATE SCHEMA p1397_up;
         CREATE TYPE p1397_up.mutation_response AS (succeeded boolean, state_changed boolean, \
         error_class text, status_detail text, http_status smallint, message text, entity_id \
         uuid, entity_type text, entity jsonb, updated_fields text[], cascade jsonb, \
         error_detail jsonb, metadata jsonb);
         CREATE FUNCTION p1397_up.fn_create(p jsonb) RETURNS SETOF p1397_up.mutation_response \
         LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT * FROM fraiseql.mutation_ok(p, \
         p_entity_type => 'Order'); END $$;
         CREATE FUNCTION p1397_up.fn_fail(p jsonb) RETURNS SETOF p1397_up.mutation_response \
         LANGUAGE plpgsql AS $$ BEGIN RETURN QUERY SELECT * FROM \
         fraiseql.mutation_err_entries('validation', 'bad', \
         fraiseql.error_entry(422::smallint, 'x', 'y')); END $$;",
    )
    .await
    .unwrap();

    tx.batch_execute(include_str!("../sql/helpers/mutation_response.sql"))
        .await
        .unwrap();

    let row = tx
        .query_one("SELECT succeeded, entity FROM p1397_up.fn_create('{\"id\": 7}'::jsonb)", &[])
        .await
        .expect("a 2.3.0 function runs on 2.4.0 with its type untouched");
    assert!(row.get::<_, bool>(0));
    assert_eq!(row.get::<_, serde_json::Value>(1), serde_json::json!({ "id": 7 }));
    let failed: bool = tx
        .query_one("SELECT succeeded FROM p1397_up.fn_fail('{}'::jsonb)", &[])
        .await
        .expect("the error builders too")
        .get(0);
    assert!(!failed);

    // (builder, overloads, columns it returns)
    let shapes: Vec<(String, i64, i32)> = tx
        .query(
            "SELECT p.proname::text, count(*), max(cardinality(p.proallargtypes) \
             - p.pronargs)::int FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = 'fraiseql' AND p.proname LIKE 'mutation\\_%' GROUP BY 1 ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        shapes,
        [
            ("mutation_err", 1, 13),
            ("mutation_err_entries", 1, 13),
            ("mutation_err_entries_result", 1, 14),
            ("mutation_err_result", 1, 14),
            ("mutation_ok", 1, 13),
            ("mutation_ok_result", 1, 14),
        ]
        .map(|(n, c, k)| (n.to_string(), c, k))
        .to_vec(),
        "the 13-column builders unchanged, one overload each; the 14-column forms added"
    );
    let version: String =
        tx.query_one("SELECT fraiseql.library_version()", &[]).await.unwrap().get(0);
    assert_eq!(version, "2.4.0");
    tx.rollback().await.unwrap();
}

/// #1397: the 14-column forms build the same row as their 13-column builder, plus `result`:
/// `p_result` on success, NULL on an error. A function that declares `result jsonb` in its
/// own row returns them. Rolled back.
#[tokio::test]
async fn the_fourteen_column_forms_add_result_to_their_builders_row() {
    let Some(url) = fraiseql_test_support::try_database_url() else {
        return;
    };
    let (mut client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let tx = client.transaction().await.unwrap();
    tx.batch_execute(include_str!("../sql/helpers/mutation_response.sql"))
        .await
        .unwrap();
    for (form, builder, result) in [
        (
            "fraiseql.mutation_ok_result('{\"recovered_items\": 3}'::jsonb, '{\"id\": 1}'::jsonb, \
             NULL, 'Order', TRUE, ARRAY['total'], '{\"a\": 1}'::jsonb, '{\"t\": 1}'::jsonb)",
            "fraiseql.mutation_ok('{\"id\": 1}'::jsonb, NULL, 'Order', TRUE, ARRAY['total'], \
             '{\"a\": 1}'::jsonb, '{\"t\": 1}'::jsonb)",
            Some(serde_json::json!({ "recovered_items": 3 })),
        ),
        (
            "fraiseql.mutation_err_result('conflict', 'taken', '{\"f\": 1}'::jsonb, \
             409::smallint, 'TakenError')",
            "fraiseql.mutation_err('conflict', 'taken', '{\"f\": 1}'::jsonb, 409::smallint, \
             'TakenError')",
            None,
        ),
        (
            "fraiseql.mutation_err_entries_result('validation', 'bad', \
             fraiseql.error_entry(422::smallint, 'x', 'y'))",
            "fraiseql.mutation_err_entries('validation', 'bad', \
             fraiseql.error_entry(422::smallint, 'x', 'y'))",
            None,
        ),
    ] {
        let row = tx
            .query_one(
                &format!(
                    "SELECT (SELECT to_jsonb(f) - 'result' FROM {form} f) = \
                     (SELECT to_jsonb(b) FROM {builder} b), (SELECT f.result FROM {form} f)"
                ),
                &[],
            )
            .await
            .unwrap();
        assert!(row.get::<_, bool>(0), "{form}: its builder's 13 columns, unchanged");
        assert_eq!(row.get::<_, Option<serde_json::Value>>(1), result, "{form}");
    }
    tx.rollback().await.unwrap();
}

/// A database of the test's own on the server `url` names, so turning Row-Level Security
/// on for the change-log reaches no other suite. Dropped by [`OwnDatabase::drop`], which a
/// test calls before it asserts.
struct OwnDatabase {
    admin_url: String,
    name:      String,
    url:       String,
}

impl OwnDatabase {
    async fn create(admin_url: &str, tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let name = format!("fq_setup_{tag}_{}_{nanos}", std::process::id());
        connect(admin_url)
            .await
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .await
            .unwrap();
        let authority = admin_url.find("://").unwrap() + 3;
        let path = admin_url[authority..].find('/').map_or(admin_url.len(), |s| authority + s);
        let query = admin_url[path..].find('?').map_or("", |q| &admin_url[path + q..]);
        let url = format!("{}/{name}{query}", &admin_url[..path]);
        Self {
            admin_url: admin_url.to_string(),
            name,
            url,
        }
    }

    async fn drop(self) {
        connect(&self.admin_url)
            .await
            .batch_execute(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name))
            .await
            .unwrap();
    }
}

async fn connect(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// Run `fraiseql setup` on `url` with `extra` arguments; its exit status and stderr.
fn setup(url: &str, extra: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(["setup", "--database", url])
        .args(extra)
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// The change-log's Row-Level Security as the catalog states it: whether it is on, forced,
/// and each policy's name, command, roles and expressions, in name order.
async fn change_log_rls(client: &tokio_postgres::Client) -> (bool, bool, Vec<String>) {
    let row = client
        .query_one(
            "SELECT relrowsecurity, relforcerowsecurity FROM pg_class \
             WHERE oid = 'core.tb_entity_change_log'::regclass",
            &[],
        )
        .await
        .unwrap();
    let policies = client
        .query(
            "SELECT format('%s %s %s %s %s', policyname, cmd, roles, qual, with_check) \
             FROM pg_policies WHERE schemaname = 'core' AND tablename = 'tb_entity_change_log' \
             ORDER BY policyname",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    (row.get(0), row.get(1), policies)
}

/// The rows of the change-log a role that is neither its owner nor `BYPASSRLS`, and has
/// not set `fraiseql.tenant_id`, reads, after one row is written for a tenant.
async fn rows_a_tenantless_reader_sees(client: &tokio_postgres::Client) -> i64 {
    client
        .batch_execute(
            "DO $$ BEGIN CREATE ROLE fq_setup_rls_reader NOLOGIN NOSUPERUSER NOBYPASSRLS;
               EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             GRANT USAGE ON SCHEMA core TO fq_setup_rls_reader;
             GRANT SELECT ON core.tb_entity_change_log TO fq_setup_rls_reader;
             INSERT INTO core.tb_entity_change_log
               (object_type, modification_type, object_id, object_data, tenant_id)
             VALUES ('Post', 'INSERT', gen_random_uuid(), '{}'::jsonb, gen_random_uuid());",
        )
        .await
        .unwrap();
    let all: i64 = client
        .query_one("SELECT count(*) FROM core.tb_entity_change_log", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(all, 1, "the owner reads the row it wrote");
    client.batch_execute("SET ROLE fq_setup_rls_reader").await.unwrap();
    let seen: i64 = client
        .query_one("SELECT count(*) FROM core.tb_entity_change_log", &[])
        .await
        .unwrap()
        .get(0);
    client.batch_execute("RESET ROLE").await.unwrap();
    seen
}

/// `--change-log-rls` turns Row-Level Security on for the change-log, with its read and
/// write policies, and a reader without the tenant setting reads none of its rows.
#[tokio::test]
async fn setup_with_change_log_rls_turns_it_on() {
    let Some(admin_url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping setup --change-log-rls test: DATABASE_URL not set");
        return;
    };
    let db = OwnDatabase::create(&admin_url, "rls_on").await;
    let (ok, stderr) = setup(&db.url, &["--change-log-rls"]);
    let (rls, seen) = if ok {
        let client = connect(&db.url).await;
        (
            Some(change_log_rls(&client).await),
            Some(rows_a_tenantless_reader_sees(&client).await),
        )
    } else {
        (None, None)
    };
    db.drop().await;

    assert!(ok, "fraiseql setup --change-log-rls must succeed:\n{stderr}");
    let (enabled, forced, policies) = rls.unwrap();
    assert!(enabled, "Row-Level Security must be on for core.tb_entity_change_log");
    assert!(!forced, "it is enabled, not forced: the owner and BYPASSRLS roles read all");
    let names: Vec<&str> = policies.iter().map(|p| p.split(' ').next().unwrap()).collect();
    assert_eq!(names, ["p_change_log_insert", "p_change_log_tenant_read"], "{policies:#?}");
    assert_eq!(seen, Some(0), "a reader without fraiseql.tenant_id reads no row");
}

/// Running `setup --change-log-rls` again leaves the change-log's security as it was.
#[tokio::test]
async fn setup_with_change_log_rls_twice_changes_nothing() {
    let Some(admin_url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping setup --change-log-rls test: DATABASE_URL not set");
        return;
    };
    let db = OwnDatabase::create(&admin_url, "rls_twice").await;
    let first = setup(&db.url, &["--change-log-rls"]);
    let after_first = if first.0 {
        Some(change_log_rls(&connect(&db.url).await).await)
    } else {
        None
    };
    let second = setup(&db.url, &["--change-log-rls"]);
    let after_second = if second.0 {
        Some(change_log_rls(&connect(&db.url).await).await)
    } else {
        None
    };
    db.drop().await;

    assert!(first.0, "the first run must succeed:\n{}", first.1);
    assert!(second.0, "the second run must succeed:\n{}", second.1);
    assert!(after_first.as_ref().unwrap().0, "the first run turns Row-Level Security on");
    assert_eq!(after_second, after_first, "the second run changes nothing");
}

/// Without `--change-log-rls`, setup leaves Row-Level Security off on the change-log.
#[tokio::test]
async fn setup_without_change_log_rls_leaves_it_off() {
    let Some(admin_url) = fraiseql_test_support::try_database_url() else {
        eprintln!("skipping setup --change-log-rls test: DATABASE_URL not set");
        return;
    };
    let db = OwnDatabase::create(&admin_url, "rls_off").await;
    let (ok, stderr) = setup(&db.url, &[]);
    let rls = if ok {
        Some(change_log_rls(&connect(&db.url).await).await)
    } else {
        None
    };
    db.drop().await;

    assert!(ok, "fraiseql setup must succeed:\n{stderr}");
    let (enabled, _, policies) = rls.unwrap();
    assert!(!enabled, "setup alone must leave Row-Level Security off");
    assert!(policies.is_empty(), "setup alone installs no policy: {policies:#?}");
}
