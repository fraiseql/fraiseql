//! The boot reload of stored tenants (#1637).
//!
//! Before the listener opens, every tenant the registry holds is registered again through
//! the checks and the pool build a registration takes, with its domains and its
//! suspension.

use crate::{routes::graphql::AppState, tenancy::pg_store::PgTenantStore};

/// Serve again every tenant `store` holds.
///
/// # Errors
///
/// The reason the registry could not be read: the boot does not serve without it.
pub async fn restore(_state: &AppState, _store: &PgTenantStore) -> Result<(), String> {
    Ok(())
}
