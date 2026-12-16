#![allow(clippy::unwrap_used)] // Reason: test code
#![allow(clippy::missing_panics_doc)] // Reason: test code
#![allow(missing_docs)] // Reason: test code

use axum::http::{HeaderMap, HeaderValue};
use fraiseql_core::security::SecurityContext;
use fraiseql_error::FraiseQLError;

use super::key::{DomainRegistry, MAX_TENANT_KEY_LEN, TenantKeyResolver};

fn headers_with_tenant_id(value: &str) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert("X-Tenant-ID", HeaderValue::from_str(value).unwrap());
    map
}

fn headers_with_host(value: &str) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert("Host", HeaderValue::from_str(value).unwrap());
    map
}

fn ctx_with_tenant(tenant_id: &str) -> SecurityContext {
    SecurityContext {
        user_id:          fraiseql_core::types::UserId::new("test-user"),
        roles:            vec![],
        tenant_id:        Some(fraiseql_core::types::TenantId::new(tenant_id)),
        scopes:           vec![],
        attributes:       std::collections::HashMap::from([(
            "tenant_id".to_string(),
            serde_json::json!(tenant_id),
        )]),
        request_id:       "test-req".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now()
            + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

// ── An authenticated request's tenant is its token's ──
//
// Client headers address a tenant; for an authenticated caller they may only agree
// with the token. Before, the token won a disagreement only in strict mode, and a
// token naming no tenant let `X-Tenant-ID` or `Host` choose any registered one.

const fn refused(result: &fraiseql_error::Result<Option<String>>) -> bool {
    matches!(result, Err(FraiseQLError::Authorization { .. }))
}

#[test]
fn an_authenticated_request_is_served_its_tokens_tenant() {
    let ctx = ctx_with_tenant("tenant_a");
    let registry = DomainRegistry::new();
    let key =
        TenantKeyResolver::resolve(Some(&ctx), &HeaderMap::new(), Some(&registry), false, false);
    assert_eq!(key.unwrap(), Some("tenant_a".to_string()));
    // A header that agrees is no conflict.
    let headers = headers_with_tenant_id("tenant_a");
    let key = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false, false);
    assert_eq!(key.unwrap(), Some("tenant_a".to_string()));
}

#[test]
fn a_header_naming_another_tenant_is_refused_even_outside_strict_mode() {
    let ctx = ctx_with_tenant("tenant_a");
    let headers = headers_with_tenant_id("tenant_b");
    let registry = DomainRegistry::new();
    for strict in [false, true] {
        let result =
            TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), strict, false);
        assert!(refused(&result), "strict={strict}");
    }
}

#[test]
fn a_host_naming_another_tenant_is_refused_for_an_authenticated_request() {
    let ctx = ctx_with_tenant("tenant_a");
    let headers = headers_with_host("b.example.com");
    let registry = DomainRegistry::new();
    registry.register("b.example.com", "tenant_b");
    let result = TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false, false);
    assert!(refused(&result));
}

#[test]
fn a_token_binding_no_tenant_cannot_be_routed_by_a_header_or_host() {
    let mut ctx = ctx_with_tenant("unused");
    ctx.tenant_id = None;
    let registry = DomainRegistry::new();
    registry.register("b.example.com", "tenant_b");
    for headers in [
        headers_with_tenant_id("tenant_b"),
        headers_with_host("b.example.com"),
    ] {
        let result =
            TenantKeyResolver::resolve(Some(&ctx), &headers, Some(&registry), false, false);
        assert!(refused(&result), "{headers:?}");
    }
    // With no client hint it is simply the default executor.
    let key =
        TenantKeyResolver::resolve(Some(&ctx), &HeaderMap::new(), Some(&registry), false, false);
    assert_eq!(key.unwrap(), None);
}

#[test]
fn test_resolve_from_header_when_no_jwt() {
    let headers = headers_with_tenant_id("from_header");
    let registry = DomainRegistry::new();
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, Some("from_header".to_string()));
}

#[test]
fn test_resolve_from_host_header() {
    let headers = headers_with_host("api.example.com");
    let registry = DomainRegistry::new();
    registry.register("api.example.com", "from-host");
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, Some("from-host".to_string()));
}

#[test]
fn test_resolve_returns_none_when_no_tenant() {
    let headers = HeaderMap::new();
    let registry = DomainRegistry::new();
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, None);
}

#[test]
fn test_resolve_rejects_invalid_header_chars() {
    let headers = headers_with_tenant_id("invalid@chars!");
    let registry = DomainRegistry::new();
    let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false);
    assert!(result.is_err());
}

#[test]
fn test_resolve_rejects_oversized_header() {
    let oversized = "a".repeat(MAX_TENANT_KEY_LEN + 1);
    let headers = headers_with_tenant_id(&oversized);
    let registry = DomainRegistry::new();
    let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false);
    assert!(result.is_err());
}

#[test]
fn test_resolve_accepts_valid_header() {
    let headers = headers_with_tenant_id("valid_tenant_123");
    let registry = DomainRegistry::new();
    let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(result, Some("valid_tenant_123".to_string()));
}

#[test]
fn test_domain_registry_lookup() {
    let headers = headers_with_host("api.example.com");
    let registry = DomainRegistry::new();
    registry.register("api.example.com", "tenant-abc");
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, Some("tenant-abc".to_string()));
}

#[test]
fn test_domain_registry_strips_port() {
    let reg = DomainRegistry::new();
    reg.register("api.acme.com", "tenant-acme");
    assert_eq!(reg.lookup("api.acme.com:8080"), Some("tenant-acme".to_string()));
}

#[test]
fn test_domain_registry_remove() {
    let reg = DomainRegistry::new();
    reg.register("api.acme.com", "tenant-acme");
    assert!(reg.remove("api.acme.com"));
    assert_eq!(reg.lookup("api.acme.com"), None);
    assert!(!reg.remove("api.acme.com"));
}

#[test]
fn test_domain_registry_len() {
    let reg = DomainRegistry::new();
    assert!(reg.is_empty());
    reg.register("a.com", "t-a");
    reg.register("b.com", "t-b");
    assert_eq!(reg.len(), 2);
}

#[test]
fn test_host_header_unregistered_domain_returns_none() {
    let headers = headers_with_host("unknown.com");
    let registry = DomainRegistry::new();
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, None);
}

/// Anonymous routing is unchanged: in strict mode two client hints that disagree are
/// refused; outside it the header wins.
#[test]
fn anonymous_conflicting_hints_are_refused_in_strict_mode() {
    let mut headers = headers_with_tenant_id("tenant_a");
    headers.insert("Host", HeaderValue::from_static("b.example.com"));
    let registry = DomainRegistry::new();
    registry.register("b.example.com", "tenant_b");
    let result = TenantKeyResolver::resolve(None, &headers, Some(&registry), true, false);
    assert!(
        matches!(&result, Err(FraiseQLError::Validation { message, .. })
            if message.contains("Conflicting tenant values")),
        "{result:?}"
    );
    let key = TenantKeyResolver::resolve(None, &headers, Some(&registry), false, false).unwrap();
    assert_eq!(key, Some("tenant_a".to_string()));
}
