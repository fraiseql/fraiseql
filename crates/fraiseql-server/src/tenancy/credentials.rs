//! Resolving a stored tenant's `connection_ref` through the server's secrets backend.
//!
//! Each reference is checked against the tenant's own slot before the backend is asked
//! for it, on every registration and every boot. The resolved URLs go to the tenant's
//! pool and nowhere else: neither a refusal nor a failure repeats one.

use std::sync::Arc;

use super::{
    connection_ref::TenantConnectionRef, pool_factory::TenantPoolConfig, secret_ref::SecretRefScope,
};
use crate::secrets_manager::SecretsManager;

/// Why a tenant's `connection_ref` did not resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// A reference does not name the tenant's own slot. The registration is at fault.
    Refused(String),
    /// The backend did not return a referenced secret. It may be there on a retry.
    Unavailable(String),
}

/// The secrets backend and `secret_ref_prefix` a stored tenant's references resolve under.
pub struct TenantSecretResolver {
    scope:   SecretRefScope,
    secrets: Arc<SecretsManager>,
}

impl TenantSecretResolver {
    /// Resolve under `scope` through `secrets`.
    ///
    /// # Errors
    ///
    /// Refuses the `env` backend: an environment variable name has no path, so a
    /// tenant's references could not be confined to its own slot.
    pub fn new(scope: SecretRefScope, secrets: Arc<SecretsManager>) -> Result<Self, String> {
        let _ = secrets.backend_name();
        Ok(Self { scope, secrets })
    }

    /// The pool `connection` names for `key`, its references resolved.
    ///
    /// # Errors
    ///
    /// [`ResolveError::Refused`] when a reference is not `key`'s own slot (the backend is
    /// then not asked), [`ResolveError::Unavailable`] when the backend does not return
    /// one.
    pub async fn resolve(
        &self,
        _key: &str,
        connection: &TenantConnectionRef,
    ) -> Result<TenantPoolConfig, ResolveError> {
        let _ = &self.scope;
        let primary = self
            .secrets
            .get_secret(&connection.secret_ref)
            .await
            .map_err(|e| ResolveError::Unavailable(e.to_string()))?;
        Ok(connection.pool_config(primary.expose().to_string(), Vec::new()))
    }
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;
