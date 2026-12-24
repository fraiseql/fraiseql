//! #1637: the tenant registry in schema `fraiseql_control`, on the control role.
//!
//! The store writes each admin change and its event in one transaction, and refuses a
//! change it cannot make whole. The engine's role reaches none of its tables.
//!
//! Each test runs on a database of its own with an engine role and a control role
//! (`fraiseql_test_support::separated`), and creates the tables as the control role.
//!
//! Self-skips when no `DATABASE_URL` is set.
//!
//! **Execution engine:** `PostgreSQL` · **Infrastructure:** `DATABASE_URL` ·
//! **Parallelism:** each test creates and drops its own database and roles.
#![allow(clippy::unwrap_used, clippy::panic, clippy::print_stderr)] // Reason: test code — panics/skips are fine

use fraiseql_server::tenancy::{
    audit::{AuditActor, TenantAuditLog, TenantEventKind},
    connection_ref::TenantConnectionRef,
    pg_store::{PgTenantStore, TENANT_REGISTRY_SCHEMA_SQL},
    registry::TenantQuota,
    store::{ApplyError, StoredKey, TenantChange, TenantRecord, TenantStore},
};
use fraiseql_test_support::separated::{SeparatedDatabase, separated_database};
use serde_json::{Value, json};
use sqlx::PgPool;

/// PostgreSQL's SQLSTATE for a privilege the role does not hold.
const INSUFFICIENT_PRIVILEGE: &str = "42501";

/// The registry's tables.
const TABLES: [&str; 3] = ["tb_tenant", "tb_tenant_domain", "tb_tenant_event"];

/// A separated database with the registry's tables created by the control role, and a
/// store on the control role's pool.
struct Rig {
    db:    SeparatedDatabase,
    store: PgTenantStore,
}

impl Rig {
    async fn new(tag: &str) -> Option<Self> {
        let Some(db) = separated_database(tag).await else {
            eprintln!("skipping {tag}: DATABASE_URL not set");
            return None;
        };
        let control = db.control_pool().await;
        fraiseql_server::migration_lock::run_migration(&control, TENANT_REGISTRY_SCHEMA_SQL)
            .await
            .unwrap();
        Some(Self {
            db,
            store: PgTenantStore::new(control),
        })
    }

    async fn apply(&self, key: &str, change: TenantChange) -> Result<(), ApplyError> {
        self.apply_as(key, change, fraiseql_server::uuid::Uuid::new_v4()).await
    }

    async fn apply_as(
        &self,
        key: &str,
        change: TenantChange,
        change_id: fraiseql_server::uuid::Uuid,
    ) -> Result<(), ApplyError> {
        self.store
            .apply(key, change, change_id, &actor(), Some(json!({ "by": "test" })))
            .await
    }

    /// The pool of a role that may read every table: the test's view of what is stored.
    async fn admin(&self) -> PgPool {
        self.db.admin_pool().await
    }

    /// `key`'s stored row: `schema`, `connection_ref`, `quota` and `suspended`.
    async fn row(&self, key: &str) -> Option<(Value, Value, Value, bool)> {
        let admin = self.admin().await;
        let row = sqlx::query_as(
            "SELECT schema, connection_ref, quota, suspended FROM fraiseql_control.tb_tenant \
             WHERE tenant_key = $1",
        )
        .bind(key)
        .fetch_optional(&admin)
        .await
        .unwrap();
        admin.close().await;
        row
    }

    /// Every stored domain, with its tenant, sorted.
    async fn domains(&self) -> Vec<(String, String)> {
        let admin = self.admin().await;
        let rows = sqlx::query_as(
            "SELECT domain, tenant_key FROM fraiseql_control.tb_tenant_domain ORDER BY domain",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        admin.close().await;
        rows
    }

    /// `key`'s events, newest first, as their labels.
    async fn events(&self, key: &str) -> Vec<&'static str> {
        self.page(key, 100, 0).await
    }

    /// One page of `key`'s events, newest first, as their labels.
    async fn page(&self, key: &str, limit: usize, offset: usize) -> Vec<&'static str> {
        let events = self.store.events_for(key, limit, offset).await.unwrap();
        events.into_iter().map(|event| event.event.as_str()).collect()
    }
}

fn actor() -> AuditActor {
    AuditActor {
        id:         Some("ops@example.com".to_string()),
        actor_type: Some("human_user".to_string()),
        acting_for: None,
    }
}

/// A registration whose schema and quota carry `n`, so two of them differ.
fn record(key: &str, n: u32) -> TenantRecord {
    let connection_ref: TenantConnectionRef = serde_json::from_value(json!({
        "secret_ref": format!("fraiseql/tenants/{key}/primary"),
        "max_connections": n,
    }))
    .unwrap();
    TenantRecord {
        schema: json!({ "types": [], "revision": n }),
        connection_ref,
        quota: TenantQuota {
            max_concurrent: Some(n),
            ..TenantQuota::default()
        },
    }
}

fn created(key: &str, n: u32) -> TenantChange {
    TenantChange::Created(Box::new(record(key, n)))
}

fn changed(key: &str, n: u32) -> TenantChange {
    TenantChange::ConfigChanged(Box::new(record(key, n)))
}

/// What the row for `record(key, n)` holds.
fn stored(key: &str, n: u32, suspended: bool) -> (Value, Value, Value, bool) {
    let record = record(key, n);
    (
        record.schema,
        serde_json::to_value(&record.connection_ref).unwrap(),
        serde_json::to_value(&record.quota).unwrap(),
        suspended,
    )
}

#[tokio::test]
async fn a_new_tenant_is_stored_with_its_event() {
    let Some(rig) = Rig::new("treg_created").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();

    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, false)));
    let events = rig.store.events_for("acme", 10, 0).await.unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].event, TenantEventKind::Created);
    assert_eq!(events[0].actor.as_deref(), Some("ops@example.com"));
    assert_eq!(events[0].actor_type.as_deref(), Some("human_user"));
    assert_eq!(events[0].payload, Some(json!({ "by": "test" })));
}

/// A change is known as committed by its own id, and by no other: not a change to another
/// tenant, nor one the store refused, nor an id never written.
#[tokio::test]
async fn a_change_is_known_committed_by_its_own_id_alone() {
    let Some(rig) = Rig::new("treg_committed").await else {
        return;
    };
    let new_id = fraiseql_server::uuid::Uuid::new_v4;
    let (made, refused, never) = (new_id(), new_id(), new_id());
    rig.apply_as("acme", created("acme", 1), made).await.unwrap();
    rig.apply_as("acme", created("acme", 2), refused).await.unwrap_err();

    assert!(rig.store.committed("acme", made).await.unwrap(), "its own change");
    assert!(!rig.store.committed("globex", made).await.unwrap(), "another tenant's key");
    assert!(!rig.store.committed("acme", refused).await.unwrap(), "a refused change");
    assert!(!rig.store.committed("acme", never).await.unwrap(), "an id never written");
}

/// Install, as the superuser, a trigger on the events table that fails: on each insert, or
/// at the commit when `deferred`.
async fn failing_event_trigger(rig: &Rig, deferred: bool) {
    let admin = rig.admin().await;
    let timing = if deferred {
        "CREATE CONSTRAINT TRIGGER refuse_event AFTER INSERT ON fraiseql_control.tb_tenant_event \
         DEFERRABLE INITIALLY DEFERRED"
    } else {
        "CREATE TRIGGER refuse_event BEFORE INSERT ON fraiseql_control.tb_tenant_event"
    };
    // Reason: test SQL, one of two fixed statements.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION fraiseql_control.refuse_event() RETURNS trigger LANGUAGE plpgsql
         AS $$ BEGIN RAISE EXCEPTION 'events refused by the test'; END $$;
         {timing} FOR EACH ROW EXECUTE FUNCTION fraiseql_control.refuse_event();"
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
}

/// A write that fails before its commit is sent did not commit.
#[tokio::test]
async fn a_write_refused_before_its_commit_is_not_committed() {
    let Some(rig) = Rig::new("treg_precommit").await else {
        return;
    };
    failing_event_trigger(&rig, false).await;
    let refused = rig.apply("acme", created("acme", 1)).await.unwrap_err();
    assert!(matches!(refused, ApplyError::NotCommitted(_)), "{refused}");
    assert_eq!(rig.row("acme").await, None);
}

/// A write whose commit itself answers an error is of unknown outcome: the commit was sent.
#[tokio::test]
async fn a_write_whose_commit_fails_is_of_unknown_outcome() {
    let Some(rig) = Rig::new("treg_atcommit").await else {
        return;
    };
    failing_event_trigger(&rig, true).await;
    let change_id = fraiseql_server::uuid::Uuid::new_v4();
    let refused = rig.apply_as("acme", created("acme", 1), change_id).await.unwrap_err();
    assert!(matches!(refused, ApplyError::Unknown(_)), "{refused}");
    assert!(!rig.store.committed("acme", change_id).await.unwrap(), "the commit failed");
}

/// A read of the registry waits for a write in flight: it never answers past a commit that
/// was sent and has not yet landed.
#[tokio::test]
async fn a_read_back_waits_for_a_write_in_flight() {
    let Some(rig) = Rig::new("treg_inflight").await else {
        return;
    };
    // A transaction holding the registry's lock, as a write whose commit is in flight does.
    let admin = rig.admin().await;
    let mut writer = admin.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(x'6672747265676c6b'::bigint)")
        .execute(&mut *writer)
        .await
        .unwrap();
    let change_id = fraiseql_server::uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO fraiseql_control.tb_tenant_event (tenant_key, event, change_id) \
         VALUES ('acme', 'created', $1)",
    )
    .bind(change_id)
    .execute(&mut *writer)
    .await
    .unwrap();

    let store = rig.store.clone();
    let read = tokio::spawn(async move { store.committed("acme", change_id).await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!read.is_finished(), "the read answered past a write in flight");
    writer.commit().await.unwrap();
    assert!(read.await.unwrap().unwrap(), "the read sees the write that landed");
    admin.close().await;
}

#[tokio::test]
async fn a_registration_replaces_the_stored_one() {
    let Some(rig) = Rig::new("treg_changed").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    rig.apply("acme", changed("acme", 9)).await.unwrap();

    assert_eq!(rig.row("acme").await, Some(stored("acme", 9, false)));
    assert_eq!(rig.events("acme").await, ["config_changed", "created"]);
}

#[tokio::test]
async fn suspend_and_resume_are_stored() {
    let Some(rig) = Rig::new("treg_suspend").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    rig.apply("acme", TenantChange::Suspended).await.unwrap();
    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, true)));
    rig.apply("acme", TenantChange::Resumed).await.unwrap();
    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, false)));
    assert_eq!(rig.events("acme").await, ["resumed", "suspended", "created"]);
}

/// A change to one tenant writes that tenant's row only: another keeps its registration
/// and its suspension, and is still stored after the deletion.
#[tokio::test]
async fn a_change_to_one_tenant_leaves_every_other_tenant_as_it_was() {
    let Some(rig) = Rig::new("treg_neighbour").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    rig.apply("globex", created("globex", 5)).await.unwrap();

    let replaced = rig.apply("acme", changed("acme", 9)).await;
    assert!(replaced.is_ok(), "{replaced:?}");
    assert_eq!(
        rig.row("globex").await,
        Some(stored("globex", 5, false)),
        "after acme's registration"
    );

    let suspended = rig.apply("acme", TenantChange::Suspended).await;
    assert!(suspended.is_ok(), "{suspended:?}");
    assert_eq!(
        rig.row("globex").await,
        Some(stored("globex", 5, false)),
        "after acme's suspension"
    );

    let removed = rig.apply("acme", TenantChange::Removed).await;
    assert!(removed.is_ok(), "{removed:?}");
    assert_eq!(rig.row("acme").await, None);
    assert_eq!(
        rig.row("globex").await,
        Some(stored("globex", 5, false)),
        "after acme's deletion"
    );
}

/// A change the store cannot make writes nothing, its event included.
#[tokio::test]
async fn a_change_to_a_tenant_never_stored_writes_nothing() {
    let Some(rig) = Rig::new("treg_unknown").await else {
        return;
    };
    for change in [
        changed("ghost", 1),
        TenantChange::Suspended,
        TenantChange::Resumed,
        TenantChange::Removed,
        TenantChange::DomainUnmapped("ghost.example.com".to_string()),
        TenantChange::DomainMapped("ghost.example.com".to_string()),
    ] {
        let label = change.event().as_str();
        assert!(rig.apply("ghost", change).await.is_err(), "{label} was accepted");
    }
    assert_eq!(rig.row("ghost").await, None);
    assert_eq!(
        rig.domains().await,
        Vec::<(String, String)>::new(),
        "a refused change maps nothing"
    );
    assert!(rig.events("ghost").await.is_empty(), "a refused change records no event");
}

#[tokio::test]
async fn a_tenant_is_created_once() {
    let Some(rig) = Rig::new("treg_twice").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    assert!(rig.apply("acme", created("acme", 9)).await.is_err());
    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, false)));
    assert_eq!(rig.events("acme").await, ["created"]);
}

#[tokio::test]
async fn domains_are_mapped_moved_and_unmapped() {
    let Some(rig) = Rig::new("treg_domains").await else {
        return;
    };
    rig.apply("acme", created("acme", 1)).await.unwrap();
    rig.apply("globex", created("globex", 1)).await.unwrap();
    let mapped = |d: &str| TenantChange::DomainMapped(d.to_string());
    let unmapped = |d: &str| TenantChange::DomainUnmapped(d.to_string());

    rig.apply("acme", mapped("a.example.com")).await.unwrap();
    rig.apply("acme", mapped("shared.example.com")).await.unwrap();
    // Mapping a domain again moves it, as the registry in memory does.
    rig.apply("globex", mapped("shared.example.com")).await.unwrap();
    assert_eq!(
        rig.domains().await,
        [
            ("a.example.com".to_string(), "acme".to_string()),
            ("shared.example.com".to_string(), "globex".to_string()),
        ]
    );

    // A tenant does not unmap another's domain.
    assert!(rig.apply("acme", unmapped("shared.example.com")).await.is_err());
    rig.apply("globex", unmapped("shared.example.com")).await.unwrap();
    assert_eq!(rig.domains().await, [("a.example.com".to_string(), "acme".to_string())]);

    assert_eq!(rig.events("acme").await, ["domain_mapped", "domain_mapped", "created"]);
    assert_eq!(rig.events("globex").await, ["domain_unmapped", "domain_mapped", "created"]);
}

/// A purge marks the tenant it names, and no other; only that tenant's own domains refuse
/// it, and the refusal names those alone.
#[tokio::test]
async fn a_purge_marks_its_own_tenant_and_only_its_own_domains_refuse_it() {
    let Some(rig) = Rig::new("treg_purge_own").await else {
        return;
    };
    for key in ["acme", "globex", "initech"] {
        rig.apply(key, created(key, 1)).await.unwrap();
    }
    let mapped = |d: &str| TenantChange::DomainMapped(d.to_string());
    rig.apply("globex", mapped("globex.example")).await.unwrap();
    rig.apply("initech", mapped("initech.example")).await.unwrap();

    let purged = rig.apply("acme", TenantChange::PurgeStarted).await;
    assert!(purged.is_ok(), "another tenant's domain does not refuse it: {purged:?}");
    let admin = rig.admin().await;
    let purging: Vec<(String, bool)> = sqlx::query_as(
        "SELECT tenant_key, purging FROM fraiseql_control.tb_tenant ORDER BY tenant_key",
    )
    .fetch_all(&admin)
    .await
    .unwrap();
    admin.close().await;
    let purging: Vec<(&str, bool)> = purging.iter().map(|(k, p)| (k.as_str(), *p)).collect();
    assert_eq!(purging, [("acme", true), ("globex", false), ("initech", false)]);

    let refused = rig.apply("initech", TenantChange::PurgeStarted).await.unwrap_err();
    let refused = format!("{refused:?}");
    assert!(refused.contains("initech.example"), "its own domain is named: {refused}");
    assert!(
        !refused.contains("globex.example"),
        "another tenant's domain is named: {refused}"
    );
}

/// A key is read back from its own row and its own domains alone: another tenant's are not
/// its, and a key never stored has neither.
#[tokio::test]
async fn a_key_is_read_back_from_its_own_row_and_domains_alone() {
    let Some(rig) = Rig::new("treg_stored_own").await else {
        return;
    };
    let mapped = |d: &str| TenantChange::DomainMapped(d.to_string());
    for key in ["acme", "globex"] {
        rig.apply(key, created(key, 4)).await.unwrap();
        rig.apply(key, mapped(&format!("{key}.example"))).await.unwrap();
    }

    let acme = rig.store.stored("acme").await.unwrap();
    let tenant = acme.tenant.map(|t| (t.key, t.record.ok()));
    assert_eq!(tenant, Some(("acme".to_string(), Some(record("acme", 4)))));
    assert_eq!(acme.domains, ["acme.example"], "its own domains alone");

    let never = rig.store.stored("initech").await.unwrap();
    assert_eq!(never, StoredKey::default(), "a key never stored has no row and no domain");
}

/// RESTRICT: a tenant with a domain is not deleted, and its domain still maps to it.
#[tokio::test]
async fn a_tenant_a_domain_maps_to_is_not_deleted() {
    let Some(rig) = Rig::new("treg_restrict").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    rig.apply("acme", TenantChange::DomainMapped("a.example.com".to_string()))
        .await
        .unwrap();

    assert!(rig.apply("acme", TenantChange::Removed).await.is_err());
    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, false)));
    assert_eq!(rig.domains().await, [("a.example.com".to_string(), "acme".to_string())]);
    assert_eq!(rig.events("acme").await, ["domain_mapped", "created"]);

    // The foreign key holds on its own, for a write that does not go through the store.
    let control = rig.db.control_pool().await;
    let direct = sqlx::query("DELETE FROM fraiseql_control.tb_tenant WHERE tenant_key = 'acme'")
        .execute(&control)
        .await;
    control.close().await;
    let error = direct.unwrap_err();
    let code = error.as_database_error().and_then(|d| d.code()).map(|c| c.into_owned());
    // 23001, restrict_violation: RESTRICT, where NO ACTION would answer 23503.
    assert_eq!(code.as_deref(), Some("23001"), "a RESTRICT violation: {error}");
}

#[tokio::test]
async fn a_deleted_tenant_keeps_its_events() {
    let Some(rig) = Rig::new("treg_removed").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    rig.apply("acme", TenantChange::Removed).await.unwrap();
    assert_eq!(rig.row("acme").await, None);
    assert_eq!(rig.events("acme").await, ["deleted", "created"]);
}

#[tokio::test]
async fn events_page_newest_first() {
    let Some(rig) = Rig::new("treg_paging").await else {
        return;
    };
    rig.apply("acme", created("acme", 1)).await.unwrap();
    rig.apply("acme", TenantChange::Suspended).await.unwrap();
    rig.apply("acme", TenantChange::Resumed).await.unwrap();
    assert_eq!(rig.page("acme", 2, 0).await, ["resumed", "suspended"]);
    assert_eq!(rig.page("acme", 2, 2).await, ["created"]);
    assert!(rig.events("globex").await.is_empty(), "another tenant's events are not listed");
}

/// Every statement the engine's role could read or write a registry table with is
/// refused.
#[tokio::test]
async fn the_engine_role_can_neither_read_nor_write_the_registry() {
    let Some(rig) = Rig::new("treg_engine_dml").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    let engine = rig.db.engine_pool().await;
    let mut allowed = Vec::new();
    for table in TABLES {
        let qualified = format!("fraiseql_control.{table}");
        for sql in [
            format!("SELECT * FROM {qualified}"),
            format!("INSERT INTO {qualified} DEFAULT VALUES"),
            format!("UPDATE {qualified} SET tenant_key = tenant_key"),
            format!("DELETE FROM {qualified}"),
            format!("TRUNCATE {qualified}"),
        ] {
            // Reason: test SQL built from the names this suite defines.
            let result = sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone())).execute(&engine).await;
            let code = result.err().map(|e| {
                e.as_database_error()
                    .and_then(|d| d.code())
                    .map_or_else(|| e.to_string(), |code| code.into_owned())
            });
            if code.as_deref() != Some(INSUFFICIENT_PRIVILEGE) {
                allowed.push(format!("{sql}: {code:?}"));
            }
        }
    }
    engine.close().await;
    assert!(
        allowed.is_empty(),
        "the engine's role reached the registry:\n{}",
        allowed.join("\n")
    );
}

/// The DDL runs again over its own tables without error, and changes nothing stored.
#[tokio::test]
async fn the_schema_is_created_twice_without_harm() {
    let Some(rig) = Rig::new("treg_ddl_twice").await else {
        return;
    };
    rig.apply("acme", created("acme", 4)).await.unwrap();
    fraiseql_server::migration_lock::run_migration(rig.store.pool(), TENANT_REGISTRY_SCHEMA_SQL)
        .await
        .unwrap();
    assert_eq!(rig.row("acme").await, Some(stored("acme", 4, false)));
}

#[tokio::test]
async fn the_registry_loads_back_every_tenant_its_domains_and_suspension() {
    let Some(rig) = Rig::new("treg_load").await else {
        return;
    };
    rig.apply("globex", created("globex", 2)).await.unwrap();
    rig.apply("acme", created("acme", 1)).await.unwrap();
    rig.apply("globex", TenantChange::Suspended).await.unwrap();
    rig.apply("globex", TenantChange::DomainMapped("globex.example".to_string()))
        .await
        .unwrap();
    rig.apply("acme", TenantChange::DomainMapped("acme.example".to_string()))
        .await
        .unwrap();

    let loaded = rig.store.load().await.unwrap();
    let tenants: Vec<(&str, Option<&TenantRecord>, bool)> = loaded
        .tenants
        .iter()
        .map(|tenant| (tenant.key.as_str(), tenant.record.as_ref().ok(), tenant.suspended))
        .collect();
    assert_eq!(
        tenants,
        [
            ("acme", Some(&record("acme", 1)), false),
            ("globex", Some(&record("globex", 2)), true),
        ],
        "every tenant, by key, with its registration and its suspension"
    );
    assert_eq!(
        loaded.domains,
        [
            ("acme.example".to_string(), "acme".to_string()),
            ("globex.example".to_string(), "globex".to_string()),
        ]
    );
}

/// A row edited out of shape is read back as a tenant that does not verify, naming the
/// column, not as a registry that cannot be read.
#[tokio::test]
async fn a_stored_row_out_of_shape_loads_as_a_tenant_that_does_not_verify() {
    let Some(rig) = Rig::new("treg_load_bad").await else {
        return;
    };
    rig.apply("acme", created("acme", 1)).await.unwrap();
    rig.apply("globex", created("globex", 2)).await.unwrap();
    let admin = rig.admin().await;
    sqlx::query(
        "UPDATE fraiseql_control.tb_tenant SET quota = '{\"max_concurrent\": \"many\"}' \
         WHERE tenant_key = 'acme'",
    )
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;

    let loaded = rig.store.load().await.unwrap();
    let outcomes: Vec<(&str, Result<&TenantRecord, &str>)> = loaded
        .tenants
        .iter()
        .map(|tenant| (tenant.key.as_str(), tenant.record.as_ref().map_err(String::as_str)))
        .collect();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert_eq!(outcomes[1], ("globex", Ok(&record("globex", 2))));
    let refusal = match outcomes[0] {
        ("acme", Err(refusal)) => refusal,
        other => panic!("acme does not verify: {other:?}"),
    };
    assert!(refusal.contains("quota"), "{refusal}");
}

/// A tenant table the control role cannot read fails the load: it is not read back as a
/// registry with no tenants.
#[tokio::test]
async fn a_tenant_table_that_cannot_be_read_fails_the_load() {
    let Some(rig) = Rig::new("treg_load_denied").await else {
        return;
    };
    rig.apply("acme", created("acme", 1)).await.unwrap();
    let admin = rig.admin().await;
    // The table's owner is the control role.
    sqlx::query(
        "DO $$ BEGIN EXECUTE format('REVOKE SELECT ON fraiseql_control.tb_tenant FROM %I', \
         (SELECT tableowner FROM pg_tables WHERE schemaname = 'fraiseql_control' \
         AND tablename = 'tb_tenant')); END $$",
    )
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;

    let loaded = rig.store.load().await;
    assert!(loaded.is_err(), "{loaded:?}");
}

/// The document a stored tenant serves, compiled at registration.
fn tenant_schema() -> Value {
    json!({
        "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
        "types": [],
        "queries": [],
        "mutations": [],
    })
}

#[test]
fn the_document_loads_without_a_database() {
    // As the registration loads it.
    fraiseql_core::schema::CompiledSchema::from_json_with_function_operations(
        &tenant_schema().to_string(),
        false,
    )
    .expect("the tenant's document loads");
}

/// A server on the binary's boot path with `[tenancy.persistence]` on: the boot provisions
/// the registry on the control role, and the admin routes write through it.
#[cfg(feature = "secrets")]
mod boot {
    use std::sync::Arc;

    use fraiseql_server::{
        secrets_manager::{EnvBackend, FileBackend, SecretsBackend, SecretsManager},
        server_config::{
            ControlDatabaseConfig, ControlServerConfig, ServerConfig, TenancyPersistenceConfig,
        },
    };
    use reqwest::{Method, StatusCode};

    use super::*;

    /// The variable `[control.database]` names in this suite.
    const CONTROL_URL_ENV: &str = "FRAISEQL_TEST_TENANT_REGISTRY_CONTROL_URL";
    const ADMIN_TOKEN: &str = "tenant-registry-admin-token-at-least-32-chars";

    /// Persistent tenancy on `db`, its control role reached through `CONTROL_URL_ENV`.
    fn config(db: &SeparatedDatabase) -> ServerConfig {
        // Each test sets the variable it reads; the leg runs the suite single-threaded.
        std::env::set_var(CONTROL_URL_ENV, db.control_url());
        let mut config = ServerConfig {
            cors_enabled: false,
            database_url: db.engine_url(),
            admin_api_enabled: true,
            admin_token: Some(ADMIN_TOKEN.to_string()),
            control: ControlServerConfig {
                database: Some(ControlDatabaseConfig::new(CONTROL_URL_ENV)),
            },
            ..ServerConfig::default()
        };
        config.tenancy.runtime.enabled = true;
        config.tenancy.persistence = TenancyPersistenceConfig {
            enabled: true,
            secret_ref_prefix: Some("fraiseql/tenants".to_string()),
            ..TenancyPersistenceConfig::default()
        };
        config
    }

    /// A file backend holding `key`'s primary: the engine's own database.
    fn secrets(dir: &std::path::Path, db: &SeparatedDatabase, key: &str) -> Arc<SecretsManager> {
        let slot = dir.join("fraiseql/tenants").join(key);
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join("primary"), db.engine_url()).unwrap();
        Arc::new(SecretsManager::new(Arc::new(FileBackend::new(dir))))
    }

    struct Server {
        base:   String,
        client: reqwest::Client,
        stop:   tokio::sync::oneshot::Sender<()>,
        handle: tokio::task::JoinHandle<Result<(), fraiseql_server::ServerError>>,
    }

    impl Server {
        /// Build `config` as the binary does, install `secrets`, and serve; `Err` carries
        /// the refusal of a boot that does not serve.
        async fn boot(
            config: ServerConfig,
            secrets: Option<Arc<SecretsManager>>,
        ) -> Result<Self, String> {
            Box::pin(Self::boot_serving(
                config,
                secrets,
                fraiseql_core::schema::CompiledSchema::new(),
            ))
            .await
        }

        /// [`Self::boot`], serving `schema`.
        async fn boot_serving(
            config: ServerConfig,
            secrets: Option<Arc<SecretsManager>>,
            schema: fraiseql_core::schema::CompiledSchema,
        ) -> Result<Self, String> {
            let mut server = Box::pin(fraiseql_server::build_server(config, schema.into()))
                .await
                .map_err(|e| format!("{e:#}"))?;
            if let Some(secrets) = secrets {
                server.set_secrets_manager(secrets);
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
            let (stop, rx) = tokio::sync::oneshot::channel::<()>();
            let handle = tokio::spawn(async move {
                server
                    .serve_on_listener(listener, async {
                        let _ = rx.await;
                    })
                    .await
            });
            let client = reqwest::Client::new();
            for _ in 0..200 {
                if handle.is_finished() {
                    return Err(match handle.await.unwrap() {
                        Err(e) => e.to_string(),
                        Ok(()) => "the server stopped without an error".to_string(),
                    });
                }
                if client.get(format!("{base}/health")).send().await.is_ok() {
                    return Ok(Self {
                        base,
                        client,
                        stop,
                        handle,
                    });
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("the server neither served nor stopped");
        }

        async fn call(
            &self,
            method: Method,
            path: &str,
            body: Option<Value>,
        ) -> (StatusCode, Value) {
            let request = self
                .client
                .request(method, format!("{}{path}", self.base))
                .bearer_auth(ADMIN_TOKEN);
            let request = match body {
                Some(body) => request.json(&body),
                None => request,
            };
            let response = request.send().await.unwrap();
            let status = response.status();
            (status, response.json().await.unwrap_or(Value::Null))
        }

        async fn shutdown(self) {
            let _ = self.stop.send(());
            let _ = self.handle.await;
        }
    }

    /// The registry's tables and their owners, as the superuser sees them.
    async fn registry_owners(db: &SeparatedDatabase) -> Vec<(String, String)> {
        let admin = db.admin_pool().await;
        let owners = sqlx::query_as(
            "SELECT c.relname::text, pg_get_userbyid(c.relowner)::text FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = 'fraiseql_control' AND c.relkind = 'r' \
             AND c.relname::text LIKE 'tb_tenant%' ORDER BY c.relname::text COLLATE \"C\"",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        admin.close().await;
        owners
    }

    #[tokio::test]
    async fn the_boot_provisions_the_registry_and_a_registration_is_stored() {
        let Some(db) = separated_database("treg_boot").await else {
            eprintln!("skipping treg_boot: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let server =
            Server::boot(config(&db), Some(secrets(dir.path(), &db, "acme"))).await.unwrap();

        let owners = registry_owners(&db).await;
        let tables: Vec<&str> = owners.iter().map(|(table, _)| table.as_str()).collect();
        assert_eq!(tables, TABLES, "the registry's tables, in schema fraiseql_control");
        for (table, owner) in &owners {
            assert_eq!(owner, db.control_role(), "{table} belongs to the control role");
        }

        let (status, body) = server
            .call(
                Method::PUT,
                "/api/v1/admin/tenants/acme",
                Some(json!({
                    "schema": tenant_schema(),
                    "connection_ref": { "secret_ref": "fraiseql/tenants/acme/primary" },
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) =
            server.call(Method::GET, "/api/v1/admin/tenants/acme/events", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        server.shutdown().await;

        let store = PgTenantStore::new(db.control_pool().await);
        let events = store.events_for("acme", 10, 0).await.unwrap();
        let kinds: Vec<&str> = events.iter().map(|event| event.event.as_str()).collect();
        assert_eq!(kinds, ["created"], "the registration's event is in the registry");
        assert_eq!(body["events"][0]["event"], json!("created"), "and the route lists it: {body}");

        let admin = db.admin_pool().await;
        let stored: (Value,) = sqlx::query_as(
            "SELECT connection_ref FROM fraiseql_control.tb_tenant WHERE tenant_key = 'acme'",
        )
        .fetch_one(&admin)
        .await
        .unwrap();
        admin.close().await;
        assert_eq!(stored.0["secret_ref"], json!("fraiseql/tenants/acme/primary"));
        assert!(!stored.0.to_string().contains(&db.engine_url()), "no URL is stored");
    }

    #[tokio::test]
    async fn kept_tenants_without_a_secrets_backend_refuse_to_serve() {
        let Some(db) = separated_database("treg_no_secrets").await else {
            eprintln!("skipping treg_no_secrets: DATABASE_URL not set");
            return;
        };
        let refused = Server::boot(config(&db), None).await.err();
        assert!(refused.is_some(), "the boot must refuse");
        let refused = refused.unwrap_or_default();
        assert!(refused.contains("[tenancy.persistence]"), "{refused}");
        assert!(refused.contains("FRAISEQL_SECRETS_BACKEND"), "{refused}");
    }

    #[tokio::test]
    async fn kept_tenants_on_the_env_backend_refuse_to_serve() {
        let Some(db) = separated_database("treg_env_secrets").await else {
            eprintln!("skipping treg_env_secrets: DATABASE_URL not set");
            return;
        };
        let env: Arc<dyn SecretsBackend> = Arc::new(EnvBackend::new());
        let refused =
            Server::boot(config(&db), Some(Arc::new(SecretsManager::new(env)))).await.err();
        assert!(refused.is_some(), "the boot must refuse");
        let refused = refused.unwrap_or_default();
        assert!(refused.contains("FRAISEQL_SECRETS_BACKEND=env"), "{refused}");
    }

    /// Register `key` on `server`, its connection named by reference.
    async fn put(server: &Server, key: &str) {
        put_schema(server, key, tenant_schema()).await;
    }

    /// Register `key` with `schema`.
    async fn put_schema(server: &Server, key: &str, schema: Value) {
        let (status, body) = server
            .call(
                Method::PUT,
                &format!("/api/v1/admin/tenants/{key}"),
                Some(json!({
                    "schema": schema,
                    "connection_ref": { "secret_ref": format!("fraiseql/tenants/{key}/primary") },
                })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// `key` as `GET /api/v1/admin/tenants/{key}` answers it.
    async fn tenant(server: &Server, key: &str) -> (StatusCode, Value) {
        server.call(Method::GET, &format!("/api/v1/admin/tenants/{key}"), None).await
    }

    #[tokio::test]
    async fn a_restart_serves_the_stored_tenants_their_domains_and_suspension() {
        let Some(db) = separated_database("treg_restart").await else {
            eprintln!("skipping treg_restart: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        std::fs::create_dir_all(dir.path().join("fraiseql/tenants/globex")).unwrap();
        std::fs::write(dir.path().join("fraiseql/tenants/globex/primary"), db.engine_url())
            .unwrap();

        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        put(&first, "globex").await;
        let (status, body) = first
            .call(
                Method::PUT,
                "/api/v1/admin/domains/acme.example",
                Some(json!({ "tenant_key": "acme" })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) =
            first.call(Method::POST, "/api/v1/admin/tenants/globex/suspend", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        first.shutdown().await;

        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(
            (status, &acme["status"], &acme["held"]),
            (StatusCode::OK, &json!("active"), &Value::Null),
            "{acme}"
        );
        let (status, globex) = tenant(&second, "globex").await;
        assert_eq!((status, &globex["status"]), (StatusCode::OK, &json!("suspended")), "{globex}");
        let (status, domains) = second.call(Method::GET, "/api/v1/admin/domains", None).await;
        assert_eq!(status, StatusCode::OK, "{domains}");
        assert_eq!(
            domains["domains"],
            json!([{ "domain": "acme.example", "tenant_key": "acme" }]),
            "{domains}"
        );
        let (status, health) =
            second.call(Method::GET, "/api/v1/admin/tenants/acme/health", None).await;
        assert_eq!(status, StatusCode::OK, "acme's own pool answers: {health}");
        second.shutdown().await;
    }

    /// A stored tenant the registration checks refuse under the configuration it boots
    /// with is held, not dropped: its reason is the check's, and it is not retried.
    #[tokio::test]
    async fn a_stored_tenant_refused_at_boot_is_held_with_the_refusal() {
        let Some(db) = separated_database("treg_refused").await else {
            eprintln!("skipping treg_refused: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;

        let mut moved = config(&db);
        moved.tenancy.persistence.secret_ref_prefix = Some("fraiseql/moved".to_string());
        moved.tenancy.persistence.retry_interval_secs = 1;
        let second = Server::boot(moved, Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(false), "{acme}");
        let reason = acme["held"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("connection_ref"), "the refusing check is named: {acme}");
        let (_, list) = second.call(Method::GET, "/api/v1/admin/tenants", None).await;
        assert_eq!(list["held"][0]["key"], "acme", "{list}");
        assert_eq!(list["held"][0]["reason"], acme["held"]["reason"], "{list}");
        assert_eq!(list["held"][0]["retried"], json!(false), "{list}");
        // Only a tenant's own pool is retried: this hold is left as the boot placed it.
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let (_, later) = tenant(&second, "acme").await;
        assert_eq!(later["held"], acme["held"], "not tried again: {later}");
        second.shutdown().await;
    }

    /// A stored tenant is checked against the server that boots it: a session variable on
    /// the header that server reads an API key from holds the tenant, naming the variable
    /// and the header, though the server it was registered on read no API key.
    #[tokio::test]
    async fn a_stored_tenant_on_the_servers_api_key_header_is_held() {
        let Some(db) = separated_database("treg_keyheader").await else {
            eprintln!("skipping treg_keyheader: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        let mut schema = tenant_schema();
        schema["session_variables"] = json!({"variables": [
            {"name": "app.value", "source": "header", "header": "x-SERVICE-key"}]});
        put_schema(&first, "acme", schema).await;
        first.shutdown().await;

        let mut keyed = tenant_schema();
        keyed["security"] = json!({"api_keys": {
            "enabled": true,
            "header": "X-Service-Key",
            "static": [{
                "key_hash": format!("sha256:{}", "ab".repeat(32)),
                "scopes": ["read:*"],
                "name": "svc",
            }],
        }});
        let keyed =
            fraiseql_core::schema::CompiledSchema::from_json(&keyed.to_string(), false).unwrap();
        let second = Server::boot_serving(config(&db), Some(secrets), keyed).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(false), "{acme}");
        let reason = acme["held"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("`app.value`"), "the variable is named: {acme}");
        assert!(reason.contains("`x-SERVICE-key`"), "the header is named: {acme}");
        second.shutdown().await;
    }

    /// Overwrite one column of `key`'s stored row with `value`, as the superuser.
    async fn overwrite(db: &SeparatedDatabase, column: &str, value: Value) {
        let sql = match column {
            "quota" => "UPDATE fraiseql_control.tb_tenant SET quota = $1 WHERE tenant_key = 'acme'",
            "connection_ref" => {
                "UPDATE fraiseql_control.tb_tenant SET connection_ref = $1 WHERE tenant_key = 'acme'"
            },
            other => panic!("no such column: {other}"),
        };
        let admin = db.admin_pool().await;
        sqlx::query(sql).bind(value).execute(&admin).await.unwrap();
        admin.close().await;
    }

    /// A stored tenant is checked at boot as a registration is: a quota the checks refuse
    /// holds it, naming the quota, and it is not retried.
    #[tokio::test]
    async fn a_stored_tenant_the_registration_checks_refuse_is_held() {
        let Some(db) = separated_database("treg_checks").await else {
            eprintln!("skipping treg_checks: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;
        // Not a schema-mode tenant: its storage cannot be measured.
        overwrite(&db, "quota", json!({ "max_storage_bytes": 1000 })).await;

        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(false), "{acme}");
        let reason = acme["held"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("max_storage_bytes"), "{acme}");
        second.shutdown().await;
    }

    /// A stored row out of shape holds its tenant and the boot goes on.
    #[tokio::test]
    async fn a_stored_row_out_of_shape_is_held_and_the_boot_serves() {
        let Some(db) = separated_database("treg_bad_row").await else {
            eprintln!("skipping treg_bad_row: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;
        overwrite(&db, "connection_ref", json!({ "connection_string": "postgres://x" })).await;

        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(false), "{acme}");
        let reason = acme["held"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("connection_ref"), "{acme}");
        second.shutdown().await;
    }

    /// A stored tenant whose own database does not answer at boot is held for the retry,
    /// and its reason names no URL.
    #[tokio::test]
    async fn a_stored_tenant_whose_database_does_not_answer_is_held_for_retry() {
        let Some(db) = separated_database("treg_unreach").await else {
            eprintln!("skipping treg_unreach: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;

        let nowhere = "postgres://nobody:pw@127.0.0.1:1/nowhere";
        std::fs::write(dir.path().join("fraiseql/tenants/acme/primary"), nowhere).unwrap();
        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");
        assert!(!acme.to_string().contains("127.0.0.1:1"), "no URL in the reason: {acme}");
        let (status, _) = second.call(Method::GET, "/api/v1/admin/tenants/acme/health", None).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        second.shutdown().await;
    }

    /// A registry the control role cannot read refuses the boot: nothing is served.
    #[tokio::test]
    async fn a_registry_that_cannot_be_read_refuses_the_boot() {
        let Some(db) = separated_database("treg_unreadable").await else {
            eprintln!("skipping treg_unreadable: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;

        let admin = db.admin_pool().await;
        // The table's owner is the control role.
        sqlx::query(
            "DO $$ BEGIN EXECUTE format('REVOKE SELECT ON fraiseql_control.tb_tenant FROM %I', \
             (SELECT tableowner FROM pg_tables WHERE schemaname = 'fraiseql_control' \
             AND tablename = 'tb_tenant')); END $$",
        )
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;

        let refused = Server::boot(config(&db), Some(secrets)).await.err();
        assert!(refused.is_some(), "the boot must refuse");
        let refused = refused.unwrap_or_default();
        assert!(refused.contains("tenant registry"), "{refused}");
    }

    /// [`config`], trying held tenants again every second.
    fn retrying(db: &SeparatedDatabase) -> ServerConfig {
        let mut config = config(db);
        config.tenancy.persistence.retry_interval_secs = 1;
        config
    }

    /// `key` as the admin API answers it once `done` holds, or after ten seconds.
    async fn eventually(server: &Server, key: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut answer = Value::Null;
        for _ in 0..100 {
            answer = tenant(server, key).await.1;
            if done(&answer) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        answer
    }

    /// A tenant held because its database did not answer is served once it answers, as
    /// it was stored: still suspended.
    #[tokio::test]
    async fn a_held_tenant_is_served_once_its_database_answers() {
        let Some(db) = separated_database("treg_retry").await else {
            eprintln!("skipping treg_retry: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        let (status, body) =
            first.call(Method::POST, "/api/v1/admin/tenants/acme/suspend", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        first.shutdown().await;

        let primary = dir.path().join("fraiseql/tenants/acme/primary");
        std::fs::write(&primary, "postgres://nobody:pw@127.0.0.1:1/nowhere").unwrap();
        let second = Server::boot(retrying(&db), Some(secrets)).await.unwrap();
        let (_, acme) = tenant(&second, "acme").await;
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");
        // Two attempts fail first: a tenant still not answering stays held for the retry.
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let (_, acme) = tenant(&second, "acme").await;
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");

        std::fs::write(&primary, db.engine_url()).unwrap();
        let acme = eventually(&second, "acme", |acme| acme["held"].is_null()).await;
        assert_eq!(
            (&acme["status"], &acme["held"]),
            (&json!("suspended"), &Value::Null),
            "served by the retry, still suspended: {acme}"
        );
        second.shutdown().await;
    }

    /// A tenant whose secret the backend does not return at boot is held for the retry,
    /// named by the reference that could not be read, and served once the backend returns
    /// it.
    #[tokio::test]
    async fn a_tenant_whose_secret_cannot_be_read_is_served_once_it_can() {
        let Some(db) = separated_database("treg_secret_retry").await else {
            eprintln!("skipping treg_secret_retry: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;

        let primary = dir.path().join("fraiseql/tenants/acme/primary");
        std::fs::remove_file(&primary).unwrap();
        let second = Server::boot(retrying(&db), Some(secrets)).await.unwrap();
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");
        let reason = acme["held"]["reason"].as_str().unwrap_or_default();
        assert!(reason.contains("connection_ref.secret_ref"), "the reference is named: {acme}");
        // Two attempts fail first: a secret still not returned keeps the tenant held.
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        let (_, acme) = tenant(&second, "acme").await;
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");

        std::fs::write(&primary, db.engine_url()).unwrap();
        let acme = eventually(&second, "acme", |acme| acme["held"].is_null()).await;
        assert_eq!(
            (&acme["status"], &acme["held"]),
            (&json!("active"), &Value::Null),
            "served by the retry: {acme}"
        );
        second.shutdown().await;
    }

    /// A tenant held while it is stored suspended and registered again is served as the
    /// registry keeps it: still suspended, as a served tenant registered again would be.
    #[tokio::test]
    async fn a_held_tenant_registered_again_keeps_its_stored_suspension() {
        let Some(db) = separated_database("treg_held_susp").await else {
            eprintln!("skipping treg_held_susp: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        let (status, body) =
            first.call(Method::POST, "/api/v1/admin/tenants/acme/suspend", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        first.shutdown().await;

        // Held at boot, its secret not returned; the retry is thirty seconds away.
        let primary = dir.path().join("fraiseql/tenants/acme/primary");
        std::fs::remove_file(&primary).unwrap();
        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (_, acme) = tenant(&second, "acme").await;
        assert_eq!(acme["held"]["retried"], json!(true), "{acme}");

        std::fs::write(&primary, db.engine_url()).unwrap();
        put(&second, "acme").await;
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::OK, "{acme}");
        assert_eq!(
            (&acme["status"], &acme["held"]),
            (&json!("suspended"), &Value::Null),
            "registered again, still suspended as stored: {acme}"
        );
        second.shutdown().await;
    }

    /// A tenant deleted while it is held stays deleted when its database answers again.
    #[tokio::test]
    async fn a_tenant_deleted_while_held_is_not_served_by_the_retry() {
        let Some(db) = separated_database("treg_retry_del").await else {
            eprintln!("skipping treg_retry_del: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;

        let primary = dir.path().join("fraiseql/tenants/acme/primary");
        std::fs::write(&primary, "postgres://nobody:pw@127.0.0.1:1/nowhere").unwrap();
        let second = Server::boot(retrying(&db), Some(secrets)).await.unwrap();
        let (status, body) = second.call(Method::DELETE, "/api/v1/admin/tenants/acme", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        std::fs::write(&primary, db.engine_url()).unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let (status, acme) = tenant(&second, "acme").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{acme}");
        second.shutdown().await;
    }

    /// The stored domains, as the superuser reads the registry.
    async fn stored_domains(db: &SeparatedDatabase) -> Vec<(String, String)> {
        let admin = db.admin_pool().await;
        let rows = sqlx::query_as(
            "SELECT domain, tenant_key FROM fraiseql_control.tb_tenant_domain \
             ORDER BY domain COLLATE \"C\"",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        admin.close().await;
        rows
    }

    /// A domain is stored as a request's `Host` is compared: mapped under one spelling, it
    /// is mapped again and removed under others, and no row is left behind to come back
    /// at the next boot.
    #[tokio::test]
    async fn a_domain_is_stored_and_removed_whatever_its_spelling() {
        let Some(db) = separated_database("treg_spelling").await else {
            eprintln!("skipping treg_spelling: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        let map = |domain: &'static str| {
            let first = &first;
            async move {
                first
                    .call(
                        Method::PUT,
                        &format!("/api/v1/admin/domains/{domain}"),
                        Some(json!({ "tenant_key": "acme" })),
                    )
                    .await
            }
        };

        let (status, body) = map("Acme.Example.:8443").await;
        assert_eq!((status, &body["domain"]), (StatusCode::OK, &json!("acme.example")), "{body}");
        let (status, body) = map("ACME.EXAMPLE").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let one = vec![("acme.example".to_string(), "acme".to_string())];
        assert_eq!(stored_domains(&db).await, one, "one row, under the compared spelling");

        let (status, body) =
            first.call(Method::DELETE, "/api/v1/admin/domains/acme.EXAMPLE.", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(stored_domains(&db).await, Vec::new(), "the row is removed");
        first.shutdown().await;

        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let (status, domains) = second.call(Method::GET, "/api/v1/admin/domains", None).await;
        assert_eq!((status, &domains["domains"]), (StatusCode::OK, &json!([])), "{domains}");
        second.shutdown().await;
    }

    /// A stored domain that is not a host name, which the admin API never writes, is not
    /// mapped at boot, and the boot says so.
    #[tokio::test]
    async fn a_stored_domain_that_is_not_a_host_name_is_reported_and_not_mapped() {
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let Some(db) = separated_database("treg_bad_domain").await else {
            eprintln!("skipping treg_bad_domain: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        put(&first, "acme").await;
        first.shutdown().await;
        let admin = db.admin_pool().await;
        sqlx::query(
            "INSERT INTO fraiseql_control.tb_tenant_domain (domain, tenant_key) \
             VALUES ('a:b:c', 'acme')",
        )
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;

        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber =
            tracing_subscriber::fmt().json().with_writer(move || writer.clone()).finish();
        // The test's runtime runs on this thread, so the restore is recorded here.
        let guard = fraiseql_test_support::tracing_capture::set_default(subscriber);
        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        drop(guard);
        let (status, domains) = second.call(Method::GET, "/api/v1/admin/domains", None).await;
        assert_eq!((status, &domains["domains"]), (StatusCode::OK, &json!([])), "{domains}");
        second.shutdown().await;

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        let reported: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["fields"]["message"] == "a stored domain is not a host name")
            .collect();
        let [event] = reported.as_slice() else {
            panic!("one report of the stored domain: {reported:?}")
        };
        assert_eq!(event["fields"]["domain"], "\"a:b:c\"", "{event}");
    }

    /// Whether the schema named `schema` exists in `db`.
    async fn schema_exists(db: &SeparatedDatabase, schema: &str) -> bool {
        let admin = db.admin_pool().await;
        let (exists,): (bool,) =
            sqlx::query_as("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
                .bind(schema)
                .fetch_one(&admin)
                .await
                .unwrap();
        admin.close().await;
        exists
    }

    /// Make every event insert fail, so a change's transaction commits nothing: as the
    /// superuser, which the control role cannot undo.
    async fn refuse_events(db: &SeparatedDatabase) {
        let admin = db.admin_pool().await;
        sqlx::raw_sql(
            "CREATE FUNCTION fraiseql_control.refuse_event() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'events refused by the test'; END $$;
             CREATE TRIGGER refuse_event BEFORE INSERT ON fraiseql_control.tb_tenant_event
             FOR EACH ROW EXECUTE FUNCTION fraiseql_control.refuse_event();",
        )
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;
    }

    /// How many events of `event` the registry holds for `key`.
    async fn events_of(db: &SeparatedDatabase, key: &str, event: &str) -> i64 {
        let admin = db.admin_pool().await;
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM fraiseql_control.tb_tenant_event \
             WHERE tenant_key = $1 AND event = $2",
        )
        .bind(key)
        .bind(event)
        .fetch_one(&admin)
        .await
        .unwrap();
        admin.close().await;
        count
    }

    /// A change whose write committed nothing is not answered as made, even when the
    /// registry already holds what it asked for: here, a second suspension.
    #[tokio::test]
    async fn a_change_that_committed_nothing_is_not_made_though_the_registry_matches_it() {
        let Some(db) = separated_database("treg_noop_write").await else {
            eprintln!("skipping treg_noop_write: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let server =
            Server::boot(config(&db), Some(secrets(dir.path(), &db, "acme"))).await.unwrap();
        put_schema(&server, "acme", tenant_schema()).await;
        let suspend = "/api/v1/admin/tenants/acme/suspend";
        let (status, body) = server.call(Method::POST, suspend, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        refuse_events(&db).await;
        let (status, body) = server.call(Method::POST, suspend, None).await;
        let suspensions = events_of(&db, "acme", "suspended").await;
        server.shutdown().await;

        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "the second suspension committed nothing: {body}"
        );
        assert_eq!(suspensions, 1, "one suspension is recorded");
    }

    /// The same change made by another server sharing the registry is not this server's:
    /// a change of its own that committed nothing is not answered as made.
    #[tokio::test]
    async fn another_servers_identical_change_is_not_taken_for_this_ones() {
        let Some(db) = separated_database("treg_other_replica").await else {
            eprintln!("skipping treg_other_replica: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let server =
            Server::boot(config(&db), Some(secrets(dir.path(), &db, "acme"))).await.unwrap();
        put_schema(&server, "acme", tenant_schema()).await;

        // Another server suspended it: the registry holds it suspended, this one serves it.
        let admin = db.admin_pool().await;
        sqlx::query(
            "UPDATE fraiseql_control.tb_tenant SET suspended = true WHERE tenant_key = 'acme'",
        )
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;

        refuse_events(&db).await;
        let (status, body) =
            server.call(Method::POST, "/api/v1/admin/tenants/acme/suspend", None).await;
        server.shutdown().await;

        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "this server's suspension committed nothing: {body}"
        );
    }

    /// A purge whose deregistration the registry refuses never answers "not changed" over
    /// a dropped schema.
    ///
    /// The registry refuses it here because a domain maps to the tenant in the store and
    /// not in this server's memory, as a mapping made through another replica does: the
    /// foreign key refuses the deletion.
    #[tokio::test]
    async fn a_purge_the_registry_refuses_does_not_drop_the_schema_it_reports_unchanged() {
        let Some(db) = separated_database("treg_purge_refused").await else {
            eprintln!("skipping treg_purge_refused: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let server =
            Server::boot(config(&db), Some(secrets(dir.path(), &db, "acme"))).await.unwrap();
        let mut schema = tenant_schema();
        schema["security"] =
            json!({ "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } });
        put_schema(&server, "acme", schema).await;
        let tenant_schema_name =
            fraiseql_server::tenancy::schema_isolation::tenant_schema_name("acme").unwrap();
        assert!(schema_exists(&db, &tenant_schema_name).await, "the registration provisions it");

        let admin = db.admin_pool().await;
        sqlx::query(
            "INSERT INTO fraiseql_control.tb_tenant_domain (domain, tenant_key) \
             VALUES ('acme.example', 'acme')",
        )
        .execute(&admin)
        .await
        .unwrap();
        admin.close().await;

        let (status, body) =
            server.call(Method::DELETE, "/api/v1/admin/tenants/acme?purge=true", None).await;
        let still_there = schema_exists(&db, &tenant_schema_name).await;
        let (_, acme) = tenant(&server, "acme").await;
        server.shutdown().await;

        assert_eq!(status, StatusCode::CONFLICT, "the registry refuses the purge: {body}");
        assert!(
            body.to_string().contains("acme.example"),
            "the refusal names the domain to remove first: {body}"
        );
        assert!(
            still_there || !body.to_string().contains("was not changed"),
            "the answer says the tenant was not changed, and its schema is gone: {body}"
        );
        assert!(
            still_there || acme["status"] != json!("active"),
            "a tenant whose schema is gone is still served: {acme}"
        );
    }

    /// Make `schema` belong to the superuser, so the engine's role cannot drop it, or give it
    /// back to the engine's role.
    async fn own_schema(db: &SeparatedDatabase, schema: &str, by_engine: bool) {
        let admin = db.admin_pool().await;
        let owner = if by_engine {
            db.engine_role().to_string()
        } else {
            "CURRENT_USER".to_string()
        };
        // Reason: a schema name derived from a checked key, and a role name from the rig.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("ALTER SCHEMA {schema} OWNER TO {owner}")))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
    }

    /// A purge whose drop fails is finished later: the tenant is not served meanwhile, and
    /// once the drop can succeed, a restart completes it.
    #[tokio::test]
    async fn a_purge_whose_drop_fails_is_completed_after_a_restart() {
        let Some(db) = separated_database("treg_purge_resume").await else {
            eprintln!("skipping treg_purge_resume: DATABASE_URL not set");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let secrets = secrets(dir.path(), &db, "acme");
        let first = Server::boot(config(&db), Some(secrets.clone())).await.unwrap();
        let mut schema = tenant_schema();
        schema["security"] =
            json!({ "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } });
        put_schema(&first, "acme", schema).await;
        let tenant_schema_name =
            fraiseql_server::tenancy::schema_isolation::tenant_schema_name("acme").unwrap();
        assert!(schema_exists(&db, &tenant_schema_name).await, "the registration provisions it");

        own_schema(&db, &tenant_schema_name, false).await;
        let (status, body) =
            first.call(Method::DELETE, "/api/v1/admin/tenants/acme?purge=true", None).await;
        assert_ne!(status, StatusCode::OK, "the drop was refused: {body}");
        let (_, acme) = tenant(&first, "acme").await;
        assert_ne!(acme["status"], json!("active"), "a tenant being purged is not served: {acme}");
        first.shutdown().await;

        own_schema(&db, &tenant_schema_name, true).await;
        let second = Server::boot(config(&db), Some(secrets)).await.unwrap();
        let mut dropped = false;
        for _ in 0..100 {
            if !schema_exists(&db, &tenant_schema_name).await {
                dropped = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let (status, acme) = tenant(&second, "acme").await;
        second.shutdown().await;
        assert!(dropped, "the restart finishes the purge: the schema is still there");
        assert_eq!(status, StatusCode::NOT_FOUND, "the purged tenant is gone: {acme}");
    }
}
