//! Where registered tenants are kept across restarts (`[tenancy.persistence]`).
//!
//! An admin request that changes a tenant writes the change and the event that records it
//! through a [`TenantStore`], in one transaction, before the in-memory registry changes.
//! What is served follows what the store holds: a write that did not commit is not applied,
//! one whose outcome is unknown is asked about by its id, and a tenant whose stored state
//! cannot be read is refused until it can.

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

/// A stored tenant, as it is read back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTenant {
    /// Its key.
    pub key:       String,
    /// Its registration, or why its stored row does not verify.
    pub record:    Result<TenantRecord, String>,
    /// Whether it was suspended.
    pub suspended: bool,
    /// Whether its purge began: it is never served, and its purge is finished instead.
    pub purging:   bool,
}

/// One tenant key as the store holds it now: its row, if it has one, and the domains that
/// map to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredKey {
    /// The tenant, when the store holds it.
    pub tenant:  Option<StoredTenant>,
    /// Every domain the store maps to the key, sorted.
    pub domains: Vec<String>,
}

/// Why [`TenantStore::apply`] did not answer that its change committed.
#[derive(Debug)]
pub enum ApplyError {
    /// The change did not commit: refused, or failed before its commit was sent. Nothing
    /// is changed. A refusal the store reaches before writing anything is a
    /// [`FraiseQLError::Conflict`](fraiseql_error::FraiseQLError::Conflict), answered to
    /// the caller as it is.
    NotCommitted(fraiseql_error::FraiseQLError),
    /// The commit was sent and its answer did not arrive: the change may have committed.
    Unknown(fraiseql_error::FraiseQLError),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCommitted(e) => write!(f, "not committed: {e}"),
            Self::Unknown(e) => write!(f, "commit outcome unknown: {e}"),
        }
    }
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
    /// [`ApplyError::NotCommitted`] when the change did not commit, and
    /// [`ApplyError::Unknown`] when its commit was sent and not answered: [`committed`]
    /// then tells which.
    ///
    /// [`committed`]: Self::committed
    async fn apply(
        &self,
        key: &str,
        change: TenantChange,
        change_id: uuid::Uuid,
        actor: &AuditActor,
        payload: Option<serde_json::Value>,
    ) -> Result<(), ApplyError>;

    /// Whether the [`apply`] call given `change_id` for `key` committed: read once after it
    /// answered [`ApplyError::Unknown`].
    ///
    /// Answers for that call alone. A change that left the tenant as it was, or the same
    /// change made by another server sharing the store, has its own id and is not this
    /// call's. It answers only once no write to the store is in flight, so a commit that
    /// was sent and not yet applied is waited for, never read past.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read, or a write in flight does not end in
    /// time: whether the call committed is then unknown, and the caller answers so.
    ///
    /// [`apply`]: Self::apply
    async fn committed(&self, key: &str, change_id: uuid::Uuid) -> fraiseql_error::Result<bool>;

    /// `key` as the store holds it now: what a server brings its memory to after a change
    /// that did not commit, or whose outcome it does not know.
    ///
    /// Like [`committed`](Self::committed), it answers only once no write to the store is in
    /// flight.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be read, or a write in flight does not end in
    /// time.
    async fn stored(&self, key: &str) -> fraiseql_error::Result<StoredKey>;
}

/// A shared [`TenantStore`].
pub type TenantStoreHandle = Arc<dyn TenantStore>;
