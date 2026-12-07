#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use super::{ObjectTenant, TENANT_PREFIX};
use crate::config::RESERVED_BUCKET_NAMES;

/// The default tenant keeps the backend key every object had before objects were scoped.
#[test]
fn the_default_tenant_keeps_the_unscoped_backend_key() {
    assert_eq!(ObjectTenant::default_tenant().backend_key("docs", "a/b.txt"), "docs/a/b.txt");
    assert_eq!(ObjectTenant::new(None).unwrap(), ObjectTenant::default_tenant());
}

/// A named tenant's backend key is under its own reserved segment, so the same bucket and
/// key in two tenants, or in a tenant and the default tenant, are different backend keys.
#[test]
fn each_tenant_has_its_own_backend_key() {
    let a = ObjectTenant::new(Some("acme")).unwrap();
    let b = ObjectTenant::new(Some("other")).unwrap();
    let default = ObjectTenant::default_tenant();
    assert_eq!(a.backend_key("docs", "x.txt"), ".fraiseql-tenants/acme/docs/x.txt");
    let keys = [&a, &b, &default].map(|t| t.backend_key("docs", "x.txt"));
    assert_ne!(keys[0], keys[1]);
    assert_ne!(keys[0], keys[2]);
    assert_ne!(keys[1], keys[2]);
}

/// No bucket can be named like the tenant segment, so no default-tenant key reaches it.
#[test]
fn the_tenant_segment_is_a_reserved_bucket_name() {
    assert!(RESERVED_BUCKET_NAMES.contains(&TENANT_PREFIX));
}

/// A key that would not be one backend key segment is refused.
#[test]
fn a_tenant_key_that_is_not_one_segment_is_refused() {
    for key in ["", "a/b", "..", "a b", "ü", &"x".repeat(129)] {
        assert!(ObjectTenant::new(Some(key)).is_err(), "{key:?}");
    }
    assert_eq!(ObjectTenant::new(Some("t_1")).unwrap().key(), Some("t_1"));
}
