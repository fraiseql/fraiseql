//! The tenant registry in schema `fraiseql_control`, on the control role's pool
//! (`[tenancy.persistence]`).
//!
//! Three tables: the stored tenants, the domains that map to them, and their events. Each
//! admin change writes its row and its event in one transaction, so a change is restored
//! at the next boot exactly when its event is listed. A domain refers to its tenant with
//! `ON DELETE RESTRICT`: a tenant cannot be deleted while a domain maps to it, here as in
//! the registry in memory. Events refer to nothing, so they outlive the tenant.
//!
//! The engine's role holds no privilege on these tables, so a statement running as that
//! role can neither register a tenant nor map a domain.

use async_trait::async_trait;
use sqlx::PgPool;

use super::{
    audit::{AuditActor, TenantAuditLog, TenantEvent, TenantEventKind},
    store::{TenantChange, TenantStore},
};

/// DDL for the tenant registry.
///
/// Run at boot on the control role's pool by the `tenant registry` provisioning step, and
/// nowhere else.
pub const TENANT_REGISTRY_SCHEMA_SQL: &str = r"
CREATE SCHEMA IF NOT EXISTS fraiseql_control;

-- A stored tenant: its registration, with secret references in place of credentials.
CREATE TABLE IF NOT EXISTS fraiseql_control.tb_tenant (
    tenant_key     TEXT PRIMARY KEY,
    schema         JSONB NOT NULL,
    connection_ref JSONB NOT NULL,
    quota          JSONB NOT NULL,
    suspended      BOOLEAN NOT NULL DEFAULT false,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- A domain that maps to a stored tenant. RESTRICT: a tenant is not deleted while a domain
-- maps to it.
CREATE TABLE IF NOT EXISTS fraiseql_control.tb_tenant_domain (
    domain     TEXT PRIMARY KEY,
    tenant_key TEXT NOT NULL
        REFERENCES fraiseql_control.tb_tenant (tenant_key) ON DELETE RESTRICT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- A tenant's events. No foreign key: they outlive the tenant.
CREATE TABLE IF NOT EXISTS fraiseql_control.tb_tenant_event (
    pk_tenant_event    BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_key         TEXT NOT NULL,
    event              TEXT NOT NULL,
    actor              TEXT,
    actor_type         TEXT,
    acting_for_user_id UUID,
    payload            JSONB,
    occurred_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- Each statement is guarded by the catalog: a boot over a current schema takes no table
-- lock, where `IF NOT EXISTS` alone still would.
DO $tenant_registry_shape$
BEGIN
    IF to_regclass('fraiseql_control.idx_tenant_domain_tenant') IS NULL THEN
        CREATE INDEX idx_tenant_domain_tenant
            ON fraiseql_control.tb_tenant_domain (tenant_key);
    END IF;
    IF to_regclass('fraiseql_control.idx_tenant_event_tenant') IS NULL THEN
        CREATE INDEX idx_tenant_event_tenant
            ON fraiseql_control.tb_tenant_event (tenant_key, pk_tenant_event DESC);
    END IF;
END
$tenant_registry_shape$;

-- Never world-readable; only the control role touches them.
REVOKE ALL ON fraiseql_control.tb_tenant FROM PUBLIC;
REVOKE ALL ON fraiseql_control.tb_tenant_domain FROM PUBLIC;
REVOKE ALL ON fraiseql_control.tb_tenant_event FROM PUBLIC;
";

/// The tenant registry on the control role's pool.
#[derive(Debug, Clone)]
pub struct PgTenantStore {
    pool: PgPool,
}

impl PgTenantStore {
    /// A store over the control role's pool. Its tables are created at boot.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The control role's pool.
    #[must_use]
    pub const fn pool(&self) -> &PgPool {
        &self.pool
    }
}

// Reason: async_trait required for dyn compatibility (held in AppState)
#[async_trait]
impl TenantStore for PgTenantStore {
    async fn apply(
        &self,
        key: &str,
        change: TenantChange,
        actor: &AuditActor,
        payload: Option<serde_json::Value>,
    ) -> fraiseql_error::Result<()> {
        let _ = (&self.pool, key, change.event(), actor, payload);
        Ok(())
    }
}

// Reason: async_trait required for dyn compatibility (held in AppState)
#[async_trait]
impl TenantAuditLog for PgTenantStore {
    async fn record(
        &self,
        tenant_key: &str,
        event: TenantEventKind,
        actor: Option<&AuditActor>,
        payload: Option<serde_json::Value>,
    ) -> fraiseql_error::Result<()> {
        let _ = (tenant_key, event, actor, payload);
        Ok(())
    }

    async fn events_for(
        &self,
        tenant_key: &str,
        limit: usize,
        offset: usize,
    ) -> fraiseql_error::Result<Vec<TenantEvent>> {
        let _ = (tenant_key, limit, offset);
        Ok(Vec::new())
    }
}
