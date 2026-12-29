#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use tonic::Code;

use super::FraiseQLFlightService;

/// Build a minimal authenticated core `SecurityContext` for the export call.
fn test_security_context() -> fraiseql_core::security::SecurityContext {
    let user = fraiseql_core::security::auth_middleware::AuthenticatedUser {
        user_id:      fraiseql_core::types::UserId::new("user-1".to_string()),
        scopes:       vec![],
        expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        email:        None,
        display_name: None,
        extra_claims: std::collections::HashMap::new(),
        provenance:   fraiseql_core::security::Provenance::BearerToken,
    };
    fraiseql_core::security::SecurityContext::from_user(&user, "req-1".to_string())
}

#[test]
fn bulk_export_disabled_by_default() {
    assert!(
        FraiseQLFlightService::new(std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission))
            .bulk_export_allowed_tables
            .is_none()
    );
}

/// `Response<FlightDataStream>` is not `Debug`, so `unwrap_err()` is unavailable;
/// pull the `Status` out by hand.
async fn export_err_code(svc: &FraiseQLFlightService, table: &str) -> Code {
    match svc.execute_bulk_export(table, None, None, None, &test_security_context()).await {
        Ok(_) => panic!("expected BulkExport to error for table '{table}'"),
        Err(status) => status.code(),
    }
}

#[tokio::test]
async fn bulk_export_rejected_when_disabled() {
    let svc =
        FraiseQLFlightService::new(std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission));
    assert_eq!(
        export_err_code(&svc, "orders").await,
        Code::PermissionDenied,
        "H39: BulkExport must be fail-closed (disabled) by default"
    );
}

#[tokio::test]
async fn bulk_export_rejected_for_non_allowlisted_table() {
    let svc =
        FraiseQLFlightService::new(std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission))
            .with_bulk_export_tables(["orders"]);
    assert_eq!(
        export_err_code(&svc, "users").await,
        Code::PermissionDenied,
        "H39: a table not on the allow-list must be denied"
    );
}

#[tokio::test]
async fn bulk_export_allowlisted_table_passes_authz_gate() {
    // An allow-listed table passes the authz gate; with no db adapter configured the
    // call then fails at the adapter check (failed_precondition) — proving the gate
    // itself did NOT deny (it would otherwise be permission_denied).
    let svc =
        FraiseQLFlightService::new(std::sync::Arc::new(fraiseql_core::security::ClaimsAdmission))
            .with_bulk_export_tables(["orders"]);
    assert_eq!(
        export_err_code(&svc, "orders").await,
        Code::FailedPrecondition,
        "an allow-listed table must pass the authz gate (then fail on the missing adapter)"
    );
}
