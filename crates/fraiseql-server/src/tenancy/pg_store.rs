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
use fraiseql_error::FraiseQLError;
use sqlx::{PgPool, Postgres, Row, Transaction};

use super::{
    audit::{AuditActor, TenantAuditLog, TenantEvent, TenantEventKind},
    store::{ApplyError, StoredKey, TenantChange, TenantRecord, TenantStore},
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
    -- A tenant whose purge began: never served again, deleted once its schema is dropped.
    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'fraiseql_control.tb_tenant'::regclass
          AND attname = 'purging' AND NOT attisdropped
    ) THEN
        ALTER TABLE fraiseql_control.tb_tenant
            ADD COLUMN purging BOOLEAN NOT NULL DEFAULT false;
    END IF;
    -- The id of the admin change an event records: read back to learn whether that
    -- change's transaction committed when its answer was lost.
    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'fraiseql_control.tb_tenant_event'::regclass
          AND attname = 'change_id' AND NOT attisdropped
    ) THEN
        ALTER TABLE fraiseql_control.tb_tenant_event ADD COLUMN change_id UUID;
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

/// The transaction-level lock every registry transaction takes, reads included, so a read
/// never passes a write whose commit is in flight: `"frtreglk"`.
const REGISTRY_LOCK_KEY: i64 = 0x6672_7472_6567_6c6b;

/// How long a registry transaction waits for the one before it.
const REGISTRY_LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '5s'";

/// A registry transaction that holds the registry's lock. Every statement on the
/// registry's tables runs in one: a read never passes a write in flight, and a write is
/// never in flight unseen. Only [`Locked::take`] makes one.
struct Locked(Transaction<'static, Postgres>);

impl Locked {
    /// Take the registry's lock in `tx`, waiting at most `REGISTRY_LOCK_TIMEOUT` for the
    /// registry transaction before it, on any server sharing the registry.
    async fn take(mut tx: Transaction<'static, Postgres>) -> fraiseql_error::Result<Self> {
        sqlx::query(REGISTRY_LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(|e| database(&e))?;
        // Not the DDL lock: it orders the registry's row reads and writes on every server
        // sharing the registry, and no DDL runs under it; the migration lock's key would
        // make each of them wait on another server's migration.
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(REGISTRY_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(|e| database(&e))?;
        Ok(Self(tx))
    }

    /// The connection its statements run on.
    fn conn(&mut self) -> &mut sqlx::PgConnection {
        &mut self.0
    }

    async fn commit(self) -> Result<(), sqlx::Error> {
        self.0.commit().await
    }
}

/// A registry transaction on `pool`, holding the registry's lock.
async fn begin_locked(pool: &PgPool) -> fraiseql_error::Result<Locked> {
    Locked::take(pool.begin().await.map_err(|e| database(&e))?).await
}

/// A database error as the registry reports it.
fn database(e: &sqlx::Error) -> FraiseQLError {
    FraiseQLError::database(format!("tenant registry: {e}"))
}

/// `record` as stored: the schema, the references and the quota, as JSON.
fn columns(
    record: &TenantRecord,
) -> fraiseql_error::Result<(serde_json::Value, serde_json::Value, serde_json::Value)> {
    let json = |what: &str, e: serde_json::Error| {
        FraiseQLError::internal(format!("tenant registry: the {what} does not serialize: {e}"))
    };
    Ok((
        record.schema.clone(),
        serde_json::to_value(&record.connection_ref).map_err(|e| json("connection_ref", e))?,
        serde_json::to_value(&record.quota).map_err(|e| json("quota", e))?,
    ))
}

/// Fail unless the statement changed exactly one row.
fn one_row(
    result: &sqlx::postgres::PgQueryResult,
    key: &str,
    what: &str,
) -> fraiseql_error::Result<()> {
    if result.rows_affected() == 1 {
        Ok(())
    } else {
        Err(FraiseQLError::database(format!(
            "tenant registry: {what} for tenant '{key}' changed {} rows",
            result.rows_affected()
        )))
    }
}

/// Write `change` to `key`'s rows inside `tx`.
async fn write_change(
    tx: &mut Locked,
    key: &str,
    change: &TenantChange,
) -> fraiseql_error::Result<()> {
    match change {
        TenantChange::Created(record) => {
            let (schema, connection_ref, quota) = columns(record)?;
            sqlx::query(
                "INSERT INTO fraiseql_control.tb_tenant \
                 (tenant_key, schema, connection_ref, quota) VALUES ($1, $2, $3, $4)",
            )
            .bind(key)
            .bind(schema)
            .bind(connection_ref)
            .bind(quota)
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
        },
        TenantChange::ConfigChanged(record) => {
            let (schema, connection_ref, quota) = columns(record)?;
            let result = sqlx::query(
                "UPDATE fraiseql_control.tb_tenant SET schema = $2, connection_ref = $3, \
                 quota = $4, updated_at = now() WHERE tenant_key = $1 AND NOT purging",
            )
            .bind(key)
            .bind(schema)
            .bind(connection_ref)
            .bind(quota)
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
            one_row(&result, key, "the registration")?;
        },
        TenantChange::Suspended | TenantChange::Resumed => {
            let result = sqlx::query(
                "UPDATE fraiseql_control.tb_tenant SET suspended = $2, updated_at = now() \
                 WHERE tenant_key = $1 AND NOT purging",
            )
            .bind(key)
            .bind(matches!(change, TenantChange::Suspended))
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
            one_row(&result, key, "the suspension")?;
        },
        TenantChange::Removed => {
            let result =
                sqlx::query("DELETE FROM fraiseql_control.tb_tenant WHERE tenant_key = $1")
                    .bind(key)
                    .execute(tx.conn())
                    .await
                    .map_err(|e| database(&e))?;
            one_row(&result, key, "the deletion")?;
        },
        TenantChange::DomainMapped(domain) => {
            sqlx::query(
                "INSERT INTO fraiseql_control.tb_tenant_domain (domain, tenant_key) \
                 VALUES ($1, $2) ON CONFLICT (domain) DO UPDATE SET tenant_key = $2",
            )
            .bind(domain)
            .bind(key)
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
        },
        TenantChange::DomainUnmapped(domain) => {
            let result = sqlx::query(
                "DELETE FROM fraiseql_control.tb_tenant_domain \
                 WHERE domain = $1 AND tenant_key = $2",
            )
            .bind(domain)
            .bind(key)
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
            one_row(&result, key, "the domain removal")?;
        },
        TenantChange::PurgeStarted => {
            // Refused while a domain maps to the tenant, whichever server mapped it: its
            // schema is not dropped while requests can still be routed to it.
            let result = sqlx::query(
                "UPDATE fraiseql_control.tb_tenant SET purging = true, updated_at = now() \
                 WHERE tenant_key = $1 AND NOT EXISTS ( \
                     SELECT 1 FROM fraiseql_control.tb_tenant_domain WHERE tenant_key = $1)",
            )
            .bind(key)
            .execute(tx.conn())
            .await
            .map_err(|e| database(&e))?;
            if result.rows_affected() == 0 {
                refuse_purge_while_mapped(tx, key).await?;
            }
            one_row(&result, key, "the purge")?;
        },
    }
    Ok(())
}

/// Refuse `key`'s purge, naming each domain the registry maps to it, when there is one.
async fn refuse_purge_while_mapped(tx: &mut Locked, key: &str) -> fraiseql_error::Result<()> {
    let mapped: Vec<String> = sqlx::query_scalar(
        "SELECT domain FROM fraiseql_control.tb_tenant_domain WHERE tenant_key = $1 \
         ORDER BY domain COLLATE \"C\"",
    )
    .bind(key)
    .fetch_all(tx.conn())
    .await
    .map_err(|e| database(&e))?;
    if mapped.is_empty() {
        return Ok(());
    }
    Err(FraiseQLError::Conflict {
        message: format!(
            "tenant '{key}' still has domains mapped to it in the tenant registry: {}. \
             Remove each with DELETE /api/v1/admin/domains/{{domain}} first, on any server \
             sharing the registry.",
            mapped.join(", ")
        ),
    })
}

/// An event as it is stored.
struct Event<'a> {
    kind:      &'a TenantEventKind,
    /// The id of the store change it records, when it records one.
    change_id: Option<uuid::Uuid>,
    actor:     Option<&'a AuditActor>,
    payload:   Option<serde_json::Value>,
}

/// Insert `event` for `key` inside `tx`.
async fn insert_event(tx: &mut Locked, key: &str, event: Event<'_>) -> fraiseql_error::Result<()> {
    let Event {
        kind,
        change_id,
        actor,
        payload,
    } = event;
    sqlx::query(
        "INSERT INTO fraiseql_control.tb_tenant_event \
         (tenant_key, event, actor, actor_type, acting_for_user_id, payload, change_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(key)
    .bind(kind.as_str())
    .bind(actor.and_then(|a| a.id.clone()))
    .bind(actor.and_then(|a| a.actor_type.clone()))
    .bind(actor.and_then(|a| a.acting_for))
    .bind(payload)
    .bind(change_id)
    .execute(tx.conn())
    .await
    .map_err(|e| database(&e))?;
    Ok(())
}

pub use super::store::StoredTenant;

/// Everything the registry holds, as the boot reads it back.
#[derive(Debug, Default)]
pub struct StoredTenants {
    /// Every stored tenant, by key.
    pub tenants: Vec<StoredTenant>,
    /// Every domain and the tenant it maps to, by domain.
    pub domains: Vec<(String, String)>,
}

/// A `tb_tenant` row as the boot reads it.
type StoredRow = (String, serde_json::Value, serde_json::Value, serde_json::Value, bool, bool);

impl PgTenantStore {
    /// Read back every stored tenant and domain, as one snapshot.
    ///
    /// # Errors
    ///
    /// [`FraiseQLError::Database`] when the registry cannot be read.
    pub async fn load(&self) -> fraiseql_error::Result<StoredTenants> {
        let mut tx = self.pool.begin().await.map_err(|e| database(&e))?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|e| database(&e))?;
        let mut tx = Locked::take(tx).await?;
        let rows: Vec<StoredRow> = sqlx::query_as(
            "SELECT tenant_key, schema, connection_ref, quota, suspended, purging \
                 FROM fraiseql_control.tb_tenant ORDER BY tenant_key COLLATE \"C\"",
        )
        .fetch_all(tx.conn())
        .await
        .map_err(|e| database(&e))?;
        let domains: Vec<(String, String)> = sqlx::query_as(
            "SELECT domain, tenant_key FROM fraiseql_control.tb_tenant_domain \
             ORDER BY domain COLLATE \"C\"",
        )
        .fetch_all(tx.conn())
        .await
        .map_err(|e| database(&e))?;
        tx.commit().await.map_err(|e| database(&e))?;

        let tenants = rows.into_iter().map(stored_tenant).collect();
        Ok(StoredTenants { tenants, domains })
    }
}

/// The tenant a stored row holds.
fn stored_tenant(
    (key, schema, connection_ref, quota, suspended, purging): StoredRow,
) -> StoredTenant {
    StoredTenant {
        key,
        record: verify(schema, connection_ref, quota),
        suspended,
        purging,
    }
}

/// The registration a stored row holds, or which of its columns is out of shape.
fn verify(
    schema: serde_json::Value,
    connection_ref: serde_json::Value,
    quota: serde_json::Value,
) -> Result<TenantRecord, String> {
    let connection_ref = serde_json::from_value(connection_ref)
        .map_err(|e| format!("its stored connection_ref does not verify: {e}"))?;
    let quota = serde_json::from_value(quota)
        .map_err(|e| format!("its stored quota does not verify: {e}"))?;
    Ok(TenantRecord {
        schema,
        connection_ref,
        quota,
    })
}

// Reason: async_trait required for dyn compatibility (held in AppState)
#[async_trait]
impl TenantStore for PgTenantStore {
    async fn apply(
        &self,
        key: &str,
        change: TenantChange,
        change_id: uuid::Uuid,
        actor: &AuditActor,
        payload: Option<serde_json::Value>,
    ) -> Result<(), ApplyError> {
        // Until the commit is sent, an error rolls the transaction back: nothing changed.
        let mut tx = begin_locked(&self.pool).await.map_err(ApplyError::NotCommitted)?;
        write_change(&mut tx, key, &change).await.map_err(ApplyError::NotCommitted)?;
        let event = Event {
            kind: &change.event(),
            change_id: Some(change_id),
            actor: Some(actor),
            payload,
        };
        insert_event(&mut tx, key, event).await.map_err(ApplyError::NotCommitted)?;
        tx.commit().await.map_err(|e| ApplyError::Unknown(database(&e)))
    }

    async fn committed(&self, key: &str, change_id: uuid::Uuid) -> fraiseql_error::Result<bool> {
        let mut tx = begin_locked(&self.pool).await?;
        let committed = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM fraiseql_control.tb_tenant_event \
             WHERE tenant_key = $1 AND change_id = $2)",
        )
        .bind(key)
        .bind(change_id)
        .fetch_one(tx.conn())
        .await
        .map_err(|e| database(&e))?;
        tx.commit().await.map_err(|e| database(&e))?;
        Ok(committed)
    }

    async fn stored(&self, key: &str) -> fraiseql_error::Result<StoredKey> {
        let mut tx = begin_locked(&self.pool).await?;
        let row: Option<StoredRow> = sqlx::query_as(
            "SELECT tenant_key, schema, connection_ref, quota, suspended, purging \
             FROM fraiseql_control.tb_tenant WHERE tenant_key = $1",
        )
        .bind(key)
        .fetch_optional(tx.conn())
        .await
        .map_err(|e| database(&e))?;
        let domains: Vec<String> = sqlx::query_scalar(
            "SELECT domain FROM fraiseql_control.tb_tenant_domain WHERE tenant_key = $1 \
             ORDER BY domain COLLATE \"C\"",
        )
        .bind(key)
        .fetch_all(tx.conn())
        .await
        .map_err(|e| database(&e))?;
        tx.commit().await.map_err(|e| database(&e))?;
        Ok(StoredKey {
            tenant: row.map(stored_tenant),
            domains,
        })
    }
}

/// The event kind `label` names, as [`TenantEventKind::as_str`] spells it.
fn event_kind(label: &str) -> fraiseql_error::Result<TenantEventKind> {
    Ok(match label {
        "created" => TenantEventKind::Created,
        "config_changed" => TenantEventKind::ConfigChanged,
        "suspended" => TenantEventKind::Suspended,
        "resumed" => TenantEventKind::Resumed,
        "deleted" => TenantEventKind::Deleted,
        "domain_mapped" => TenantEventKind::DomainMapped,
        "domain_unmapped" => TenantEventKind::DomainUnmapped,
        "purge_started" => TenantEventKind::PurgeStarted,
        other => {
            return Err(FraiseQLError::database(format!(
                "tenant registry: an event names the unknown kind '{other}'"
            )));
        },
    })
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
        let mut tx = begin_locked(&self.pool).await?;
        let event = Event {
            kind: &event,
            change_id: None,
            actor,
            payload,
        };
        insert_event(&mut tx, tenant_key, event).await?;
        tx.commit().await.map_err(|e| database(&e))
    }

    async fn events_for(
        &self,
        tenant_key: &str,
        limit: usize,
        offset: usize,
    ) -> fraiseql_error::Result<Vec<TenantEvent>> {
        let rows = sqlx::query(
            "SELECT tenant_key, event, actor, actor_type, acting_for_user_id, payload, \
             occurred_at FROM fraiseql_control.tb_tenant_event WHERE tenant_key = $1 \
             ORDER BY pk_tenant_event DESC LIMIT $2 OFFSET $3",
        )
        .bind(tenant_key)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(i64::try_from(offset).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| database(&e))?;
        rows.iter()
            .map(|row| {
                let occurred_at: fraiseql_time::Timestamp = row.get("occurred_at");
                Ok(TenantEvent {
                    tenant_key:         row.get("tenant_key"),
                    event:              event_kind(row.get("event"))?,
                    actor:              row.get("actor"),
                    actor_type:         row.get("actor_type"),
                    acting_for_user_id: row.get("acting_for_user_id"),
                    payload:            row.get("payload"),
                    occurred_at:        occurred_at.to_rfc3339(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "pg_store_tests.rs"]
mod tests;
