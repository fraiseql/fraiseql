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
        if secrets.backend_name() == "env" {
            return Err("[tenancy.persistence] needs a secrets backend with paths (vault or \
                        file): FRAISEQL_SECRETS_BACKEND=env names environment variables, \
                        which secret_ref_prefix cannot scope"
                .to_string());
        }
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
        key: &str,
        connection: &TenantConnectionRef,
    ) -> Result<TenantPoolConfig, ResolveError> {
        connection.check(&self.scope, key).map_err(ResolveError::Refused)?;
        let primary = self.read(key, "connection_ref.secret_ref", &connection.secret_ref).await?;
        let mut replicas = Vec::with_capacity(connection.read_replica_secret_refs.len());
        for (n, reference) in connection.read_replica_secret_refs.iter().enumerate() {
            let field = format!("connection_ref.read_replica_secret_refs[{n}]");
            replicas.push(self.read(key, &field, reference).await?);
        }
        Ok(connection.pool_config(primary, replicas))
    }

    /// The value of `reference`, which `field` names.
    async fn read(&self, key: &str, field: &str, reference: &str) -> Result<String, ResolveError> {
        match self.secrets.get_secret(reference).await {
            Ok(secret) => Ok(secret.expose().to_string()),
            Err(e) => {
                tracing::warn!(
                    tenant_key = %key,
                    field,
                    secret_ref = %reference,
                    error = %e,
                    "a tenant's secret could not be read"
                );
                Err(ResolveError::Unavailable(format!(
                    "the secret `{field}` names could not be read from the secrets backend"
                )))
            },
        }
    }
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;
