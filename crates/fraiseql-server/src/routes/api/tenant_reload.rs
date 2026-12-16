//! The boot reload of stored tenants (#1637).
//!
//! Before the listener opens, every tenant the registry holds is registered again through
//! the checks and the pool build a registration takes, with its domains and its
//! suspension. A tenant that cannot be served is held, with the reason, instead of
//! dropped.

use std::sync::Arc;

use fraiseql_core::{runtime::Executor, schema::TenancyMode};
use fraiseql_error::FraiseQLError;
use tracing::{info, warn};

use super::tenant_admin::{OpenFailure, check_registration, open_tenant};
use crate::{
    routes::graphql::AppState,
    tenancy::{
        pg_store::{PgTenantStore, StoredTenant},
        pool_factory::TenantPoolConfig,
        registry::{HeldTenant, HoldReason, ServedAgain},
        store::TenantRecord,
    },
};

/// What a held tenant's reason says when its own database did not answer: never the URL
/// its references resolved to.
const UNREACHABLE: &str = "no connection could be made with the secrets its `connection_ref` names";

/// A stored tenant held because its database did not answer at boot, and the hold the
/// boot placed: what [`retry`] tries again.
#[derive(Debug)]
pub struct HeldForRetry {
    tenant: StoredTenant,
    seen:   HeldTenant,
}

/// Serve again every tenant `store` holds. Returns the tenants held for the retry.
///
/// # Errors
///
/// The reason the registry could not be read: the boot does not serve without it.
pub async fn restore(state: &AppState, store: &PgTenantStore) -> Result<Vec<HeldForRetry>, String> {
    let stored = store.load().await.map_err(|e| e.to_string())?;
    let Some(registry) = state.tenant_registry() else {
        // `[tenancy.persistence]` requires `[tenancy.runtime]`: configuration refuses this.
        return Err("[tenancy.persistence] is on but there is no tenant registry".to_string());
    };

    let (mut served, mut held) = (0_usize, 0_usize);
    let mut pending = Vec::new();
    for tenant in stored.tenants {
        match build_executor(state, &tenant).await {
            Ok((executor, record)) => {
                registry.upsert_with_quota(&tenant.key, executor, record.quota.clone());
                registry.measure_storage(&tenant.key).await;
                if tenant.suspended {
                    if let Err(e) = registry.suspend(&tenant.key) {
                        warn!(tenant_key = %tenant.key, error = %e, "a stored suspension could not be restored");
                    }
                }
                served += 1;
            },
            Err(reason) => {
                warn!(
                    tenant_key = %tenant.key,
                    retried = reason.retried(),
                    reason = reason.detail(),
                    "a stored tenant is held"
                );
                let schema = tenant
                    .record
                    .as_ref()
                    .ok()
                    .and_then(|record| isolating_schema(&tenant.key, record));
                let retried = reason.retried();
                if registry.hold(&tenant.key, reason, schema, tenant.suspended) {
                    held += 1;
                    if let Some(seen) = registry.held(&tenant.key).filter(|_| retried) {
                        pending.push(HeldForRetry { tenant, seen });
                    }
                }
            },
        }
    }
    // Stored as the admin API normalised them; one that is not a host name is not mapped.
    for (domain, key) in &stored.domains {
        if state.domain_registry().register(domain, key).is_none() {
            warn!(domain = ?domain, tenant_key = %key, "a stored domain is not a host name");
        }
    }
    info!(served, held, domains = stored.domains.len(), "stored tenants restored");
    Ok(pending)
}

/// Try the tenants in `pending` again every `interval`, until each is served, deleted,
/// registered again or refused.
pub async fn retry(state: AppState, mut pending: Vec<HeldForRetry>, interval: std::time::Duration) {
    let Some(registry) = state.tenant_registry().cloned() else {
        return;
    };
    while !pending.is_empty() {
        tokio::time::sleep(interval).await;
        let mut again = Vec::with_capacity(pending.len());
        for held in pending {
            let key = held.tenant.key.as_str();
            // Registered again or deleted since: nothing is left to retry.
            if registry.held(key).as_ref() != Some(&held.seen) {
                continue;
            }
            let outcome = match build_executor(&state, &held.tenant).await {
                Ok((executor, record)) => Ok(ServedAgain {
                    executor,
                    quota: record.quota.clone(),
                }),
                // Still not answering: the hold stands as it was, and is tried again.
                Err(reason) if reason.retried() => {
                    again.push(held);
                    continue;
                },
                Err(reason) => Err(reason),
            };
            let serves = outcome.is_ok();
            if registry.settle_held(key, &held.seen, outcome) {
                if serves {
                    registry.measure_storage(key).await;
                    info!(tenant_key = %key, "a held tenant is served");
                } else {
                    warn!(tenant_key = %key, "a held tenant is refused on retry and stays held");
                }
            }
        }
        pending = again;
    }
}

/// `tenant`'s executor, built as its registration was, or why it is held.
async fn build_executor<'a>(
    state: &AppState,
    tenant: &'a StoredTenant,
) -> Result<(Arc<Executor>, &'a TenantRecord), HoldReason> {
    let record = tenant.record.as_ref().map_err(|e| HoldReason::Refused(e.clone()))?;
    let key = tenant.key.as_str();
    let schema_json = check_registration(state, &record.schema, &record.quota)
        .map_err(|e| HoldReason::Refused(e.error))?;
    let pool_config = resolve(state, key, record).await?;
    let resolved: Vec<String> = std::iter::once(pool_config.connection_string.clone())
        .chain(pool_config.read_replica_urls.iter().cloned())
        .collect();
    let factory = state.tenant_executor_factory().ok_or_else(|| {
        HoldReason::Refused("this server has no tenant executor factory".to_string())
    })?;
    let executor =
        open_tenant(state, factory, key, schema_json, pool_config)
            .await
            .map_err(|failure| match failure {
                OpenFailure::Factory(
                    FraiseQLError::ConnectionPool { .. } | FraiseQLError::Database { .. },
                ) => HoldReason::Unreachable(UNREACHABLE.to_string()),
                OpenFailure::Factory(e) => HoldReason::Refused(scrubbed(&e.to_string(), &resolved)),
                OpenFailure::Ledger(_) => HoldReason::Unreachable(
                    "its function-dispatch ledger could not be created in its database".to_string(),
                ),
            })?;
    Ok((executor, record))
}

/// The pool `record`'s references name for `key`.
#[cfg(feature = "secrets")]
async fn resolve(
    state: &AppState,
    key: &str,
    record: &TenantRecord,
) -> Result<TenantPoolConfig, HoldReason> {
    use crate::tenancy::credentials::ResolveError;

    let resolver = state.tenant_secrets().ok_or_else(|| {
        HoldReason::Refused("this server has no tenant secrets resolver".to_string())
    })?;
    // A secret the backend did not return may be there on a later attempt; a reference
    // outside the tenant's own slot will not be.
    resolver.resolve(key, &record.connection_ref).await.map_err(|e| match e {
        ResolveError::Refused(message) => HoldReason::Refused(message),
        ResolveError::Unavailable(message) => HoldReason::Unreachable(message),
    })
}

/// Without `secrets` there is nothing to resolve through; configuration refuses
/// `[tenancy.persistence]` in such a build.
#[cfg(not(feature = "secrets"))]
#[allow(clippy::unused_async)] // Reason: the same signature as the `secrets` build
async fn resolve(
    _state: &AppState,
    _key: &str,
    _record: &TenantRecord,
) -> Result<TenantPoolConfig, HoldReason> {
    Err(HoldReason::Refused(
        "[tenancy.persistence] needs the `secrets` feature".to_string(),
    ))
}

/// `text` with every URL in `resolved` replaced.
fn scrubbed(text: &str, resolved: &[String]) -> String {
    resolved.iter().fold(text.to_string(), |text, url| {
        text.replace(url.as_str(), "<resolved from connection_ref>")
    })
}

/// The schema `record` isolates `key` in, when it has one: what deleting it leaves behind.
fn isolating_schema(key: &str, record: &TenantRecord) -> Option<String> {
    let schema = fraiseql_core::schema::CompiledSchema::from_json_with_function_operations(
        &record.schema.to_string(),
        false,
    )
    .ok()?;
    (schema.tenancy_mode() == TenancyMode::Schema)
        .then(|| crate::tenancy::schema_isolation::tenant_schema_name(key).ok())
        .flatten()
}

#[cfg(test)]
#[path = "tenant_reload_tests.rs"]
mod tests;
