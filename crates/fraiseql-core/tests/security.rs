//! Security tests for FraiseQL core.
//!
//! Covers SQL injection prevention, Row-Level Security enforcement,
//! field-level RBAC, and path/identifier injection hardening.

mod security {
    // SQL injection prevention
    //
    // The former `tenancy_sql_injection_test` (SR-2/AA1) suite is gone with its
    // subject: the string-interpolating `tenancy::where_clause*` helpers were
    // deleted in #736 — no tenancy SQL-generation path exists to inject into.
    mod path_injection_tests;
    mod security_sql_identifier_test;
    // It reads the parameterised generator, which lives behind `postgres`.
    #[cfg(feature = "postgres")]
    mod where_sql_injection_prevention;

    // End-to-end injection and RBAC pipeline
    mod e2e_field_rbac_pipeline;

    // Row-Level Security and Field RBAC integration
    mod integration_executor_field_rbac;
    mod integration_field_rbac_errors;
    mod integration_field_rbac_runtime;
    mod integration_field_rbac_toml;
    mod integration_rls;

    // APQ / RLS cache key isolation (pure unit tests, no database required)
    mod apq_rls_isolation_test;
}
