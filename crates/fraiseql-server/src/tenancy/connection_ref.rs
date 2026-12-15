//! A stored tenant's connection, named by references into the secrets backend.
//!
//! With `[tenancy.persistence]` on, what a tenant registration sends is kept and restored
//! at the next boot, so it must not carry a credential. It sends `connection_ref`: the
//! secret holding its primary connection URL, one per read replica, and the pool sizes.
//! The server resolves each reference on every registration and every boot, and stores
//! only the references.

use fraiseql_core::db::postgres::{
    PostgresTlsConfig, ReadReplicaPolicy, TransactionRetry, VectorScanConfig,
};
use serde::{Deserialize, Serialize};

use super::{
    pool_factory::{
        TenantPoolConfig, default_connect_timeout, default_idle_timeout, default_max_connections,
    },
    secret_ref::{SecretRefScope, SecretSlot},
};

/// `connection_ref` in a tenant registration.
///
/// `deny_unknown_fields`: a URL sent here as `connection_string` is refused, not ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantConnectionRef {
    /// `<secret_ref_prefix>/<key>/primary`: the secret holding the tenant's primary connection
    /// URL.
    pub secret_ref:               String,
    /// `<secret_ref_prefix>/<key>/replica/<n>` for read replica `n`, listed from 0 in
    /// order.
    #[serde(default)]
    pub read_replica_secret_refs: Vec<String>,
    /// Maximum number of connections in the pool.
    #[serde(default = "default_max_connections")]
    pub max_connections:          u32,
    /// Connection timeout in seconds.
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_secs:     u64,
    /// Idle connection timeout in seconds.
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_secs:        u64,
}

impl TenantConnectionRef {
    /// Check that every reference names `key`'s own slot under `scope`: `secret_ref` its
    /// primary, and entry `n` of `read_replica_secret_refs` its replica `n`.
    ///
    /// # Errors
    ///
    /// A message naming the first field refused and why.
    pub fn check(&self, scope: &SecretRefScope, key: &str) -> Result<(), String> {
        expect_slot(
            scope,
            key,
            "connection_ref.secret_ref",
            &self.secret_ref,
            SecretSlot::Primary,
        )?;
        for (n, reference) in self.read_replica_secret_refs.iter().enumerate() {
            let field = format!("connection_ref.read_replica_secret_refs[{n}]");
            let n = u32::try_from(n)
                .map_err(|_| format!("`{field}` is refused: too many read replicas"))?;
            expect_slot(scope, key, &field, reference, SecretSlot::Replica(n))?;
        }
        Ok(())
    }

    /// The pool this connection names, with `primary` and `replicas` the URLs its
    /// references resolved to. The operator's settings are stamped on later, by the
    /// executor factory.
    #[must_use]
    pub fn pool_config(&self, primary: String, replicas: Vec<String>) -> TenantPoolConfig {
        TenantPoolConfig {
            connection_string:    primary,
            max_connections:      self.max_connections,
            connect_timeout_secs: self.connect_timeout_secs,
            idle_timeout_secs:    self.idle_timeout_secs,
            search_path:          None,
            tls:                  PostgresTlsConfig::default(),
            vector_scan:          VectorScanConfig::default(),
            transaction_retry:    TransactionRetry::default(),
            read_replica_urls:    replicas,
            read_replica_policy:  ReadReplicaPolicy::default(),
        }
    }
}

/// Refuse `reference` unless it names `want`.
fn expect_slot(
    scope: &SecretRefScope,
    key: &str,
    field: &str,
    reference: &str,
    want: SecretSlot,
) -> Result<(), String> {
    match scope.slot(key, reference) {
        Ok(slot) if slot == want => Ok(()),
        Ok(_) => Err(match want {
            SecretSlot::Primary => format!(
                "`{field}` is refused: it must name the tenant's primary slot, \
                 `<secret_ref_prefix>/{key}/primary`"
            ),
            SecretSlot::Replica(n) => format!(
                "`{field}` is refused: it must name `<secret_ref_prefix>/{key}/replica/{n}`"
            ),
        }),
        Err(refusal) => Err(format!("`{field}` is refused: {refusal}")),
    }
}
