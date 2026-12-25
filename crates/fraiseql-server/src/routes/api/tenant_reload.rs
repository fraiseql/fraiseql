//! The boot reload of stored tenants (#1637).
//!
//! Before the listener opens, every tenant the registry holds is registered again through
//! the checks and the pool build a registration takes, with its domains and its
//! suspension. A tenant that cannot be served is held, with the reason, instead of
//! dropped. A tenant whose purge began is never served: its purge is finished instead, now
//! or, when its database does not answer, by the retry.

use std::sync::Arc;

use fraiseql_core::{runtime::Executor, schema::TenancyMode};
use fraiseql_error::FraiseQLError;
use tracing::{info, warn};

use super::tenant_admin::{OpenFailure, check_registration, open_tenant};
use crate::{
    routes::graphql::AppState,
    tenancy::{
        audit::AuditActor,
        pg_store::{PgTenantStore, StoredTenant},
        pool_factory::TenantPoolConfig,
        registry::{HeldTenant, HoldReason, ServedAgain},
        store::{TenantChange, TenantRecord},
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
        if tenant.purging {
            if let Some(held) = finish_stored_purge(state, tenant).await {
                pending.push(held);
            }
            continue;
        }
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
            if held.seen.purging {
                if !retry_purge(&state, &held).await {
                    again.push(held);
                }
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

/// Who finishes a purge the boot or the retry takes over: the server itself.
fn system_actor() -> AuditActor {
    AuditActor {
        id:         Some("fraiseql".to_string()),
        actor_type: Some(fraiseql_core::security::ActorType::SystemJob.as_str().to_string()),
        acting_for: None,
    }
}

/// Drop `key`'s schema through `executor`, then delete its stored registration.
async fn purge(state: &AppState, key: &str, executor: &Executor) -> Result<(), String> {
    crate::tenancy::destroy_tenant_schema(key, executor)
        .await
        .map_err(|e| format!("its schema could not be dropped: {e}"))?;
    let store = state
        .tenant_store()
        .ok_or_else(|| "this server has no tenant store".to_string())?;
    let schema = crate::tenancy::schema_isolation::tenant_schema_name(key).ok();
    let payload = serde_json::json!({
        "purged": true,
        "schema_retained": null,
        "schema_dropped": schema,
        "finished_by": "boot",
    });
    store
        .apply(key, TenantChange::Removed, uuid::Uuid::new_v4(), &system_actor(), Some(payload))
        .await
        .map_err(|e| format!("its registration could not be deleted: {e}"))
}

/// Finish the purge of `tenant`, whose purge began before this boot. Returns it held for
/// the retry when its database does not answer.
///
/// When the purge cannot be finished, the tenant is registered as purging, never served,
/// and the next `DELETE ?purge=true` finishes it.
async fn finish_stored_purge(state: &AppState, tenant: StoredTenant) -> Option<HeldForRetry> {
    let registry = state.tenant_registry()?;
    let key = tenant.key.clone();
    match build_executor(state, &tenant).await {
        Ok((executor, record)) => {
            if let Err(reason) = purge(state, &key, &executor).await {
                warn!(tenant_key = %key, reason, "a purge begun before this boot is not finished");
                registry.upsert_with_quota(&key, executor, record.quota.clone());
                if let Err(e) = registry.mark_purging(&key) {
                    warn!(tenant_key = %key, error = %e, "a purging tenant could not be marked");
                }
            } else {
                info!(tenant_key = %key, "a purge begun before this boot is finished");
            }
            None
        },
        Err(reason) => {
            warn!(
                tenant_key = %key,
                reason = reason.detail(),
                "a purge begun before this boot waits for its database"
            );
            let schema = crate::tenancy::schema_isolation::tenant_schema_name(&key).ok();
            if !registry.hold_purging(&key, reason, schema) {
                return None;
            }
            let seen = registry.held(&key)?;
            Some(HeldForRetry { tenant, seen })
        },
    }
}

/// Try again to finish `held`'s purge. Returns `false` while it is still to be tried.
async fn retry_purge(state: &AppState, held: &HeldForRetry) -> bool {
    let key = held.tenant.key.as_str();
    let Ok((executor, _)) = build_executor(state, &held.tenant).await else {
        return false;
    };
    // Admin changes to the key wait for this one.
    let _key = state.tenant_key_locks.lock(key).await;
    let Some(registry) = state.tenant_registry() else {
        return true;
    };
    if registry.held(key).as_ref() != Some(&held.seen) {
        return true;
    }
    match purge(state, key, &executor).await {
        Ok(()) => {
            if registry.remove(key).is_ok() {
                info!(tenant_key = %key, "a held tenant's purge is finished");
            }
            true
        },
        Err(reason) => {
            warn!(tenant_key = %key, reason, "a held tenant's purge is not finished");
            false
        },
    }
}

/// How long an unsettled tenant waits between reads of the store.
const SETTLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Bring this server's memory of `key` to what the store holds: its registration, its
/// suspension, its purge and its domains. The caller holds `key`'s lock.
///
/// A tenant served here is rebuilt from its stored registration when `rebuild` is set,
/// which a change of registration that did not settle asks for; otherwise only its status
/// follows the store. A tenant the store holds and this server does not is built as the
/// boot builds it, or held. A held tenant stays held: its retry serves it.
///
/// # Errors
///
/// The store could not be read: memory is left as it was.
pub(super) async fn bring_to_store(
    state: &AppState,
    key: &str,
    rebuild: bool,
) -> Result<(), FraiseQLError> {
    let (Some(store), Some(registry)) = (state.tenant_store(), state.tenant_registry()) else {
        return Ok(());
    };
    let stored = store.stored(key).await?;
    let served = registry.executor_for_admin(key).is_ok();
    let held = registry.held(key);
    match stored.tenant {
        None => {
            if served || held.is_some() {
                let _ = registry.remove(key);
            }
        },
        Some(tenant) if tenant.purging => {
            if served {
                let _ = registry.mark_purging(key);
            } else if !held.as_ref().is_some_and(|held| held.purging) {
                if held.is_some() {
                    let _ = registry.remove(key);
                }
                let schema = crate::tenancy::schema_isolation::tenant_schema_name(key).ok();
                let reason = HoldReason::Refused(
                    "its purge began: the next DELETE ?purge=true or the next boot finishes it"
                        .to_string(),
                );
                let _ = registry.hold_purging(key, reason, schema);
            }
        },
        Some(tenant) => {
            if (served && rebuild) || (!served && held.is_none()) {
                match build_executor(state, &tenant).await {
                    Ok((executor, record)) => {
                        registry.upsert_with_quota(key, executor, record.quota.clone());
                        registry.measure_storage(key).await;
                    },
                    Err(reason) => {
                        let schema = tenant
                            .record
                            .as_ref()
                            .ok()
                            .and_then(|record| isolating_schema(key, record));
                        let _ = registry.remove(key);
                        let _ = registry.hold(key, reason, schema, tenant.suspended);
                    },
                }
            }
            if registry.executor_for_admin(key).is_ok() {
                let _ = if tenant.suspended {
                    registry.suspend(key)
                } else {
                    registry.resume(key)
                };
            }
        },
    }
    let domains = state.domain_registry();
    for domain in domains.domains_of(key) {
        if !stored.domains.contains(&domain) {
            let _ = domains.remove(&domain);
        }
    }
    for domain in &stored.domains {
        if domains.lookup(domain).as_deref() != Some(key) {
            let _ = domains.register(domain, key);
        }
    }
    registry.settle(key);
    Ok(())
}

/// Bring every unsettled tenant to the store, for as long as the server runs: idle until a
/// change leaves a tenant unsettled, then reading the store every [`SETTLE_INTERVAL`] until
/// none is. Spawned once at boot, on the server's task set, so a graceful shutdown ends it.
pub async fn settle(state: AppState) {
    loop {
        state.tenant_settle_wake.notified().await;
        settle_while_unsettled(&state, SETTLE_INTERVAL).await;
    }
}

/// Read the store for each unsettled tenant every `interval`, until none is unsettled.
/// Each read takes the tenant's lock, and none sleeps holding it. A tenant whose store
/// stays unreadable is logged when it first fails and when it settles, not at every read.
pub(super) async fn settle_while_unsettled(state: &AppState, interval: std::time::Duration) {
    let Some(registry) = state.tenant_registry().cloned() else {
        return;
    };
    let mut failing = std::collections::HashSet::new();
    loop {
        let unsettled = registry.unsettled_keys();
        if unsettled.is_empty() {
            return;
        }
        tokio::time::sleep(interval).await;
        for key in unsettled {
            let _key = state.tenant_key_locks.lock(&key).await;
            if !registry.is_unsettled(&key) {
                failing.remove(&key);
                continue;
            }
            match bring_to_store(state, &key, true).await {
                Ok(()) => {
                    failing.remove(&key);
                    info!(tenant_key = %key, "an unsettled tenant is served as stored");
                },
                Err(e) => {
                    if failing.insert(key.clone()) {
                        warn!(tenant_key = %key, error = %e, "an unsettled tenant's registry is unreadable; reading again until it answers");
                    }
                },
            }
        }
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
