//! Boot gates every constructor runs (H16): the compiled-schema format version, the
//! multi-tenant cache posture, and the mutations a result cache cannot attribute.
//!
//! The version and multi-tenant gates once lived inline in some constructors and not in
//! others, so a schema `Server::new` refused booted through `with_relay_pagination` or
//! `with_flight_service`. Each is asserted here through every constructor; the counterweights
//! assert that a schema the gate has no reason to refuse still boots.

use std::sync::Arc;

use fraiseql_core::schema::{
    CompiledSchema, MutationDefinition, QueryDefinition, SecurityConfig, TenancyConfig,
    TenancyMode, TypeDefinition,
};

use super::{NoopRelayAdapter, refusals_through_every_constructor};
use crate::{Server, server_config::ServerConfig};

/// A schema stamped with a release whose compiled format this build does not read.
fn incompatible_schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.fraiseql_version =
        serde_json::from_value(serde_json::json!("2.14.0")).expect("a release version");
    schema
}

/// A schema that declares row-level tenancy and nothing else. With caching on, every
/// constructor must refuse it: cache keys carry no tenant, so without RLS two tenants
/// issuing the same query share one entry.
fn multi_tenant_schema_without_rls() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.security = Some(SecurityConfig {
        tenancy: TenancyConfig {
            mode: TenancyMode::Row,
            ..TenancyConfig::default()
        },
        ..SecurityConfig::default()
    });
    schema
}

fn caching_config() -> ServerConfig {
    ServerConfig {
        cache_enabled: true,
        cors_enabled: false,
        ..ServerConfig::default()
    }
}

fn uncached_config() -> ServerConfig {
    ServerConfig {
        cache_enabled: false,
        cors_enabled: false,
        ..ServerConfig::default()
    }
}

async fn new_server(config: ServerConfig, schema: CompiledSchema) -> crate::server::Result<Server> {
    Server::new(config, schema, Arc::new(NoopRelayAdapter::default()), None).await
}

#[tokio::test]
async fn an_incompatible_schema_format_is_refused_through_every_constructor() {
    let refusals = refusals_through_every_constructor(
        &incompatible_schema(),
        &uncached_config(),
        &NoopRelayAdapter::default(),
    )
    .await;
    for (path, err) in refusals {
        assert!(
            err.contains("Incompatible compiled schema"),
            "{path} must refuse the format version, got: {err}"
        );
    }
}

#[tokio::test]
async fn multi_tenant_caching_without_rls_is_refused_through_every_constructor() {
    let refusals = refusals_through_every_constructor(
        &multi_tenant_schema_without_rls(),
        &caching_config(),
        &NoopRelayAdapter::default(),
    )
    .await;
    for (path, err) in refusals {
        assert!(
            err.contains("multi-tenant") && err.contains("[security.rls]"),
            "{path} must refuse multi-tenant caching without RLS, naming the knob: {err}"
        );
    }
}

/// The refusal says why, and names a knob that exists.
#[tokio::test]
async fn server_new_refuses_multi_tenant_caching_without_rls() {
    let Err(e) = new_server(caching_config(), multi_tenant_schema_without_rls()).await else {
        panic!("Server::new must refuse multi-tenant + cache + no RLS");
    };
    let msg = e.to_string();
    assert!(msg.contains("multi-tenant"), "the refusal must say why: {msg}");
    assert!(
        msg.contains("[security.rls]"),
        "the refusal must name a knob that exists: {msg}"
    );
}

/// Counterweight: the gate must not refuse a single-tenant schema, or it would break every
/// non-tenanted deployment while proving nothing about isolation.
#[tokio::test]
async fn a_single_tenant_schema_still_boots_with_caching() {
    let result = new_server(caching_config(), CompiledSchema::new()).await;
    assert!(result.is_ok(), "single-tenant + cache must still boot: {:?}", result.err());
}

/// Counterweight: declaring RLS lets a multi-tenant schema boot. This adapter answers no
/// rows, which the live catalog check treats as "relation does not exist", so the
/// declaration path is asserted here only up to the point where it hands off.
#[tokio::test]
async fn declaring_rls_changes_the_outcome() {
    let mut schema = multi_tenant_schema_without_rls();
    if let Some(security) = schema.security.as_mut() {
        security.rls.enabled = true;
    }
    let refused_without =
        new_server(caching_config(), multi_tenant_schema_without_rls()).await.is_err();
    assert!(refused_without, "precondition: the undeclared schema is refused");

    // With RLS declared the *declaration* gate passes; the schema below has no queries, so
    // the live check has no relation to inspect and also passes.
    let result = new_server(caching_config(), schema).await;
    assert!(
        result.is_ok(),
        "declaring [security.rls] must change the outcome: {:?}",
        result.err()
    );
}

/// Declared RLS is a claim the boot checks against the catalog, not a switch that turns
/// the check off. This adapter finds no relation, so the one source the schema reads is not
/// shown to be protected, and the server must refuse to cache over it.
#[tokio::test]
async fn declared_rls_is_checked_against_each_source_the_schema_reads() {
    let mut schema = multi_tenant_schema_without_rls();
    if let Some(security) = schema.security.as_mut() {
        security.rls.enabled = true;
    }
    schema.types.push(TypeDefinition::new("Item", "v_item"));
    let mut query = QueryDefinition::new("items", "Item");
    query.sql_source = Some("v_item".to_string());
    schema.queries.push(query);

    let err = new_server(caching_config(), schema)
        .await
        .err()
        .expect("a declared RLS posture the catalog does not show must refuse to boot");
    let msg = err.to_string();
    assert!(
        msg.contains("Row-Level Security is declared") && msg.contains("v_item"),
        "the refusal must name the claim and the source; got: {msg}"
    );
}

/// A schema with one cacheable view and one mutation that resolves to no view: an unbacked
/// payload, no `entity` field, no `invalidates_views`. `fraiseql compile` refuses this
/// shape, so the boot gate is the backstop for a hand-authored or older artifact. A
/// successful mutation whose views resolve to nothing would leave every entry for a
/// `cache_ttl_seconds = 0` view warm forever.
fn unattributable_mutation_schema() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition::new("Price", "v_price"));
    schema.types.push(TypeDefinition::new("RebuildResult", ""));

    let mut query = QueryDefinition::new("prices", "Price");
    query.sql_source = Some("v_price".to_string());
    query.cache_ttl_seconds = Some(0);
    schema.queries.push(query);

    schema
        .mutations
        .push(MutationDefinition::new("rebuildPricing", "RebuildResult"));
    schema
}

#[tokio::test]
async fn an_unattributable_mutation_refuses_to_boot_with_the_cache_on() {
    let err = new_server(caching_config(), unattributable_mutation_schema())
        .await
        .err()
        .expect("a mutation that resolves to no view must refuse to boot with caching on");
    let msg = err.to_string();
    assert!(
        msg.contains("rebuildPricing") && msg.contains("invalidates_views"),
        "the refusal must name the mutation and the fix; got: {msg}"
    );
}

/// Counterweight: with no result cache there is no entry to strand.
#[tokio::test]
async fn the_same_schema_boots_with_the_cache_off() {
    let result = new_server(uncached_config(), unattributable_mutation_schema()).await;
    assert!(result.is_ok(), "cache_enabled = false must still boot: {:?}", result.err());
}

#[tokio::test]
async fn declaring_invalidates_views_lets_it_boot() {
    let mut schema = unattributable_mutation_schema();
    schema.mutations[0].invalidates_views = vec!["v_price".to_string()];
    let result = new_server(caching_config(), schema).await;
    assert!(
        result.is_ok(),
        "declaring what the mutation writes must change the outcome: {:?}",
        result.err()
    );
}
