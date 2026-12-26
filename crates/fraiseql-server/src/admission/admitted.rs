//! A request [`admit`](super::admit) admitted.
//!
//! Its own file because the steps' audit guard classifies `mod.rs`'s functions by name,
//! and these accessors share names with the steps they read.

use fraiseql_core::security::{AdmittedCaller, SecurityContext};

use super::{Identified, Tenant};
use crate::tenancy::dispatch::TenantDispatch;

/// A request admitted to run: identified, its tenant resolved, and dispatched to that
/// tenant's executor, whose concurrency permit it holds for as long as it lives.
pub struct Admitted {
    identified: Identified,
    tenant:     Tenant,
    dispatch:   TenantDispatch,
}

impl std::fmt::Debug for Admitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admitted")
            .field("identified", &self.identified)
            .field("tenant", &self.tenant)
            .finish_non_exhaustive()
    }
}

impl Admitted {
    pub(super) const fn new(
        identified: Identified,
        tenant: Tenant,
        dispatch: TenantDispatch,
    ) -> Self {
        Self {
            identified,
            tenant,
            dispatch,
        }
    }

    /// The request as identified.
    #[must_use]
    pub const fn identified(&self) -> &Identified {
        &self.identified
    }

    /// The principal, or `None` for an anonymous request.
    #[must_use]
    pub fn security_context(&self) -> Option<&SecurityContext> {
        self.identified.security_context()
    }

    /// The principal, as the executor runs as it, or `None` for an anonymous request.
    #[must_use]
    pub const fn caller(&self) -> Option<&AdmittedCaller> {
        self.identified.caller()
    }

    /// The tenant the request runs as, which charges its cost budget.
    #[must_use]
    pub const fn tenant(&self) -> &Tenant {
        &self.tenant
    }

    /// The tenant's executor, and the permit the request holds.
    #[must_use]
    pub const fn dispatch(&self) -> &TenantDispatch {
        &self.dispatch
    }
}
