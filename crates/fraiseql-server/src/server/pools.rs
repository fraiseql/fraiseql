//! The PostgreSQL pools a server runs on.
//!
//! Two pools, two types:
//!
//! - [`ApplicationPool`]: what every pool-backed capability provisions its tables in and runs
//!   against — the RBAC backend, SCIM, tenant admin tokens, API keys, async operations, the
//!   `postgres` session-state backend, sources, inbound webhooks and mail, function dispatch
//!   tracking, the before-mutation hooks and the observer management API.
//! - [`ObserverPool`]: the observer runtime's own. Its listener holds a connection for as long as
//!   it runs, which must not take a slot a request needs.
//!
//! Each type is constructed by name and read by name, so handing the observer runtime the
//! application pool, or the reverse, is a visible edit rather than a swapped argument.
//!
//! - [`ControlPool`]: `[control.database]`, on a role of its own: the control tables in schema
//!   `fraiseql_control`, which decide who the server lets in and what it serves. The engine's role
//!   holds nothing there (`crate::control_schema`).
//!
//! `[auth.database]` is a fourth pool, on its own role, owned by first-party auth
//! (`crate::auth_database`).

use sqlx::PgPool;

/// The pool every pool-backed capability except the observer runtime runs against.
#[derive(Clone, Debug)]
pub struct ApplicationPool(PgPool);

impl ApplicationPool {
    /// Wrap `pool` as the application pool.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self(pool)
    }

    /// The underlying pool.
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.0
    }
}

/// The observer runtime's own pool.
#[derive(Clone, Debug)]
pub struct ObserverPool(PgPool);

impl ObserverPool {
    /// Wrap `pool` as the observer runtime's pool.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self(pool)
    }

    /// The underlying pool.
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.0
    }
}

/// The control role's pool: every control table, and the separation check.
#[derive(Clone, Debug)]
pub struct ControlPool(PgPool);

impl ControlPool {
    /// Wrap `pool` as the control pool. It must log in as a role other than the engine's.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self(pool)
    }

    /// The underlying pool.
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.0
    }
}

/// The pools a [`Server`](super::Server) is constructed with.
///
/// The binary opens the two separately. A library embedder that hands a constructor one
/// `Option<PgPool>` gets that pool in both roles, as before the split.
#[derive(Clone, Debug, Default)]
pub struct ServerPools {
    pub(super) application: Option<ApplicationPool>,
    pub(super) observer:    Option<ObserverPool>,
    pub(super) control:     Option<ControlPool>,
}

impl ServerPools {
    /// Two pools, each in its own role.
    ///
    /// On a build without the `observers` feature there is no observer runtime, and
    /// `observer` is unused.
    #[must_use]
    pub const fn new(application: Option<ApplicationPool>, observer: Option<ObserverPool>) -> Self {
        Self {
            application,
            observer,
            control: None,
        }
    }

    /// These pools, with `control` as the control pool.
    #[must_use]
    pub fn with_control(mut self, control: Option<ControlPool>) -> Self {
        self.control = control;
        self
    }

    /// The application pool, if any.
    #[must_use]
    pub const fn application(&self) -> Option<&ApplicationPool> {
        self.application.as_ref()
    }

    /// The observer runtime's pool, if any.
    #[must_use]
    pub const fn observer(&self) -> Option<&ObserverPool> {
        self.observer.as_ref()
    }

    /// The control pool, if any.
    #[must_use]
    pub const fn control(&self) -> Option<&ControlPool> {
        self.control.as_ref()
    }
}

#[cfg(test)]
impl ServerPools {
    /// `pool` in every role, the control role's included: for an in-process test that
    /// never runs the boot's separation check, which refuses one role in both.
    pub(crate) fn one_for_tests(pool: PgPool) -> Self {
        Self::from(Some(pool.clone())).with_control(Some(ControlPool::new(pool)))
    }
}

/// One pool in both roles: what every constructor took before the split.
impl From<Option<PgPool>> for ServerPools {
    fn from(pool: Option<PgPool>) -> Self {
        Self {
            application: pool.clone().map(ApplicationPool::new),
            observer:    pool.map(ObserverPool::new),
            control:     None,
        }
    }
}

impl super::Server {
    /// The pools this server was constructed with.
    #[must_use]
    pub const fn pools(&self) -> &ServerPools {
        &self.pools
    }

    /// The application pool: what every pool-backed capability except the observer runtime
    /// provisions its tables in and runs against.
    pub(crate) const fn application_pool(&self) -> Option<&PgPool> {
        match self.pools.application() {
            Some(pool) => Some(pool.pool()),
            None => None,
        }
    }

    /// The observer runtime's pool: its tables, its start-up checks and its listener.
    #[cfg(feature = "observers")]
    pub(crate) const fn observer_pool(&self) -> Option<&PgPool> {
        match self.pools.observer() {
            Some(pool) => Some(pool.pool()),
            None => None,
        }
    }
}
