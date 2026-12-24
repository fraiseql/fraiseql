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
    /// Apply `change` to `key` and record its event, with `change_id`, `actor` and
    /// `payload`, in one transaction.
    ///
    /// `change_id` is new for every call. The store keeps it with the event, so that
    /// [`committed`] can tell afterwards whether this call's transaction committed.
    ///
    /// # Errors
    ///
    /// Returns an error when the change is refused or the transaction may not have
    /// committed. An error whose answer was lost can follow a commit: [`committed`] tells
    /// which. A refusal the store reaches before writing anything is
    /// [`FraiseQLError::Conflict`](fraiseql_error::FraiseQLError::Conflict), answered to the
    /// caller as it is.
    ///
    /// [`committed`]: Self::committed
    async fn apply(
        &self,
        key: &str,
        change: TenantChange,
        change_id: uuid::Uuid,
        actor: &AuditActor,
        payload: Option<serde_json::Value>,
    ) -> fraiseql_error::Result<()>;

    /// Whether the [`apply`] call given `change_id` for `key` committed: read once after it
    /// answered an error.
    ///
    /// Answers for that call alone. A change that left the tenant as it was, or the same
    /// change made by another server sharing the store, has its own id and is not this
    /// call's.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read: whether the call committed is then
    /// unknown, and the caller answers so.
    ///
    /// [`apply`]: Self::apply
    async fn committed(&self, key: &str, change_id: uuid::Uuid) -> fraiseql_error::Result<bool>;
}

/// A shared [`TenantStore`].
pub type TenantStoreHandle = Arc<dyn TenantStore>;
