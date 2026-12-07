//! #384 — `compile --database` must be a drift linter that can FAIL.
//!
//! The view-composition linter (L1 relation existence, L2 column shape, L3
//! JSONB key sampling) and the mutation→function contract check have existed
//! since `d3e2f188a`/`829e66db9`, but every finding was advisory: `warn!` +
//! exit 0, with the compiled artifact written as if the schema were clean.
//! That is the #818/#820/#821 "validator that cannot fail" class.
//!
//! This suite pins the failure semantics against a real database:
//!
//! - error-severity drift (missing relation, required field's JSONB key absent from every sampled
//!   row, missing backing function) fails the compile with a non-zero exit and writes NO artifact;
//! - a clean schema↔database pair compiles green (the linter does not cry wolf);
//! - `--allow-drift` restores the advisory behaviour, loudly;
//! - warn-severity drift (a nullable field's key absent from samples) never fails the compile;
//! - `doctor --against-db --json` reports the same view drift as structured `Fail` checks, so CI
//!   can consume the report (acceptance: JSON output mode).
//!
//! Self-skips when no `DATABASE_URL` is set.
//!
//! **Execution engine:** `PostgreSQL`
//! **Infrastructure:** `DATABASE_URL`

#![cfg(feature = "test-postgres")]
#![allow(clippy::unwrap_used, clippy::print_stderr, clippy::panic)]
// Reason: test code — panics and skip diagnostics are acceptable
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use std::{io::Write, process::Command};

use serde_json::json;
use tempfile::{Builder, NamedTempFile, TempDir};
use tokio_postgres::NoTls;

/// Connect to the rig database, or `None` (skip) when unavailable.
async fn client() -> Option<tokio_postgres::Client> {
    let url = fraiseql_test_support::try_database_url()?;
    match tokio_postgres::connect(&url, NoTls).await {
        Ok((client, conn)) => {
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Some(client)
        },
        Err(e) => {
            eprintln!("skipping #384 drift test: cannot connect ({e})");
            None
        },
    }
}

/// (Re-)create a one-row jsonb view named `view` whose `data` column holds
/// `payload`. Views are cheap and self-contained — no backing table needed.
async fn create_jsonb_view(client: &tokio_postgres::Client, view: &str, payload: &str) {
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {view};
             CREATE VIEW {view} AS
             SELECT gen_random_uuid() AS id, '{payload}'::jsonb AS data;"
        ))
        .await
        .unwrap();
}

/// Write an authoring (intermediate) schema declaring one type + one query
/// against `sql_source`, with the `author` field's nullability chosen by the
/// caller. The `author` key is the drift probe: present or absent in the view.
fn schema_file(sql_source: &str, author_nullable: bool) -> NamedTempFile {
    let schema = json!({
        "types": [{
            "name": "Thing",
            "sql_source": sql_source,
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "author", "type": "String", "nullable": author_nullable}
            ]
        }],
        "queries": [{
            "name": "things",
            "return_type": "Thing",
            "returns_list": true,
            "sql_source": sql_source
        }]
    });
    write_json(&schema)
}

fn write_json(value: &serde_json::Value) -> NamedTempFile {
    let mut f = Builder::new().suffix(".json").tempfile().unwrap();
    f.write_all(serde_json::to_string_pretty(value).unwrap().as_bytes()).unwrap();
    f.flush().unwrap();
    f
}

/// Run `fraiseql-cli compile <schema> --database <url> -o <out>` plus `extra`
/// flags; returns (success, combined stdout+stderr).
fn run_compile(
    schema_path: &std::path::Path,
    url: &str,
    out: &std::path::Path,
    extra: &[&str],
) -> (bool, String) {
    let mut args = vec![
        "compile".to_string(),
        schema_path.to_str().unwrap().to_string(),
        "--database".to_string(),
        url.to_string(),
        "--skip-hash".to_string(),
        "-o".to_string(),
        out.to_str().unwrap().to_string(),
    ];
    args.extend(extra.iter().map(ToString::to_string));
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args(&args)
        .output()
        .expect("failed to run fraiseql-cli");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), combined)
}

/// A required field whose JSONB key is absent from every sampled row is
/// error-severity drift: the compile fails and no artifact is written.
#[tokio::test]
async fn drifted_required_key_fails_compile_and_writes_nothing() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    // The comment's headline shape: the type declares `author`, the view
    // carries `author_id`.
    create_jsonb_view(&client, "v_cdf384_req_drift", r#"{"author_id": "a-1"}"#).await;

    let schema = schema_file("v_cdf384_req_drift", false);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(
        !ok,
        "compile must FAIL on a required field whose JSONB key is missing from every \
         sampled row; it exited 0. log:\n{log}"
    );
    assert!(
        log.contains("author"),
        "the failure must name the drifted field `author`. log:\n{log}"
    );
    assert!(
        log.contains("v_cdf384_req_drift"),
        "the failure must name the drifted view. log:\n{log}"
    );
    assert!(
        !out.exists(),
        "a failed compile must not write the compiled artifact (watch mode relies on \
         the previous good artifact surviving a bad save)"
    );
}

/// A clean schema↔view pair compiles green — the linter does not cry wolf.
#[tokio::test]
async fn clean_schema_compiles_green() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_clean", r#"{"author": "ada", "title": "t"}"#).await;

    let schema = schema_file("v_cdf384_clean", false);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(ok, "a clean schema↔view pair must compile. log:\n{log}");
    assert!(out.exists(), "a green compile must write the artifact");
}

/// `--allow-drift` restores the advisory behaviour: exit 0, artifact written,
/// finding still reported.
#[tokio::test]
async fn allow_drift_downgrades_errors_to_advisories() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_allow", r#"{"author_id": "a-1"}"#).await;

    let schema = schema_file("v_cdf384_allow", false);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &["--allow-drift"]);
    assert!(ok, "--allow-drift must let the compile through. log:\n{log}");
    assert!(out.exists(), "--allow-drift must write the artifact");
    assert!(
        log.contains("author"),
        "--allow-drift must still report the drift, not swallow it. log:\n{log}"
    );
}

/// A `sql_source` that resolves to no relation is error-severity drift.
#[tokio::test]
async fn missing_relation_fails_compile() {
    let Some(_client) = client().await else {
        return;
    };
    let url = fraiseql_test_support::try_database_url().unwrap();

    let schema = schema_file("v_cdf384_absent", false);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(!ok, "compile must FAIL when sql_source resolves to no relation. log:\n{log}");
    assert!(
        log.contains("v_cdf384_absent"),
        "the failure must name the missing relation. log:\n{log}"
    );
    assert!(!out.exists(), "a failed compile must not write the artifact");
}

/// A NULLABLE field whose key is absent from samples is a warning, not an
/// error — optional fields may legitimately be unset in every sampled row.
#[tokio::test]
async fn nullable_field_absent_key_warns_but_compiles() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_nullable", r#"{"title": "t"}"#).await;

    let schema = schema_file("v_cdf384_nullable", true);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(
        ok,
        "a nullable field's absent key is advisory; the compile must pass. log:\n{log}"
    );
    assert!(out.exists(), "warn-severity drift must still write the artifact");
}

/// A mutation whose backing function does not exist is error-severity contract
/// drift (comment category 3) and fails the compile.
#[tokio::test]
async fn mutation_with_no_backing_function_fails_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_mut", r#"{"author": "ada"}"#).await;

    let schema = json!({
        "types": [{
            "name": "Thing",
            "sql_source": "v_cdf384_mut",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "author", "type": "String", "nullable": false}
            ]
        }],
        "queries": [{
            "name": "things",
            "return_type": "Thing",
            "returns_list": true,
            "sql_source": "v_cdf384_mut"
        }],
        "mutations": [{
            "name": "createThing",
            "return_type": "Thing",
            "sql_source": "fn_cdf384_absent",
            "operation": "INSERT",
            "arguments": [{"name": "author", "type": "String", "nullable": false}]
        }]
    });
    let schema = write_json(&schema);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(
        !ok,
        "compile must FAIL when a declared mutation has no backing function. log:\n{log}"
    );
    assert!(
        log.contains("fn_cdf384_absent"),
        "the failure must name the missing function. log:\n{log}"
    );
    assert!(!out.exists(), "a failed compile must not write the artifact");
}

/// `doctor --against-db --json` reports view drift as structured `Fail`
/// checks and exits non-zero — the CI-consumable form of the same linter.
#[tokio::test]
async fn doctor_reports_view_drift_as_structured_fail() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_doctor", r#"{"author_id": "a-1"}"#).await;

    // Produce a compiled artifact for doctor via --allow-drift (doctor consumes
    // compiled schemas, and this one is deliberately drifted).
    let schema = schema_file("v_cdf384_doctor", false);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let (ok, log) = run_compile(schema.path(), &url, &out, &["--allow-drift"]);
    assert!(ok, "--allow-drift compile must succeed to feed doctor. log:\n{log}");

    let mut config = Builder::new().suffix(".toml").tempfile().unwrap();
    config.write_all(b"[server]\nhost = \"0.0.0.0\"\nport = 8000\n").unwrap();
    config.flush().unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "doctor",
            "--config",
            config.path().to_str().unwrap(),
            "--schema",
            out.to_str().unwrap(),
            "--against-db",
            &url,
            "--json",
        ])
        .output()
        .expect("failed to run fraiseql-cli doctor");

    assert!(
        !output.status.success(),
        "doctor must exit non-zero on view drift. stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json_start = stdout.find('[').expect("doctor --json must print a JSON array");
    let checks: serde_json::Value = serde_json::from_str(stdout[json_start..].trim())
        .expect("doctor --json must be valid JSON");
    let drift_fail = checks.as_array().unwrap().iter().any(|c| {
        c["status"] == "fail"
            && c["detail"].as_str().unwrap_or_default().contains("v_cdf384_doctor")
    });
    assert!(
        drift_fail,
        "doctor --json must contain a Fail check naming the drifted view. got:\n{checks:#}"
    );
}

/// #384 category 2 e2e: a real plpgsql function that extracts one payload key
/// but not another declared input field. Warn-severity: the compile passes and
/// the log names the dropped field.
#[tokio::test]
async fn unreferenced_input_field_warns_but_compiles() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf384_payload", r#"{"author": "ada"}"#).await;
    client
        .batch_execute(
            "DROP FUNCTION IF EXISTS fn_cdf384_update(jsonb);
             CREATE FUNCTION fn_cdf384_update(payload jsonb)
             RETURNS TABLE(succeeded boolean, state_changed boolean, message text)
             LANGUAGE plpgsql AS $$
             BEGIN
               RETURN QUERY SELECT true, true, payload->>'author';
             END $$;",
        )
        .await
        .unwrap();

    let schema = json!({
        "types": [{
            "name": "Thing",
            "sql_source": "v_cdf384_payload",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "author", "type": "String", "nullable": false}
            ]
        }],
        "input_types": [{
            "name": "UpdateThingInput",
            "fields": [
                {"name": "author", "type": "String", "nullable": true},
                {"name": "ownerId", "type": "String", "nullable": true}
            ]
        }],
        "queries": [{
            "name": "things",
            "return_type": "Thing",
            "returns_list": true,
            "sql_source": "v_cdf384_payload"
        }],
        "mutations": [{
            "name": "updateThing",
            "return_type": "Thing",
            "sql_source": "fn_cdf384_update",
            "operation": "UPDATE",
            "arguments": [{"name": "input", "type": "UpdateThingInput", "nullable": false}]
        }]
    });
    let schema = write_json(&schema);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");

    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(
        ok,
        "an unreferenced input field is warn-grade — the compile must pass. log:\n{log}"
    );
    assert!(
        log.contains("ownerId") || log.contains("owner_id"),
        "the log must name the silently-dropped input field. log:\n{log}"
    );
    assert!(
        !log.contains("input field `author`"),
        "the extracted field `author` must not be flagged. log:\n{log}"
    );
}

/// The `DATABASE_URL` rewritten in libpq `key=value` form — the same database.
fn libpq_form(url: &str) -> String {
    let config: tokio_postgres::Config = url.parse().unwrap();
    let mut parts = Vec::new();
    if let Some(tokio_postgres::config::Host::Tcp(host)) = config.get_hosts().first() {
        parts.push(format!("host={host}"));
    }
    if let Some(port) = config.get_ports().first() {
        parts.push(format!("port={port}"));
    }
    if let Some(user) = config.get_user() {
        parts.push(format!("user={user}"));
    }
    if let Some(password) = config.get_password() {
        parts.push(format!("password={}", String::from_utf8_lossy(password)));
    }
    if let Some(dbname) = config.get_dbname() {
        parts.push(format!("dbname={dbname}"));
    }
    parts.join(" ")
}

/// #1403: the mutation-contract check runs for a libpq `key=value` connection
/// string exactly as for a `postgresql://` URL.
///
/// The function takes the payload only, while the mutation injects `tenant_id`:
/// an arity the call cannot satisfy. The URL form is the control; the libpq form
/// used to run the drift check, then skip the contract check behind a
/// `starts_with("postgres")` test and report success.
#[tokio::test]
async fn the_mutation_contract_is_checked_for_a_libpq_connection_string() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf1403", r#"{"author": "ada"}"#).await;
    client
        .batch_execute(
            "DROP FUNCTION IF EXISTS fn_cdf1403_update(jsonb);
             CREATE FUNCTION fn_cdf1403_update(payload jsonb)
             RETURNS TABLE(succeeded boolean, state_changed boolean, message text)
             LANGUAGE sql AS $$ SELECT true, true, payload->>'author' $$;",
        )
        .await
        .unwrap();

    let schema = json!({
        "types": [{
            "name": "Thing",
            "sql_source": "v_cdf1403",
            "fields": [
                {"name": "id", "type": "ID", "nullable": false},
                {"name": "author", "type": "String", "nullable": false}
            ]
        }],
        "input_types": [{
            "name": "UpdateThingInput",
            "fields": [{"name": "author", "type": "String", "nullable": true}]
        }],
        "queries": [{
            "name": "things",
            "return_type": "Thing",
            "returns_list": true,
            "sql_source": "v_cdf1403"
        }],
        "mutations": [{
            "name": "updateThing",
            "return_type": "Thing",
            "sql_source": "fn_cdf1403_update",
            "operation": "UPDATE",
            "arguments": [{"name": "input", "type": "UpdateThingInput", "nullable": false}],
            "inject_params": {"tenant_id": "jwt:tenant_id"}
        }]
    });
    let schema = write_json(&schema);

    for (form, conn) in [
        ("postgresql:// URL", url.clone()),
        ("libpq key=value", libpq_form(&url)),
    ] {
        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join("schema.compiled.json");
        let (ok, log) = run_compile(schema.path(), &conn, &out, &[]);
        assert!(
            !ok,
            "{form}: a mutation whose function cannot take its injected argument must \
             fail the compile. log:\n{log}"
        );
        assert!(
            log.contains("mutation `updateThing` (sql_source: fn_cdf1403_update)"),
            "{form}: the failure must be the contract check's, naming the mutation and \
             its function. log:\n{log}"
        );
        assert!(!out.exists(), "{form}: a failed compile must not write the artifact");
    }
}

/// #1385: a base `[inject_defaults]` entry that the mutation functions do not take fails the
/// compile **once**, naming the default and every mutation it does not fit — not once per
/// mutation as an arity error that never mentions the config line. And a mutation passing
/// the same claim under its own parameter name gets no second argument.
#[tokio::test]
async fn an_ill_fitting_inject_default_is_named_once() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    create_jsonb_view(&client, "v_cdf1385", r#"{"author": "ada"}"#).await;
    client
        .batch_execute(
            "DROP FUNCTION IF EXISTS fn_cdf1385_a(jsonb);
             DROP FUNCTION IF EXISTS fn_cdf1385_b(jsonb);
             DROP FUNCTION IF EXISTS fn_cdf1385_c(jsonb, text);
             CREATE FUNCTION fn_cdf1385_a(payload jsonb)
             RETURNS TABLE(succeeded boolean, state_changed boolean, message text)
             LANGUAGE sql AS $$ SELECT true, true, payload->>'author' $$;
             CREATE FUNCTION fn_cdf1385_b(payload jsonb)
             RETURNS TABLE(succeeded boolean, state_changed boolean, message text)
             LANGUAGE sql AS $$ SELECT true, true, payload->>'author' $$;
             CREATE FUNCTION fn_cdf1385_c(payload jsonb, p_org text)
             RETURNS TABLE(succeeded boolean, state_changed boolean, message text)
             LANGUAGE sql AS $$ SELECT true, true, payload->>'author' $$;",
        )
        .await
        .unwrap();

    let mutation = |name: &str, function: &str| {
        json!({
            "name": name,
            "return_type": "Thing",
            "sql_source": function,
            "operation": "UPDATE",
            "arguments": [{"name": "input", "type": "ThingInput", "nullable": false}]
        })
    };
    let mut takes_org_itself = mutation("updateC", "fn_cdf1385_c");
    takes_org_itself["inject_params"] = json!({"p_org": "jwt:org_id"});
    let schema = |mutations: Vec<serde_json::Value>| {
        write_json(&json!({
            "types": [{
                "name": "Thing",
                "sql_source": "v_cdf1385",
                "fields": [
                    {"name": "id", "type": "ID", "nullable": false},
                    {"name": "author", "type": "String", "nullable": false}
                ]
            }],
            "input_types": [{
                "name": "ThingInput",
                "fields": [{"name": "author", "type": "String", "nullable": true}]
            }],
            "queries": [{
                "name": "things",
                "return_type": "Thing",
                "returns_list": true,
                "sql_source": "v_cdf1385",
                "exclude_inject_defaults": ["org_id"]
            }],
            "mutations": mutations,
            "inject_defaults": {"base": {"org_id": "jwt:org_id"}}
        }))
    };

    // Two functions that do not take the default's argument: one error naming both.
    let ill_fitting = schema(vec![
        mutation("updateA", "fn_cdf1385_a"),
        mutation("updateB", "fn_cdf1385_b"),
    ]);
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let (ok, log) = run_compile(ill_fitting.path(), &url, &out, &[]);
    assert!(!ok, "a default the functions cannot take must fail the compile. log:\n{log}");
    assert!(
        log.contains("adds `org_id` to 2 mutation(s)")
            && log.contains("`updateA`")
            && log.contains("`updateB`"),
        "the failure must name the default once, with every mutation it does not fit. \
         log:\n{log}"
    );
    assert!(
        log.contains("1 error(s)"),
        "the two arity errors must collapse into one. log:\n{log}"
    );

    // The same claim under the function's own parameter name: no second argument.
    let fitting = schema(vec![takes_org_itself]);
    let out = out_dir.path().join("fitting.compiled.json");
    let (ok, log) = run_compile(fitting.path(), &url, &out, &[]);
    assert!(
        ok,
        "a mutation already passing jwt:org_id must not receive the default again. log:\n{log}"
    );
}

/// #1382: a query whose `inject_params` key its relation cannot provide — no column of
/// that name, and no sampled `data` row carrying it — fails `compile --database`, instead
/// of compiling clean and answering every caller with an empty list. A relation that has
/// the column, or whose JSON carries the key, compiles.
#[tokio::test]
async fn an_inject_key_the_relation_cannot_provide_fails_the_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf1382_global;
             DROP VIEW IF EXISTS v_cdf1382_column;
             DROP VIEW IF EXISTS v_cdf1382_json;
             CREATE VIEW v_cdf1382_global AS
               SELECT gen_random_uuid() AS id, '{\"name\": \"widget\"}'::jsonb AS data;
             CREATE VIEW v_cdf1382_column AS
               SELECT gen_random_uuid() AS id, gen_random_uuid() AS tenant_id,
                      '{\"name\": \"widget\"}'::jsonb AS data;
             CREATE VIEW v_cdf1382_json AS
               SELECT gen_random_uuid() AS id,
                      jsonb_build_object('name', 'widget', 'tenant_id', gen_random_uuid()) AS data;",
        )
        .await
        .unwrap();

    let schema = |view: &str| {
        write_json(&json!({
            "types": [{
                "name": "Product",
                "sql_source": view,
                "fields": [
                    {"name": "id", "type": "ID", "nullable": false},
                    {"name": "name", "type": "String", "nullable": false}
                ]
            }],
            "queries": [{
                "name": "products",
                "return_type": "Product",
                "returns_list": true,
                "sql_source": view,
                "inject_params": {"tenant_id": "jwt:tenant_id"}
            }]
        }))
    };
    let out_dir = TempDir::new().unwrap();

    let global = schema("v_cdf1382_global");
    let (ok, log) = run_compile(global.path(), &url, &out_dir.path().join("g.json"), &[]);
    assert!(!ok, "an inject key nothing in the relation carries must fail. log:\n{log}");
    assert!(
        log.contains("inject_params['tenant_id'] filters `v_cdf1382_global`")
            && log.contains("none of the sampled `data` rows carries the key"),
        "the failure must name the query's parameter, the relation and why. log:\n{log}"
    );

    for view in ["v_cdf1382_column", "v_cdf1382_json"] {
        let fits = schema(view);
        let (ok, log) =
            run_compile(fits.path(), &url, &out_dir.path().join(format!("{view}.json")), &[]);
        assert!(ok, "`{view}` provides tenant_id and must compile. log:\n{log}");
    }
}

/// #1394: a camelCase argument (as the SDKs emit `customer_id`) resolves to the `snake_case`
/// column the runtime filters on, instead of missing it and falling back to a JSON key the
/// view does not carry. And an argument the relation can provide neither way fails.
#[tokio::test]
async fn a_camel_case_argument_resolves_to_its_snake_case_column() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf1394;
             CREATE VIEW v_cdf1394 AS
               SELECT gen_random_uuid() AS id, gen_random_uuid() AS customer_id,
                      '{\"id\": \"o1\", \"total\": 3}'::jsonb AS data;",
        )
        .await
        .unwrap();

    let schema = |argument: &str| {
        write_json(&json!({
            "types": [{
                "name": "Order",
                "sql_source": "v_cdf1394",
                "fields": [
                    {"name": "id", "type": "ID", "nullable": false},
                    {"name": "total", "type": "Int", "nullable": false}
                ]
            }],
            "queries": [{
                "name": "ordersByCustomer",
                "return_type": "Order",
                "returns_list": true,
                "sql_source": "v_cdf1394",
                "arguments": [{"name": argument, "type": "ID", "nullable": true}]
            }]
        }))
    };
    let out_dir = TempDir::new().unwrap();

    let out = out_dir.path().join("camel.json");
    let (ok, log) = run_compile(schema("customerId").path(), &url, &out, &[]);
    assert!(ok, "`customerId` must resolve to the `customer_id` column. log:\n{log}");
    let artifact: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let query = artifact["queries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["name"] == "ordersByCustomer")
        .unwrap();
    assert!(
        query["native_columns"].get("customerId").is_some(),
        "the argument must compile to a native-column predicate: {query}"
    );

    let (ok, log) =
        run_compile(schema("regionCode").path(), &url, &out_dir.path().join("x.json"), &[]);
    assert!(!ok, "an argument nothing in the relation carries must fail. log:\n{log}");
    assert!(
        log.contains("argument `regionCode` filters `v_cdf1394` on `region_code`"),
        "the failure must name the argument and the key the runtime reads. log:\n{log}"
    );
}

/// #1579: a query scoped by an `inject_params` column that is a native column of its view,
/// whose type publishes the key, reads the column at the root and the document key wherever
/// the document is embedded. A view whose column and key disagree fails the compile, naming
/// both; one that builds the key from the column compiles.
#[tokio::test]
async fn a_native_inject_column_must_agree_with_the_key_it_publishes() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf1579_agree; DROP VIEW IF EXISTS v_cdf1579_disagree;
             CREATE VIEW v_cdf1579_agree AS SELECT t.id, t.tenant_id, jsonb_build_object('id', \
             t.id, 'tenant_id', t.tenant_id) AS data FROM (VALUES (1, \
             '00000000-0000-0000-0000-00000000000a'::uuid)) t(id, tenant_id);
             CREATE VIEW v_cdf1579_disagree AS SELECT t.id, t.tenant_id, \
             jsonb_build_object('id', t.id, 'tenant_id', '00000000-0000-0000-0000-00000000000b') \
             AS data FROM (VALUES (1, '00000000-0000-0000-0000-00000000000a'::uuid)) \
             t(id, tenant_id);",
        )
        .await
        .unwrap();
    let schema = |view: &str| {
        write_json(&json!({
            "types": [{
                "name": "Customer",
                "sql_source": view,
                "fields": [
                    {"name": "id", "type": "Int", "nullable": false},
                    {"name": "tenant_id", "type": "UUID", "nullable": false}
                ]
            }],
            "queries": [{
                "name": "customers",
                "return_type": "Customer",
                "returns_list": true,
                "sql_source": view,
                "inject_params": {"tenant_id": "jwt:tenant_id"}
            }]
        }))
    };

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let disagreeing = schema("v_cdf1579_disagree");
    let (ok, log) = run_compile(disagreeing.path(), &url, &out, &[]);
    assert!(!ok, "a column and a key holding different values must fail the compile:\n{log}");
    assert!(
        log.contains("query `customers`: is scoped by `tenant_id`")
            && log.contains("1 of 1 sampled `v_cdf1579_disagree` rows"),
        "the failure names the query, the column and the rows:\n{log}"
    );
    assert!(!out.exists(), "a failed compile must not write the artifact");

    let agreeing = schema("v_cdf1579_agree");
    let (ok, log) = run_compile(agreeing.path(), &url, &out, &[]);
    assert!(ok, "a key built from the column compiles:\n{log}");
    let compiled: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let query = &compiled["queries"][0];
    assert!(
        query["native_columns"].get("tenant_id").is_some(),
        "the root read keeps the native column: {query}"
    );
}

/// `Order` embeds its scoped `OrderLine`s under `lines`, declared
/// `scoped_like_parent`. The nested level is filtered on each embedded line's `tenant_id`
/// key, so `compile --database` samples the embedded documents: a line without the key,
/// or with another value than its order's, fails the compile; one built from the row passes.
fn scoped_embedding_schema(order_view: &str, line_fields: usize) -> NamedTempFile {
    let mut order_fields = vec![
        json!({"name": "id", "type": "Int", "nullable": false}),
        json!({"name": "tenant_id", "type": "String", "nullable": false}),
    ];
    let lines = |name: String| json!({"name": name, "type": "[OrderLine!]", "nullable": true, "scoped_like_parent": true});
    if line_fields == 1 {
        order_fields.push(lines("lines".to_string()));
    } else {
        order_fields.extend((0..line_fields).map(|n| lines(format!("lines{n}"))));
    }
    write_json(&json!({
        "types": [
            {"name": "Order", "sql_source": order_view, "fields": order_fields},
            {
                "name": "OrderLine",
                "sql_source": "v_cdf2006_line",
                "fields": [
                    {"name": "id", "type": "Int", "nullable": false},
                    {"name": "tenant_id", "type": "String", "nullable": false}
                ]
            }
        ],
        "queries": [
            {
                "name": "orders",
                "return_type": "Order",
                "returns_list": true,
                "sql_source": order_view,
                "inject_params": {"tenant_id": "jwt:tenant_id"}
            },
            {
                "name": "orderLines",
                "return_type": "OrderLine",
                "returns_list": true,
                "sql_source": "v_cdf2006_line",
                "inject_params": {"tenant_id": "jwt:tenant_id"}
            }
        ]
    }))
}

/// An order view over one row of tenant `tenant-row-q7z`, embedding `lines`.
async fn create_order_view(client: &tokio_postgres::Client, view: &str, lines: &str) {
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {view};
             CREATE VIEW {view} AS SELECT t.id, t.tenant_id, jsonb_build_object('id', t.id, \
             'tenant_id', t.tenant_id, 'lines', '{lines}'::jsonb) AS data FROM (VALUES (1, \
             'tenant-row-q7z')) t(id, tenant_id);"
        ))
        .await
        .unwrap();
}

async fn create_line_view(client: &tokio_postgres::Client) {
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2006_line;
             CREATE VIEW v_cdf2006_line AS SELECT 1 AS id, 'tenant-row-q7z' AS tenant_id, \
             jsonb_build_object('id', 1, 'tenant_id', 'tenant-row-q7z') AS data;",
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn an_embedded_document_without_the_scope_key_fails_the_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_line_view(&client).await;
    create_order_view(&client, "v_cdf2006_missing", r#"[{"id": 1}, {"id": 2}]"#).await;

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = scoped_embedding_schema("v_cdf2006_missing", 1);
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);

    assert!(!ok, "an embedded document without the key must fail the compile:\n{log}");
    assert!(
        log.contains(
            "`Order.lines` declares `scoped_like_parent`, and 2 of 2 `OrderLine` documents"
        ) && log.contains("do not carry the key `tenant_id`"),
        "the failure names the type, the field and the key:\n{log}"
    );
    assert!(!out.exists(), "a failed compile must not write the artifact");
}

#[tokio::test]
async fn an_embedded_scope_key_other_than_its_rows_fails_the_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_line_view(&client).await;
    create_order_view(
        &client,
        "v_cdf2006_differ",
        r#"[{"id": 1, "tenant_id": "tenant-embedded-k4x"}, {"id": 2, "tenant_id": "tenant-row-q7z"}]"#,
    )
    .await;

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = scoped_embedding_schema("v_cdf2006_differ", 1);
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);

    assert!(!ok, "an embedded key other than its row's must fail the compile:\n{log}");
    assert!(
        log.contains("1 of 2 `OrderLine` documents embedded at `lines`")
            && log.contains("hold another `tenant_id` than their row's column `tenant_id`"),
        "the failure names the holding column and the embedded key:\n{log}"
    );
    // The log reaches CI: it names columns and counts, never a sampled value.
    for value in ["tenant-embedded-k4x", "tenant-row-q7z"] {
        assert!(!log.contains(value), "the log carries the sampled value `{value}`:\n{log}");
    }

    // Without `--database`, nothing is sampled: the same schema compiles.
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "compile",
            schema.path().to_str().unwrap(),
            "--skip-hash",
            "-o",
        ])
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "without --database the schema compiles: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn embedded_documents_built_from_their_row_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_line_view(&client).await;
    create_order_view(
        &client,
        "v_cdf2006_ok",
        r#"[{"id": 1, "tenant_id": "tenant-row-q7z"}, {"id": 2, "tenant_id": "tenant-row-q7z"}]"#,
    )
    .await;

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = scoped_embedding_schema("v_cdf2006_ok", 1);
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(ok, "embedded documents built from their row compile:\n{log}");
    assert!(!log.contains("scoped_like_parent"), "a correct view draws no finding:\n{log}");
}

/// An empty view proves nothing either way, and routes past the cap are named, not
/// silently skipped: both warn, neither fails.
#[tokio::test]
async fn an_empty_view_and_routes_past_the_cap_warn() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_line_view(&client).await;
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2006_empty;
             CREATE VIEW v_cdf2006_empty AS SELECT 1 AS id, 't' AS tenant_id, '{}'::jsonb AS \
             data WHERE false;",
        )
        .await
        .unwrap();

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = scoped_embedding_schema("v_cdf2006_empty", 70);
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);

    assert!(ok, "warnings do not fail the compile:\n{log}");
    assert!(
        log.contains("`v_cdf2006_empty` holds no rows, so the scope keys of the documents `Order`"),
        "the empty view is named:\n{log}"
    );
    assert!(
        log.contains(
            "`Order` reaches fields declaring `scoped_like_parent` by more routes than \
                      are sampled: 64 checked, 6 not checked"
        ),
        "the unchecked routes are counted:\n{log}"
    );
}

/// `Slot` publishes one field of each temporal scalar, read from `view`'s document; `Booking`
/// embeds a `Slot` under `slot`. The query `slotsAt` filters on `at`, a native column when the
/// view has one.
fn temporal_schema(view: &str, booking_view: &str) -> NamedTempFile {
    write_json(&json!({
        "types": [
            {
                "name": "Slot",
                "sql_source": view,
                "fields": [
                    {"name": "id", "type": "Int", "nullable": false},
                    {"name": "at", "type": "DateTime", "nullable": true},
                    {"name": "wall", "type": "LocalDateTime", "nullable": true},
                    {"name": "day", "type": "Date", "nullable": true},
                    {"name": "opens", "type": "Time", "nullable": true}
                ]
            },
            {
                "name": "Booking",
                "sql_source": booking_view,
                "fields": [
                    {"name": "id", "type": "Int", "nullable": false},
                    {"name": "slot", "type": "Slot", "nullable": true}
                ]
            }
        ],
        "queries": [
            {"name": "slots", "return_type": "Slot", "returns_list": true, "sql_source": view},
            {
                "name": "bookings",
                "return_type": "Booking",
                "returns_list": true,
                "sql_source": booking_view
            }
        ]
    }))
}

/// The parts of the temporal values the views below sample, each of which a log must not
/// carry. The compile log holds the compiler's tracing lines, whose timestamps read the wall
/// clock (`2026-11-26T13:57:42.512345Z`), so a time of day alone would match a run at that
/// second: the year is one no run reads, and the time has one fractional digit where a
/// timestamp has six, so [`carries`] can tell the two apart.
const SAMPLED: [&str; 2] = ["1987-07-01", "13:57:42.5"];

/// Whether `log` carries `value` as a value, not as the start of a longer number: a tracing
/// timestamp's `13:57:42.512345` continues a sampled `13:57:42.5` with digits.
fn carries(log: &str, value: &str) -> bool {
    log.match_indices(value)
        .any(|(at, _)| !log[at + value.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// A tracing timestamp at the sampled time of day is not a sampled value; the value itself,
/// however it is quoted, is.
#[test]
fn a_timestamp_at_the_sampled_time_is_not_a_sampled_value() {
    let traced = "2026-11-26T13:57:42.512345Z  WARN fraiseql_cli: query `slots`: 1 of 1";
    assert!(!SAMPLED.iter().any(|value| carries(traced, value)), "{traced}");
    for printed in [
        "`13:57:42.5`",
        "\"1987-07-01T13:57:42.5+00:00\"",
        "13:57:42.5+00",
        "at 13:57:42.5",
    ] {
        assert!(carries(printed, "13:57:42.5"), "{printed}");
    }
    assert!(carries("day 1987-07-01", "1987-07-01"));
}

/// A view whose document writes each temporal key from a column of the given types, in
/// that order: `at`, `wall`, `day`, `opens`.
async fn create_temporal_view(client: &tokio_postgres::Client, view: &str, types: [&str; 4]) {
    let [at, wall, day, opens] = types;
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {view} CASCADE;
             CREATE VIEW {view} AS SELECT 1 AS id, jsonb_build_object('id', 1, \
             'at', '1987-07-01 13:57:42.5+00'::{at}, 'wall', '1987-07-01 13:57:42.5'::{wall}, \
             'day', '1987-07-01'::{day}, 'opens', '13:57:42.5'::{opens}) AS data;"
        ))
        .await
        .unwrap();
}

/// A booking view embedding, under `slot`, the document `slot_view` serves.
async fn create_booking_view(client: &tokio_postgres::Client, view: &str, slot_view: &str) {
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {view};
             CREATE VIEW {view} AS SELECT s.id, jsonb_build_object('id', s.id, 'slot', s.data) \
             AS data FROM {slot_view} s;"
        ))
        .await
        .unwrap();
}

const RIGHT_TYPES: [&str; 4] = ["timestamptz", "timestamp", "date", "time"];

/// A view writing each temporal key from a column of its scalar's type compiles, with no
/// finding on any temporal field.
#[tokio::test]
async fn temporal_keys_written_from_their_own_column_types_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_temporal_view(&client, "v_cdf2176_right", RIGHT_TYPES).await;
    create_booking_view(&client, "v_cdf2176_right_booking", "v_cdf2176_right").await;

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = temporal_schema("v_cdf2176_right", "v_cdf2176_right_booking");
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(ok, "temporal keys in their scalars' formats compile:\n{log}");
    assert!(!log.contains("Slot.at"), "a correct view draws no temporal finding:\n{log}");
}

/// `to_jsonb` of a `timestamp` writes no offset, so a `DateTime` read from it is served
/// offset-less; likewise a `timestamptz` under a `LocalDateTime` carries one, a `timestamp`
/// under a `Date` is a date-time, and a `timetz` under a `Time` carries an offset. Each fails
/// the compile, naming the field, its scalar and the count, never a sampled value; the same
/// documents embedded in another view fail it too.
#[tokio::test]
async fn a_temporal_key_outside_its_scalars_format_fails_the_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    for (field, scalar, types) in [
        ("at", "DateTime", ["timestamp", "timestamp", "date", "time"]),
        ("wall", "LocalDateTime", ["timestamptz", "timestamptz", "date", "time"]),
        ("day", "Date", ["timestamptz", "timestamp", "timestamp", "time"]),
        ("opens", "Time", ["timestamptz", "timestamp", "date", "timetz"]),
    ] {
        let view = format!("v_cdf2176_wrong_{field}");
        let booking = format!("v_cdf2176_wrong_{field}_booking");
        create_temporal_view(&client, &view, types).await;
        create_booking_view(&client, &booking, &view).await;

        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join("schema.compiled.json");
        let (ok, log) = run_compile(temporal_schema(&view, &booking).path(), &url, &out, &[]);

        assert!(!ok, "`Slot.{field}` served outside the {scalar} format must fail:\n{log}");
        assert!(
            log.contains(&format!(
                "query `slots`: 1 of 1 sampled `{view}` documents hold `Slot.{field}` \
                 outside the {scalar} format"
            )),
            "the failure names the view, the field, its scalar and the count:\n{log}"
        );
        assert!(
            log.contains(&format!(
                "query `bookings`: 1 of 1 `Slot` documents embedded at `slot` in sampled \
                 `{booking}` rows hold `Slot.{field}` outside the {scalar} format"
            )),
            "an embedded document is held to the same format:\n{log}"
        );
        for value in SAMPLED {
            assert!(!carries(&log, value), "the log carries a sampled value `{value}`:\n{log}");
        }
        assert!(!out.exists(), "a failed compile must not write the artifact");
    }
}

/// An empty view proves nothing about its temporal keys: it warns and compiles.
#[tokio::test]
async fn an_empty_view_leaves_its_temporal_keys_unchecked_and_warns() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_temporal_view(&client, "v_cdf2176_full", RIGHT_TYPES).await;
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2176_empty_booking;
             CREATE VIEW v_cdf2176_empty_booking AS SELECT 1 AS id, '{}'::jsonb AS data \
             WHERE false;",
        )
        .await
        .unwrap();

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let schema = temporal_schema("v_cdf2176_full", "v_cdf2176_empty_booking");
    let (ok, log) = run_compile(schema.path(), &url, &out, &[]);
    assert!(ok, "an empty view warns, it does not fail:\n{log}");
    assert!(
        log.contains(
            "query `bookings`: `v_cdf2176_empty_booking` holds no rows, so the formats of its \
             temporal fields are unchecked"
        ),
        "the empty view is named:\n{log}"
    );
}

/// An argument filtering a native column binds its value with the column's type: a
/// `DateTime` over a `timestamp` column drops the offset the argument carries, and the other
/// scalars likewise compare against a column of another meaning. Each fails the compile,
/// naming the argument and both types; the matching column type compiles.
#[tokio::test]
async fn a_temporal_argument_over_a_column_of_another_type_fails_the_compile() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();

    for (scalar, right, wrong) in [
        ("DateTime", "timestamptz", "timestamp"),
        ("LocalDateTime", "timestamp", "timestamptz"),
        ("Date", "date", "timestamp"),
        ("Time", "time", "timetz"),
    ] {
        let schema = |view: &str| {
            write_json(&json!({
                "types": [{
                    "name": "Slot",
                    "sql_source": view,
                    "fields": [{"name": "id", "type": "Int", "nullable": false}]
                }],
                "queries": [{
                    "name": "slotsAt",
                    "return_type": "Slot",
                    "returns_list": true,
                    "sql_source": view,
                    "arguments": [{"name": "at", "type": scalar, "nullable": true}]
                }]
            }))
        };
        let out_dir = TempDir::new().unwrap();
        for (column_type, compiles) in [(right, true), (wrong, false)] {
            let view = format!("v_cdf2176_arg_{}", column_type.replace(' ', "_"));
            client
                .batch_execute(&format!(
                    "DROP VIEW IF EXISTS {view};
                     CREATE VIEW {view} AS SELECT 1 AS id, NULL::{column_type} AS at, \
                     '{{\"id\": 1}}'::jsonb AS data;"
                ))
                .await
                .unwrap();
            let out = out_dir.path().join(format!("{view}.json"));
            let (ok, log) = run_compile(schema(&view).path(), &url, &out, &[]);
            assert_eq!(ok, compiles, "{scalar} over `{column_type}`:\n{log}");
            if !compiles {
                assert!(
                    log.contains(&format!(
                        "query `slotsAt`: argument `at` is a {scalar}, which a `{right}` column \
                         holds, but `{view}.at` is"
                    )),
                    "the failure names the argument, the scalar and both types:\n{log}"
                );
            }
        }
    }
}

/// A base table of stored documents, one row, every temporal text carrying an offset so the
/// casts below parse.
async fn create_cast_source(client: &tokio_postgres::Client) {
    client
        .batch_execute(
            r#"DROP TABLE IF EXISTS tb_cdf2213 CASCADE;
             CREATE TABLE tb_cdf2213 (id int PRIMARY KEY, src jsonb NOT NULL, ts timestamptz);
             INSERT INTO tb_cdf2213 VALUES (1, '{
                 "at": "1987-07-01T13:57:42.5+02:00", "path": {"at": "1987-07-01T13:57:42.5+02:00"},
                 "nested": "1987-07-01T13:57:42.5+02:00", "spelled": "1987-07-01T13:57:42.5+02:00",
                 "day": "1987-07-01", "opens": "13:57:42.5", "label": "1987-07-01T13:57:42.5+02:00"
             }', '1987-07-01T11:57:42.5Z');"#,
        )
        .await
        .unwrap();
}

/// A schema of one type, `Cast { id, at: DateTime }`, read from `view`, with gRPC enabled
/// when `grpc`.
fn cast_schema(view: &str, grpc: bool) -> NamedTempFile {
    let mut schema = json!({
        "types": [{
            "name": "Cast",
            "sql_source": view,
            "fields": [
                {"name": "id", "type": "Int", "nullable": false},
                {"name": "at", "type": "DateTime", "nullable": true}
            ]
        }],
        "queries": [{
            "name": "casts",
            "return_type": "Cast",
            "returns_list": true,
            "sql_source": view
        }]
    });
    if grpc {
        schema["grpc_config"] = json!({"enabled": true, "descriptor_path": "service.binpb"});
    }
    write_json(&schema)
}

/// The warning for `key` of `view` cast to `cast`, up to the reason.
fn cast_warning(view: &str, key: &str, cast: &str) -> String {
    format!("`{view}` reads the key `{key}` as text cast to `{cast}`")
}

/// A view reading a document key as text cast to a temporal type has reinterpreted the text
/// before the server sees it, and its output is a valid value, so no sample can tell. Each
/// shape warns, naming the view and the key, never a value, and the compile succeeds: the
/// cast is exact whenever the text carries an offset. `CAST(… AS timestamptz)` and
/// `::text::timestamptz` reach PostgreSQL's deparsed definition as `->>`'s shape.
/// `label` is no temporal field of the schema, and warns anyway: whatever reads it, the
/// database has already chosen a zone for it.
#[tokio::test]
async fn a_text_key_cast_to_a_temporal_type_warns() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_cast_source(&client).await;
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2213_doc;
             CREATE VIEW v_cdf2213_doc AS SELECT id, jsonb_build_object(
                 'id', id,
                 'at', (src->>'at')::timestamptz,
                 'path_at', (src#>>'{path,at}')::timestamptz,
                 'nested_at', (src->>'nested')::text::timestamptz,
                 'spelled_at', CAST(src->>'spelled' AS timestamptz),
                 'day', (src->>'day')::date,
                 'opens', (src->>'opens')::time,
                 'label', (src->>'label')::timestamptz
             ) AS data FROM tb_cdf2213;",
        )
        .await
        .unwrap();

    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let (ok, log) = run_compile(cast_schema("v_cdf2213_doc", false).path(), &url, &out, &[]);
    assert!(ok, "a cast is a warning, never drift:\n{log}");
    for (key, cast) in [
        ("at", "timestamp with time zone"),
        ("{path,at}", "timestamp with time zone"),
        ("nested", "timestamp with time zone"),
        ("spelled", "timestamp with time zone"),
        ("day", "date"),
        ("opens", "time without time zone"),
        ("label", "timestamp with time zone"),
    ] {
        assert!(log.contains(&cast_warning("v_cdf2213_doc", key, cast)), "`{key}`:\n{log}");
    }
    for value in SAMPLED.iter().chain(&["11:57:42.5"]) {
        assert!(!carries(&log, value), "the warning carries a stored value `{value}`:\n{log}");
    }
}

/// The row view a gRPC read selects from (`vr_<sql_source>`) is read too, when gRPC is
/// enabled, and only then. A key served from a `timestamptz` column draws nothing.
#[tokio::test]
async fn a_row_views_cast_warns_only_when_grpc_is_enabled() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_cast_source(&client).await;
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2213_typed;
             DROP VIEW IF EXISTS vr_v_cdf2213_typed;
             CREATE VIEW v_cdf2213_typed AS
                 SELECT id, jsonb_build_object('id', id, 'at', ts) AS data FROM tb_cdf2213;
             CREATE VIEW vr_v_cdf2213_typed AS
                 SELECT id, (src->>'at')::timestamptz AS at FROM tb_cdf2213;",
        )
        .await
        .unwrap();

    for grpc in [true, false] {
        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join("schema.compiled.json");
        let (ok, log) = run_compile(cast_schema("v_cdf2213_typed", grpc).path(), &url, &out, &[]);
        assert!(ok, "grpc={grpc}:\n{log}");
        let warning = cast_warning("vr_v_cdf2213_typed", "at", "timestamp with time zone");
        assert_eq!(log.contains(&warning), grpc, "the row view is read iff gRPC is on:\n{log}");
        assert!(
            !log.contains("`v_cdf2213_typed` reads"),
            "a `timestamptz` column draws nothing:\n{log}"
        );
    }
}

/// `doctor --against-db` reads the same definitions and reports the same warning.
#[tokio::test]
async fn doctor_reports_a_text_key_cast_to_a_temporal_type() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    create_cast_source(&client).await;
    client
        .batch_execute(
            "DROP VIEW IF EXISTS v_cdf2213_doctor;
             CREATE VIEW v_cdf2213_doctor AS SELECT id, jsonb_build_object(
                 'id', id, 'at', (src->>'at')::timestamptz) AS data FROM tb_cdf2213;",
        )
        .await
        .unwrap();
    let out_dir = TempDir::new().unwrap();
    let out = out_dir.path().join("schema.compiled.json");
    let (ok, log) = run_compile(cast_schema("v_cdf2213_doctor", false).path(), &url, &out, &[]);
    assert!(ok, "{log}");

    let mut config = Builder::new().suffix(".toml").tempfile().unwrap();
    config.write_all(b"[server]\nhost = \"0.0.0.0\"\nport = 8000\n").unwrap();
    config.flush().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "doctor",
            "--config",
            config.path().to_str().unwrap(),
            "--schema",
            out.to_str().unwrap(),
            "--against-db",
            &url,
            "--json",
        ])
        .output()
        .expect("failed to run fraiseql-cli doctor");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&cast_warning("v_cdf2213_doctor", "at", "timestamp with time zone")),
        "doctor names the view and the key. stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A ledger schema whose `total`, and the `qty` of the `line` its document embeds, are
/// declared `field_type`, over `view`.
fn ledger_schema(view: &str, field_type: &str) -> NamedTempFile {
    write_json(&json!({
        "types": [
            {
                "name": "Line",
                "sql_source": view,
                "fields": [{"name": "qty", "type": field_type, "nullable": true}]
            },
            {
                "name": "Ledger",
                "sql_source": view,
                "fields": [
                    {"name": "id", "type": "Int", "nullable": false},
                    {"name": "total", "type": field_type, "nullable": true},
                    {"name": "line", "type": "Line", "nullable": true}
                ]
            }
        ],
        "queries": [
            {"name": "ledgers", "return_type": "Ledger", "returns_list": true, "sql_source": view}
        ]
    }))
}

/// A view of two ledgers whose `total` and embedded `line.qty` are `totals` and `qtys`.
async fn create_ledger_view(
    client: &tokio_postgres::Client,
    view: &str,
    totals: [i64; 2],
    qtys: [i64; 2],
) {
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {view};
             CREATE VIEW {view} AS SELECT id, jsonb_build_object('id', id, 'total', total, \
             'line', jsonb_build_object('qty', qty)) AS data FROM (VALUES \
             (1, {}::bigint, {}::bigint), (2, {}::bigint, {}::bigint)) AS t(id, total, qty);",
            totals[0], qtys[0], totals[1], qtys[1]
        ))
        .await
        .unwrap();
}

/// An `Int` is a signed 32-bit integer, and a response refuses a stored value outside it as
/// a field error. Sampled documents holding one, at the root or embedded, warn and name
/// `BigInt`, counting documents and never quoting a value; the compile still succeeds.
/// Values within the range draw no finding, nor do the same values under `BigInt`.
#[tokio::test]
async fn an_int_holding_values_past_32_bits_warns_naming_big_int() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    let out_dir = TempDir::new().unwrap();

    let wide = "v_cdf2175_wide_ledger";
    create_ledger_view(&client, wide, [9_007_199_254_740_993, 7], [3_000_000_000, -3_000_000_000])
        .await;
    let out = out_dir.path().join("wide.json");
    let (ok, log) = run_compile(ledger_schema(wide, "Int").path(), &url, &out, &[]);
    assert!(ok, "an Int past 32 bits warns, it does not fail:\n{log}");
    assert!(
        log.contains(&format!(
            "query `ledgers`: 1 of 2 sampled `{wide}` documents hold `Ledger.total` outside \
             the signed 32-bit range of an `Int`"
        )),
        "the warning names the field and the count:\n{log}"
    );
    assert!(
        log.contains(&format!(
            "query `ledgers`: 2 of 2 `Line` documents embedded at `line` in sampled `{wide}` \
             rows hold `Line.qty` outside the signed 32-bit range of an `Int`"
        )),
        "an embedded document is held to the same range:\n{log}"
    );
    assert!(log.contains("Declare it `BigInt`"), "the warning names the scalar:\n{log}");
    assert!(!log.contains("9007199254740993"), "the log carries a sampled value:\n{log}");

    let out = out_dir.path().join("wide-big-int.json");
    let (ok, log) = run_compile(ledger_schema(wide, "BigInt").path(), &url, &out, &[]);
    assert!(ok, "{log}");
    assert!(!log.contains("signed 32-bit range"), "a BigInt holds them:\n{log}");

    let narrow = "v_cdf2175_narrow_ledger";
    create_ledger_view(&client, narrow, [2_147_483_647, -2_147_483_648], [1, 2]).await;
    let out = out_dir.path().join("narrow.json");
    let (ok, log) = run_compile(ledger_schema(narrow, "Int").path(), &url, &out, &[]);
    assert!(ok, "{log}");
    assert!(!log.contains("signed 32-bit range"), "values within it draw nothing:\n{log}");

    // An empty view proves nothing, and an `Int` alone names no temporal format unchecked.
    let empty = "v_cdf2175_empty_ledger";
    client
        .batch_execute(&format!(
            "DROP VIEW IF EXISTS {empty};
             CREATE VIEW {empty} AS SELECT 1 AS id, '{{}}'::jsonb AS data WHERE false;"
        ))
        .await
        .unwrap();
    let out = out_dir.path().join("empty.json");
    let (ok, log) = run_compile(ledger_schema(empty, "Int").path(), &url, &out, &[]);
    assert!(ok, "{log}");
    assert!(!log.contains("unchecked"), "an Int is no temporal format:\n{log}");
}

/// An `Int` argument filtering a `bigint` column cannot be passed a value past 32 bits: it
/// warns, naming the argument, the column and `BigInt`, and the compile succeeds. A `BigInt`
/// argument, and an `Int` over an `integer` column, draw no finding.
#[tokio::test]
async fn an_int_argument_over_a_bigint_column_warns_naming_big_int() {
    let Some(client) = client().await else { return };
    let url = fraiseql_test_support::try_database_url().unwrap();
    let out_dir = TempDir::new().unwrap();
    let schema = |view: &str, arg_type: &str| {
        write_json(&json!({
            "types": [{
                "name": "Account",
                "sql_source": view,
                "fields": [{"name": "id", "type": "Int", "nullable": false}]
            }],
            "queries": [{
                "name": "accounts",
                "return_type": "Account",
                "returns_list": true,
                "sql_source": view,
                "arguments": [{"name": "account", "type": arg_type, "nullable": true}]
            }]
        }))
    };
    for (column_type, arg_type, warns) in [
        ("bigint", "Int", true),
        ("bigint", "BigInt", false),
        ("integer", "Int", false),
    ] {
        let view = format!("v_cdf2175_account_{column_type}");
        client
            .batch_execute(&format!(
                "DROP VIEW IF EXISTS {view};
                 CREATE VIEW {view} AS SELECT 1 AS id, 1::{column_type} AS account, \
                 '{{\"id\": 1}}'::jsonb AS data;"
            ))
            .await
            .unwrap();
        let out = out_dir.path().join(format!("{view}-{arg_type}.json"));
        let (ok, log) = run_compile(schema(&view, arg_type).path(), &url, &out, &[]);
        assert!(ok, "{arg_type} over `{column_type}` compiles:\n{log}");
        let finding = "query `accounts`: argument `account` is an `Int`, a signed 32-bit integer";
        assert_eq!(log.contains(finding), warns, "{arg_type} over `{column_type}`:\n{log}");
        if warns {
            assert!(
                log.contains(&format!("{finding}, but `{view}.account` is `bigint`")),
                "the warning names the column and its type:\n{log}"
            );
            assert!(log.contains("Declare it `BigInt`"), "the warning names the scalar:\n{log}");
        }
    }
}

#[path = "compile_drift_fail_pg/null_native_key.rs"]
mod null_native_key;
