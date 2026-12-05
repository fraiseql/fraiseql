//! The requests the rate limiter refused, counted by the budget that refused them.
//!
//! Exposed on `/metrics` as `fraiseql_rate_limit_rejected_total{scope="ip|user|path|admin"}`.
//! It counts request-rate refusals and the admin plane's failed-credential budget: the
//! GraphQL validation-error budget and the MFA verification budget are separate limiters,
//! and are not counted here.

use std::sync::atomic::{AtomicU64, Ordering};

/// The budget that refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RejectedScope {
    /// The client address's budget.
    Ip,
    /// A verified user's budget.
    User,
    /// An endpoint rule's budget, per client address.
    Path,
    /// The admin plane's budget of failed credentials, per peer address.
    Admin,
}

impl RejectedScope {
    /// Every scope, in the order `/metrics` lists them.
    pub const ALL: [Self; 4] = [Self::Ip, Self::User, Self::Path, Self::Admin];

    /// The `scope` label value.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ip => "ip",
            Self::User => "user",
            Self::Path => "path",
            Self::Admin => "admin",
        }
    }

    const fn counter(self) -> &'static AtomicU64 {
        match self {
            Self::Ip => &IP,
            Self::User => &USER,
            Self::Path => &PATH,
            Self::Admin => &ADMIN,
        }
    }
}

static IP: AtomicU64 = AtomicU64::new(0);
static USER: AtomicU64 = AtomicU64::new(0);
static PATH: AtomicU64 = AtomicU64::new(0);
static ADMIN: AtomicU64 = AtomicU64::new(0);

/// Count one refusal by `scope`'s budget.
pub fn record(scope: RejectedScope) {
    scope.counter().fetch_add(1, Ordering::Relaxed);
}

/// The requests `scope`'s budget has refused in this process.
#[must_use]
pub fn rate_limit_rejected_total(scope: RejectedScope) -> u64 {
    scope.counter().load(Ordering::Relaxed)
}
