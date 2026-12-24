//! Tenant management admin API endpoints.
//!
//! All endpoints require multi-tenant mode to be enabled (tenant registry present
//! in `AppState`). When disabled, they return 404 to avoid leaking the feature.
//!
//! Write endpoints (PUT, DELETE) require `admin_token`.
//! Read endpoints (GET, health) accept `admin_readonly_token` or `admin_token`.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use dashmap::DashMap;
use fraiseql_core::{schema::TenancyMode, security::ActorType};
use fraiseql_error::FraiseQLError;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    extractors::OptionalSecurityContext,
    routes::{api::types::ApiError, graphql::AppState},
    tenancy::{
        audit::{AuditActor, TenantEventKind},
        connection_ref::TenantConnectionRef,
        key::normalise_host,
        pool_factory::TenantPoolConfig,
        registry::{ActorCostBudget, TenantQuota, TenantStatus},
        store::{ApplyError, TenantChange, TenantRecord},
    },
};

/// Resolve the actor behind a tenant-admin operation for the audit trail (#390).
///
/// Prefers the request's `SecurityContext` (a JWT principal, with its derived
/// actor classification + any delegated user). Admin endpoints gated only by the
/// static admin token carry no `SecurityContext`, so they record a synthetic
/// `admin_token` service-account actor — honest, and it fills the field that
/// would otherwise stay NULL.
fn audit_actor(ctx: &OptionalSecurityContext) -> AuditActor {
    ctx.0.as_ref().map_or_else(
        || AuditActor {
            id:         Some("admin_token".to_string()),
            actor_type: Some(ActorType::ServiceAccount.as_str().to_string()),
            acting_for: None,
        },
        |c| AuditActor {
            id:         Some(c.user_id.as_str().to_string()),
            actor_type: Some(c.actor_type().as_str().to_string()),
            acting_for: c.acting_for(),
        },
    )
}

/// One lock per tenant key, or per domain, held by an admin change from before it reads
/// what is registered until both the store and memory hold its result.
///
/// Every change reads the registry in memory, writes the store, then changes memory. Two
/// changes to one tenant, or to one domain, that interleave between those steps serve what
/// the store did not keep: a replacement applied after a deletion re-inserts the tenant, a
/// resumption applied after a suspension serves a tenant stored suspended, and of two
/// mappings of one domain the host can route to the one the store replaced. So each change
/// holds its locks across all three steps:
///
/// - a registration, a deletion, a suspension and a resumption hold their tenant's key, a
///   registration from before its pool is built;
/// - a domain change holds the domain's lock, then the key of every tenant it touches (the tenant
///   it maps the domain to and the one it maps it from), in sorted order. Locks are always taken
///   domain first, then keys in order, so no two changes each wait for a lock the other holds.
///
/// A deletion holds its key while it checks that no domain maps to the tenant, and a domain
/// change to that tenant waits for the same key, so none is mapped in between.
///
/// One map per [`AppState`] for keys and one for domains, shared by its clones: two servers
/// in one process lock nothing of each other's.
#[derive(Debug, Default)]
pub(crate) struct TenantKeyLocks(DashMap<String, Arc<tokio::sync::Mutex<()>>>);

/// Holds a key's lock until dropped; the key's entry goes with its last holder.
pub(super) struct KeyLock {
    locks: Arc<TenantKeyLocks>,
    key:   String,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl TenantKeyLocks {
    /// Wait for `key`'s lock.
    pub(super) async fn lock(self: &Arc<Self>, key: &str) -> KeyLock {
        let lock = self.0.entry(key.to_string()).or_default().clone();
        KeyLock {
            locks: Arc::clone(self),
            key:   key.to_string(),
            guard: Some(lock.lock_owned().await),
        }
    }

    /// Whether `key` has an entry: some change holds or awaits its lock.
    #[cfg(all(test, feature = "secrets"))]
    pub(super) fn has(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// How many hold or await `key`'s lock, the map's own reference included.
    #[cfg(test)]
    pub(super) fn holders(&self, key: &str) -> usize {
        self.0.get(key).map_or(0, |lock| Arc::strong_count(&lock))
    }
}

impl Drop for KeyLock {
    fn drop(&mut self) {
        drop(self.guard.take());
        self.locks.0.remove_if(&self.key, |_, lock| Arc::strong_count(lock) == 1);
    }
}

/// The locks a change to `domain` holds: the domain's, then the key of the tenant it maps to
/// now and of `to`, the tenant it is mapped to, in sorted order.
///
/// The tenant it maps to is read once the domain's lock is held, so no other change to the
/// domain moves it in between.
///
/// Each tenant an earlier change left unsettled is brought to the store before the change
/// decides.
async fn domain_locks(
    state: &AppState,
    domain: &str,
    to: Option<&str>,
) -> Result<Vec<KeyLock>, ApiError> {
    let mut held = vec![state.tenant_domain_locks.lock(domain).await];
    let mut keys: Vec<String> = state.domain_registry().lookup(domain).into_iter().collect();
    keys.extend(to.map(str::to_string));
    keys.sort_unstable();
    keys.dedup();
    for key in &keys {
        held.push(state.tenant_key_locks.lock(key).await);
    }
    for key in &keys {
        settle_first(state, key).await?;
    }
    Ok(held)
}

/// The code a change whose outcome is unknown is answered with (503).
pub(crate) const CHANGE_OUTCOME_UNKNOWN: &str = "CHANGE_OUTCOME_UNKNOWN";

/// Run an admin change to its end, whatever happens to the request that asked for it.
///
/// A client that disconnects, or a request timeout, drops the request's future. A change
/// dropped between its store write and its memory update would leave the tenant stored
/// one way and served another until a restart, so the change runs as a task of its own and
/// the request only waits for it. The change keeps its locks until its store write
/// returns, so a store that does not answer holds back later changes to the same tenant
/// or domain until it does.
async fn to_the_end<T: Send + 'static>(
    change: impl std::future::Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(change).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a tenant change did not finish");
        Err(ApiError::internal_error("the tenant change did not finish"))
    })
}

/// Make `change` to `key`: written with its event through the tenant store first, when
/// there is one, then applied in memory by `apply`.
///
/// What is served follows what the store holds:
///
/// - a write that committed is applied, `apply` running;
/// - one that did not commit answers 503, or 409 with the store's reason when the store refused it
///   before writing (a purge while a domain maps to the tenant), and memory is brought to what the
///   store holds of the tenant;
/// - one whose commit was sent and not answered is asked about once, by the id its event was
///   written with, and is then one of the two above. When the store cannot answer, the answer is
///   [`CHANGE_OUTCOME_UNKNOWN`] (503): memory is brought to what the store holds if it can be read,
///   and otherwise the tenant is refused until it can.
///
/// Without a store, the event goes to the audit log after `apply`, and a failure there is
/// only logged.
async fn write_through(
    state: &AppState,
    key: &str,
    change: TenantChange,
    ctx: &OptionalSecurityContext,
    payload: Option<serde_json::Value>,
    apply: impl FnOnce() -> Result<(), ApiError>,
) -> Result<(), ApiError> {
    let actor = audit_actor(ctx);
    let Some(store) = state.tenant_store() else {
        apply()?;
        if let Some(audit_log) = state.tenant_audit_log() {
            if let Err(e) = audit_log.record(key, change.event(), Some(&actor), payload).await {
                tracing::warn!(tenant_key = %key, error = %e, "failed to record audit event");
            }
        }
        return Ok(());
    };
    let registration = matches!(change, TenantChange::Created(_) | TenantChange::ConfigChanged(_));
    let change_id = uuid::Uuid::new_v4();
    let not_changed = || {
        ApiError::new(
            format!("tenant '{key}' was not changed: the tenant registry could not be written"),
            "SERVICE_UNAVAILABLE",
        )
    };
    let unknown = match store.apply(key, change, change_id, &actor, payload).await {
        Ok(()) => return apply(),
        Err(ApplyError::NotCommitted(FraiseQLError::Conflict { message })) => {
            follow_store(state, key, registration, false).await;
            return Err(ApiError::conflict(message));
        },
        Err(ApplyError::NotCommitted(e)) => {
            tracing::warn!(tenant_key = %key, %change_id, error = %e, "tenant store write failed");
            follow_store(state, key, registration, false).await;
            return Err(not_changed());
        },
        Err(ApplyError::Unknown(e)) => e,
    };
    tracing::warn!(tenant_key = %key, %change_id, error = %unknown, "tenant store commit unanswered");
    match store.committed(key, change_id).await {
        Ok(true) => {
            tracing::warn!(tenant_key = %key, %change_id, "an unanswered tenant store commit committed: applied");
            apply()
        },
        Ok(false) => {
            follow_store(state, key, registration, false).await;
            Err(not_changed())
        },
        Err(read) => {
            tracing::warn!(tenant_key = %key, %change_id, error = %read, "tenant registry could not be read back");
            let served = if follow_store(state, key, registration, true).await {
                "This server now serves the tenant as the registry holds it"
            } else {
                "This server refuses the tenant until the registry can be read"
            };
            Err(ApiError::new(
                format!(
                    "the change to tenant '{key}' may or may not be stored: the tenant \
                     registry could not be read back. {served}; its events show whether the \
                     change was stored"
                ),
                CHANGE_OUTCOME_UNKNOWN,
            ))
        },
    }
}

/// Bring memory of `key` to what the store holds, after a change that did not settle.
/// Returns whether it was. When the store cannot be read and `unsettle` is set (the
/// change's outcome is unknown), `key` is refused until a read succeeds; otherwise memory,
/// which the change left as it was, stands.
async fn follow_store(state: &AppState, key: &str, rebuild: bool, unsettle: bool) -> bool {
    match super::tenant_reload::bring_to_store(state, key, rebuild).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(tenant_key = %key, error = %e, "tenant registry could not be read");
            if unsettle {
                if let Some(registry) = state.tenant_registry() {
                    registry.unsettle(key);
                    super::tenant_reload::settle_later(state.clone(), key.to_string());
                }
            }
            false
        },
    }
}

/// Before a change to `key`: when an earlier change left it unsettled, bring memory to the
/// store first, so the change decides from what is stored. The caller holds `key`'s lock.
async fn settle_first(state: &AppState, key: &str) -> Result<(), ApiError> {
    let unsettled = state.tenant_registry().is_some_and(|registry| registry.is_unsettled(key));
    if !unsettled {
        return Ok(());
    }
    super::tenant_reload::bring_to_store(state, key, true).await.map_err(|e| {
        tracing::warn!(tenant_key = %key, error = %e, "tenant registry could not be read");
        ApiError::new(
            format!(
                "tenant '{key}' was not changed: an earlier change's outcome is not known, and \
                 the tenant registry cannot be read to learn it"
            ),
            "SERVICE_UNAVAILABLE",
        )
    })
}

/// 404 unless `key` is registered or held.
fn known(registry: &crate::tenancy::TenantExecutorRegistry, key: &str) -> Result<(), ApiError> {
    registry
        .tenant_status(key)
        .map(drop)
        .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
}

// ── Request / Response types ─────────────────────────────────────────────

/// Body for `PUT /api/v1/admin/tenants/{key}`.
///
/// `deny_unknown_fields`: a registration that names a setting this server does not
/// have must fail, not silently register a tenant configured differently from what
/// the caller asked for.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantRegistrationRequest {
    /// Compiled schema JSON (the full `schema.compiled.json` contents).
    pub schema: serde_json::Value,
    /// Database connection configuration for this tenant, its URL included. Refused with
    /// `[tenancy.persistence]` enabled, where the registration is stored: send
    /// `connection_ref`.
    #[serde(default)]
    pub connection: Option<TenantPoolConfig>,
    /// The tenant's connection, named by references into the secrets backend. Required
    /// with `[tenancy.persistence]` enabled, refused without it.
    #[serde(default)]
    pub connection_ref: Option<TenantConnectionRef>,
    /// Maximum requests per second (token bucket rate). `None` = unlimited.
    #[serde(default)]
    pub max_requests_per_sec: Option<u32>,
    /// Maximum concurrent in-flight requests. `None` = unlimited.
    #[serde(default)]
    pub max_concurrent: Option<u32>,
    /// Maximum storage in bytes, enforced (#633). Schema-mode tenancy only; refused for a
    /// tenant whose schema is not. `None` = no quota. The old `max_storage_bytes_advisory`
    /// key is refused (`deny_unknown_fields`), and the refusal lists this one.
    #[serde(default)]
    pub max_storage_bytes: Option<u64>,
    /// Maximum estimated cost of a single GraphQL operation (#379). `None` = no
    /// cost budget.
    #[serde(default)]
    pub cost_budget: Option<usize>,
    /// Rolling per-minute cost budget (#379): total estimated cost the tenant
    /// may spend per fixed 60-second window. `None` = no window budget.
    #[serde(default)]
    pub cost_budget_per_minute: Option<usize>,
    /// Per-actor-class budget overrides (#966), keyed by the `snake_case` actor
    /// token (`human_user`, `service_account`, `ai_agent`, `system_job`).
    ///
    /// A class listed here gets its own per-request ceiling and its own rolling
    /// window, independent of the tenant-wide ones — so a batch job cannot spend
    /// the allowance the humans are drawing on. An override that sets neither
    /// number is refused, not stored.
    #[serde(default)]
    pub cost_budget_per_actor: std::collections::HashMap<ActorType, ActorCostBudget>,
    /// Open `WebSocket` subscription connections this tenant's authenticated principals
    /// may hold at once: a positive number or `"unlimited"`. `None` = the server's
    /// `[subscriptions] max_connections_per_tenant`; `0` is refused.
    #[serde(default)]
    pub max_subscription_connections: Option<fraiseql_core::schema::ConnectionCap>,
}

/// Response for tenant write operations.
#[derive(Debug, Serialize)]
pub struct TenantResponse {
    /// The tenant key.
    pub key:             String,
    /// What happened: `"created"`, `"updated"`, `"removed_schema_retained"`, or
    /// `"removed_and_purged"`.
    pub status:          &'static str,
    /// The PostgreSQL schema this tenant's data lives in, when deletion left it in
    /// place. Present precisely when an operator still has data to deal with —
    /// deletion used to answer `"removed"` and say nothing about the surviving
    /// schema, which read as a completed erasure (#859).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_retained: Option<String>,
    /// The PostgreSQL schema that was dropped, when `?purge=true` was given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema_dropped:  Option<String>,
}

impl TenantResponse {
    /// An outcome that touches no schema: registration, suspension, resumption.
    const fn status_only(key: String, status: &'static str) -> Self {
        Self {
            key,
            status,
            schema_retained: None,
            schema_dropped: None,
        }
    }
}

/// Query parameters for `DELETE /api/v1/admin/tenants/{key}`.
#[derive(Debug, Deserialize)]
pub struct DeleteTenantQuery {
    /// Also drop the tenant's PostgreSQL schema and everything in it.
    ///
    /// Defaults to `false`, and deliberately so: `DROP SCHEMA … CASCADE` is
    /// irreversible and there is no undo. Deletion without this flag deregisters
    /// the tenant and reports `schema_retained` so the operator knows the data is
    /// still there. Only in `tenancy.mode = "schema"` does this have any meaning;
    /// in other modes the tenant owns no schema and the flag is refused rather
    /// than silently ignored.
    #[serde(default)]
    pub purge: bool,
}

/// Response for `GET /api/v1/admin/tenants/{key}`.
#[derive(Debug, Serialize)]
pub struct TenantMetadata {
    /// The tenant key.
    pub key:            String,
    /// Tenant lifecycle status (`"active"`, `"suspended"` or `"held"`).
    pub status:         &'static str,
    /// Number of queries in the tenant's compiled schema.
    pub query_count:    usize,
    /// Number of mutations in the tenant's compiled schema.
    pub mutation_count: usize,
    /// Why the tenant is held, when its status is `"held"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held:           Option<HeldMetadata>,
}

/// A held tenant's hold, as `GET /api/v1/admin/tenants/{key}` and the tenant list report it.
#[derive(Debug, Serialize)]
pub struct HeldMetadata {
    /// What failed when it was restored.
    pub reason:          String,
    /// Whether the server retries it in the background.
    pub retried:         bool,
    /// When it was held, in seconds since the Unix epoch.
    pub since_unix_secs: u64,
}

impl From<&crate::tenancy::registry::HeldTenant> for HeldMetadata {
    fn from(hold: &crate::tenancy::registry::HeldTenant) -> Self {
        Self {
            reason:          hold.reason.detail().to_string(),
            retried:         hold.reason.retried(),
            since_unix_secs: hold
                .since
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs()),
        }
    }
}

/// A held tenant in `GET /api/v1/admin/tenants`: its key and its hold.
#[derive(Debug, Serialize)]
pub struct HeldTenantEntry {
    /// The tenant key.
    pub key:  String,
    /// Its hold.
    #[serde(flatten)]
    pub hold: HeldMetadata,
}

/// Response for `GET /api/v1/admin/tenants`.
#[derive(Debug, Serialize)]
pub struct TenantListResponse {
    /// All registered tenant keys.
    pub tenants: Vec<String>,
    /// Number of registered tenants.
    pub count:   usize,
    /// The tenants among them that are held, stored but not restored, each with its hold.
    pub held:    Vec<HeldTenantEntry>,
}

/// Response for `GET /api/v1/admin/tenants/{key}/health`.
#[derive(Debug, Serialize)]
pub struct TenantHealthResponse {
    /// The tenant key.
    pub key:    String,
    /// Health status.
    pub status: &'static str,
}

/// Query parameters for `GET /api/v1/admin/tenants/{key}/events`.
#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    /// Maximum number of events to return (default: 50, max: 200).
    #[serde(default = "default_events_limit")]
    pub limit:  usize,
    /// Offset for pagination (default: 0).
    #[serde(default)]
    pub offset: usize,
}

const fn default_events_limit() -> usize {
    50
}

/// Response for `GET /api/v1/admin/tenants/{key}/events`.
#[derive(Debug, Serialize)]
pub struct TenantEventsResponse {
    /// The tenant key.
    pub key:    String,
    /// The events, newest first.
    pub events: Vec<crate::tenancy::audit::TenantEvent>,
    /// Total number of events returned.
    pub count:  usize,
}

/// Body for `PUT /api/v1/admin/domains/{domain}`.
#[derive(Debug, Deserialize)]
pub struct DomainRegistrationRequest {
    /// The tenant key to map this domain to.
    pub tenant_key: String,
}

/// Response for domain write operations.
#[derive(Debug, Serialize)]
pub struct DomainResponse {
    /// The domain name.
    pub domain:     String,
    /// Whether this was `"registered"` or `"removed"`.
    pub status:     &'static str,
    /// The tenant key the domain maps to (omitted on removal).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tenant_key: Option<String>,
}

/// Response for `GET /api/v1/admin/domains`.
#[derive(Debug, Serialize)]
pub struct DomainListResponse {
    /// All registered domain → tenant key mappings.
    pub domains: Vec<DomainMapping>,
    /// Number of registered domains.
    pub count:   usize,
}

/// A single domain → tenant key mapping.
#[derive(Debug, Serialize)]
pub struct DomainMapping {
    /// The custom domain.
    pub domain:     String,
    /// The tenant key it resolves to.
    pub tenant_key: String,
}

// ── Handlers ─────────────────────────────────────────────────────────────

/// `PUT /api/v1/admin/tenants/{key}` — register or update a tenant.
///
/// Accepts compiled schema JSON and connection configuration in a single request.
/// Returns `"created"` or `"updated"` status.
///
/// Uses the `TenantExecutorFactory` stored in `AppState` to construct the
/// executor, avoiding the need for `A: FromPoolConfig` on the handler.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled, 400 for invalid
/// schema JSON, or 503 if the connection cannot be established.
pub async fn upsert_tenant_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: OptionalSecurityContext,
    Json(body): Json<TenantRegistrationRequest>,
) -> Result<Json<TenantResponse>, ApiError> {
    // Boxed: a registration builds a pool and a schema, a large future to move.
    to_the_end(Box::pin(upsert_tenant(state, key, ctx, body))).await
}

/// [`upsert_tenant_handler`], run to its end.
async fn upsert_tenant(
    state: AppState,
    key: String,
    ctx: OptionalSecurityContext,
    body: TenantRegistrationRequest,
) -> Result<Json<TenantResponse>, ApiError> {
    // Reject keys that the header validator would accept but schema-mode
    // provisioning would later reject, so the drift surfaces at registration
    // time rather than at the first schema-mode DDL job (#333).
    crate::tenancy::key::validate_tenant_key(&key)
        .map_err(|e| ApiError::validation_error(e.to_string()))?;

    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;
    // Held from before the pool is built and the schema provisioned, so a deletion of the
    // key cannot run between the provisioning and the registration.
    let _key = state.tenant_key_locks.lock(&key).await;
    settle_first(&state, &key).await?;
    refuse_purging(registry, &key)?;

    let factory = state
        .tenant_executor_factory()
        .ok_or_else(|| ApiError::internal_error("tenant executor factory not configured"))?;

    let quota = TenantQuota {
        max_requests_per_sec:         body.max_requests_per_sec,
        max_concurrent:               body.max_concurrent,
        max_storage_bytes:            body.max_storage_bytes,
        cost_budget:                  body.cost_budget,
        cost_budget_per_minute:       body.cost_budget_per_minute,
        cost_budget_per_actor:        body.cost_budget_per_actor.clone(),
        max_subscription_connections: body.max_subscription_connections,
    };
    let schema_json = check_registration(&state, &body.schema, &quota)?;

    // One body shape per mode. A stored registration names its credentials by reference,
    // resolved here before any pool is built; a URL sent to a server that stores tenants
    // would be stored, and a reference sent to one that does not would be read by nothing.
    let (pool_config, connection_ref) =
        tenant_connection(&state, &key, body.connection, body.connection_ref).await?;
    // The URLs the references resolved to, kept out of every answer below.
    let resolved: Vec<String> = if connection_ref.is_some() {
        std::iter::once(pool_config.connection_string.clone())
            .chain(pool_config.read_replica_urls.iter().cloned())
            .collect()
    } else {
        Vec::new()
    };

    let executor = open_tenant(&state, factory, &key, schema_json, pool_config)
        .await
        .map_err(|failure| match failure {
            OpenFailure::Factory(e) => factory_error(&key, &e, &resolved),
            OpenFailure::Ledger(e) => ApiError::new(
                format!(
                    "Function dispatch ledger (_fraiseql_function_dispatch) could not be created: {e}"
                ),
                "SERVICE_UNAVAILABLE",
            ),
        })?;

    if let Some(connection_ref) = connection_ref {
        let record = Box::new(TenantRecord {
            schema: body.schema,
            connection_ref,
            quota: quota.clone(),
        });
        // A held tenant is stored, so registering it again changes it.
        let change = if registry.tenant_status(&key).is_ok() {
            TenantChange::ConfigChanged(record)
        } else {
            TenantChange::Created(record)
        };
        let status = if matches!(change, TenantChange::Created(_)) {
            "created"
        } else {
            "updated"
        };
        write_through(&state, &key, change, &ctx, None, || {
            registry.upsert_with_quota(&key, executor, quota);
            Ok(())
        })
        .await?;
        registry.measure_storage(&key).await;
        info!(tenant_key = %key, status, "tenant executor registered and stored");
        return Ok(Json(TenantResponse::status_only(key, status)));
    }

    let was_insert = registry.upsert_with_quota(&key, executor, quota);
    // #633: measured now, so a tenant registered over its quota is refused its first write.
    registry.measure_storage(&key).await;
    let status = if was_insert { "created" } else { "updated" };

    info!(tenant_key = %key, status, "tenant executor registered");

    // Record audit event (fire-and-forget — audit failure must not block the operation)
    if let Some(audit_log) = state.tenant_audit_log() {
        let event = if was_insert {
            TenantEventKind::Created
        } else {
            TenantEventKind::ConfigChanged
        };
        if let Err(e) = audit_log.record(&key, event, Some(&audit_actor(&ctx)), None).await {
            tracing::warn!(tenant_key = %key, error = %e, "failed to record audit event");
        }
    }

    Ok(Json(TenantResponse::status_only(key, status)))
}

/// The checks a registration passes before any pool is built: its schema loads, the static
/// schema gates accept it, and its quota can enforce something. The boot runs the same
/// checks on each stored tenant. Returns the schema as the factory takes it.
///
/// # Errors
///
/// A validation error naming the check that refused.
pub(crate) fn check_registration(
    state: &AppState,
    schema: &serde_json::Value,
    quota: &TenantQuota,
) -> Result<String, ApiError> {
    let schema_json = serde_json::to_string(schema)
        .map_err(|e| ApiError::validation_error(format!("invalid schema JSON: {e}")))?;

    // The static half of the schema gates boot and reload run, under what this tenant is
    // served with: checked before the factory runs, so a refused schema leaves no pool
    // behind. The factory runs the live half, against the tenant's own database.
    //
    // The boot-only subsystem checks (explain, state encryption, PKCE, OIDC, the rate
    // limiter, the client address, inbound webhooks, revocation, trusted documents) are not
    // run: each builds a server subsystem once, from the server's own schema, and a
    // registration builds none.
    let compiled = fraiseql_core::schema::CompiledSchema::from_json_with_function_operations(
        &schema_json,
        false,
    )
    .map_err(|e| ApiError::validation_error(format!("invalid schema: {e}")))?;
    // The load checked the schema's session variables against the headers the schema
    // itself names. A tenant's requests are admitted by this server, which reads a
    // credential from the headers it is configured with, so those are refused too.
    let served_with = crate::admission::credential::SecretHeaders::of(state);
    let served_with: Vec<&str> =
        served_with.as_slice().iter().map(axum::http::HeaderName::as_str).collect();
    compiled
        .validate_session_variables(&served_with)
        .map_err(|e| ApiError::validation_error(format!("invalid schema: {e}")))?;
    crate::server::schema_gates::check_static(&compiled, &registration_gates(state))
        .map_err(ApiError::validation_error)?;

    // Refuse a quota that cannot enforce anything *before* provisioning the
    // executor (#966). Tenants are registered here rather than from a config
    // file, so this endpoint is where "a configured-but-unconsumed budget is an
    // error, not a silent no-op" lands — the registration-time analogue of a boot
    // refusal. Checked ahead of the factory call so a rejected registration does
    // not leave a connection pool behind.
    quota.validate().map_err(ApiError::validation_error)?;

    // #633: a storage quota is measured on the tenant's schema, which exists only in
    // schema-mode tenancy. A row-mode tenant shares its tables, so nothing could be
    // measured and the quota would never bind: refused, not stored.
    if quota.max_storage_bytes.is_some() && compiled.tenancy_mode() != TenancyMode::Schema {
        return Err(ApiError::validation_error(
            "`max_storage_bytes` needs schema-mode tenancy (`[tenancy] mode = \
             \"schema\"`): it is measured on the tenant's own schema, and this tenant's \
             schema is not in schema mode",
        ));
    }
    Ok(schema_json)
}

/// Why a tenant's executor could not be built.
pub(crate) enum OpenFailure {
    /// The factory refused the tenant, or could not reach its database.
    Factory(fraiseql_error::FraiseQLError),
    /// Its function-dispatch ledger could not be created in its database.
    Ledger(String),
}

/// Build `key`'s executor from a checked schema and its pool, as a registration and the
/// boot both do.
///
/// # Errors
///
/// [`OpenFailure`] naming the step that failed.
pub(crate) async fn open_tenant(
    state: &AppState,
    factory: &crate::tenancy::TenantExecutorFactory,
    key: &str,
    schema_json: String,
    pool_config: TenantPoolConfig,
) -> Result<std::sync::Arc<fraiseql_core::runtime::Executor>, OpenFailure> {
    // #1333: the config a tenant runs under is read here, from the executor the server
    // is serving with *now* — not captured when the factory was built, which is before
    // `prepare_functions_runtime` rebuilds the executor to install the before:mutation
    // gate.
    let runtime_config = state.executor().config().clone();
    // Whether this server's writes record their function dispatches.
    let records_dispatches = runtime_config
        .after_mutation_observer
        .as_deref()
        .and_then(fraiseql_core::runtime::AfterMutationObserver::ledger_lease)
        .is_some();

    let executor = factory(key.to_string(), schema_json, pool_config, runtime_config)
        .await
        .map_err(OpenFailure::Factory)?;

    // A tenant's writes record their function dispatches where its connections
    // resolve the ledger (its own schema, in schema mode). Created before the tenant serves,
    // or its first triggering write would fail on a missing table.
    if records_dispatches {
        executor
            .provision_dispatch_ledger()
            .await
            .map_err(|e| OpenFailure::Ledger(e.to_string()))?;
    }
    Ok(executor)
}

/// The pool a registration names, and its `connection_ref` when it is to be stored.
async fn tenant_connection(
    state: &AppState,
    key: &str,
    connection: Option<TenantPoolConfig>,
    connection_ref: Option<TenantConnectionRef>,
) -> Result<(TenantPoolConfig, Option<TenantConnectionRef>), ApiError> {
    if state.tenant_store().is_none() {
        return match (connection, connection_ref) {
            (_, Some(_)) => Err(ApiError::validation_error(
                "`connection_ref` needs [tenancy.persistence] enabled: this server keeps \
                 tenants in memory only, so send `connection`",
            )),
            (Some(connection), None) => Ok((connection, None)),
            (None, None) => Err(ApiError::validation_error("`connection` is required")),
        };
    }
    if connection.is_some() {
        return Err(ApiError::validation_error(
            "`connection` is refused with [tenancy.persistence] enabled: a registration is \
             stored, so it names its credentials by `connection_ref`, never by URL",
        ));
    }
    let connection_ref = connection_ref.ok_or_else(|| {
        ApiError::validation_error(
            "`connection_ref` is required with [tenancy.persistence] enabled",
        )
    })?;
    let pool_config = resolve_connection_ref(state, key, &connection_ref).await?;
    Ok((pool_config, Some(connection_ref)))
}

/// `connection_ref` resolved through the server's secrets backend.
#[cfg(feature = "secrets")]
async fn resolve_connection_ref(
    state: &AppState,
    key: &str,
    connection_ref: &TenantConnectionRef,
) -> Result<TenantPoolConfig, ApiError> {
    use crate::tenancy::credentials::ResolveError;

    let resolver = state
        .tenant_secrets()
        .ok_or_else(|| ApiError::internal_error("tenant secrets resolver not configured"))?;
    resolver.resolve(key, connection_ref).await.map_err(|e| match e {
        ResolveError::Refused(message) => ApiError::validation_error(message),
        ResolveError::Unavailable(message) => ApiError::new(
            format!("tenant '{key}' was not registered: {message}"),
            "SERVICE_UNAVAILABLE",
        ),
    })
}

/// Without `secrets` there is nothing to resolve through; configuration refuses
/// `[tenancy.persistence]` in such a build.
#[cfg(not(feature = "secrets"))]
async fn resolve_connection_ref(
    _state: &AppState,
    _key: &str,
    _connection_ref: &TenantConnectionRef,
) -> Result<TenantPoolConfig, ApiError> {
    Err(ApiError::internal_error("[tenancy.persistence] needs the `secrets` feature"))
}

/// The answer to a factory failure. When the pool's URLs were resolved from references
/// (`resolved` is not empty), a connection failure says only that it failed, and any other
/// failure whose text carries one of those URLs is answered the same way.
fn factory_error(key: &str, e: &fraiseql_error::FraiseQLError, resolved: &[String]) -> ApiError {
    use fraiseql_error::FraiseQLError;

    let connection =
        matches!(e, FraiseQLError::ConnectionPool { .. } | FraiseQLError::Database { .. });
    let text = e.to_string();
    if !resolved.is_empty()
        && (connection || resolved.iter().any(|url| text.contains(url.as_str())))
    {
        let scrubbed = resolved
            .iter()
            .fold(text, |text, url| text.replace(url.as_str(), "<resolved from connection_ref>"));
        tracing::warn!(tenant_key = %key, error = %scrubbed, "a stored tenant's pool could not be built");
        return ApiError::new(
            format!(
                "tenant '{key}' was not registered: no connection could be made with the \
                 secrets its `connection_ref` names"
            ),
            "SERVICE_UNAVAILABLE",
        );
    }
    match e {
        FraiseQLError::Parse { .. } | FraiseQLError::Validation { .. } => {
            ApiError::validation_error(text)
        },
        FraiseQLError::ConnectionPool { .. } | FraiseQLError::Database { .. } => {
            ApiError::new(format!("Connection failed: {text}"), "SERVICE_UNAVAILABLE")
        },
        _ => ApiError::internal_error(text),
    }
}

/// The context a tenant's schema gates run under: boot's, with the tenant's cache
/// ([`TENANT_CACHE_ENABLED`](crate::tenancy::TENANT_CACHE_ENABLED)) and the server's
/// enrichment resolver.
pub(crate) fn registration_gates(state: &AppState) -> crate::server::schema_gates::GateContext {
    let gates = state
        .schema_gates
        .clone()
        .with_cache_enabled(crate::tenancy::TENANT_CACHE_ENABLED);
    #[cfg(feature = "auth")]
    {
        gates.with_resolves_enrichment(state.identity.resolves_enrichment())
    }
    #[cfg(not(feature = "auth"))]
    {
        gates
    }
}

/// `DELETE /api/v1/admin/tenants/{key}` — remove a tenant.
///
/// In-flight requests on the old executor complete via Arc semantics.
///
/// # What this does and does not destroy
///
/// By default this deregisters the tenant and **retains its data**. In
/// `tenancy.mode = "schema"` the response then carries `schema_retained` naming
/// the PostgreSQL schema that is still there, so an operator cannot read the
/// result as a completed erasure — which is exactly what the previous
/// `{"status":"removed"}` invited, while `destroy_tenant_schema` sat in the
/// codebase with no callers (#859).
///
/// `?purge=true` additionally runs `DROP SCHEMA … CASCADE`. That is irreversible,
/// so it is opt-in, it is resolved through the tenant's own adapter **before** the
/// registry entry is dropped, and a failure aborts the whole operation with the
/// tenant left registered — never a success response over surviving data.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the tenant
/// key is not found; 409 naming them while domains map to the tenant; 400 if
/// `?purge=true` is given for a tenant that owns no schema; 500 if the schema
/// drop fails.
pub async fn delete_tenant_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(params): Query<DeleteTenantQuery>,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    to_the_end(delete_tenant(state, key, params, ctx)).await
}

/// [`delete_tenant_handler`], run to its end.
async fn delete_tenant(
    state: AppState,
    key: String,
    params: DeleteTenantQuery,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;
    let _key = state.tenant_key_locks.lock(&key).await;
    settle_first(&state, &key).await?;
    if !params.purge {
        refuse_purging(registry, &key)?;
    }

    if let Some(hold) = registry.held(&key) {
        return delete_held_tenant(&state, key, params.purge, &ctx, hold.schema).await;
    }

    // Resolve the executor first: it owns the only adapter that can reach the
    // tenant's database, and `registry.remove` would drop it.
    let executor = registry
        .executor_for_admin(&key)
        .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))?;
    let owns_a_schema = executor.public_schema().tenancy_mode() == TenancyMode::Schema;

    refuse_while_domains_map_to(&state, &key)?;

    if params.purge && !owns_a_schema {
        return Err(ApiError::validation_error(format!(
            "tenant '{key}' does not use schema isolation (tenancy.mode is not \"schema\"), \
             so there is no schema to purge. Remove ?purge=true."
        )));
    }

    let schema_name = owns_a_schema
        .then(|| crate::tenancy::schema_isolation::tenant_schema_name(&key))
        .transpose()
        .map_err(|e| ApiError::validation_error(e.to_string()))?;

    let dropped = if params.purge {
        // Irreversible, and explicitly asked for. The purge is recorded first and the
        // tenant is no longer served, so a drop that fails, or a deletion the registry
        // refuses after it, leaves a tenant that is never served again over a schema that
        // may be gone, and that this same request or the next boot finishes.
        begin_purge(&state, registry, &key, &ctx, schema_name.as_deref()).await?;
        crate::tenancy::destroy_tenant_schema(&key, &executor).await.map_err(|e| {
            ApiError::internal_error(format!(
                "tenant '{key}' is being purged and is no longer served, but its schema \
                 could not be dropped: {e}. Send DELETE ?purge=true again to finish."
            ))
        })?;
        schema_name.clone()
    } else {
        None
    };
    drop(executor);

    let retained = if params.purge { None } else { schema_name };
    // The event must distinguish "deregistered" from "data destroyed"; they are very
    // different events to be reading back a year later.
    let payload = serde_json::json!({
        "purged": params.purge,
        "schema_retained": retained,
        "schema_dropped": dropped,
    });
    write_through(&state, &key, TenantChange::Removed, &ctx, Some(payload), || {
        registry
            .remove(&key)
            .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
    })
    .await
    .map_err(|e| {
        if !params.purge {
            return e;
        }
        ApiError::new(
            format!(
                "tenant '{key}' is being purged and is no longer served: its schema was \
                 dropped, and its registration could not be deleted ({}). Send DELETE \
                 ?purge=true again to finish.",
                e.error
            ),
            e.code,
        )
    })?;
    info!(
        tenant_key = %key,
        purged = params.purge,
        schema_retained = ?retained,
        "tenant executor removed"
    );

    Ok(Json(TenantResponse {
        status: if params.purge {
            "removed_and_purged"
        } else if retained.is_some() {
            "removed_schema_retained"
        } else {
            "removed"
        },
        key,
        schema_retained: retained,
        schema_dropped: dropped,
    }))
}

/// Refuse to delete `key` while domains map to it, naming them.
///
/// Called before anything changes, `?purge=true` included: a domain left mapped to a
/// deleted key would route its requests to a tenant that is gone.
fn refuse_while_domains_map_to(state: &AppState, key: &str) -> Result<(), ApiError> {
    let mapped = state.domain_registry().domains_of(key);
    if mapped.is_empty() {
        return Ok(());
    }
    Err(ApiError::conflict(format!(
        "tenant '{key}' still has domains mapped to it: {}. Remove each with \
         DELETE /api/v1/admin/domains/{{domain}} first.",
        mapped.join(", ")
    )))
}

/// Delete a held tenant: it has no executor, so its schema can only be reported, never
/// dropped.
async fn delete_held_tenant(
    state: &AppState,
    key: String,
    purge: bool,
    ctx: &OptionalSecurityContext,
    schema: Option<String>,
) -> Result<Json<TenantResponse>, ApiError> {
    refuse_while_domains_map_to(state, &key)?;
    if purge && registry_of(state)?.held(&key).is_some_and(|held| held.purging) {
        return Err(ApiError::new(
            format!(
                "tenant '{key}' is being purged and is no longer served, but its database \
                 cannot be reached: its purge finishes once it answers again."
            ),
            "SERVICE_UNAVAILABLE",
        ));
    }
    if purge {
        return Err(ApiError::conflict(format!(
            "tenant '{key}' is held: its database cannot be reached, so its schema cannot be \
             purged. Register it again and then purge it, or delete it without ?purge=true."
        )));
    }
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;
    let payload = serde_json::json!({
        "purged": false,
        "held": true,
        "schema_retained": schema,
        "schema_dropped": null,
    });
    write_through(state, &key, TenantChange::Removed, ctx, Some(payload), || {
        registry
            .remove(&key)
            .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
    })
    .await?;
    info!(tenant_key = %key, schema_retained = ?schema, "held tenant removed");

    Ok(Json(TenantResponse {
        status: if schema.is_some() {
            "removed_schema_retained"
        } else {
            "removed"
        },
        key,
        schema_retained: schema,
        schema_dropped: None,
    }))
}

/// The tenant registry, when multi-tenant mode is on.
fn registry_of(state: &AppState) -> Result<&crate::tenancy::TenantExecutorRegistry, ApiError> {
    state
        .tenant_registry()
        .map(Arc::as_ref)
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))
}

/// Refuse every change but its purge to a tenant whose purge began: it is never served
/// again, so it is not registered again, suspended, resumed, or deleted with its schema left.
fn refuse_purging(
    registry: &crate::tenancy::TenantExecutorRegistry,
    key: &str,
) -> Result<(), ApiError> {
    let purging = registry.tenant_status(key).is_ok_and(|s| s == TenantStatus::Purging)
        || registry.held(key).is_some_and(|held| held.purging);
    if !purging {
        return Ok(());
    }
    Err(ApiError::conflict(format!(
        "tenant '{key}' is being purged: it is no longer served. Send \
         DELETE /api/v1/admin/tenants/{key}?purge=true to finish."
    )))
}

/// Record that `key`'s purge begins and stop serving it, unless an earlier purge already
/// did. The registry refuses it while a domain maps to the tenant, whichever server
/// mapped it, and nothing is dropped then.
async fn begin_purge(
    state: &AppState,
    registry: &crate::tenancy::TenantExecutorRegistry,
    key: &str,
    ctx: &OptionalSecurityContext,
    schema: Option<&str>,
) -> Result<(), ApiError> {
    if registry.tenant_status(key).is_ok_and(|s| s == TenantStatus::Purging) {
        return Ok(());
    }
    let payload = serde_json::json!({ "schema": schema });
    write_through(state, key, TenantChange::PurgeStarted, ctx, Some(payload), || {
        registry
            .mark_purging(key)
            .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
    })
    .await
}

/// Refuse a lifecycle change of a held tenant: it is not served, so there is nothing to
/// suspend or resume.
fn refuse_held(
    registry: &crate::tenancy::TenantExecutorRegistry,
    key: &str,
) -> Result<(), ApiError> {
    if registry.held(key).is_none() {
        return Ok(());
    }
    Err(ApiError::conflict(format!(
        "tenant '{key}' is held: it is not served, so it cannot be suspended or resumed. \
         Register it again, or delete it."
    )))
}

/// `POST /api/v1/admin/tenants/{key}/suspend` — suspend a tenant.
///
/// Suspended tenants' data requests return 503 with `Retry-After: 60`.
/// No executor teardown occurs — database connections remain open.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the tenant
/// key is not found.
pub async fn suspend_tenant_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    to_the_end(suspend_tenant(state, key, ctx)).await
}

/// [`suspend_tenant_handler`], run to its end.
async fn suspend_tenant(
    state: AppState,
    key: String,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let _key = state.tenant_key_locks.lock(&key).await;
    settle_first(&state, &key).await?;
    refuse_purging(registry, &key)?;
    refuse_held(registry, &key)?;
    known(registry, &key)?;
    write_through(&state, &key, TenantChange::Suspended, &ctx, None, || {
        registry
            .suspend(&key)
            .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
    })
    .await?;

    info!(tenant_key = %key, "tenant suspended");

    Ok(Json(TenantResponse::status_only(key, "suspended")))
}

/// `POST /api/v1/admin/tenants/{key}/resume` — resume a suspended tenant.
///
/// Restores the tenant to active status so data requests are served normally.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the tenant
/// key is not found.
pub async fn resume_tenant_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    to_the_end(resume_tenant(state, key, ctx)).await
}

/// [`resume_tenant_handler`], run to its end.
async fn resume_tenant(
    state: AppState,
    key: String,
    ctx: OptionalSecurityContext,
) -> Result<Json<TenantResponse>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let _key = state.tenant_key_locks.lock(&key).await;
    settle_first(&state, &key).await?;
    refuse_purging(registry, &key)?;
    refuse_held(registry, &key)?;
    known(registry, &key)?;
    write_through(&state, &key, TenantChange::Resumed, &ctx, None, || {
        registry
            .resume(&key)
            .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))
    })
    .await?;

    info!(tenant_key = %key, "tenant resumed");

    Ok(Json(TenantResponse::status_only(key, "resumed")))
}

/// `GET /api/v1/admin/tenants/{key}` — get tenant metadata.
///
/// Returns query/mutation counts. Never includes credentials.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the tenant
/// key is not found.
pub async fn get_tenant_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Json<TenantMetadata>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let status = registry
        .tenant_status(&key)
        .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))?;

    if let Some(hold) = registry.held(&key) {
        return Ok(Json(TenantMetadata {
            key,
            status: status.as_str(),
            query_count: 0,
            mutation_count: 0,
            held: Some(HeldMetadata::from(&hold)),
        }));
    }

    let executor = registry
        .executor_for_admin(&key)
        .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))?;

    Ok(Json(TenantMetadata {
        key,
        status: status.as_str(),
        query_count: executor.public_schema().queries.len(),
        mutation_count: executor.public_schema().mutations.len(),
        held: None,
    }))
}

/// `GET /api/v1/admin/tenants` — list all registered tenant keys, and each held tenant
/// with its hold: what failed, and whether it is retried. `fraiseql doctor --server` reads
/// it.
///
/// Never includes credentials.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled.
pub async fn list_tenants_handler(
    State(state): State<AppState>,
) -> Result<Json<TenantListResponse>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let held: Vec<HeldTenantEntry> = registry
        .held_tenants()
        .into_iter()
        .map(|(key, hold)| HeldTenantEntry {
            key,
            hold: HeldMetadata::from(&hold),
        })
        .collect();
    let mut tenants = registry.tenant_keys();
    tenants.extend(held.iter().map(|entry| entry.key.clone()));
    let count = tenants.len();

    Ok(Json(TenantListResponse {
        tenants,
        count,
        held,
    }))
}

/// `GET /api/v1/admin/tenants/{key}/health` — health check a tenant's pool.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the tenant
/// key is not found. Returns 503 if the health check fails.
pub async fn tenant_health_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
) -> Result<Json<TenantHealthResponse>, ApiError> {
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    if let Some(hold) = registry.held(&key) {
        return Err(ApiError::new(
            format!("tenant '{key}' is held: {}", hold.reason.detail()),
            "SERVICE_UNAVAILABLE",
        ));
    }

    registry.health_check(&key).await.map_err(|e| match &e {
        fraiseql_error::FraiseQLError::NotFound { .. } => {
            ApiError::not_found(format!("tenant '{key}'"))
        },
        _ => ApiError::new(format!("Health check failed: {e}"), "SERVICE_UNAVAILABLE"),
    })?;

    Ok(Json(TenantHealthResponse {
        key,
        status: "healthy",
    }))
}

/// Maximum events per page to prevent abuse.
const MAX_EVENTS_LIMIT: usize = 200;

/// `GET /api/v1/admin/tenants/{key}/events` — query tenant audit trail.
///
/// Returns lifecycle events for a specific tenant, newest first.
/// Supports pagination via `limit` and `offset` query parameters.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled, the tenant
/// key is not found, or no audit log is configured.
pub async fn tenant_events_handler(
    State(state): State<AppState>,
    Path(key): Path<String>,
    Query(params): Query<EventsQuery>,
) -> Result<Json<TenantEventsResponse>, ApiError> {
    // Multi-tenant mode must be enabled + verify tenant exists
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    registry
        .tenant_status(&key)
        .map_err(|_| ApiError::not_found(format!("tenant '{key}'")))?;

    let audit_log = state
        .tenant_audit_log()
        .ok_or_else(|| ApiError::not_found("audit log not configured"))?;

    let limit = params.limit.min(MAX_EVENTS_LIMIT);
    let events = audit_log
        .events_for(&key, limit, params.offset)
        .await
        .map_err(|e| ApiError::internal_error(format!("failed to query audit events: {e}")))?;

    let count = events.len();

    Ok(Json(TenantEventsResponse { key, events, count }))
}

// ── Domain management handlers ──────────────────────────────────────────

/// `PUT /api/v1/admin/domains/{domain}` — register a domain → tenant mapping.
///
/// Validates that the referenced tenant key exists in the tenant registry
/// (when multi-tenant mode is enabled). Overwrites any existing mapping
/// for the same domain: the domain is compared as a request's `Host` is, so
/// `Acme.com` and `acme.com.` are the same domain. The response names it as stored.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the
/// referenced tenant key is not registered, and 400 if the domain is not a host name.
pub async fn upsert_domain_handler(
    State(state): State<AppState>,
    Path(domain): Path<String>,
    ctx: OptionalSecurityContext,
    Json(body): Json<DomainRegistrationRequest>,
) -> Result<Json<DomainResponse>, ApiError> {
    to_the_end(upsert_domain(state, domain, ctx, body)).await
}

/// [`upsert_domain_handler`], run to its end.
async fn upsert_domain(
    state: AppState,
    domain: String,
    ctx: OptionalSecurityContext,
    body: DomainRegistrationRequest,
) -> Result<Json<DomainResponse>, ApiError> {
    // Multi-tenant mode must be enabled
    let registry = state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    // Stored, persisted and answered as a request's `Host` is compared.
    let domain = normalise_host(&domain)
        .ok_or_else(|| ApiError::validation_error(format!("{domain:?} is not a host name")))?;
    let _locks = domain_locks(&state, &domain, Some(&body.tenant_key)).await?;

    // Verify the tenant key is actually registered
    registry
        .executor_for(Some(&body.tenant_key))
        .map_err(|_| ApiError::not_found(format!("tenant '{}'", body.tenant_key)))?;
    let change = TenantChange::DomainMapped(domain.clone());
    write_through(&state, &body.tenant_key, change, &ctx, None, || {
        let _ = state.domain_registry().register(&domain, &body.tenant_key);
        Ok(())
    })
    .await?;

    info!(domain = %domain, tenant_key = %body.tenant_key, "domain mapping registered");

    Ok(Json(DomainResponse {
        domain,
        status: "registered",
        tenant_key: Some(body.tenant_key),
    }))
}

/// `DELETE /api/v1/admin/domains/{domain}` — remove a domain mapping, named in any
/// spelling that maps to it: the domain is compared as a request's `Host` is.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled or the
/// domain is not registered.
pub async fn delete_domain_handler(
    State(state): State<AppState>,
    Path(domain): Path<String>,
    ctx: OptionalSecurityContext,
) -> Result<Json<DomainResponse>, ApiError> {
    to_the_end(delete_domain(state, domain, ctx)).await
}

/// [`delete_domain_handler`], run to its end.
async fn delete_domain(
    state: AppState,
    domain: String,
    ctx: OptionalSecurityContext,
) -> Result<Json<DomainResponse>, ApiError> {
    state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let not_found = || ApiError::not_found(format!("domain '{domain}'"));
    // Removed under whatever spelling it was mapped with: the row holds the normalised one.
    let domain = normalise_host(&domain).ok_or_else(not_found)?;
    let _locks = domain_locks(&state, &domain, None).await?;
    let key = state.domain_registry().lookup(&domain).ok_or_else(not_found)?;
    let change = TenantChange::DomainUnmapped(domain.clone());
    write_through(&state, &key, change, &ctx, None, || {
        state.domain_registry().remove(&domain).then_some(()).ok_or_else(not_found)
    })
    .await?;

    info!(domain = %domain, "domain mapping removed");

    Ok(Json(DomainResponse {
        domain,
        status: "removed",
        tenant_key: None,
    }))
}

/// `GET /api/v1/admin/domains` — list all domain → tenant mappings.
///
/// # Errors
///
/// Returns `ApiError` with 404 if multi-tenant mode is disabled.
pub async fn list_domains_handler(
    State(state): State<AppState>,
) -> Result<Json<DomainListResponse>, ApiError> {
    state
        .tenant_registry()
        .ok_or_else(|| ApiError::not_found("multi-tenant mode not enabled"))?;

    let mappings = state.domain_registry().domains();
    let count = mappings.len();

    Ok(Json(DomainListResponse {
        domains: mappings
            .into_iter()
            .map(|(domain, tenant_key)| DomainMapping { domain, tenant_key })
            .collect(),
        count,
    }))
}
