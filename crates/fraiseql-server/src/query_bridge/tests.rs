//! Unit tests for the shared query-bridge's pure logic: identity resolution (the
//! per-message tenant seam) and reserved-variable splitting.
//!
//! The live `execute_query` round-trip (a guest actually mutating through the
//! server `Executor`) is exercised end-to-end by the scheduler integration test
//! against real PostgreSQL. Here: the identity/variable logic, and the dispatch depth a
//! bridge write carries, over a mock writer.
#![allow(clippy::unwrap_used)] // Reason: test module

use fraiseql_core::{security::SecurityContext, types::TenantId};
use serde_json::json;

use super::{SOURCE_TENANT_VAR, resolve_identity, split_tenant_override};

/// The base `run_as` identity: a `SystemJob` context with a role ceiling and,
/// optionally, a pinned tenant.
fn base(tenant: Option<&str>) -> SecurityContext {
    SecurityContext::system_job(
        "orders",
        "fire-1",
        vec!["ingest_writer".to_string()],
        vec!["write:order".to_string()],
        tenant.map(TenantId::from),
    )
}

#[test]
fn multi_tenant_source_scopes_to_the_per_message_tenant() {
    // Base has no pinned tenant (multi-tenant source) → a per-message tenant scopes
    // this write, and the role/scope ceiling is preserved.
    let ctx = resolve_identity(&base(None), Some("acme"));
    assert_eq!(ctx.tenant_id.as_ref().map(TenantId::as_str), Some("acme"));
    assert!(ctx.has_role("ingest_writer"));
    assert!(ctx.has_scope("write:order"));
}

#[test]
fn pinned_source_ignores_a_tenant_override() {
    // Base is pinned to "corp" (single-tenant source) → an override cannot forge a
    // write for another tenant; the identity stays scoped to "corp".
    let ctx = resolve_identity(&base(Some("corp")), Some("acme"));
    assert_eq!(ctx.tenant_id.as_ref().map(TenantId::as_str), Some("corp"));
}

#[test]
fn global_source_without_override_stays_global() {
    let ctx = resolve_identity(&base(None), None);
    assert!(ctx.tenant_id.is_none());
    assert!(ctx.has_role("ingest_writer"));
}

#[test]
fn split_extracts_and_strips_the_reserved_tenant() {
    let vars = json!({ SOURCE_TENANT_VAR: "acme", "id": 1 });
    let (cleaned, tenant) = split_tenant_override(Some(&vars));
    assert_eq!(tenant.as_deref(), Some("acme"));
    // The reserved key never reaches the mutation; the real variables survive.
    let cleaned = cleaned.unwrap();
    assert!(cleaned.get(SOURCE_TENANT_VAR).is_none());
    assert_eq!(cleaned.get("id"), Some(&json!(1)));
}

#[test]
fn split_passes_variables_through_untouched_when_absent() {
    let vars = json!({ "id": 1 });
    let (cleaned, tenant) = split_tenant_override(Some(&vars));
    assert!(tenant.is_none());
    assert_eq!(cleaned, Some(json!({ "id": 1 })));

    // No variables at all → nothing to split.
    let (cleaned, tenant) = split_tenant_override(None);
    assert!(cleaned.is_none());
    assert!(tenant.is_none());
}

#[test]
fn split_strips_a_blank_tenant_without_scoping() {
    // A blank reserved value is a no-op tenant, but the key is still stripped.
    let vars = json!({ SOURCE_TENANT_VAR: "   ", "id": 1 });
    let (cleaned, tenant) = split_tenant_override(Some(&vars));
    assert!(tenant.is_none(), "a blank tenant scopes nothing");
    assert!(cleaned.unwrap().get(SOURCE_TENANT_VAR).is_none(), "but the key is stripped");
}

/// A write made through the bridge is observed at dispatch depth 1, so the
/// after-mutation observer never dispatches on it (M-bridge, #1340, #1440). The same
/// write made directly, as a request makes it, is depth 0: the control.
#[tokio::test]
async fn a_bridge_write_runs_at_dispatch_depth_one() {
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwap;
    use fraiseql_core::{
        runtime::{AfterMutationObserver, CommittedMutation, Executor, RuntimeConfig},
        schema::CompiledSchema,
    };
    use fraiseql_functions::host::live::QueryExecutor as _;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    #[derive(Default)]
    struct Depths(Mutex<Vec<u8>>);
    impl AfterMutationObserver for Depths {
        fn on_committed(&self, mutation: &CommittedMutation<'_>) {
            self.0.lock().unwrap().push(mutation.dispatch_depth);
        }
    }

    let schema: CompiledSchema = serde_json::from_value(json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "fields": [ { "name": "id", "field_type": "ID" } ]
        }],
        "mutations": [{
            "name": "updateOrder",
            "return_type": "Order",
            "sql_source": "fn_update_order",
            "operation": { "Update": { "table": "tb_order" } },
            "arguments": []
        }]
    }))
    .unwrap();
    let row = std::collections::HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({ "id": "o1" })),
        ("entity_type".to_string(), json!("Order")),
        ("cascade".to_string(), serde_json::Value::Null),
    ]);
    let adapter = FailingAdapter::new().with_function_response("fn_update_order", vec![row]);
    let depths = Arc::new(Depths::default());
    let config = RuntimeConfig::default().with_after_mutation_observer(depths.clone());
    let executor = Arc::new(Executor::with_config(schema, Arc::new(adapter), config));
    let mutation = "mutation { updateOrder { id } }";

    executor.execute(mutation, None).await.unwrap();
    let bridge = super::RunAsQueryExecutor::new(
        super::ExecutorSource::single(Arc::new(ArcSwap::from(Arc::clone(&executor)))),
        base(None),
    );
    bridge.execute_query(mutation, None).await.unwrap();

    assert_eq!(*depths.0.lock().unwrap(), [0, 1]);
}

/// A function's bridge reaches a mutation only functions may call; the same document sent
/// as a request is refused as one naming no mutation, as on a schema without it.
#[tokio::test]
async fn a_bridge_reaches_a_function_only_mutation_a_request_cannot() {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use fraiseql_core::{runtime::Executor, schema::CompiledSchema};
    use fraiseql_functions::host::live::QueryExecutor as _;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    let document = |hidden: bool| {
        let mut mutations = vec![json!({
            "name": "updateOrder", "return_type": "Order", "sql_source": "fn_update_order",
            "operation": { "Update": { "table": "tb_order" } }, "arguments": []
        })];
        if hidden {
            mutations.push(json!({
                "name": "closeOrder", "return_type": "Order", "sql_source": "fn_close_order",
                "operation": { "Update": { "table": "tb_order" } }, "arguments": [],
                "expose": "functions"
            }));
        }
        json!({
            "types": [{
                "name": "Order",
                "sql_source": "v_order",
                "fields": [ { "name": "id", "field_type": "ID" } ]
            }],
            "mutations": mutations
        })
        .to_string()
    };
    let row = std::collections::HashMap::from([
        ("succeeded".to_string(), json!(true)),
        ("state_changed".to_string(), json!(true)),
        ("entity".to_string(), json!({ "id": "o1" })),
        ("entity_type".to_string(), json!("Order")),
        ("cascade".to_string(), serde_json::Value::Null),
    ]);
    let executor = |hidden: bool| {
        let schema =
            CompiledSchema::from_json_with_function_operations(&document(hidden), false).unwrap();
        let adapter =
            FailingAdapter::new().with_function_response("fn_close_order", vec![row.clone()]);
        Arc::new(Executor::new(schema, Arc::new(adapter)))
    };
    let mutation = "mutation { closeOrder { id } }";

    let on_s = executor(true);
    let bridge = super::RunAsQueryExecutor::new(
        super::ExecutorSource::single(Arc::new(ArcSwap::from(Arc::clone(&on_s)))),
        base(None),
    );
    let written = bridge.execute_query(mutation, None).await.unwrap();
    assert_eq!(written["data"]["closeOrder"]["id"], json!("o1"), "{written}");

    let refused = on_s.execute(mutation, None).await.unwrap_err().to_string();
    let refused_without = executor(false).execute(mutation, None).await.unwrap_err().to_string();
    assert_eq!(refused, refused_without);
}

/// Gates on a function-only operation, reached through a function's bridge.
///
/// `expose` decides who can name an operation, not what it may do once named: each gate a
/// public operation applies to a request, a function-only one applies to a function's
/// bridge, with the same answer. Each cell sends the same document twice, under the same
/// identity: through the bridge to the operation declared for functions only, and as a
/// request to the same operation declared public.
mod gates_on_a_function_only_operation {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use fraiseql_core::{runtime::Executor, schema::CompiledSchema, security::SecurityContext};
    use fraiseql_functions::host::live::QueryExecutor as _;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;
    use serde_json::{Value, json};

    /// `closeOrder`, a write, declared with `audience` and shaped by `with`; its result
    /// type `Order` has an `id` and a `secret` readable with the `read:Order.secret` scope,
    /// which the `auditor` role grants.
    fn executor(audience: &str, with: &(dyn Fn(&mut Value) + Sync)) -> Arc<Executor> {
        let mut mutation = json!({
            "name": "closeOrder", "return_type": "Order", "sql_source": "fn_close_order",
            "operation": { "Update": { "table": "tb_order" } }, "arguments": [],
            "expose": audience
        });
        with(&mut mutation);
        let document = json!({
            "types": [{
                "name": "Order",
                "sql_source": "v_order",
                "fields": [
                    { "name": "id", "field_type": "ID" },
                    { "name": "secret", "field_type": "String",
                      "requires_scope": "read:Order.secret" }
                ]
            }],
            "mutations": [mutation],
            "security": {
                "role_definitions": [{ "name": "auditor", "scopes": ["read:Order.secret"] }]
            }
        })
        .to_string();
        let schema = CompiledSchema::from_json_with_function_operations(&document, false).unwrap();
        let row = std::collections::HashMap::from([
            ("succeeded".to_string(), json!(true)),
            ("state_changed".to_string(), json!(true)),
            ("entity".to_string(), json!({ "id": "o1", "secret": "s1" })),
            ("entity_type".to_string(), json!("Order")),
            ("cascade".to_string(), Value::Null),
        ]);
        let adapter = FailingAdapter::new().with_function_response("fn_close_order", vec![row]);
        Arc::new(Executor::new(schema, Arc::new(adapter)))
    }

    /// A function's identity: global (no tenant), with `roles` and `scopes`.
    fn identity(roles: &[&str], scopes: &[&str]) -> SecurityContext {
        SecurityContext::system_job(
            "closer",
            "fire-1",
            roles.iter().map(ToString::to_string).collect(),
            scopes.iter().map(ToString::to_string).collect(),
            None,
        )
    }

    /// What the bridge answers for the function-only operation, and what a request under
    /// the same identity is answered for the public one; an error as its message.
    async fn answers(
        document: &str,
        identity: &SecurityContext,
        with: &(dyn Fn(&mut Value) + Sync),
    ) -> (Result<Value, String>, Result<Value, String>) {
        let hidden = executor("functions", with);
        let bridge = super::super::RunAsQueryExecutor::new(
            super::super::ExecutorSource::single(Arc::new(ArcSwap::from(hidden))),
            identity.clone(),
        );
        let through_the_bridge = bridge.execute_query(document, None).await;
        let as_a_request =
            executor("public", with).execute_with_security(document, None, identity).await;
        (
            through_the_bridge.map_err(|e| e.to_string()),
            as_a_request.map_err(|e| e.to_string()),
        )
    }

    fn requiring_billing(mutation: &mut Value) {
        mutation["requires_role"] = json!("billing");
    }

    #[tokio::test]
    async fn a_required_role_refuses_a_function_without_it_as_it_refuses_a_request() {
        let (bridge, request) = answers(
            "mutation { closeOrder { id } }",
            &identity(&["reporter"], &[]),
            &requiring_billing,
        )
        .await;
        assert!(
            bridge
                .as_ref()
                .is_err_and(|e| e.contains("Mutation 'closeOrder' not found in schema")),
            "the bridge wrote without the role: {bridge:?}"
        );
        assert_eq!(bridge, request);
    }

    #[tokio::test]
    async fn a_required_role_admits_a_function_holding_it() {
        let (bridge, request) = answers(
            "mutation { closeOrder { id } }",
            &identity(&["billing"], &[]),
            &requiring_billing,
        )
        .await;
        assert_eq!(bridge, Ok(json!({ "data": { "closeOrder": { "id": "o1" } } })));
        assert_eq!(bridge, request);
    }

    #[tokio::test]
    async fn a_scoped_field_is_answered_to_a_function_without_the_scope_as_to_a_request() {
        let document = "mutation { closeOrder { id secret } }";
        let (without, request) = answers(document, &identity(&[], &[]), &|_| {}).await;
        let (with, _) = answers(document, &identity(&["auditor"], &[]), &|_| {}).await;
        assert!(
            without.as_ref().is_err_and(|e| e.contains("requires a scope you do not have")),
            "the bridge read a scoped field without the scope: {without:?}"
        );
        assert_eq!(without, request);
        assert_eq!(with, Ok(json!({ "data": { "closeOrder": { "id": "o1", "secret": "s1" } } })));
    }

    #[tokio::test]
    async fn a_tenant_inject_refuses_a_global_function_as_it_refuses_a_tenantless_request() {
        let (bridge, request) =
            answers("mutation { closeOrder { id } }", &identity(&[], &[]), &|mutation| {
                mutation["inject_params"] =
                    json!({ "tenant_id": { "source": "jwt", "claim": "tenant_id" } });
            })
            .await;
        assert!(
            bridge.as_ref().is_err_and(|e| e.contains("JWT claim 'tenant_id' not present")),
            "a global identity wrote with a tenant inject: {bridge:?}"
        );
        assert_eq!(bridge, request);
    }
}
