//! Multi-tenancy infrastructure: pool factory, executor construction, health monitoring.

pub mod audit;
pub mod connection_ref;
#[cfg(feature = "secrets")]
pub mod credentials;
pub(crate) mod dispatch;
pub mod key;
pub mod pg_store;
pub mod pool_factory;
pub mod registry;
pub mod schema_isolation;
pub mod secret_ref;
pub mod store;

#[cfg(test)]
mod host_tests;
#[cfg(test)]
mod key_tests;
#[cfg(test)]
mod registry_tests;
#[cfg(test)]
mod tests;

use std::{future::Future, pin::Pin, sync::Arc};

use fraiseql_core::runtime::Executor;
use fraiseql_error::Result;
pub use key::{DomainRegistry, TenantKeyResolver};
pub use pool_factory::{
    FromPoolConfig, TENANT_CACHE_ENABLED, TenantPoolConfig, create_tenant_executor,
    create_tenant_executor_with_adapter, destroy_tenant_schema, tenant_cache_config,
};
pub use registry::{TenantExecutorRegistry, TenantStatusSource};

/// Type-erased async factory for creating tenant executors.
///
/// Stored in `AppState` so that the management API handler (`upsert_tenant_handler`)
/// can build an `Executor` without requiring `A: FromPoolConfig` as a bound on
/// the route handler or the `Server` impl. The factory is set once at server
/// startup by code that knows the concrete adapter type.
pub type TenantExecutorFactory = Arc<
    dyn Fn(
            String,
            String,
            TenantPoolConfig,
            fraiseql_core::runtime::RuntimeConfig,
        ) -> Pin<Box<dyn Future<Output = Result<Arc<Executor>>> + Send>>
        + Send
        + Sync,
>;

/// Create a `TenantExecutorFactory` for an adapter that implements `FromPoolConfig`.
///
/// Captures the `FromPoolConfig` bound at construction time so that the factory
/// can be stored as a type-erased closure in `AppState`.
///
/// The first argument is the tenant key, used for schema isolation naming.
///
/// `database_tls` is the server's own `[database_tls]` setting, stamped onto every
/// tenant pool here rather than read from the registration request. Tenant pool
/// configuration arrives as an admin-API request body, so the transport security of
/// a tenant's connections must be decided by the operator who configured the server,
/// not by the payload that registers the tenant (#801). This mirrors the way
/// `search_path` is recomputed rather than trusted.
///
/// `read_replica_policy` is stamped for the same reason (#957). A tenant names its
/// own replica URLs — topology, like its connection string — but not the pin
/// window, staleness budget or probe cadence those replicas are routed under: a
/// registration that could send its own `max_lag` would be choosing how stale its
/// reads may be, against a server whose operator already decided.
///
/// `vector_scan` is stamped for the third time in the same shape (#1116): whether a
/// filtered similarity search may quietly return fewer rows than it was asked for
/// is the operator's answer, not the registration payload's.
///
/// `transaction_retry` is stamped too (#1879): whether a tenant's mutation runs again
/// after a deadlock is the operator's answer, as it is for the server's own pool.
///
/// The server's [`RuntimeConfig`](fraiseql_core::runtime::RuntimeConfig) is the fourth
/// (#1333), and it is deliberately **not** captured here like the three above. The
/// booting server rebuilds its executor after this factory is made —
/// `prepare_functions_runtime` installs the `before:mutation` gate and the
/// function-query resolver at serve time — so a snapshot taken now would be missing the
/// very gate #1327 exists for. The caller passes the live config per registration
/// instead, which is the same reason `search_path` is recomputed rather than trusted.
#[must_use]
pub fn make_executor_factory<A: FromPoolConfig + fraiseql_core::db::traits::Writer + 'static>(
    database_tls: fraiseql_core::db::postgres::PostgresTlsConfig,
    read_replica_policy: fraiseql_core::db::postgres::ReadReplicaPolicy,
    vector_scan: fraiseql_core::db::postgres::VectorScanConfig,
    transaction_retry: fraiseql_core::db::postgres::TransactionRetry,
) -> TenantExecutorFactory {
    let operator = OperatorPoolSettings {
        database_tls,
        read_replica_policy,
        vector_scan,
        transaction_retry,
    };
    Arc::new(move |tenant_key, schema_json, pool_config, runtime_config| {
        let pool_config = operator.stamp(pool_config);
        Box::pin(async move {
            create_tenant_executor::<A>(&tenant_key, &schema_json, &pool_config, &runtime_config)
                .await
        })
    })
}

/// The pool settings the operator owns, stamped over a tenant registration's.
struct OperatorPoolSettings {
    database_tls:        fraiseql_core::db::postgres::PostgresTlsConfig,
    read_replica_policy: fraiseql_core::db::postgres::ReadReplicaPolicy,
    vector_scan:         fraiseql_core::db::postgres::VectorScanConfig,
    transaction_retry:   fraiseql_core::db::postgres::TransactionRetry,
}

impl OperatorPoolSettings {
    fn stamp(&self, pool_config: TenantPoolConfig) -> TenantPoolConfig {
        TenantPoolConfig {
            tls: self.database_tls.clone(),
            read_replica_policy: self.read_replica_policy.clone(),
            vector_scan: self.vector_scan,
            transaction_retry: self.transaction_retry.clone(),
            ..pool_config
        }
    }
}
