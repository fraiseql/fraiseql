//! A tenant's executor keeps its functions view through every rebuild the registry makes.
//!
//! A storage quota installs a write gate by rebuilding the tenant's executor. Rebuilt from
//! the schema it serves clients (its public view), it would lose the operations only
//! functions call, and the tenant's functions could no longer name them.
#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::sync::Arc;

use arc_swap::ArcSwap;
use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
use fraiseql_test_utils::failing_adapter::FailingAdapter;
use serde_json::json;

use super::{TenantExecutorRegistry, TenantQuota};

fn executor() -> Arc<Executor> {
    let document = json!({
        "types": [
            {"name": "Item", "sql_source": "v_item", "fields": [{"name": "id", "field_type": "ID"}]},
            {"name": "HiddenResult", "sql_source": "v_hidden",
             "fields": [{"name": "id", "field_type": "ID"}]}
        ],
        "queries": [
            {"name": "items", "return_type": "Item", "returns_list": true, "sql_source": "v_item"},
            {"name": "hiddenReport", "return_type": "HiddenResult", "sql_source": "v_hidden",
             "expose": "functions"}
        ]
    });
    let schema =
        CompiledSchema::from_json_with_function_operations(&document.to_string(), false).unwrap();
    Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())))
}

#[test]
fn a_tenant_with_a_storage_quota_keeps_its_functions_view() {
    let registry = TenantExecutorRegistry::new(Arc::new(ArcSwap::from(executor())));
    let quota = TenantQuota {
        max_storage_bytes: Some(1_000_000),
        ..TenantQuota::default()
    };
    registry.upsert_with_quota("acme", executor(), quota);
    let tenant = registry.executor_for(Some("acme")).unwrap();
    assert!(tenant.public_schema().find_query("hiddenReport").is_none());
    assert!(tenant.whole_schema().find_query("hiddenReport").is_some());
}
