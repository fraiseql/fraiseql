//! Where registered tenants are kept across restarts (`[tenancy.persistence]`).
//!
//! An admin request that changes a tenant writes the change and the event that records it
//! through a [`TenantStore`], in one transaction, before the in-memory registry changes.
//! A write that fails fails the request and leaves the registry as it was, so what is
//! served never runs ahead of what the next boot restores.

use std::sync::Arc;

use async_trait::async_trait;

use super::{
    audit::{AuditActor, TenantEventKind},
    connection_ref::TenantConnectionRef,
    registry::TenantQuota,
};

/// What a stored tenant is restored from: its registration, with references in place of
/// credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantRecord {
    /// The compiled schema, as the registration sent it.
    pub schema:         serde_json::Value,
    /// The secrets its pool resolves from.
    pub connection_ref: TenantConnectionRef,
    /// Its quotas.
    pub quota:          TenantQuota,
}

/// One change to a stored tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TenantChange {
    /// The tenant is registered for the first time.
    Created(Box<TenantRecord>),
    /// A registered or held tenant is registered again.
    ConfigChanged(Box<TenantRecord>),
    /// The tenant is suspended.
    Suspended,
    /// The tenant is resumed.
    Resumed,
    /// The tenant is deleted. Its events stay.
    Removed,
    /// This domain now maps to the tenant.
    DomainMapped(String),
    /// This domain no longer maps to the tenant.
    DomainUnmapped(String),
    /// The tenant's purge begins: it is not served again, and is deleted once its schema
    /// is dropped. Refused while a domain maps to it.
    PurgeStarted,
}

impl TenantChange {
    /// The event that records this change.
    #[must_use]
    pub const fn event(&self) -> TenantEventKind {
        match self {
            Self::Created(_) => TenantEventKind::Created,
            Self::ConfigChanged(_) => TenantEventKind::ConfigChanged,
            Self::Suspended => TenantEventKind::Suspended,
            Self::Resumed => TenantEventKind::Resumed,
            Self::Removed => TenantEventKind::Deleted,
            Self::DomainMapped(_) => TenantEventKind::DomainMapped,
            Self::DomainUnmapped(_) => TenantEventKind::DomainUnmapped,
            Self::PurgeStarted => TenantEventKind::PurgeStarted,
        }
    }
}

/// A backend that keeps tenants across restarts.
// Reason: async_trait required for dyn compatibility (held in AppState)
#[async_trait]
pub trait TenantStore: Send + Sync {
    /// Apply `change` to `key` and record its event, with `actor` and `payload`, in one
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when the transaction does not commit. Nothing is then changed.
    async fn apply(
        &self,
        key: &str,
        change: TenantChange,
        actor: &AuditActor,
        payload: Option<serde_json::Value>,
    ) -> fraiseql_error::Result<()>;

    /// Whether the store holds `change` to `key` now: read back after [`apply`] answered an
    /// error, when the transaction may have committed and its answer been lost.
    ///
    /// The caller holds every lock the change takes, so no other change to the same rows
    /// runs in this server between the write and this read.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read: whether the change is stored is
    /// then unknown.
    ///
    /// [`apply`]: Self::apply
    async fn holds(&self, key: &str, change: &TenantChange) -> fraiseql_error::Result<bool>;
}

/// A shared [`TenantStore`].
pub type TenantStoreHandle = Arc<dyn TenantStore>;
