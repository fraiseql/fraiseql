//! One cell per schema gate: each refuses, or warns, through the set, so a gate dropped
//! from [`check_static`] or [`check_live`] is caught here whichever path calls the set.

#![allow(clippy::unwrap_used)] // Reason: test code

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use fraiseql_core::{
    error::{FraiseQLError, Result as CoreResult},
    schema::{
        CompiledSchema, FieldDefinition, FieldEncryptionConfig, FieldType, LocaleConfig,
        LocaleSource, MutationDefinition, PolicySettingRead, QueryDefinition, RlsConfig,
        SecurityConfig, ServiceAccountConfig, SessionVariableMapping, SessionVariableSource,
        TypeDefinition,
    },
};

use super::{GateContext, LiveGates, check_live, check_static};
use crate::server_config::ServerConfig;

fn ctx(cache_enabled: bool) -> GateContext {
    GateContext::for_boot(&ServerConfig {
        cache_enabled,
        ..ServerConfig::default()
    })
}

fn refusal(result: crate::Result<()>) -> String {
    result.expect_err("the gate must refuse").to_string()
}

fn with_locale(sources: Vec<LocaleSource>) -> CompiledSchema {
    CompiledSchema {
        locale: Some(
            LocaleConfig::new(
                "en-US",
                vec!["en-US".to_string()],
                std::collections::BTreeMap::new(),
                sources,
            )
            .unwrap(),
        ),
        ..CompiledSchema::new()
    }
}

fn multi_tenant(rls: bool) -> CompiledSchema {
    CompiledSchema {
        security: Some(SecurityConfig {
            multi_tenant: true,
            rls: RlsConfig { enabled: rls },
            ..SecurityConfig::default()
        }),
        ..CompiledSchema::new()
    }
}

/// A query reading `v_user` with a cache TTL: a view the cache serves.
fn cacheable_users() -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    let mut users = QueryDefinition::new("users", "User").returning_list();
    users.sql_source = Some("v_user".to_string());
    users.cache_ttl_seconds = Some(60);
    schema.queries.push(users);
    schema
}

// ── the static half ──────────────────────────────────────────────────────────

#[test]
fn a_field_marked_for_encryption_is_refused() {
    let mut schema = CompiledSchema::new();
    let mut user = TypeDefinition::new("User", "v_user");
    user.fields
        .push(FieldDefinition::new("email", FieldType::String).with_encryption(
            FieldEncryptionConfig {
                key_reference: "keys/user-email".to_string(),
                algorithm:     "AES-256-GCM".to_string(),
            },
        ));
    schema.types.push(user);
    let err = refusal(check_static(&schema, &ctx(false)));
    assert!(err.contains("User.email"), "{err}");
}

/// A relay query keyed on a field under a policy, handed over in memory (past the loader).
#[test]
fn a_relay_query_keyed_on_a_restricted_field_is_refused() {
    let mut schema = CompiledSchema::new();
    let mut item = TypeDefinition::new("Item", "v_item");
    item.relay = true;
    let mut pk = FieldDefinition::new("pk_item", FieldType::Int);
    pk.authorize = true;
    item.fields.push(pk);
    schema.types.push(item);
    let mut items = QueryDefinition::new("items", "Item");
    items.relay = true;
    items.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(items);
    let err = refusal(check_static(&schema, &ctx(false)));
    assert!(err.contains("Item.pk_item"), "{err}");
}

/// A relay query over a type not marked `relay`, handed over in memory (past the loader).
#[test]
fn a_relay_query_over_a_type_that_is_not_a_relay_type_is_refused() {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition::new("Item", "v_item"));
    let mut items = QueryDefinition::new("items", "Item");
    items.relay = true;
    items.relay_cursor_column = Some("pk_item".to_string());
    schema.queries.push(items);
    let err = refusal(check_static(&schema, &ctx(false)));
    assert!(err.contains("relay query `items` returns `Item`"), "{err}");
    assert!(err.contains("`Item` is not marked `relay`"), "{err}");
}

/// A schema reading an enriched field, with nothing to resolve it.
#[test]
fn an_enriched_field_nothing_resolves_is_refused() {
    let mut schema = CompiledSchema::new();
    schema.session_variables.variables.push(SessionVariableMapping {
        name:   "app.actor".to_string(),
        source: SessionVariableSource::Enrichment {
            field: "actor_id".to_string(),
        },
    });
    let err = refusal(check_static(&schema, &ctx(false)));
    assert!(err.contains("`actor_id`"), "{err}");
}

#[cfg(feature = "auth")]
#[test]
fn a_locale_source_reading_a_field_enrichment_does_not_produce_is_refused() {
    let schema = with_locale(vec![LocaleSource::Enrichment {
        enrichment: "preferred_locale".to_string(),
    }]);
    // Enrichment is on, and its `map` produces `actor_id` only.
    let config = ServerConfig {
        identity: Some(crate::identity::IdentityConfig {
            enrichment: Some(crate::identity::EnrichmentQueryConfig {
                enabled:           true,
                query:             "SELECT 1 AS col".to_string(),
                map:               [("col".to_string(), "actor_id".to_string())].into(),
                cache_ttl_secs:    60,
                negative_ttl_secs: 5,
                provision:         None,
                roles:             None,
            }),
            sender:     None,
        }),
        cache_enabled: false,
        ..ServerConfig::default()
    };
    let err = refusal(check_static(&schema, &GateContext::for_boot(&config)));
    assert!(err.contains("`map` does not produce"), "{err}");
}

#[test]
fn a_static_enriched_field_nothing_reads_is_refused() {
    let mut schema = CompiledSchema::new();
    schema.security.get_or_insert_with(SecurityConfig::default).service_accounts =
        Some(HashMap::from([(
            "sidecar".to_string(),
            ServiceAccountConfig {
                secret_env:      "SIDECAR_SECRET".to_string(),
                roles:           vec!["manager".to_string()],
                scopes:          Vec::new(),
                tenant:          None,
                static_enriched: HashMap::from([(
                    "agent_role".to_string(),
                    serde_json::json!("manager"),
                )]),
            },
        )]));
    let err = refusal(check_static(&schema, &ctx(false)));
    assert!(err.contains("service account `sidecar` declares `agent_role`"), "{err}");
}

#[test]
fn a_cached_multi_tenant_schema_without_rls_is_refused() {
    let err = refusal(check_static(&multi_tenant(false), &ctx(true)));
    assert!(err.contains("no Row-Level Security is declared"), "{err}");
    check_static(&multi_tenant(false), &ctx(false))
        .expect("with the cache off, no tenant shares a cached response");
}

#[test]
fn a_cached_schema_with_an_unattributable_mutation_is_refused() {
    let mut schema = cacheable_users();
    let mut result = TypeDefinition::new("RebuildResult", "");
    result.fields.push(FieldDefinition::new("rows", FieldType::Int));
    schema.types.push(result);
    schema
        .mutations
        .push(MutationDefinition::new("rebuildPricing", "RebuildResult"));
    let err = refusal(check_static(&schema, &ctx(true)));
    assert!(err.contains("rebuildPricing"), "{err}");
}

/// The messages `check_static` logs at WARN for `schema`.
fn warnings(schema: &CompiledSchema, ctx: &GateContext) -> Vec<String> {
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt().json().with_writer(move || writer.clone()).finish();
    fraiseql_test_support::tracing_capture::with_default(subscriber, || {
        check_static(schema, ctx).unwrap();
    });
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    log.lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["level"] == "WARN")
        .map(|event| event.to_string())
        .collect()
}

#[test]
fn declared_cache_ttls_with_the_cache_off_are_reported() {
    let logged = warnings(&cacheable_users(), &ctx(false));
    assert!(logged.iter().any(|w| w.contains("users")), "{logged:?}");
}

#[test]
fn a_cache_no_query_opts_into_is_reported() {
    let mut schema = cacheable_users();
    for query in &mut schema.queries {
        query.cache_ttl_seconds = None;
    }
    let logged = warnings(&schema, &ctx(true));
    assert!(logged.iter().any(|w| w.contains("cacheable_queries")), "{logged:?}");
}

#[test]
fn a_cached_entry_no_other_server_evicts_is_reported() {
    let mut schema = cacheable_users();
    for query in &mut schema.queries {
        query.cache_ttl_seconds = Some(0);
    }
    let logged = warnings(&schema, &ctx(true));
    assert!(
        logged.iter().any(|w| w.contains("users") && w.contains("cache_cross_instance")),
        "{logged:?}"
    );
}

// ── the live half ────────────────────────────────────────────────────────────

/// A database that answers each live gate as told; every check passes by default.
#[derive(Default)]
struct Live {
    no_session_variables: bool,
    missing_collations:   Vec<String>,
    header_reads:         Vec<PolicySettingRead>,
    refuses:              Option<&'static str>,
}

impl Live {
    fn refusing(gate: &'static str) -> Self {
        Self {
            refuses: Some(gate),
            ..Self::default()
        }
    }

    fn answer(&self, gate: &'static str) -> CoreResult<()> {
        if self.refuses == Some(gate) {
            return Err(FraiseQLError::Configuration {
                message: format!("{gate} refused"),
            });
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl LiveGates for Live {
    fn applies_session_variables(&self) -> bool {
        !self.no_session_variables
    }

    async fn missing_locale_collations(&self, _: &CompiledSchema) -> CoreResult<Vec<String>> {
        Ok(self.missing_collations.clone())
    }

    async fn header_variables_read_by_policies(
        &self,
        _: &CompiledSchema,
    ) -> CoreResult<Vec<PolicySettingRead>> {
        Ok(self.header_reads.clone())
    }

    async fn refuse_unbound_rls_sources(&self, _: &CompiledSchema) -> CoreResult<()> {
        self.answer("rls")
    }

    async fn refuse_unfiltered_relation_scopes(&self, _: &CompiledSchema) -> CoreResult<()> {
        self.answer("relation")
    }

    async fn refuse_standby_unreadable_sources(&self, _: &CompiledSchema) -> CoreResult<()> {
        self.answer("standby")
    }

    async fn refuse_unproven_native_joins(&self, _: &CompiledSchema) -> CoreResult<()> {
        self.answer("native-joins")
    }
}

#[tokio::test]
async fn session_variables_the_adapter_cannot_apply_are_refused() {
    let schema = with_locale(vec![LocaleSource::Header {
        header: "accept-language".to_string(),
    }]);
    let live = Live {
        no_session_variables: true,
        ..Live::default()
    };
    let err = refusal(check_live(&schema, &live).await);
    assert!(err.contains("cannot apply session variables"), "{err}");
}

#[tokio::test]
async fn a_locale_without_its_collation_is_refused() {
    let live = Live {
        missing_collations: vec!["`en-US-x-icu` (for `en-US`)".to_string()],
        ..Live::default()
    };
    let err = refusal(check_live(&CompiledSchema::new(), &live).await);
    assert!(err.contains("no ICU collation") && err.contains("en-US-x-icu"), "{err}");
}

#[tokio::test]
async fn a_policy_reading_a_header_variable_is_refused() {
    let live = Live {
        header_reads: vec![PolicySettingRead {
            schema:  "public".to_string(),
            table:   "tb_order".to_string(),
            policy:  "by_region".to_string(),
            setting: "app.region".to_string(),
        }],
        ..Live::default()
    };
    let err = refusal(check_live(&CompiledSchema::new(), &live).await);
    assert!(err.contains("policy by_region on public.tb_order reads app.region"), "{err}");
}

#[tokio::test]
async fn a_declared_rls_posture_the_database_does_not_bind_is_refused() {
    let err = refusal(check_live(&multi_tenant(true), &Live::refusing("rls")).await);
    assert!(err.contains("rls refused"), "{err}");
    check_live(&CompiledSchema::new(), &Live::refusing("rls"))
        .await
        .expect("a schema declaring no RLS isolation has no posture to check");
}

#[tokio::test]
async fn an_unfiltered_relation_scope_is_refused() {
    let err = refusal(check_live(&CompiledSchema::new(), &Live::refusing("relation")).await);
    assert!(err.contains("relation refused"), "{err}");
}

#[tokio::test]
async fn a_source_a_standby_cannot_read_is_refused() {
    let err = refusal(check_live(&CompiledSchema::new(), &Live::refusing("standby")).await);
    assert!(err.contains("standby refused"), "{err}");
}

#[tokio::test]
async fn an_unproven_native_join_is_refused() {
    let err = refusal(check_live(&CompiledSchema::new(), &Live::refusing("native-joins")).await);
    assert!(err.contains("native-joins refused"), "{err}");
}
