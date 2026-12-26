//! The principal the executor runs as: one admission produced, or one a `run_as`
//! declares.
//!
//! The executor's entry points take an [`AdmittedCaller`], not a [`SecurityContext`],
//! so a transport that did not admit its request does not compile. A
//! [`SecurityContext`] can be built by anyone; an [`AdmittedCaller`] is built in two
//! places only: the server's admission step ([`AdmittedCaller::from_admission`]) and a
//! background job's declared identity ([`DeclaredCaller::from_run_as`]). The
//! workspace's `.clippy.toml` refuses both everywhere else, and
//! `tools/check-admission-calls.py` names the one file each may be called from.

use std::ops::Deref;

use super::SecurityContext;
use crate::schema::RunAs;

/// A principal admission produced, or a declared `run_as` identity: what the executor
/// runs as.
///
/// Its field is private and it has no `Default` and no `Deserialize`, so it is never
/// written by hand or read back from stored bytes. It reads as the
/// [`SecurityContext`] it holds.
#[derive(Debug, Clone)]
pub struct AdmittedCaller(SecurityContext);

impl AdmittedCaller {
    /// `context`, as the server's admission step produced it: authenticated, its
    /// session checked, stamped and enriched.
    ///
    /// Only admission calls this. The workspace's `.clippy.toml` refuses it elsewhere.
    #[must_use]
    pub const fn from_admission(context: SecurityContext) -> Self {
        Self(context)
    }

    /// `context`, as a test stands in for admission.
    #[cfg(any(test, feature = "test-utils"))]
    #[must_use]
    pub const fn for_test(context: SecurityContext) -> Self {
        Self(context)
    }

    /// The principal.
    #[must_use]
    pub const fn context(&self) -> &SecurityContext {
        &self.0
    }

    /// The principal, owned.
    #[must_use]
    pub fn into_context(self) -> SecurityContext {
        self.0
    }
}

impl Deref for AdmittedCaller {
    type Target = SecurityContext;

    fn deref(&self) -> &SecurityContext {
        &self.0
    }
}

/// The background identity a `run_as` declaration grants a job: `system_job:<job>`,
/// with the declaration's roles, scopes, tenant, subject and enriched fields, exempt
/// from enrichment.
///
/// It is built from the declaration alone, never from a [`SecurityContext`], and yields
/// the [`AdmittedCaller`] each of the job's queries runs as.
#[derive(Debug, Clone)]
pub struct DeclaredCaller(SecurityContext);

impl DeclaredCaller {
    /// The identity `run_as` grants job `job_id`, for the firing `request_id`
    /// correlates.
    ///
    /// Only the server's query bridge calls this. The workspace's `.clippy.toml` refuses
    /// it elsewhere.
    #[must_use]
    pub fn from_run_as(
        run_as: &RunAs,
        job_id: impl Into<String>,
        request_id: impl Into<String>,
    ) -> Self {
        Self(run_as.identity(job_id, request_id))
    }

    /// The identity one message's query runs as: scoped to `tenant` when the
    /// declaration pins no tenant. A declaration that pins one keeps it, whatever the
    /// message names; the roles and scopes are the declaration's either way.
    #[must_use]
    pub fn for_message(&self, tenant: Option<&str>) -> AdmittedCaller {
        match (self.0.tenant_id.is_none(), tenant) {
            (true, Some(tenant)) => AdmittedCaller(self.0.clone().with_tenant(tenant)),
            _ => AdmittedCaller(self.0.clone()),
        }
    }

    /// The declared identity.
    #[must_use]
    pub const fn context(&self) -> &SecurityContext {
        &self.0
    }
}

#[cfg(test)]
#[path = "admitted_caller_tests.rs"]
mod tests;
