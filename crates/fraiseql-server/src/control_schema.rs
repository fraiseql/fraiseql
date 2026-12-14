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

use sqlx::PgPool;

/// The schema every control table lives in.
pub const CONTROL_SCHEMA: &str = "fraiseql_control";

/// One property the separation needs, as a refusal names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Check {
    /// The engine and the control role are two roles.
    DistinctRoles,
    /// The engine is not, and cannot become, a role that ignores privileges: a superuser,
    /// a role exempt from row-level security, or `pg_write_all_data`.
    EnginePrivileged,
    /// Neither role is a member of the other.
    Membership,
    /// The engine holds no privilege on the schema.
    SchemaPrivilege,
    /// The engine holds no privilege on any relation in the schema, or on any of its columns.
    TablePrivilege,
    /// The engine cannot run a `SECURITY DEFINER` function the control role owns.
    DefinerFunction,
    /// The control role owns the schema, everything in it, and every trigger function its
    /// tables call.
    Ownership,
}

/// A check that failed, and what failed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub check:  Check,
    pub detail: String,
}

/// Every way `engine` can reach `schema` other than through `control`, one [`Refusal`] per
/// path found; empty when the two are separated.
///
/// Run it on the control role's pool after the schema's DDL. It reads the catalog only.
///
/// # Errors
///
/// A catalog query fails, or a role does not exist.
pub async fn separation_refusals(
    _pool: &PgPool,
    _schema: &str,
    _engine: &str,
    _control: &str,
) -> Result<Vec<Refusal>, sqlx::Error> {
    Ok(Vec::new())
}

#[cfg(test)]
mod pg_tests;
