//! #1340 / #1440 — the serving executor carries the after-mutation observer, bound to the
//! serving state's executor.
//!
//! Two halves have to meet for a dispatched `after:mutation` function to work. The
//! observer must be on the executor that serves writes, or nothing dispatches. And it must
//! hold that same state's executor handle, or the functions run without their
//! `fraiseql_query` bridge. Neither half is visible in a response, so this pins both on a
//! real provisioned `Server`.

#![allow(clippy::unwrap_used)] // Reason: test code

use std::sync::Arc;

use fraiseql_core::schema::CompiledSchema;
use fraiseql_test_utils::failing_adapter::FailingAdapter;

use crate::{Server, schema::loader::FunctionsConfig, server_config::ServerConfig};

#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn the_serving_executor_dispatches_through_a_bound_observer() {
    // Booting reads the functions directories from the environment, which a sibling
    // test sets inside a `temp_env` window: hold its lock with them unset.
    let unset = fraiseql_functions::modules::dirs::DIR_ENV_VARS.map(|var| (var, None::<&str>));
    Box::pin(temp_env::async_with_vars(unset, async {
        // The loader reads module bytes without validating them; the runtime would, lazily.
        let modules = tempfile::tempdir().unwrap();
        std::fs::write(modules.path().join("onOrder.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let functions: FunctionsConfig = serde_json::from_value(serde_json::json!({
            "module_dir": modules.path(),
            "definitions": [
                { "name": "onOrder", "trigger": "after:mutation:Order", "runtime": "Wasm" }
            ]
        }))
        .unwrap();
        let config = ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        };
        let mut server = Box::pin(Server::new(
            config,
            crate::Artifact {
                schema:    CompiledSchema::new(),
                functions: Some(functions),
            },
            Arc::new(FailingAdapter::new()),
            None,
        ))
        .await
        .unwrap();

        let state = server.provisioned_app_state().await.unwrap();

        assert!(
            state.executor.load().config().after_mutation_observer.is_some(),
            "the executor serving writes must carry the after-mutation observer"
        );
        let bound = server
            .after_mutation_observer
            .as_ref()
            .and_then(|observer| observer.bound_executor())
            .expect("the observer must be bound to an executor");
        let bound = bound
            .serving()
            .expect("no tenancy runtime: the observer must be bound to the serving executor");
        assert!(
            Arc::ptr_eq(bound, &state.executor),
            "the observer must hold the serving state's executor, so dispatched functions query \
             the schema that is being served"
        );
    }))
    .await;
}

/// #1550: under the tenancy runtime the observer is bound to the tenant registry, so a
/// dispatched function's write runs on its tenant's executor rather than the default one.
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn under_the_tenancy_runtime_the_observer_dispatches_through_the_registry() {
    // Booting reads the functions directories from the environment, which a sibling
    // test sets inside a `temp_env` window: hold its lock with them unset.
    let unset = fraiseql_functions::modules::dirs::DIR_ENV_VARS.map(|var| (var, None::<&str>));
    Box::pin(temp_env::async_with_vars(unset, async {
        let modules = tempfile::tempdir().unwrap();
        std::fs::write(modules.path().join("onOrder.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let functions: FunctionsConfig = serde_json::from_value(serde_json::json!({
            "module_dir": modules.path(),
            "definitions": [
                { "name": "onOrder", "trigger": "after:mutation:Order", "runtime": "Wasm" }
            ]
        }))
        .unwrap();
        let mut config = ServerConfig {
            cors_enabled: false,
            ..ServerConfig::default()
        };
        config.tenancy.runtime.enabled = true;
        let mut server = Box::pin(Server::new(
            config,
            crate::Artifact {
                schema:    CompiledSchema::new(),
                functions: Some(functions),
            },
            Arc::new(FailingAdapter::new()),
            None,
        ))
        .await
        .unwrap();

        let state = server.provisioned_app_state().await.unwrap();
        let bound = server
            .after_mutation_observer
            .as_ref()
            .and_then(|observer| observer.bound_executor())
            .expect("the observer must be bound");
        let bound = bound
            .registry()
            .expect("the tenancy runtime is on: the observer must be bound to the registry");
        assert!(Arc::ptr_eq(bound, state.tenant_registry().unwrap()), "the serving registry");

        // A tenant executor's copy dispatches within its tenant, through the same registry.
        let observer = server.after_mutation_observer.as_ref().unwrap();
        assert_eq!(observer.tenant(), None, "the default executor's copy is bound to no tenant");
        let copy = observer.for_tenant("acme");
        assert_eq!(copy.tenant(), Some("acme"));
        let copy_bound = copy.bound_executor().expect("the copy shares the binding");
        assert!(
            Arc::ptr_eq(copy_bound.registry().unwrap(), state.tenant_registry().unwrap()),
            "a tenant's copy shares the observer's executor binding"
        );
    }))
    .await;
}

/// A server with `[storage]` hands its dispatched functions the storage service, bound to
/// the serving state's tenant registry; one without hands them none, so `storage_get` and
/// `storage_put` stay unsupported.
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn dispatched_functions_reach_storage_when_the_server_has_it() {
    let unset = fraiseql_functions::modules::dirs::DIR_ENV_VARS.map(|var| (var, None::<&str>));
    Box::pin(temp_env::async_with_vars(unset, async {
        for with_storage in [true, false] {
            let modules = tempfile::tempdir().unwrap();
            std::fs::write(modules.path().join("onOrder.wasm"), b"\0asm\x01\0\0\0").unwrap();
            let functions: FunctionsConfig = serde_json::from_value(serde_json::json!({
                "module_dir": modules.path(),
                "definitions": [
                    { "name": "onOrder", "trigger": "after:mutation:Order", "runtime": "Wasm" }
                ]
            }))
            .unwrap();
            let config = ServerConfig {
                cors_enabled: false,
                ..ServerConfig::default()
            };
            let server = Box::pin(Server::new(
                config,
                crate::Artifact {
                    schema:    CompiledSchema::new(),
                    functions: Some(functions),
                },
                Arc::new(FailingAdapter::new()),
                None,
            ))
            .await
            .unwrap();
            let mut server = if with_storage {
                server.with_storage_state(unused_storage())
            } else {
                server
            };

            let _state = server.provisioned_app_state().await.unwrap();

            let hooks = server.functions_hooks.as_ref().expect("the runtime was prepared");
            match &hooks.storage {
                Some(storage) => {
                    assert!(with_storage, "storage reached functions on a server without it");
                    assert!(storage.is_bound(), "the storage service holds no tenant registry");
                },
                None => assert!(!with_storage, "a server with storage withheld it from functions"),
            }
        }
    }))
    .await;
}

/// A storage state nothing in the cell above reads: its pool connects lazily, to nothing.
fn unused_storage() -> fraiseql_storage::StorageState {
    let pool = || sqlx::PgPool::connect_lazy("postgres://127.0.0.1:1/unused").unwrap();
    fraiseql_storage::StorageState::new(
        Arc::new(fraiseql_storage::StorageBackend::Local(fraiseql_storage::LocalBackend::new(
            "/nonexistent",
        ))),
        Arc::new(fraiseql_storage::StorageMetadataRepo::new(pool())),
        fraiseql_storage::StorageRlsEvaluator::new(),
        std::collections::HashMap::new(),
        Arc::new(fraiseql_storage::UploadSessionRepo::new(pool())),
        Arc::new(fraiseql_storage::StoragePolicyStore::new(pool())),
    )
}
