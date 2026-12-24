//! Schema `fraiseql_control`: state that decides what the server serves, owned by a role the
//! engine cannot act as.
//!
//! A row in a control table changes what the server does at its next boot: a stored tenant
//! becomes a live one, with the schema and the secret its row names. Whoever can write that
//! row can provision without the admin API, and the engine's role is the role every
//! user-authored SQL function runs under. So the control tables live in their own schema,
//! owned and written by a control role on a pool of its own, and the engine role holds
//! nothing there.
//!
//! [`separation_refusals`] is the check that enforces it. It names a schema and two roles and
//! knows nothing of tenants, so any control table placed in the schema is covered.
//!
//! It reads objects that exist. A grant `ALTER DEFAULT PRIVILEGES` makes to the engine is
//! refused at the first boot after an object receives it; the schema's DDL runs before the
//! check, so that is the boot that created the object.

use sqlx::{PgPool, postgres::PgConnectOptions};

/// The schema every control table lives in.
pub const CONTROL_SCHEMA: &str = "fraiseql_control";

/// One property the separation needs, as a refusal names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// The engine and the control role are two roles.
    DistinctRoles,
    /// The engine is not, and cannot become, a role that ignores privileges: a superuser,
    /// a role exempt from row-level security, `pg_read_all_data`, `pg_write_all_data`, or
    /// one of the roles that read or write the server's files or run its programs.
    EnginePrivileged,
    /// Neither role is a member of the other.
    Membership,
    /// The engine holds no privilege on the schema.
    SchemaPrivilege,
    /// The engine holds no privilege on any relation in the schema, or on any of its columns.
    TablePrivilege,
    /// The engine cannot run a `SECURITY DEFINER` function the control role owns.
    DefinerFunction,
    /// The control role owns the schema, every relation, function and type in it, and every
    /// trigger function its tables call. A relation's row type and an array type follow the
    /// owner of what they belong to, so they are not listed twice.
    Ownership,
}

/// A check that failed, and what failed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub check:  Check,
    pub detail: String,
}

/// Whether the role a grant names is one `$1` can act as: PUBLIC (grantee 0), or any role
/// `$1` is a member of. `MEMBER` counts a membership the engine can only `SET ROLE` through,
/// which `has_*_privilege` does not.
const ENGINE_REACHES_GRANTEE: &str =
    "(a.grantee = 0 OR pg_catalog.pg_has_role($1::name, a.grantee, 'MEMBER'))";

/// Who a grant names, as a refusal shows it.
const GRANTEE: &str =
    "CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(a.grantee)::text END";

/// Every way `engine` can reach `schema` other than through `control`, one [`Refusal`] per
/// path found; empty when the two are separated.
///
/// Run it on the control role's pool after the schema's DDL. It reads the catalog only.
///
/// Role names are taken as spelled. `control` reaches `regrole` through `quote_ident`:
/// the cast reads text as an identifier and would fold `Control` to `control`. A control
/// role that does not exist fails the cast, so the check errors instead of passing.
///
/// # Errors
///
/// A catalog query fails, or a role does not exist.
pub async fn separation_refusals(
    pool: &PgPool,
    schema: &str,
    engine: &str,
    control: &str,
) -> Result<Vec<Refusal>, sqlx::Error> {
    let mut out = Vec::new();
    let mut refuse = |check, detail: String| out.push(Refusal { check, detail });

    // A role that ignores privileges explains every refusal after it, so it leads.

    let privileged: Vec<String> = sqlx::query_scalar(
        "SELECT r.rolname::text FROM pg_catalog.pg_roles r \
         WHERE (r.rolsuper OR r.rolbypassrls OR r.rolname = 'pg_write_all_data') \
           AND pg_catalog.pg_has_role($1::name, r.oid, 'MEMBER') \
         UNION \
         SELECT r.rolname::text FROM pg_catalog.pg_roles r \
         WHERE r.rolname IN ('pg_read_all_data', 'pg_read_server_files', \
                'pg_write_server_files', 'pg_execute_server_program') \
           AND pg_catalog.pg_has_role($1::name, r.oid, 'MEMBER') \
         ORDER BY 1",
    )
    .bind(engine)
    .fetch_all(pool)
    .await?;
    for role in privileged {
        refuse(Check::EnginePrivileged, format!("`{engine}` can act as `{role}`"));
    }

    if engine == control {
        refuse(Check::DistinctRoles, format!("both pools connect as `{engine}`"));
    }

    let (engine_in_control, control_in_engine): (bool, bool) = sqlx::query_as(
        "SELECT pg_catalog.pg_has_role($1::name, $2::name, 'MEMBER'), \
                pg_catalog.pg_has_role($2::name, $1::name, 'MEMBER')",
    )
    .bind(engine)
    .bind(control)
    .fetch_one(pool)
    .await?;
    if engine != control {
        if engine_in_control {
            refuse(Check::Membership, format!("`{engine}` is a member of `{control}`"));
        }
        if control_in_engine {
            refuse(Check::Membership, format!("`{control}` is a member of `{engine}`"));
        }
    }

    // Reason: GRANTEE and ENGINE_REACHES_GRANTEE are this module's own constants; the
    // engine role and the schema are bound as $1 and $2.
    let schema_grants: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT a.privilege_type, {GRANTEE} \
         FROM pg_catalog.pg_namespace n, \
              LATERAL pg_catalog.aclexplode(COALESCE(n.nspacl, \
                  pg_catalog.acldefault('n', n.nspowner))) a \
         WHERE n.nspname = $2 AND {ENGINE_REACHES_GRANTEE} ORDER BY 1, 2"
    )))
    .bind(engine)
    .bind(schema)
    .fetch_all(pool)
    .await?;
    for (privilege, grantee) in schema_grants {
        refuse(Check::SchemaPrivilege, format!("{privilege} on schema `{schema}` to {grantee}"));
    }

    // Reason: GRANTEE and ENGINE_REACHES_GRANTEE are this module's own constants; the
    // engine role and the schema are bound as $1 and $2.
    let table_grants: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT c.relname::text, a.privilege_type, {GRANTEE} \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace, \
              LATERAL pg_catalog.aclexplode(COALESCE(c.relacl, pg_catalog.acldefault( \
                  (CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::\"char\", c.relowner))) a \
         WHERE n.nspname = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
           AND {ENGINE_REACHES_GRANTEE} \
         UNION ALL \
         SELECT c.relname::text || '.' || t.attname::text, a.privilege_type, {GRANTEE} \
         FROM pg_catalog.pg_attribute t \
         JOIN pg_catalog.pg_class c ON c.oid = t.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace, \
              LATERAL pg_catalog.aclexplode(t.attacl) a \
         WHERE n.nspname = $2 AND t.attnum > 0 AND NOT t.attisdropped \
           AND t.attacl IS NOT NULL AND {ENGINE_REACHES_GRANTEE} \
         ORDER BY 1, 2, 3"
    )))
    .bind(engine)
    .bind(schema)
    .fetch_all(pool)
    .await?;
    for (relation, privilege, grantee) in table_grants {
        refuse(
            Check::TablePrivilege,
            format!("{privilege} on `{schema}.{relation}` to {grantee}"),
        );
    }

    // Reason: GRANTEE and ENGINE_REACHES_GRANTEE are this module's own constants; the
    // engine role and the control role are bound as $1 and $2.
    let definers: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT p.oid::pg_catalog.regprocedure::text, {GRANTEE} \
         FROM pg_catalog.pg_proc p, \
              LATERAL pg_catalog.aclexplode(COALESCE(p.proacl, \
                  pg_catalog.acldefault('f', p.proowner))) a \
         WHERE p.prosecdef AND p.proowner = pg_catalog.quote_ident($2)::pg_catalog.regrole \
           AND a.privilege_type = 'EXECUTE' AND {ENGINE_REACHES_GRANTEE} \
         ORDER BY 1, 2"
    )))
    .bind(engine)
    .bind(control)
    .fetch_all(pool)
    .await?;
    for (function, grantee) in definers {
        refuse(
            Check::DefinerFunction,
            format!("`{function}` runs as `{control}` and {grantee} may execute it"),
        );
    }

    let foreign_owned: Vec<(String, String)> = sqlx::query_as(
        "SELECT 'schema ' || n.nspname::text, pg_catalog.pg_get_userbyid(n.nspowner)::text \
         FROM pg_catalog.pg_namespace n \
         WHERE n.nspname = $1 AND n.nspowner <> pg_catalog.quote_ident($2)::pg_catalog.regrole \
         UNION ALL \
         SELECT 'missing schema ' || $1, '' \
         WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1) \
         UNION ALL \
         SELECT 'relation ' || n.nspname::text || '.' || c.relname::text, \
                pg_catalog.pg_get_userbyid(c.relowner)::text \
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relowner <> pg_catalog.quote_ident($2)::pg_catalog.regrole \
         UNION ALL \
         SELECT 'function ' || p.oid::pg_catalog.regprocedure::text, \
                pg_catalog.pg_get_userbyid(p.proowner)::text \
         FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname = $1 AND p.proowner <> pg_catalog.quote_ident($2)::pg_catalog.regrole \
         UNION ALL \
         SELECT 'trigger function ' || p.oid::pg_catalog.regprocedure::text || ' of ' \
                    || n.nspname::text || '.' || c.relname::text, \
                pg_catalog.pg_get_userbyid(p.proowner)::text \
         FROM pg_catalog.pg_trigger g \
         JOIN pg_catalog.pg_class c ON c.oid = g.tgrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_proc p ON p.oid = g.tgfoid \
         WHERE n.nspname = $1 AND NOT g.tgisinternal \
           AND p.proowner <> pg_catalog.quote_ident($2)::pg_catalog.regrole \
         UNION ALL \
         SELECT 'type ' || t.oid::pg_catalog.regtype::text, \
                pg_catalog.pg_get_userbyid(t.typowner)::text \
         FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
         WHERE n.nspname = $1 AND t.typrelid = 0 \
           AND t.typowner <> pg_catalog.quote_ident($2)::pg_catalog.regrole \
           AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_type e WHERE e.typarray = t.oid) \
         ORDER BY 1",
    )
    .bind(schema)
    .bind(control)
    .fetch_all(pool)
    .await?;
    for (object, owner) in foreign_owned {
        let detail = if owner.is_empty() {
            object
        } else {
            format!("{object} is owned by `{owner}`, not `{control}`")
        };
        refuse(Check::Ownership, detail);
    }

    Ok(out)
}

/// `options` for a control-pool connection: name resolution pinned to the catalog and the
/// control schema.
///
/// Control SQL runs as the control role. A name it resolves through a schema the engine can
/// create in, such as `public`, would let the engine plant an object that runs with the
/// control role's rights. The pin is a startup option, so a role default cannot change it.
#[must_use]
pub fn connect_options(options: PgConnectOptions) -> PgConnectOptions {
    options.options([("search_path", format!("pg_catalog,{CONTROL_SCHEMA}"))])
}

#[cfg(test)]
mod pg_tests;
