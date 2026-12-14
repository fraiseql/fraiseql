//! The object store a dispatched function reaches, against a real metadata store.
//!
//! One cell per rule [`FunctionStorageService`] adds to the storage service's: who the
//! invocation acts as, which tenant its objects are in, and how a refusal reads. The
//! storage service's own rules (owner or admin on an overwrite, one answer for missing
//! and not visible) are driven through it, as a function meets them.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are the failure mechanism

use std::{collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;
use fraiseql_core::{
    runtime::Executor,
    schema::{CompiledSchema, QueryDefinition},
    security::SecurityContext,
};
use fraiseql_error::FraiseQLError;
use fraiseql_functions::host::{DownloadUrlRequest, live::storage::FunctionStorage};
use fraiseql_storage::{
    BucketAccess, BucketConfig, LocalBackend, ObjectTenant, StorageMetadataRepo,
    StoragePolicyStore, StorageRlsEvaluator, StorageState, UploadSessionRepo,
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;

use super::FunctionStorageService;
use crate::{query_bridge::ExecutorSource, tenancy::registry::TenantExecutorRegistry};

/// The function every invocation in these cells is of.
const FUNCTION: &str = "reportDownload";

/// A storage state with one private bucket, `docs`, over a fresh database, or `None`
/// where the run binds no database.
async fn storage() -> Option<(StorageState, impl std::any::Any)> {
    storage_on_pool().await.map(|(state, _pool, keep)| (state, keep))
}

/// [`storage`], and a pool on its database.
async fn storage_on_pool() -> Option<(StorageState, sqlx::PgPool, impl std::any::Any)> {
    let db = fraiseql_test_support::boot_locks::fresh_database("fn_storage").await?;
    let pool = db.pool().await;
    fraiseql_storage::migrations::run_storage_migration(&pool).await.unwrap();
    // The policy table lives in schema `fraiseql_control`, created by its store.
    fraiseql_storage::StoragePolicyStore::new(pool.clone())
        .provision()
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bucket = BucketConfig {
        name: "docs".to_owned(),
        max_object_bytes: Some(64),
        access: BucketAccess::Private,
        // The dispatched functions that mint links in the `dispatched` cells.
        link_functions: vec!["onOrder".to_owned(), "nightly".to_owned()],
        ..BucketConfig::default()
    };
    let state = StorageState::new(
        Arc::new(fraiseql_storage::StorageBackend::Local(LocalBackend::new(
            dir.path().to_str().unwrap(),
        ))),
        Arc::new(StorageMetadataRepo::new(pool.clone())),
        StorageRlsEvaluator::new(),
        HashMap::from([("docs".to_owned(), bucket)]),
        Arc::new(UploadSessionRepo::new(pool.clone())),
        Arc::new(StoragePolicyStore::new(pool.clone())),
    );
    Some((state, pool, (db, dir)))
}

fn executor() -> Arc<Executor> {
    let mut schema = CompiledSchema::default();
    schema.queries.push(QueryDefinition::new("users", "User"));
    Arc::new(Executor::read_only(schema, Arc::new(FailingAdapter::new())))
}

/// The tenancy runtime with `acme` registered and active and `frozen` suspended.
fn tenants() -> ExecutorSource {
    let registry = Arc::new(TenantExecutorRegistry::new(Arc::new(ArcSwap::from(executor()))));
    registry.upsert("acme", executor());
    registry.upsert("frozen", executor());
    registry.suspend("frozen").unwrap();
    ExecutorSource::tenants(registry)
}

/// No tenancy runtime: one serving executor.
fn single() -> ExecutorSource {
    ExecutorSource::single(Arc::new(ArcSwap::from(executor())))
}

/// A caller: a request's identity, `id`, in `tenant`, with `scopes`.
fn caller(id: &str, tenant: Option<&str>, scopes: &[&str]) -> SecurityContext {
    SecurityContext::service_account(
        id,
        "req",
        Vec::new(),
        scopes.iter().map(|s| (*s).to_owned()).collect(),
        tenant.map(Into::into),
    )
}

/// A function's `run_as` identity, pinned to `tenant` if one is given.
fn run_as(function: &str, tenant: Option<&str>) -> SecurityContext {
    SecurityContext::system_job(function, "req", Vec::new(), Vec::new(), tenant.map(Into::into))
}

/// The service over `state`, its named tenants checked against `source`.
fn service(state: &StorageState, source: &ExecutorSource) -> Arc<FunctionStorageService> {
    let service = Arc::new(FunctionStorageService::new(state.clone()));
    service.bind_tenants(source);
    service
}

async fn put(
    store: &Arc<dyn FunctionStorage>,
    key: &str,
    tenant: Option<&str>,
) -> Result<(), FraiseQLError> {
    store.put("docs", key, b"bytes", "text/plain", tenant).await
}

/// The owner of `key` in `tenant`, if the object is there.
async fn owner_in(state: &StorageState, tenant: Option<&str>, key: &str) -> Option<String> {
    let tenant = ObjectTenant::new(tenant).unwrap();
    state
        .metadata
        .get(&tenant, "docs", key)
        .await
        .unwrap()
        .map(|row| row.owner_id.unwrap())
}

fn is_authorization(result: &Result<(), FraiseQLError>, op: &str) -> bool {
    matches!(result, Err(FraiseQLError::Authorization { action: Some(action), .. }) if action == op)
}

// ── Who the invocation acts as ─────────────────────────────────────────────────────────

#[tokio::test]
async fn an_invocation_with_no_identity_stores_nothing_and_reads_nothing() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let store = service(&state, &source).for_invocation(FUNCTION, None, None);

    let stored = put(&store, "a.txt", None).await;
    let read = store.get("docs", "a.txt", None).await.map(drop);

    assert!(is_authorization(&stored, "storage_put"), "{stored:?}");
    assert!(is_authorization(&read, "storage_get"), "{read:?}");
    assert_eq!(owner_in(&state, None, "a.txt").await, None, "an object was stored");
}

#[tokio::test]
async fn a_caller_owns_what_its_function_stores() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&caller("alice", None, &[])), None);

    put(&store, "a.txt", None).await.unwrap();

    assert_eq!(owner_in(&state, None, "a.txt").await.as_deref(), Some("service_account:alice"));
}

#[tokio::test]
async fn a_scheduled_function_owns_its_objects_as_its_run_as_subject_else_as_itself() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let service = service(&state, &source);
    let named = run_as("nightly", None).with_subject("svc-reports");

    put(&service.for_invocation(FUNCTION, Some(&named), None), "named.txt", None)
        .await
        .unwrap();
    put(
        &service.for_invocation(FUNCTION, Some(&run_as("nightly", None)), None),
        "bare.txt",
        None,
    )
    .await
    .unwrap();

    assert_eq!(owner_in(&state, None, "named.txt").await.as_deref(), Some("svc-reports"));
    assert_eq!(owner_in(&state, None, "bare.txt").await.as_deref(), Some("system_job:nightly"));
}

#[tokio::test]
async fn overwriting_another_subjects_object_needs_admin() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let service = service(&state, &source);
    put(
        &service.for_invocation(FUNCTION, Some(&caller("alice", None, &[])), None),
        "a.txt",
        None,
    )
    .await
    .unwrap();

    let by_bob = put(
        &service.for_invocation(FUNCTION, Some(&caller("bob", None, &[])), None),
        "a.txt",
        None,
    )
    .await;
    let admin = caller("ops", None, &[fraiseql_storage::STORAGE_ADMIN_ROLE]);
    let by_admin = put(&service.for_invocation(FUNCTION, Some(&admin), None), "a.txt", None).await;

    assert!(is_authorization(&by_bob, "storage_put"), "{by_bob:?}");
    assert!(by_admin.is_ok(), "{by_admin:?}");
    assert_eq!(
        owner_in(&state, None, "a.txt").await.as_deref(),
        Some("service_account:alice"),
        "an overwrite changed the owner"
    );
}

#[tokio::test]
async fn a_missing_object_and_one_the_identity_may_not_read_read_the_same() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let service = service(&state, &source);
    put(
        &service.for_invocation(FUNCTION, Some(&caller("alice", None, &[])), None),
        "a.txt",
        None,
    )
    .await
    .unwrap();
    let bob = service.for_invocation(FUNCTION, Some(&caller("bob", None, &[])), None);

    let not_visible = bob.get("docs", "a.txt", None).await.unwrap_err();
    let missing = bob.get("docs", "never.txt", None).await.unwrap_err();

    assert!(matches!(missing, FraiseQLError::NotFound { .. }), "{missing:?}");
    assert_eq!(not_visible.to_string(), missing.to_string());
}

// ── Which tenant ───────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_global_identity_naming_no_tenant_stores_in_the_default_tenant() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = tenants();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&run_as("nightly", None)), None);

    put(&store, "a.txt", None).await.unwrap();

    assert!(owner_in(&state, None, "a.txt").await.is_some());
    assert_eq!(owner_in(&state, Some("acme"), "a.txt").await, None);
}

#[tokio::test]
async fn a_global_identity_stores_and_reads_in_the_tenant_it_names() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = tenants();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&run_as("nightly", None)), None);

    put(&store, "a.txt", Some("acme")).await.unwrap();

    assert!(owner_in(&state, Some("acme"), "a.txt").await.is_some());
    assert_eq!(owner_in(&state, None, "a.txt").await, None);
    assert_eq!(store.get("docs", "a.txt", Some("acme")).await.unwrap(), b"bytes");
    assert!(store.get("docs", "a.txt", None).await.is_err(), "read across tenants");
}

#[tokio::test]
async fn a_pinned_identity_stores_in_its_tenant_and_may_name_none() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = tenants();
    let store = service(&state, &source).for_invocation(
        FUNCTION,
        Some(&run_as("nightly", Some("acme"))),
        None,
    );

    put(&store, "a.txt", None).await.unwrap();
    // Its own tenant's name is refused too: a pinned identity names no tenant at all.
    let own = put(&store, "b.txt", Some("acme")).await;
    let other = put(&store, "c.txt", Some("frozen")).await;
    let read = store.get("docs", "a.txt", Some("acme")).await.map(drop);

    assert!(owner_in(&state, Some("acme"), "a.txt").await.is_some());
    assert!(is_authorization(&own, "storage_put"), "{own:?}");
    assert!(is_authorization(&other, "storage_put"), "{other:?}");
    assert!(is_authorization(&read, "storage_get"), "{read:?}");
    assert_eq!(owner_in(&state, Some("acme"), "b.txt").await, None);
}

#[tokio::test]
async fn a_global_identity_a_tenants_write_triggered_stores_in_that_tenant() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = tenants();
    let store = service(&state, &source).for_invocation(
        FUNCTION,
        Some(&run_as("on_order", None)),
        Some("acme"),
    );

    put(&store, "a.txt", None).await.unwrap();
    let naming = put(&store, "b.txt", Some("acme")).await;

    assert!(owner_in(&state, Some("acme"), "a.txt").await.is_some());
    assert_eq!(owner_in(&state, None, "a.txt").await, None, "stored in the default tenant");
    assert!(is_authorization(&naming, "storage_put"), "{naming:?}");
}

#[tokio::test]
async fn a_tenant_the_registry_does_not_hold_active_is_refused() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = tenants();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&run_as("nightly", None)), None);

    let unknown = put(&store, "a.txt", Some("nobody")).await;
    let suspended = put(&store, "a.txt", Some("frozen")).await;

    assert!(matches!(unknown, Err(FraiseQLError::Authorization { .. })), "{unknown:?}");
    assert!(
        matches!(suspended, Err(FraiseQLError::ServiceUnavailable { .. })),
        "{suspended:?}"
    );
    assert_eq!(owner_in(&state, Some("nobody"), "a.txt").await, None);
    assert_eq!(owner_in(&state, Some("frozen"), "a.txt").await, None);
}

#[tokio::test]
async fn without_the_tenancy_runtime_any_valid_tenant_key_is_a_tenant() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&run_as("nightly", None)), None);

    put(&store, "a.txt", Some("anyone")).await.unwrap();
    let invalid = put(&store, "b.txt", Some("no/slash")).await;

    assert!(owner_in(&state, Some("anyone"), "a.txt").await.is_some());
    assert!(matches!(invalid, Err(FraiseQLError::Validation { .. })), "{invalid:?}");
}

#[tokio::test]
async fn before_the_registry_is_bound_a_named_tenant_is_refused() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    let store = Arc::new(FunctionStorageService::new(state.clone())).for_invocation(
        FUNCTION,
        Some(&run_as("nightly", None)),
        None,
    );

    let named = put(&store, "a.txt", Some("acme")).await;

    assert!(matches!(named, Err(FraiseQLError::ServiceUnavailable { .. })), "{named:?}");
    assert_eq!(owner_in(&state, Some("acme"), "a.txt").await, None);
    put(&store, "b.txt", None).await.unwrap();
}

// ── How a refusal reads ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn what_the_request_gets_wrong_is_a_validation_error() {
    let Some((state, _keep)) = storage().await else {
        return;
    };
    // Held for the whole test: the service holds its source weakly.
    let source = single();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&caller("alice", None, &[])), None);

    for (what, result) in [
        ("too large", store.put("docs", "big.txt", &[b'x'; 65], "text/plain", None).await),
        ("unknown bucket", store.put("nope", "a.txt", b"x", "text/plain", None).await),
        ("unsafe key", store.put("docs", "a/../b", b"x", "text/plain", None).await),
    ] {
        assert!(matches!(result, Err(FraiseQLError::Validation { .. })), "{what}: {result:?}");
    }
}

// ── Download links ─────────────────────────────────────────────────────────────────────

/// A state with `reports`, which lets [`FUNCTION`] mint links for 300 seconds, on a backend
/// that signs nothing: a mint every rule admits ends at the backend's refusal. A link reads
/// nothing, so no database is reached.
fn link_state() -> StorageState {
    let pool = || sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/unused").unwrap();
    let bucket = BucketConfig {
        name: "reports".to_owned(),
        link_functions: vec![FUNCTION.to_owned()],
        ..BucketConfig::default()
    };
    StorageState::new(
        Arc::new(fraiseql_storage::StorageBackend::Local(LocalBackend::new("/nonexistent"))),
        Arc::new(StorageMetadataRepo::new(pool())),
        StorageRlsEvaluator::new(),
        HashMap::from([("reports".to_owned(), bucket)]),
        Arc::new(UploadSessionRepo::new(pool())),
        Arc::new(StoragePolicyStore::new(pool())),
    )
}

/// A link to `team-x/march.pdf` in `reports`, for `secs`, naming `tenant`.
fn link(secs: u64, tenant: Option<&str>) -> DownloadUrlRequest {
    DownloadUrlRequest {
        bucket:          "reports".to_owned(),
        key:             "team-x/march.pdf".to_owned(),
        expires_in_secs: secs,
        tenant:          tenant.map(str::to_owned),
        filename:        None,
    }
}

/// Whether `result` passed every rule and was refused by the backend, which signs nothing.
fn reached_the_backend(result: &Result<String, FraiseQLError>) -> bool {
    matches!(result, Err(FraiseQLError::File(fraiseql_error::FileError::Unsupported { .. })))
}

fn is_link_refusal(result: &Result<String, FraiseQLError>) -> bool {
    matches!(result, Err(FraiseQLError::Authorization { action: Some(action), .. }) if action == "storage_download_url")
}

#[tokio::test]
async fn a_link_is_minted_only_for_a_function_the_bucket_names() {
    let state = link_state();
    let source = single();
    let alice = caller("alice", None, &[]);
    let named = service(&state, &source).for_invocation(FUNCTION, Some(&alice), None);
    let unnamed = service(&state, &source).for_invocation("other", Some(&alice), None);

    let minted = named.download_url(&link(60, None)).await;
    let refused = unnamed.download_url(&link(60, None)).await;

    assert!(reached_the_backend(&minted), "{minted:?}");
    assert!(
        matches!(&refused, Err(FraiseQLError::Authorization { action: Some(op), message, .. })
            if op == "storage_download_url" && message.contains("link_functions")),
        "{refused:?}"
    );
}

/// The bucket's read rule is not the decision: a caller who is neither the owner nor a
/// storage admin, of an object nobody stored, still reaches the signer.
#[tokio::test]
async fn a_link_skips_the_buckets_read_rule() {
    let state = link_state();
    let source = single();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&caller("bob", None, &[])), None);

    let minted = store.download_url(&link(300, None)).await;

    assert!(reached_the_backend(&minted), "{minted:?}");
}

#[tokio::test]
async fn an_invocation_with_no_identity_mints_no_link() {
    let state = link_state();
    let source = single();
    let store = service(&state, &source).for_invocation(FUNCTION, None, None);

    let refused = store.download_url(&link(60, None)).await;

    assert!(is_link_refusal(&refused), "{refused:?}");
}

/// A pinned identity, and an unpinned one a tenant's write triggered, mint in that tenant
/// and may not name one; a global identity may.
#[tokio::test]
async fn a_link_is_in_the_identitys_tenant() {
    let state = link_state();
    let source = single();
    let pinned = service(&state, &source).for_invocation(
        FUNCTION,
        Some(&caller("alice", Some("acme"), &[])),
        None,
    );
    let triggered = service(&state, &source).for_invocation(
        FUNCTION,
        Some(&run_as(FUNCTION, None)),
        Some("acme"),
    );
    let global =
        service(&state, &source).for_invocation(FUNCTION, Some(&run_as(FUNCTION, None)), None);

    for store in [&pinned, &triggered] {
        let own = store.download_url(&link(60, None)).await;
        let named = store.download_url(&link(60, Some("acme"))).await;
        assert!(reached_the_backend(&own), "{own:?}");
        assert!(is_link_refusal(&named), "{named:?}");
    }
    let named = global.download_url(&link(60, Some("acme"))).await;
    assert!(reached_the_backend(&named), "{named:?}");
}

#[tokio::test]
async fn a_link_past_the_buckets_cap_is_refused_as_a_bad_request() {
    let state = link_state();
    let source = single();
    let store =
        service(&state, &source).for_invocation(FUNCTION, Some(&caller("alice", None, &[])), None);

    let refused = store.download_url(&link(301, None)).await;

    assert!(
        matches!(&refused, Err(FraiseQLError::Validation { message, .. })
            if message.contains("1 to 300 seconds")),
        "{refused:?}"
    );
}

// ── Through a dispatched function ──────────────────────────────────────────────────────

/// A Deno function stores an object through `storage_put`, dispatched as the server
/// dispatches it: an `after:mutation` function on a committed write, and a `cron:` function
/// on its firing's host.
#[cfg(feature = "functions-runtime-deno")]
mod dispatched {
    use std::{sync::Arc, time::Duration};

    use fraiseql_core::{
        runtime::{AfterMutationObserver, CommittedMutation},
        schema::MutationOperation,
    };
    use fraiseql_functions::{
        FunctionDefinition, FunctionModule, FunctionObserver, RuntimeType, TriggerRegistry,
        runtime::deno::{DenoConfig, DenoRuntime},
    };

    use super::{caller, owner_in, service, storage, tenants};
    use crate::{
        routes::after_mutation::FunctionDispatchObserver, subsystems::BeforeMutationHooks,
    };

    /// Stores `receipt.txt` in `docs`, naming no tenant.
    const STORES: &str = r"
export default async () => {
    await Deno.core.ops.fraiseql_storage_put(
        'docs', 'receipt.txt', new Uint8Array([112, 97, 105, 100]), 'text/plain');
    return {};
};
";

    /// Tries to mint a link to `receipt.txt` and stores `named.txt` when the bucket named
    /// the function (the local backend then refuses to sign) or `not-named.txt` when it
    /// did not.
    const LINKS: &str = r"
export default async () => {
    let outcome;
    try {
        await Deno.core.ops.fraiseql_storage_download_url('docs', 'receipt.txt', 60);
        outcome = 'minted';
    } catch (e) {
        outcome = String(e).includes('link_functions') ? 'not-named' : 'named';
    }
    await Deno.core.ops.fraiseql_storage_put(
        'docs', outcome + '.txt', new Uint8Array([1]), 'text/plain');
    return {};
};
";

    fn deno() -> Arc<FunctionObserver> {
        let mut observer = FunctionObserver::new();
        observer
            .register_runtime(RuntimeType::Deno, DenoRuntime::new(&DenoConfig::default()).unwrap());
        Arc::new(observer)
    }

    fn module_running(name: &str, source: &str) -> FunctionModule {
        FunctionModule::from_source(name.to_owned(), source.to_owned(), RuntimeType::Deno)
    }

    /// `onOrder`, on every `Order` insert, storing through `storage`.
    fn on_order(
        storage: Arc<crate::function_storage::FunctionStorageService>,
    ) -> BeforeMutationHooks {
        on_order_running(storage, STORES)
    }

    /// `onOrder`, on every `Order` insert, running `source` with `storage`.
    fn on_order_running(
        storage: Arc<crate::function_storage::FunctionStorageService>,
        source: &str,
    ) -> BeforeMutationHooks {
        let definitions = [FunctionDefinition::new(
            "onOrder",
            "after:mutation:Order:insert",
            RuntimeType::Deno,
        )];
        let mut hooks = BeforeMutationHooks::new(
            TriggerRegistry::load_from_definitions(&definitions).unwrap(),
            std::collections::HashMap::from([(
                "onOrder".to_owned(),
                module_running("onOrder", source),
            )]),
            deno(),
        );
        hooks.storage = Some(storage);
        hooks
    }

    /// Wait for `key` to be stored in `tenant`, and say who owns it.
    async fn stored(
        state: &fraiseql_storage::StorageState,
        tenant: Option<&str>,
        key: &str,
    ) -> Option<String> {
        for _ in 0..200 {
            if let Some(owner) = owner_in(state, tenant, key).await {
                return Some(owner);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    fn write<'a>(
        operation: &'a MutationOperation,
        entity: &'a serde_json::Value,
        caller: Option<&'a fraiseql_core::security::SecurityContext>,
    ) -> CommittedMutation<'a> {
        CommittedMutation {
            mutation_name: "createOrder",
            entity_type: "Order",
            operation,
            entity,
            entity_id: None,
            security_ctx: caller,
            dispatch_depth: 0,
        }
    }

    /// An unauthenticated write to tenant `acme` dispatches `onOrder` as its `run_as`
    /// identity, unpinned, so its object lands in `acme`, owned by the function.
    #[tokio::test]
    async fn an_after_mutation_function_stores_in_the_tenant_whose_write_triggered_it() {
        let Some((state, _keep)) = storage().await else {
            return;
        };
        let source = tenants();
        let observer = FunctionDispatchObserver::new(Arc::new(on_order(service(&state, &source))));
        observer.bind_executor(&source);
        let insert = MutationOperation::Insert {
            table: "tb_order".to_owned(),
        };
        let entity = serde_json::json!({ "id": 1 });

        observer.for_tenant("acme").on_committed(&write(&insert, &entity, None));

        assert_eq!(
            stored(&state, Some("acme"), "receipt.txt").await.as_deref(),
            Some("system_job:onOrder")
        );
        assert_eq!(owner_in(&state, None, "receipt.txt").await, None);
    }

    /// A caller's write dispatches `onOrder` as that caller, who owns the object.
    #[tokio::test]
    async fn an_after_mutation_function_stores_as_the_caller_whose_write_triggered_it() {
        let Some((state, _keep)) = storage().await else {
            return;
        };
        let source = tenants();
        let observer = FunctionDispatchObserver::new(Arc::new(on_order(service(&state, &source))));
        observer.bind_executor(&source);
        let insert = MutationOperation::Insert {
            table: "tb_order".to_owned(),
        };
        let entity = serde_json::json!({ "id": 1 });
        let alice = caller("alice", None, &[]);

        observer.on_committed(&write(&insert, &entity, Some(&alice)));

        assert_eq!(
            stored(&state, None, "receipt.txt").await.as_deref(),
            Some("service_account:alice")
        );
    }

    /// An after:mutation function mints under its own name, which the bucket names.
    #[tokio::test]
    async fn an_after_mutation_function_mints_a_link_under_its_own_name() {
        let Some((state, _keep)) = storage().await else {
            return;
        };
        let source = tenants();
        let observer = FunctionDispatchObserver::new(Arc::new(on_order_running(
            service(&state, &source),
            LINKS,
        )));
        observer.bind_executor(&source);
        let insert = MutationOperation::Insert {
            table: "tb_order".to_owned(),
        };
        let entity = serde_json::json!({ "id": 1 });
        let alice = caller("alice", None, &[]);

        observer.on_committed(&write(&insert, &entity, Some(&alice)));

        assert!(stored(&state, None, "named.txt").await.is_some(), "the mint was not named");
        assert_eq!(owner_in(&state, None, "not-named.txt").await, None);
    }

    /// Invoke the module of the first of `pollers` on the host its firing builds.
    async fn fire(pollers: &[crate::cron::ScheduledPoller]) {
        let poller = pollers.first().expect("one poller was built");
        let payload = poller.payload(fraiseql_time::Timestamp::now());
        let host = poller.build_host(payload.clone(), "token");
        poller
            .observer
            .invoke_with_context(
                &poller.module,
                payload,
                host,
                fraiseql_functions::ResourceLimits::default(),
            )
            .await
            .unwrap();
    }

    /// The hooks of a server loading `name`, which stores `receipt.txt`, with `storage`.
    fn loading(
        name: &str,
        definitions: &[FunctionDefinition],
        storage: Arc<crate::function_storage::FunctionStorageService>,
    ) -> BeforeMutationHooks {
        loading_running(name, STORES, definitions, storage)
    }

    /// The hooks of a server loading `name`, which runs `source`, with `storage`.
    fn loading_running(
        name: &str,
        source: &str,
        definitions: &[FunctionDefinition],
        storage: Arc<crate::function_storage::FunctionStorageService>,
    ) -> BeforeMutationHooks {
        let mut hooks = BeforeMutationHooks::new(
            TriggerRegistry::load_from_definitions(definitions).unwrap(),
            std::collections::HashMap::from([(name.to_owned(), module_running(name, source))]),
            deno(),
        );
        hooks.storage = Some(storage);
        hooks
    }

    /// A `cron:` function, as the server builds its poller, stores as its `run_as`
    /// identity, in the default tenant: nothing triggered it.
    #[tokio::test]
    async fn a_cron_function_stores_as_its_run_as_identity() {
        let Some((state, pool, _keep)) = super::storage_on_pool().await else {
            return;
        };
        let cron_state = crate::cron::PgCronState::new(pool.clone());
        cron_state.init().await.unwrap();
        let source = tenants();
        let hooks = loading(
            "nightly",
            &[FunctionDefinition::new(
                "nightly",
                "cron:* * * * *",
                RuntimeType::Deno,
            )],
            service(&state, &source),
        );

        let pollers = crate::cron::build_cron_pollers(
            &pool,
            &source,
            &hooks,
            &fraiseql_functions::host::live::HostContextConfig::default(),
        )
        .await
        .unwrap();
        fire(&pollers).await;

        assert_eq!(
            owner_in(&state, None, "receipt.txt").await.as_deref(),
            Some("system_job:nightly")
        );
    }

    /// A `cron:` function mints under its own name, which the bucket names.
    #[tokio::test]
    async fn a_cron_function_mints_a_link_under_its_own_name() {
        let Some((state, pool, _keep)) = super::storage_on_pool().await else {
            return;
        };
        let cron_state = crate::cron::PgCronState::new(pool.clone());
        cron_state.init().await.unwrap();
        let source = tenants();
        let hooks = loading_running(
            "nightly",
            LINKS,
            &[FunctionDefinition::new(
                "nightly",
                "cron:* * * * *",
                RuntimeType::Deno,
            )],
            service(&state, &source),
        );

        let pollers = crate::cron::build_cron_pollers(
            &pool,
            &source,
            &hooks,
            &fraiseql_functions::host::live::HostContextConfig::default(),
        )
        .await
        .unwrap();
        fire(&pollers).await;

        assert!(owner_in(&state, None, "named.txt").await.is_some(), "the mint was not named");
        assert_eq!(owner_in(&state, None, "not-named.txt").await, None);
    }

    /// A scheduled source's connector, as the server builds its poller, stores as the
    /// source's `run_as` identity.
    #[cfg(feature = "sources")]
    #[tokio::test]
    async fn a_source_connector_stores_as_its_run_as_identity() {
        let Some((state, pool, _keep)) = super::storage_on_pool().await else {
            return;
        };
        let source = tenants();
        let hooks = loading("pollOrders", &[], service(&state, &source));
        let sources = [fraiseql_core::schema::SourceDefinition::new(
            "orders",
            "* * * * *",
            "pollOrders",
        )];

        let pollers = crate::sources::build_source_pollers(
            &sources,
            &pool,
            &source,
            &hooks,
            &fraiseql_functions::host::live::HostContextConfig::default(),
            false,
        )
        .unwrap();
        fire(&pollers).await;

        assert_eq!(
            owner_in(&state, None, "receipt.txt").await.as_deref(),
            Some("system_job:orders")
        );
    }
}
