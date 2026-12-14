//! A database the server reaches through two roles: the engine's, and the control role's.
//!
//! The server keeps the state that decides what it serves in schema `fraiseql_control`,
//! owned by a role the engine cannot act as, and refuses to boot when the two are not
//! separated. A test of that runs on [`separated_database`]: a database of its own, owned by
//! an ordinary engine role (so the engine creates and reads the test's own tables, as a
//! deployment's application role does), with a control role that may connect and create a
//! schema, and neither role a superuser or a member of the other.

#![allow(clippy::unwrap_used)] // Reason: test helper, a panic is the test's failure report

use std::{
    str::FromStr,
    sync::atomic::{AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::boot_locks::{FreshDatabase, database_on};

/// The password both roles log in with: test-only roles on a test server.
const PASSWORD: &str = "fq_separated";

/// A [`FreshDatabase`] with an engine role that owns it and a control role beside it.
///
/// Dropping it drops the database, then both roles.
pub struct SeparatedDatabase {
    database: Option<FreshDatabase>,
    admin:    String,
    engine:   String,
    control:  String,
}

impl SeparatedDatabase {
    /// The engine role's name.
    #[must_use]
    pub fn engine_role(&self) -> &str {
        &self.engine
    }

    /// The control role's name.
    #[must_use]
    pub fn control_role(&self) -> &str {
        &self.control
    }

    /// A URL to the database as the engine role: the server's `database_url`.
    #[must_use]
    pub fn engine_url(&self) -> String {
        with_user(&self.database().url(), &self.engine)
    }

    /// A URL to the database as the control role: the value `[control.database] url_env`
    /// names.
    #[must_use]
    pub fn control_url(&self) -> String {
        with_user(&self.database().url(), &self.control)
    }

    /// A URL to the database as the harness's own role, a superuser: for a test that sets
    /// up what neither role may, or reads what neither role can.
    #[must_use]
    pub fn admin_url(&self) -> String {
        self.database().url()
    }

    /// A pool on the database as the engine role.
    ///
    /// # Panics
    ///
    /// If the database refuses the connection.
    pub async fn engine_pool(&self) -> PgPool {
        connect(&self.engine_url()).await
    }

    /// A pool on the database as the control role.
    ///
    /// # Panics
    ///
    /// If the database refuses the connection.
    pub async fn control_pool(&self) -> PgPool {
        connect(&self.control_url()).await
    }

    /// A pool on the database as the harness's superuser.
    ///
    /// # Panics
    ///
    /// If the database refuses the connection.
    pub async fn admin_pool(&self) -> PgPool {
        connect(&self.admin_url()).await
    }

    const fn database(&self) -> &FreshDatabase {
        self.database.as_ref().unwrap()
    }
}

impl Drop for SeparatedDatabase {
    /// Drop the database, then the roles: a role that still owns a database cannot be
    /// dropped. As [`FreshDatabase`]'s own `Drop`, the statements run on a thread of their
    /// own and a failure is not reported.
    fn drop(&mut self) {
        drop(self.database.take());
        let admin = std::mem::take(&mut self.admin);
        let roles = [
            std::mem::take(&mut self.engine),
            std::mem::take(&mut self.control),
        ];
        let cleanup = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build()
            else {
                return;
            };
            runtime.block_on(async {
                let Ok(pool) = PgPoolOptions::new().max_connections(1).connect(&admin).await else {
                    return;
                };
                for role in roles {
                    // Reason: a name `separated_database` built from numbers.
                    drop(
                        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP ROLE IF EXISTS {role}")))
                            .execute(&pool)
                            .await,
                    );
                }
                pool.close().await;
            });
        });
        drop(cleanup.join());
    }
}

/// A database of its own for the test tagged `tag`, owned by a new engine role, with a new
/// control role that may connect and create in it; `None` when no PostgreSQL is available,
/// so the test skips.
///
/// Both roles are `LOGIN NOSUPERUSER`, subject to row-level security, members of nothing.
///
/// # Panics
///
/// If the server refuses the connection, the `CREATE DATABASE` or a role statement.
pub async fn separated_database(tag: &str) -> Option<SeparatedDatabase> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let service = crate::postgres().await?;
    let admin = service.url().to_string();
    let database = database_on(service, tag).await;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos();
    let suffix = format!("{}_{}_{nanos}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
    let engine = format!("fq_engine_{suffix}");
    let control = format!("fq_control_{suffix}");
    let name = database
        .url()
        .rsplit('/')
        .next()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_string();

    let pool = connect(&admin).await;
    // Reason: names built above from numbers and a checked tag, and a constant password.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {engine} LOGIN PASSWORD '{PASSWORD}' NOSUPERUSER; \
         CREATE ROLE {control} LOGIN PASSWORD '{PASSWORD}' NOSUPERUSER; \
         ALTER DATABASE {name} OWNER TO {engine}; \
         GRANT CONNECT, CREATE ON DATABASE {name} TO {control}"
    )))
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;

    Some(SeparatedDatabase {
        database: Some(database),
        admin,
        engine,
        control,
    })
}

/// `url` logging in as `role` with the test password.
///
/// # Panics
///
/// If `url` has no `scheme://authority` part.
#[allow(clippy::string_slice)] // Reason: every offset is that of an ASCII `://`, `@` or `/` found in `url`
fn with_user(url: &str, role: &str) -> String {
    let authority = url.find("://").unwrap() + 3;
    let end = url[authority..].find('/').map_or(url.len(), |slash| authority + slash);
    let host = url[authority..end].rfind('@').map_or(authority, |at| authority + at + 1);
    format!("{}{role}:{PASSWORD}@{}", &url[..authority], &url[host..])
}

async fn connect(url: &str) -> PgPool {
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(PgConnectOptions::from_str(url).unwrap())
        .await
        .unwrap()
}
