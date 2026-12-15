#![allow(clippy::unwrap_used)] // Reason: test code

use serde_json::json;

use super::*;
use crate::tenancy::registry::TenantQuota;

fn record(security: &serde_json::Value) -> TenantRecord {
    TenantRecord {
        schema:         json!({
            "fraiseql_version": fraiseql_core::schema::CURRENT_FRAISEQL_VERSION,
            "types": [], "queries": [], "mutations": [],
            "security": security,
        }),
        connection_ref: serde_json::from_value(
            json!({ "secret_ref": format!("fraiseql/tenants/{}/primary", "acme") }),
        )
        .unwrap(),
        quota:          TenantQuota::default(),
    }
}

/// A held schema-mode tenant names the schema deleting it would leave behind.
#[test]
fn a_schema_mode_tenant_is_held_with_its_schema() {
    let schema_mode =
        record(&json!({ "tenancy": { "mode": "schema", "tenant_claim": "tenant_id" } }));
    assert_eq!(
        isolating_schema("acme", &schema_mode),
        Some(crate::tenancy::schema_isolation::tenant_schema_name("acme").unwrap())
    );
}

#[test]
fn a_tenant_without_schema_isolation_is_held_with_no_schema() {
    assert_eq!(isolating_schema("acme", &record(&json!({}))), None);
}
