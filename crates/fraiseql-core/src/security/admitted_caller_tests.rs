//! What a declared identity grants, and the tenant each of its messages runs in.

#![allow(clippy::disallowed_methods)] // Reason: the tests build a declared identity directly

use super::DeclaredCaller;
use crate::{
    schema::RunAs,
    security::{ActorType, EnrichmentMark},
    types::TenantId,
};

/// A declaration with a role and a scope, pinned to `tenant` or to none.
fn declared(tenant: Option<&str>) -> DeclaredCaller {
    let run_as = RunAs {
        roles: vec!["ingest_writer".to_string()],
        scopes: vec!["write:order".to_string()],
        tenant: tenant.map(str::to_string),
        ..RunAs::default()
    };
    DeclaredCaller::from_run_as(&run_as, "orders", "fire-1")
}

/// A job that declares nothing runs as itself with no authority: no role, no scope, no
/// tenant, exempt from enrichment as the server acting as itself.
#[test]
fn a_default_declaration_grants_no_authority() {
    let caller = DeclaredCaller::from_run_as(&RunAs::default(), "orders", "fire-1");
    let identity = caller.context();

    assert_eq!(identity.user_id.0, "system_job:orders");
    assert_eq!(identity.actor_type(), ActorType::SystemJob);
    assert!(identity.roles.is_empty(), "{:?}", identity.roles);
    assert!(identity.scopes.is_empty(), "{:?}", identity.scopes);
    assert!(identity.tenant_id.is_none());
    assert_eq!(identity.enrichment_mark(), Some(EnrichmentMark::Exempt));
}

/// A declaration pinned to no tenant runs a message in the tenant the message names,
/// with the declaration's roles and scopes.
#[test]
fn an_unpinned_declaration_runs_in_the_messages_tenant() {
    let caller = declared(None).for_message(Some("acme"));

    assert_eq!(caller.tenant_id.as_ref().map(TenantId::as_str), Some("acme"));
    assert!(caller.has_role("ingest_writer"));
    assert!(caller.has_scope("write:order"));
}

/// A declaration pinned to a tenant keeps it, whatever the message names.
#[test]
fn a_pinned_declaration_keeps_its_tenant() {
    let caller = declared(Some("corp")).for_message(Some("acme"));

    assert_eq!(caller.tenant_id.as_ref().map(TenantId::as_str), Some("corp"));
}

/// A message naming no tenant runs as the declaration stands.
#[test]
fn a_message_naming_no_tenant_runs_as_declared() {
    let unpinned = declared(None).for_message(None);
    let pinned = declared(Some("corp")).for_message(None);

    assert!(unpinned.tenant_id.is_none());
    assert!(unpinned.has_role("ingest_writer"));
    assert_eq!(pinned.tenant_id.as_ref().map(TenantId::as_str), Some("corp"));
}
