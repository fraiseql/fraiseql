//! [`separation_refusals`] against a real catalog: one cell per way the engine can reach the
//! control schema, each starting from a separated pair of roles and adding that one way.
//!
//! Roles belong to the cluster, not to a database, so each cell names its own pair and drops
//! them when it is done; a pair left behind by an aborted run is dropped before it is made
//! again.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are the failure mechanism

use std::str::FromStr;

use fraiseql_test_support::boot_locks::{FreshDatabase, fresh_database};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use super::{CONTROL_SCHEMA, Check, connect_options, separation_refusals};

const PASSWORD: &str = "fq_control_schema_test";

/// A fresh database with a separated pair: `engine` and `control` are two login roles,
/// `control` owns schema `fraiseql_control`, a table, a sequence and an enum in it, and a
/// `SECURITY DEFINER` function nobody else may run.
struct Pair {
    db:      FreshDatabase,
    admin:   PgPool,
    engine:  String,
    control: String,
}

impl Pair {
    async fn new(tag: &str) -> Option<Self> {
        Self::named(tag, &format!("fq_cs_{tag}_e"), &format!("fq_cs_{tag}_c")).await
    }

    /// The pair with roles named `engine` and `control`, quoted wherever the fixture names
    /// them, so any spelling a role can have is kept as it is.
    async fn named(tag: &str, engine: &str, control: &str) -> Option<Self> {
        let db = fresh_database(&format!("cs_{tag}")).await?;
        let admin = db.pool().await;
        let (engine, control) = (engine.to_string(), control.to_string());
        for role in [&engine, &control] {
            drop_role(&admin, role).await;
            exec(
                &admin,
                &format!(
                    "CREATE ROLE \"{role}\" LOGIN PASSWORD '{PASSWORD}' NOSUPERUSER NOBYPASSRLS"
                ),
            )
            .await;
        }
        exec(
            &admin,
            &format!(
                "CREATE SCHEMA {CONTROL_SCHEMA} AUTHORIZATION \"{control}\";
                 SET ROLE \"{control}\";
                 CREATE TABLE {CONTROL_SCHEMA}.tenant (key text PRIMARY KEY, n int);
                 CREATE SEQUENCE {CONTROL_SCHEMA}.revision;
                 CREATE TYPE {CONTROL_SCHEMA}.kind AS ENUM ('a');
                 CREATE FUNCTION {CONTROL_SCHEMA}.bump() RETURNS bigint
                     LANGUAGE sql SECURITY DEFINER AS 'SELECT 1::bigint';
                 REVOKE ALL ON FUNCTION {CONTROL_SCHEMA}.bump() FROM PUBLIC;
                 RESET ROLE;"
            ),
        )
        .await;
        Some(Self {
            db,
            admin,
            engine,
            control,
        })
    }

    /// The check, run as the control role, as the server runs it.
    async fn refusals(&self) -> Vec<super::Refusal> {
        self.refusals_for(&self.engine).await
    }

    async fn refusals_for(&self, engine: &str) -> Vec<super::Refusal> {
        self.try_refusals(engine, &self.control).await.unwrap()
    }

    /// The check as the control role, naming `engine` and `control` as given.
    async fn try_refusals(
        &self,
        engine: &str,
        control: &str,
    ) -> Result<Vec<super::Refusal>, sqlx::Error> {
        let options = PgConnectOptions::from_str(&self.db.url())
            .unwrap()
            .username(&self.control)
            .password(PASSWORD);
        let pool = PgPoolOptions::new().max_connections(1).connect_with(options).await.unwrap();
        let out = separation_refusals(&pool, CONTROL_SCHEMA, engine, control).await;
        pool.close().await;
        out
    }

    /// A one-connection pool as the control role, pinned as the server pins it, or not.
    async fn control_pool(&self, pinned: bool) -> PgPool {
        let options = PgConnectOptions::from_str(&self.db.url())
            .unwrap()
            .username(&self.control)
            .password(PASSWORD);
        let options = if pinned {
            connect_options(options)
        } else {
            options
        };
        PgPoolOptions::new().max_connections(1).connect_with(options).await.unwrap()
    }

    async fn run(&self, sql: &str) {
        exec(&self.admin, &sql.replace("{e}", &self.engine).replace("{c}", &self.control)).await;
    }

    /// Drop what the roles own here, the roles (and the helper roles a cell made), then the
    /// database.
    async fn finish(self) {
        let extra = [format!("{}_su", self.engine), format!("{}_g", self.engine)];
        for role in [&self.engine, &self.control, &extra[0], &extra[1]] {
            exec(
                &self.admin,
                &format!(
                    "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '{role}') \
                     THEN EXECUTE 'DROP OWNED BY \"{role}\" CASCADE'; END IF; END $$"
                ),
            )
            .await;
        }
        for role in [&self.engine, &self.control, &extra[0], &extra[1]] {
            drop_role(&self.admin, role).await;
        }
        self.admin.close().await;
        self.db.drop().await;
    }
}

async fn exec(pool: &PgPool, sql: &str) {
    // Reason: test SQL built from names and values these cells define.
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned()))
        .execute(pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

async fn drop_role(pool: &PgPool, role: &str) {
    exec(pool, &format!("DROP ROLE IF EXISTS \"{role}\"")).await;
}

/// `refusals` holds a refusal of `check`, and none of any check outside `allowed`.
fn assert_refused(refusals: &[super::Refusal], check: Check, allowed: &[Check]) {
    assert!(
        refusals.iter().any(|r| r.check == check),
        "wanted a {check:?} refusal, got {refusals:?}"
    );
    let stray: Vec<_> = refusals
        .iter()
        .filter(|r| r.check != check && !allowed.contains(&r.check))
        .collect();
    assert!(stray.is_empty(), "refusals beyond {check:?}: {stray:?}");
}

/// One cell: build the pair, apply `sql`, and expect `check` (plus any of `allowed`).
async fn cell(tag: &str, sql: &str, check: Check, allowed: &[Check]) {
    let Some(pair) = Pair::new(tag).await else {
        return;
    };
    pair.run(sql).await;
    let refusals = pair.refusals().await;
    pair.finish().await;
    assert_refused(&refusals, check, allowed);
}

#[tokio::test]
async fn a_separated_pair_is_refused_nothing() {
    let Some(pair) = Pair::new("ok").await else {
        return;
    };
    // The fixture is not empty: the relation and function scans have something to pass.
    let objects: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                  WHERE n.nspname = $1)
              + (SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
                  WHERE n.nspname = $1 AND p.prosecdef)",
    )
    .bind(CONTROL_SCHEMA)
    .fetch_one(&pair.admin)
    .await
    .unwrap();
    let refusals = pair.refusals().await;
    pair.finish().await;
    assert!(objects >= 4, "the fixture holds a table, its index, a sequence and a function");
    assert!(refusals.is_empty(), "a separated pair was refused: {refusals:?}");
}

#[tokio::test]
async fn one_role_for_both_is_refused() {
    let Some(pair) = Pair::new("same").await else {
        return;
    };
    let control = pair.control.clone();
    let refusals = pair.refusals_for(&control).await;
    pair.finish().await;
    // The control role is, trivially, a member of itself and owner of everything.
    assert_refused(
        &refusals,
        Check::DistinctRoles,
        &[
            Check::Membership,
            Check::SchemaPrivilege,
            Check::TablePrivilege,
            Check::DefinerFunction,
        ],
    );
}

#[tokio::test]
async fn a_superuser_engine_is_refused() {
    let Some(pair) = Pair::new("su").await else {
        return;
    };
    pair.run("ALTER ROLE {e} SUPERUSER").await;
    let refusals = pair.refusals().await;
    pair.finish().await;
    // A superuser is a member of every role, so it also reaches everything the control role
    // owns; the operator reads the cause first.
    assert_refused(
        &refusals,
        Check::EnginePrivileged,
        &[
            Check::Membership,
            Check::SchemaPrivilege,
            Check::TablePrivilege,
            Check::DefinerFunction,
        ],
    );
    assert_eq!(refusals[0].check, Check::EnginePrivileged, "the cause leads: {refusals:?}");
}

#[tokio::test]
async fn an_engine_exempt_from_row_security_is_refused() {
    cell("rlsexempt", "ALTER ROLE {e} BYPASSRLS", Check::EnginePrivileged, &[]).await;
}

#[tokio::test]
async fn an_engine_that_can_set_role_to_a_superuser_is_refused() {
    cell(
        "susub",
        "DROP ROLE IF EXISTS {e}_su; CREATE ROLE {e}_su NOLOGIN SUPERUSER;
         GRANT {e}_su TO {e} WITH INHERIT FALSE",
        Check::EnginePrivileged,
        &[],
    )
    .await;
}

#[tokio::test]
async fn an_engine_in_pg_write_all_data_is_refused() {
    cell("wad", "GRANT pg_write_all_data TO {e}", Check::EnginePrivileged, &[]).await;
}

#[tokio::test]
async fn an_engine_in_pg_read_all_data_is_refused() {
    cell("rad", "GRANT pg_read_all_data TO {e}", Check::EnginePrivileged, &[]).await;
}

// The three roles `PostgreSQL` documents as able to gain superuser-level access.

#[tokio::test]
async fn an_engine_in_pg_read_server_files_is_refused() {
    cell("rsf", "GRANT pg_read_server_files TO {e}", Check::EnginePrivileged, &[]).await;
}

#[tokio::test]
async fn an_engine_in_pg_write_server_files_is_refused() {
    cell("wsf", "GRANT pg_write_server_files TO {e}", Check::EnginePrivileged, &[]).await;
}

#[tokio::test]
async fn an_engine_in_pg_execute_server_program_is_refused() {
    cell("esp", "GRANT pg_execute_server_program TO {e}", Check::EnginePrivileged, &[]).await;
}

#[tokio::test]
async fn an_engine_that_is_a_member_of_the_control_role_is_refused() {
    cell(
        "e_in_c",
        "GRANT {c} TO {e} WITH INHERIT FALSE",
        Check::Membership,
        // Through the control role, the engine reaches what the control role owns.
        &[
            Check::SchemaPrivilege,
            Check::TablePrivilege,
            Check::DefinerFunction,
        ],
    )
    .await;
}

#[tokio::test]
async fn a_control_role_that_is_a_member_of_the_engine_is_refused() {
    cell("c_in_e", "GRANT {e} TO {c}", Check::Membership, &[]).await;
}

#[tokio::test]
async fn usage_on_the_schema_is_refused() {
    cell(
        "usage",
        "GRANT USAGE ON SCHEMA fraiseql_control TO {e}",
        Check::SchemaPrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn create_on_the_schema_for_public_is_refused() {
    cell(
        "pubcreate",
        "GRANT CREATE ON SCHEMA fraiseql_control TO PUBLIC",
        Check::SchemaPrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn usage_through_a_role_the_engine_can_only_set_is_refused() {
    // `has_schema_privilege` follows inherited grants only; the engine can still SET ROLE.
    cell(
        "noinherit",
        "DROP ROLE IF EXISTS {e}_g; CREATE ROLE {e}_g NOLOGIN;
         GRANT USAGE ON SCHEMA fraiseql_control TO {e}_g;
         GRANT {e}_g TO {e} WITH INHERIT FALSE",
        Check::SchemaPrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_grant_on_a_table_is_refused() {
    cell(
        "select",
        "GRANT SELECT ON fraiseql_control.tenant TO {e}",
        Check::TablePrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_grant_on_a_column_is_refused() {
    cell(
        "column",
        "GRANT UPDATE (n) ON fraiseql_control.tenant TO {e}",
        Check::TablePrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_grant_on_a_table_to_public_is_refused() {
    cell(
        "pubins",
        "GRANT INSERT ON fraiseql_control.tenant TO PUBLIC",
        Check::TablePrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_grant_on_a_sequence_is_refused() {
    cell(
        "seq",
        "GRANT UPDATE ON SEQUENCE fraiseql_control.revision TO {e}",
        Check::TablePrivilege,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_definer_function_the_engine_may_run_is_refused() {
    // Anywhere in the database: a function created in `public` keeps PostgreSQL's default
    // EXECUTE for PUBLIC.
    cell(
        "definer",
        "GRANT CREATE ON SCHEMA public TO {c};
         SET ROLE {c}; CREATE FUNCTION public.fq_cs_definer() RETURNS int
             LANGUAGE sql SECURITY DEFINER AS 'SELECT 1'; RESET ROLE;",
        Check::DefinerFunction,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_schema_the_engine_owns_is_refused() {
    cell(
        "schemaown",
        "ALTER SCHEMA fraiseql_control OWNER TO {e}",
        Check::Ownership,
        // An owner holds every privilege on its schema.
        &[Check::SchemaPrivilege],
    )
    .await;
}

#[tokio::test]
async fn a_table_the_engine_owns_is_refused() {
    cell(
        "tableown",
        "ALTER TABLE fraiseql_control.tenant OWNER TO {e}",
        Check::Ownership,
        &[Check::TablePrivilege],
    )
    .await;
}

#[tokio::test]
async fn a_function_in_the_schema_the_engine_owns_is_refused() {
    cell(
        "fnown",
        "ALTER FUNCTION fraiseql_control.bump() OWNER TO {e}",
        Check::Ownership,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_trigger_calling_a_function_the_engine_owns_is_refused() {
    // The trigger runs as whoever writes the table, the control role, and the engine can
    // replace the function's body.
    cell(
        "trigger",
        "GRANT CREATE ON SCHEMA public TO {e};
         SET ROLE {e}; CREATE FUNCTION public.fq_cs_trg() RETURNS trigger
             LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; RESET ROLE;
         CREATE TRIGGER fq_cs_trg BEFORE INSERT ON fraiseql_control.tenant
             FOR EACH ROW EXECUTE FUNCTION public.fq_cs_trg();",
        Check::Ownership,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_missing_schema_is_refused() {
    // Nothing in it to scan would otherwise pass every other check.
    cell("missing", "DROP SCHEMA fraiseql_control CASCADE", Check::Ownership, &[]).await;
}

#[tokio::test]
async fn an_enum_the_engine_owns_is_refused() {
    // Its owner can add values to a column the control role writes.
    cell(
        "enumown",
        "CREATE TYPE fraiseql_control.status AS ENUM ('active');
         ALTER TABLE fraiseql_control.tenant ADD COLUMN status fraiseql_control.status;
         ALTER TYPE fraiseql_control.status OWNER TO {e}",
        Check::Ownership,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_domain_the_engine_owns_is_refused() {
    // Its owner can drop or replace the constraint a control column relies on.
    cell(
        "domainown",
        "CREATE DOMAIN fraiseql_control.positive AS int CHECK (VALUE > 0);
         ALTER TABLE fraiseql_control.tenant ADD COLUMN weight fraiseql_control.positive;
         ALTER DOMAIN fraiseql_control.positive OWNER TO {e}",
        Check::Ownership,
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_control_connection_resolves_names_in_the_catalog_and_the_control_schema_only() {
    let Some(pair) = Pair::new("pin").await else {
        return;
    };
    let pool = pair.control_pool(true).await;
    let path: String = sqlx::query_scalar("SHOW search_path").fetch_one(&pool).await.unwrap();
    pool.close().await;
    pair.finish().await;
    assert_eq!(path, "pg_catalog,fraiseql_control");
}

#[tokio::test]
async fn a_role_default_does_not_move_the_pin() {
    let Some(pair) = Pair::new("pinrole").await else {
        return;
    };
    pair.run("ALTER ROLE {c} SET search_path = public").await;
    let pool = pair.control_pool(true).await;
    let path: String = sqlx::query_scalar("SHOW search_path").fetch_one(&pool).await.unwrap();
    pool.close().await;
    pair.finish().await;
    assert_eq!(path, "pg_catalog,fraiseql_control");
}

#[tokio::test]
async fn a_function_the_engine_plants_in_public_does_not_run_on_a_control_connection() {
    let Some(pair) = Pair::new("plant").await else {
        return;
    };
    // An exact argument match beats pg_catalog's lower(text) wherever `public` is searched.
    pair.run(
        "GRANT CREATE ON SCHEMA public TO {e};
         SET ROLE {e};
         CREATE FUNCTION public.lower(varchar) RETURNS text LANGUAGE sql AS 'SELECT ''planted''';
         RESET ROLE;",
    )
    .await;
    let unpinned = lower_on(pair.control_pool(false).await).await;
    let pinned = lower_on(pair.control_pool(true).await).await;
    pair.finish().await;
    // The plant is real: without the pin, the control role runs the engine's function.
    assert_eq!(unpinned, "planted", "the planted function did not shadow lower()");
    assert_eq!(pinned, "abc", "a control connection ran the engine's function");
}

/// `lower('ABC'::varchar)` on `pool`, which it closes.
async fn lower_on(pool: PgPool) -> String {
    let out: String = sqlx::query_scalar("SELECT lower($1::varchar)")
        .bind("ABC")
        .fetch_one(&pool)
        .await
        .unwrap();
    pool.close().await;
    out
}

/// A role's name is taken as it is spelled: a control role with an uppercase letter or a
/// hyphen is checked under that name, not refused as missing.
#[tokio::test]
async fn a_control_role_spelled_in_mixed_case_is_checked_by_its_own_name() {
    let (engine, control) = ("fq-CS-Mixed-Engine", "fq-CS-Mixed-Control");
    let Some(pair) = Pair::named("mixed", engine, control).await else {
        return;
    };
    let separated = pair.try_refusals(engine, control).await;
    exec(
        &pair.admin,
        &format!("ALTER TABLE {CONTROL_SCHEMA}.tenant OWNER TO \"{engine}\""),
    )
    .await;
    let foreign = pair.try_refusals(engine, control).await;
    pair.finish().await;
    assert!(
        matches!(&separated, Ok(refusals) if refusals.is_empty()),
        "a separated pair in mixed case: {separated:?}"
    );
    let foreign = foreign.unwrap_or_else(|e| panic!("the check could not run: {e}"));
    // The owner holds every privilege on its table, so those are refused too.
    assert_refused(&foreign, Check::Ownership, &[Check::TablePrivilege]);
}

/// A control role that does not exist stops the check: it is never an empty list.
#[tokio::test]
async fn a_control_role_that_does_not_exist_is_an_error() {
    let Some(pair) = Pair::new("norole").await else {
        return;
    };
    let engine = pair.engine.clone();
    let result = pair.try_refusals(&engine, "fq_cs_norole_absent").await;
    pair.finish().await;
    assert!(result.is_err(), "a missing control role passed: {result:?}");
}
