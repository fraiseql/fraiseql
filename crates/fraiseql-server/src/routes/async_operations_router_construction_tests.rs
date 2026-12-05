use super::*;

/// axum validates path-capture syntax inside `Router::route`, so a bad
/// literal panics HERE, in `cargo test`, not at first server boot (the
/// axum-bump checklist's construction-test rule).
#[tokio::test]
#[allow(clippy::unwrap_used)] // Reason: test code — a lazy-pool ctor error must surface
async fn async_operations_router_constructs() {
    use std::sync::Arc;

    use fraiseql_core::runtime::Executor;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    // Construction needs state but never a live database: the pool is
    // lazy and the adapter is a stub.
    let app = AppState::new(Arc::new(Executor::new(
        fraiseql_core::schema::CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
    )));
    let runtime = AsyncOperationsRuntime {
        store:  Arc::new(crate::async_operations::AsyncOperationStore::new(
            sqlx::PgPool::connect_lazy("postgres://test:test@localhost/test").unwrap(),
        )),
        config: Arc::new(crate::server_config::AsyncOperationsConfig::default()),
    };
    let _router = router(AsyncOperationsState { runtime, app });
}
