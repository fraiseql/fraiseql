//! Tests for the `/ws` upgrade's admission and its row-visibility policies.
//!
//! The upgrade resolves its tenant exactly as `/graphql` does — the token's tenant, with a
//! header or Host that may only agree — and passes it through the tenant registry.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // Reason: test code.

use std::{collections::HashMap, sync::Arc};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use fraiseql_core::{
    runtime::{Executor, SubscriptionManager},
    schema::CompiledSchema,
    security::SecurityContext,
    types::{TenantId, UserId},
};
use fraiseql_test_utils::failing_adapter::FailingAdapter;

use super::{SubscriptionState, admit_upgrade};
use crate::{admission::Refusal, routes::graphql::AppState, tenancy::TenantExecutorRegistry};

fn executor() -> Arc<Executor> {
    Arc::new(Executor::new(CompiledSchema::default(), Arc::new(FailingAdapter::new())))
}

/// A `SubscriptionState` admitting through an application with tenants `foo` and `bar`
/// registered, `bar` suspended when `suspended`, and Host→key mappings `domains`.
fn state(suspended: bool, domains: &[(&str, &str)]) -> SubscriptionState {
    let app = AppState::new(executor());
    let registry = TenantExecutorRegistry::new(Arc::clone(&app.executor));
    registry.upsert("foo", executor());
    registry.upsert("bar", executor());
    if suspended {
        registry.suspend("bar").unwrap();
    }
    for (host, key) in domains {
        app.domain_registry().register(host, *key);
    }
    let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
    SubscriptionState::new(manager, app.with_tenant_registry(Arc::new(registry)))
}

/// A minimal `SecurityContext` carrying a JWT `tenant_id`.
fn ctx_with_tenant(tenant: &str) -> SecurityContext {
    SecurityContext {
        user_id:          UserId::new("user-1"),
        roles:            vec![],
        tenant_id:        Some(TenantId::new(tenant)),
        scopes:           vec![],
        attributes:       std::collections::HashMap::from([(
            "tenant_id".to_string(),
            serde_json::json!(tenant),
        )]),
        request_id:       "req-test".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    }
}

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        let name: HeaderName = k.parse().expect("valid header name");
        let value: HeaderValue = v.parse().expect("valid header value");
        h.insert(name, value);
    }
    h
}

/// The key the upgrade admitted, or its refusal.
fn admitted(
    state: &SubscriptionState,
    ctx: Option<&SecurityContext>,
    h: &HeaderMap,
) -> Result<Option<String>, Refusal> {
    admit_upgrade(state, ctx, h, crate::admission::Origin::default())
        .map(|tenant| tenant.key().map(str::to_owned))
}

#[test]
fn a_header_naming_another_tenant_than_the_token_is_refused() {
    // An authenticated caller's tenant is its token's, and a header may only agree
    // (GHSA-24pq-hx78-766q).
    let ctx = ctx_with_tenant("bar");
    let result = admitted(&state(false, &[]), Some(&ctx), &headers(&[("X-Tenant-ID", "foo")]));
    assert!(matches!(result, Err(Refusal::Tenant(_))), "{result:?}");
    let agreeing =
        admitted(&state(false, &[]), Some(&ctx), &headers(&[("X-Tenant-ID", "bar")])).unwrap();
    assert_eq!(agreeing.as_deref(), Some("bar"));
}

#[test]
fn header_resolves_when_no_jwt() {
    let resolved = admitted(&state(false, &[]), None, &headers(&[("X-Tenant-ID", "foo")])).unwrap();
    assert_eq!(resolved.as_deref(), Some("foo"));
}

#[test]
fn the_applications_domain_registry_is_consulted() {
    let resolved = admitted(
        &state(false, &[("tenant-a.example.com", "bar")]),
        None,
        &headers(&[("Host", "tenant-a.example.com")]),
    )
    .unwrap();
    assert_eq!(resolved.as_deref(), Some("bar"));
}

/// Under the tenancy runtime, an anonymous request that names no tenant and no host the
/// default tenant answers on is misdirected, not served from the default tenant.
#[test]
fn no_tenant_sources_and_no_host_is_misdirected() {
    let refused = admitted(&state(false, &[]), None, &HeaderMap::new()).unwrap_err();
    assert!(
        matches!(refused, Refusal::Tenant(fraiseql_error::FraiseQLError::Misdirected)),
        "{refused:?}"
    );
}

/// On a host the default tenant answers on, a request naming no tenant is the default's.
#[test]
fn no_tenant_sources_on_a_default_host_resolves_to_none() {
    let mut subscriptions = state(false, &[]);
    let app = subscriptions.app.clone();
    let domains = crate::tenancy::key::DomainRegistry::with_default_hosts(
        crate::server_config::UnmappedHost::Refuse,
        std::iter::once("api.example.com".to_string()).collect(),
    );
    subscriptions.app = app.with_domain_registry(Arc::new(domains));
    let resolved =
        admitted(&subscriptions, None, &headers(&[("Host", "API.example.com.:443")])).unwrap();
    assert!(resolved.is_none());
}

#[test]
fn an_unregistered_tenant_is_refused_at_the_upgrade() {
    let result = admitted(&state(false, &[]), None, &headers(&[("X-Tenant-ID", "nobody")]));
    assert!(matches!(result, Err(Refusal::Dispatch(_))), "{result:?}");
}

#[test]
fn a_suspended_tenant_is_refused_at_the_upgrade() {
    let result = admitted(&state(true, &[]), None, &headers(&[("X-Tenant-ID", "bar")]));
    assert!(
        matches!(
            result,
            Err(Refusal::Dispatch(fraiseql_error::FraiseQLError::ServiceUnavailable { .. }))
        ),
        "{result:?}"
    );
    let active = admitted(&state(true, &[]), None, &headers(&[("X-Tenant-ID", "foo")])).unwrap();
    assert_eq!(active.as_deref(), Some("foo"), "a sibling tenant is still admitted");
}

#[test]
fn the_upgrade_holds_no_permit_once_admitted() {
    // One concurrent request is the tenant's whole quota: a connection that kept its
    // permit for as long as it stays open would refuse every later request.
    let app = AppState::new(executor());
    let registry = TenantExecutorRegistry::new(Arc::clone(&app.executor));
    registry.upsert_with_quota(
        "foo",
        executor(),
        crate::tenancy::registry::TenantQuota {
            max_concurrent: Some(1),
            ..Default::default()
        },
    );
    let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
    let state = SubscriptionState::new(manager, app.with_tenant_registry(Arc::new(registry)));
    let h = headers(&[("X-Tenant-ID", "foo")]);
    for _ in 0..2 {
        assert_eq!(admitted(&state, None, &h).unwrap().as_deref(), Some("foo"));
    }
}

/// Row-level visibility policy derivation on the `/ws` seam (#596). Exercises the
/// security-critical adapter (`derive_policy_conditions`) and the mount-time policy-map
/// builder (`build_subscription_policies`) directly — the same enforcement point both
/// WS subprotocols route through in `handle_client_message`.
mod row_visibility_596 {
    use fraiseql_core::{
        schema::{SubscriptionDefinition, SubscriptionPolicy, TypeDefinition},
        security::ENRICHED_NAMESPACE_PREFIX,
    };

    use super::{
        super::{
            LiveSubscriptionPolicies, build_subscription_policies, derive_policy_conditions,
            resolve_subscription_rls,
        },
        *,
    };

    fn policy() -> SubscriptionPolicy {
        SubscriptionPolicy {
            owner_path:     "$.owner_id".to_string(),
            identity_field: "user_id".to_string(),
            bypass_roles:   vec!["admin".to_string()],
        }
    }

    /// A `SecurityContext` for user `sub`, with optional server-resolved enriched fields
    /// and roles.
    fn principal(sub: &str, enriched: &[(&str, &str)], roles: &[&str]) -> SecurityContext {
        let mut attributes = HashMap::new();
        for (field, value) in enriched {
            attributes.insert(
                format!("{ENRICHED_NAMESPACE_PREFIX}{field}"),
                serde_json::Value::String((*value).to_string()),
            );
        }
        SecurityContext {
            user_id: UserId::new(sub),
            roles: roles.iter().map(|r| (*r).to_string()).collect(),
            tenant_id: None,
            scopes: vec![],
            attributes,
            request_id: "req-596".to_string(),
            ip_address: None,
            authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            expires_at: fraiseql_core::fraiseql_time::Timestamp::now(),
            issuer: None,
            audience: None,
            email: None,
            display_name: None,
        }
    }

    #[test]
    fn resolvable_identity_yields_a_server_owned_owner_condition() {
        let ctx = principal("alice", &[("user_id", "alice")], &[]);
        let conds =
            derive_policy_conditions(&policy(), Some(&ctx)).expect("resolvable → conditions");
        assert_eq!(conds, vec![("owner_id".to_string(), serde_json::json!("alice"))]);
    }

    #[test]
    fn bypass_role_gets_full_visibility_no_condition() {
        let ctx = principal("root", &[("user_id", "root")], &["admin"]);
        let conds = derive_policy_conditions(&policy(), Some(&ctx)).expect("bypass → ok");
        assert!(conds.is_empty(), "a bypass role adds no owner condition (full visibility)");
    }

    #[test]
    fn anonymous_subscriber_is_refused_fail_closed() {
        // No principal at all → cannot resolve the owner → refuse (never deliver-all).
        assert!(
            derive_policy_conditions(&policy(), None).is_err(),
            "an anonymous subscriber must be refused for a policy-declaring entity"
        );
    }

    #[test]
    fn enrichment_outage_or_missing_field_is_refused_fail_closed() {
        // Authenticated principal, but enrichment produced no `user_id` field (outage,
        // denial, or NULL) → refuse rather than deliver every row.
        let ctx = principal("alice", &[], &[]);
        assert!(
            derive_policy_conditions(&policy(), Some(&ctx)).is_err(),
            "an unresolvable enriched identity must refuse the subscription"
        );
    }

    #[test]
    fn forged_plain_attribute_cannot_widen_visibility() {
        // A client that smuggles a plain (non-enriched) `user_id` attribute must not
        // resolve the owner — the derivation reads ONLY the server-resolved
        // `fraiseql.enriched.*` namespace.
        let mut ctx = principal("mallory", &[], &[]);
        ctx.attributes.insert("user_id".to_string(), serde_json::json!("victim"));
        assert!(
            derive_policy_conditions(&policy(), Some(&ctx)).is_err(),
            "a forgeable plain attribute must not resolve the owner identity"
        );
    }

    #[test]
    fn build_map_keys_policies_by_subscription_field() {
        let schema = CompiledSchema {
            types: vec![
                TypeDefinition::new("Order", "v_order").with_subscription_policy(policy()),
                TypeDefinition::new("Ping", "v_ping"), // no policy
            ],
            subscriptions: vec![
                SubscriptionDefinition::new("orderUpdated", "Order"),
                SubscriptionDefinition::new("pinged", "Ping"),
            ],
            ..Default::default()
        };
        let map = build_subscription_policies(&schema);
        assert!(map.contains_key("orderUpdated"), "policy-declaring entity is mapped");
        assert!(!map.contains_key("pinged"), "an entity without a policy is not mapped");
        assert_eq!(map.len(), 1);
    }

    /// An application over `schema` whose subjects resolve against `resolver`.
    #[cfg(feature = "auth")]
    fn resolving_app(
        resolver: crate::identity::IdentityResolver,
        schema: CompiledSchema,
    ) -> AppState {
        AppState::new(Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new()))))
            .with_identity_resolver(Arc::new(resolver))
    }

    /// The owner conditions `principal` subscribes to `orderUpdated` under: identified as
    /// the upgrade identifies it, then derived as the subscribe derives them.
    #[cfg(feature = "auth")]
    async fn subscribed(
        state: &SubscriptionState,
        principal: SecurityContext,
    ) -> Result<Vec<(String, serde_json::Value)>, String> {
        let caller = crate::admission::identify(
            &state.app,
            &HeaderMap::new(),
            None,
            Some(principal),
            &crate::admission::AdmissionPolicy::SUBSCRIPTION,
        )
        .await
        .map_err(|refusal| format!("the upgrade is refused: {refusal:?}"))?
        .into_caller();
        resolve_subscription_rls(state, None, "orderUpdated", caller.as_deref())
            .map_err(|error| format!("the subscription is refused: {error:?}"))
    }

    /// #1858: a role the actor table grants reaches `/ws`'s `bypass_roles`, so the
    /// application table can lift a subscription's owner filter. A subject the table
    /// does not grant the role to stays owner-scoped.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn an_enrichment_role_named_in_bypass_roles_lifts_the_owner_filter() {
        let bypassing = SubscriptionPolicy {
            owner_path:     "$.owner_id".to_string(),
            identity_field: "actor_id".to_string(),
            bypass_roles:   vec!["dispatcher".to_string()],
        };
        let mut schema = CompiledSchema::default();
        schema.types.push(
            TypeDefinition::new("Order", "v_order").with_subscription_policy(bypassing.clone()),
        );
        let policies: LiveSubscriptionPolicies = {
            let mut map = HashMap::new();
            map.insert("orderUpdated".to_string(), bypassing);
            let map = Arc::new(map);
            Arc::new(move || Arc::clone(&map))
        };

        let state_granting = |role: serde_json::Value| {
            let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
            let app = resolving_app(
                crate::identity::tests::resolver_granting_roles(role),
                schema.clone(),
            );
            SubscriptionState::new(manager, app)
                .with_live_subscription_policies(Some(Arc::clone(&policies)))
        };
        let alice = principal("alice", &[], &[]);

        let dispatcher = state_granting(serde_json::json!("dispatcher"));
        let lifted = subscribed(&dispatcher, alice.clone()).await;
        assert_eq!(lifted.expect("bypass → ok"), Vec::new(), "the table's role bypasses");

        let viewer = state_granting(serde_json::json!("viewer"));
        let scoped = subscribed(&viewer, alice).await;
        assert_eq!(
            scoped.expect("a resolvable identity → ok"),
            vec![("owner_id".to_string(), serde_json::json!("a-1"))],
            "without the role, the owner filter holds"
        );
    }

    /// #611 layer-1: a policy ADDED by a hot-reload applies to a NEW subscription — the live
    /// source is read per subscribe, and the newly-scoped entity fails closed for an
    /// unresolvable identity rather than staying deliver-all until restart.
    #[tokio::test]
    async fn policy_added_by_reload_applies_to_new_subscription_fail_closed() {
        use arc_swap::ArcSwap;
        // A live source the test swaps to simulate a hot-reload (exactly how the `/ws`
        // handler reads the reload-aware executor ArcSwap in production).
        let live_swap: Arc<ArcSwap<HashMap<String, SubscriptionPolicy>>> =
            Arc::new(ArcSwap::from_pointee(HashMap::new()));
        let live_swap_reader = live_swap.clone();
        let live: LiveSubscriptionPolicies = Arc::new(move || live_swap_reader.load_full());

        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        let state = SubscriptionState::new(manager, AppState::new(executor()))
            .with_live_subscription_policies(Some(live));

        // Before the reload: no policy → unscoped (deliver-all), even for an anonymous sub.
        let before = resolve_subscription_rls(&state, None, "orderUpdated", None);
        assert_eq!(before.expect("no policy → ok"), Vec::new());

        // Reload adds a policy for orderUpdated.
        let mut reloaded = HashMap::new();
        reloaded.insert("orderUpdated".to_string(), policy());
        live_swap.store(Arc::new(reloaded));

        // A NEW anonymous subscription now sees the added policy → refused (fail-closed),
        // NOT deliver-all. This is the layer-1 guarantee that closes the fail-open window.
        let after = resolve_subscription_rls(&state, None, "orderUpdated", None);
        assert!(
            after.is_err(),
            "a hot-reloaded policy must apply to new subscriptions (fail-closed): {after:?}"
        );
    }

    /// #611 layer-1: the live source overrides the mount-time snapshot. A policy REMOVED by a
    /// hot-reload leaves new subscriptions unscoped (the operator's explicit choice), rather
    /// than keeping the stale snapshot's scoping.
    #[tokio::test]
    async fn live_source_overrides_mount_time_snapshot() {
        // Mount-time snapshot HAS a policy; the live source (post-reload) does NOT.
        let mut snapshot = HashMap::new();
        snapshot.insert("orderUpdated".to_string(), policy());
        let live_empty: LiveSubscriptionPolicies = Arc::new(|| Arc::new(HashMap::new()));

        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        let state = SubscriptionState::new(manager, AppState::new(executor()))
            .with_subscription_policies(Arc::new(snapshot))
            .with_live_subscription_policies(Some(live_empty));

        // The live (empty) source wins over the snapshot → unscoped, not the snapshot's refuse.
        let r = resolve_subscription_rls(&state, None, "orderUpdated", None);
        assert_eq!(
            r.expect("live source removed the policy → unscoped"),
            Vec::new(),
            "the live source must override the mount-time snapshot"
        );
    }

    /// Without a live source, behavior is unchanged: the mount-time snapshot is used and
    /// fails closed for a policy-declaring subscription with an anonymous principal.
    #[tokio::test]
    async fn no_live_source_falls_back_to_snapshot_fail_closed() {
        let mut snapshot = HashMap::new();
        snapshot.insert("orderUpdated".to_string(), policy());
        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        let state = SubscriptionState::new(manager, AppState::new(executor()))
            .with_subscription_policies(Arc::new(snapshot));

        let r = resolve_subscription_rls(&state, None, "orderUpdated", None);
        assert!(r.is_err(), "snapshot policy still fails closed for an anonymous sub: {r:?}");
    }

    /// A subscription scoped by the actor the application's resolver maps the subject to.
    #[cfg(feature = "auth")]
    fn resolving_against(resolver: crate::identity::IdentityResolver) -> SubscriptionState {
        let mut snapshot = HashMap::new();
        snapshot.insert(
            "orderUpdated".to_string(),
            SubscriptionPolicy {
                identity_field: "actor_id".to_string(),
                ..policy()
            },
        );
        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        SubscriptionState::new(manager, resolving_app(resolver, CompiledSchema::default()))
            .with_subscription_policies(Arc::new(snapshot))
    }

    /// The subscriber's owner is the actor the resolver maps it to when it connects.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_resolved_subscriber_is_scoped_to_the_actor_it_resolves_to() {
        let state = resolving_against(crate::identity::tests::resolver_returning(&[
            ("actor_id", serde_json::json!("a-1")),
            ("actor_role", serde_json::json!("viewer")),
        ]));
        let alice = principal("alice", &[], &[]);
        let scoped = subscribed(&state, alice).await;
        assert_eq!(
            scoped.expect("a resolved subject → ok"),
            vec![("owner_id".to_string(), serde_json::json!("a-1"))]
        );
    }

    /// A subject the resolver denies merges no enriched field, so its policy-declaring
    /// subscription is refused at derivation.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_subject_the_resolver_denies_is_refused_a_scoped_subscription() {
        let state = resolving_against(crate::identity::tests::resolver_returning(&[]));
        let alice = principal("alice", &[], &[]);
        let refused = subscribed(&state, alice).await;
        assert!(refused.is_err(), "a denied subject is refused: {refused:?}");
    }

    /// A resolver that cannot answer merges no enriched field either: the subscription is
    /// refused, never served unscoped.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_resolver_outage_refuses_a_scoped_subscription() {
        let state = resolving_against(crate::identity::tests::resolver_unavailable());
        let alice = principal("alice", &[], &[]);
        let refused = subscribed(&state, alice).await;
        assert!(refused.is_err(), "an outage refuses: {refused:?}");
    }

    /// A subject the resolver denies, or cannot answer for, is refused the subscription
    /// whatever roles it carries, as `/graphql` refuses its request. The
    /// control: the same principal, resolved, holds the policy's every-row role.
    #[cfg(feature = "auth")]
    #[tokio::test]
    async fn a_subject_the_resolver_refuses_is_refused_whatever_roles_it_carries() {
        let admin = principal("alice", &[], &["admin"]);
        for (resolver, what) in [
            (crate::identity::tests::resolver_returning(&[]), "denied"),
            (crate::identity::tests::resolver_unavailable(), "outage"),
        ] {
            let state = resolving_against(resolver);
            let refused = subscribed(&state, admin.clone()).await;
            assert!(refused.is_err(), "{what}: {refused:?}");
        }

        let state = resolving_against(crate::identity::tests::resolver_returning(&[
            ("actor_id", serde_json::json!("a-1")),
            ("actor_role", serde_json::json!("viewer")),
        ]));
        let every_row = subscribed(&state, admin).await;
        assert_eq!(every_row.expect("resolved → ok"), Vec::new(), "the role sees every row");
    }
}

/// `create_next_message` wire-contract (#425): the Change-Spine envelope rides in
/// the graphql-transport-ws `extensions.changeSpine` slot, leaving `data` untouched;
/// events without an envelope keep the plain payload.
mod create_next_message_tests {
    use fraiseql_core::runtime::subscription::{
        ChangeSpineEnvelope, SubscriptionEvent, SubscriptionId, SubscriptionOperation,
        SubscriptionPayload,
    };

    use super::super::create_next_message;

    fn payload_with(envelope: Option<ChangeSpineEnvelope>) -> SubscriptionPayload {
        let mut event = SubscriptionEvent::new(
            "Order",
            "ord_1",
            SubscriptionOperation::Update,
            serde_json::json!({ "id": "ord_1" }),
        );
        if let Some(env) = envelope {
            event = event.with_change_spine(env);
        }
        SubscriptionPayload {
            subscription_id: SubscriptionId::new(),
            subscription_name: "orderUpdated".to_string(),
            event,
            data: serde_json::json!({ "id": "ord_1", "status": "PAID" }),
            pending: false,
        }
    }

    #[test]
    fn attaches_envelope_under_extensions_change_spine() {
        let env = ChangeSpineEnvelope {
            actor_type: Some("human_user".to_string()),
            schema_version: Some("v3".to_string()),
            seq: Some(42),
            ..Default::default()
        };
        let msg = create_next_message("op_1", "orderUpdated", &payload_with(Some(env)));
        let payload = msg.payload.expect("next payload");
        // Resolved data is untouched under the client's response key.
        assert_eq!(payload["data"]["orderUpdated"]["status"], "PAID");
        // Envelope rides in extensions.changeSpine, camelCase, nulls omitted.
        let cs = &payload["extensions"]["changeSpine"];
        assert_eq!(cs["actorType"], "human_user");
        assert_eq!(cs["schemaVersion"], "v3");
        assert_eq!(cs["seq"], 42);
        assert!(cs.get("actingFor").is_none(), "unset envelope fields are omitted");
    }

    #[test]
    fn no_envelope_emits_no_extensions() {
        let msg = create_next_message("op_1", "orderUpdated", &payload_with(None));
        let payload = msg.payload.expect("next payload");
        assert_eq!(payload["data"]["orderUpdated"]["status"], "PAID");
        assert!(
            payload.get("extensions").is_none(),
            "events without an envelope keep the plain next payload (back-compat)"
        );
    }

    /// #906: the frame is keyed by the client's response key, which is the root
    /// field's alias when it wrote one — not by the subscription's own name.
    #[test]
    fn keys_the_frame_by_the_clients_response_key() {
        let msg = create_next_message("op_1", "order", &payload_with(None));
        let payload = msg.payload.expect("next payload");
        assert_eq!(
            payload["data"]["order"]["status"], "PAID",
            "the alias must be the response key: {payload}"
        );
        assert!(
            payload["data"].get("orderUpdated").is_none(),
            "the subscription's own name must not appear when an alias was given: {payload}"
        );
    }

    /// #1522: an event the plan could not complete carries its errors, each path rooted at
    /// the client's response key; a complete one carries none.
    #[test]
    fn carries_an_incomplete_events_errors_under_the_response_key() {
        let mut payload = payload_with(None);
        payload.data = serde_json::Value::Null;
        payload.event.errors = vec![serde_json::json!({
            "message": "Cannot return null for non-nullable field Order.status.",
            "path": ["orderUpdated", "status"],
        })];
        let msg = create_next_message("op_1", "order", &payload);
        let body = msg.payload.expect("next payload");
        assert_eq!(body["data"]["order"], serde_json::Value::Null, "{body}");
        assert_eq!(body["errors"][0]["path"], serde_json::json!(["order", "status"]), "{body}");

        let complete = create_next_message("op_1", "order", &payload_with(None));
        assert!(complete.payload.expect("next payload").get("errors").is_none());
    }
}

// =============================================================================
// Document validation on `/ws` (#1154)
// =============================================================================

mod document_validation {
    use fraiseql_core::schema::{
        AutoParams, CompiledSchema, FieldDefinition, FieldType, QueryDefinition,
        SubscriptionDefinition, TypeDefinition,
    };

    use super::super::{
        SubscriptionDocumentError, extract_subscription_root, validate_subscription_document,
        validate_subscription_variables,
    };

    /// A schema that can adjudicate § 5.8.2: it carries input-type information,
    /// so an unknown type name is a positive contradiction rather than an
    /// absence of evidence.
    fn schema() -> CompiledSchema {
        let mut schema = CompiledSchema::default();
        let mut order = TypeDefinition::new("Order", "v_order");
        order.fields.push(FieldDefinition::new("id", FieldType::Id));
        order.fields.push(FieldDefinition::new("status", FieldType::String));
        schema.types.push(order);

        let mut orders = QueryDefinition::new("orders", "Order");
        orders.returns_list = true;
        orders.auto_params = AutoParams::all();
        schema.queries.push(orders);

        schema.subscriptions.push(SubscriptionDefinition::new("orderUpdated", "Order"));
        schema.build_indexes();
        schema
    }

    /// The executor serving [`schema`], which § 5.8.2 resolves against.
    fn serving() -> fraiseql_core::runtime::Executor {
        fraiseql_core::runtime::Executor::new(
            schema(),
            std::sync::Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
        )
    }

    /// Refuse a document and return `(code, message)`.
    fn refuse(query: &str) -> (&'static str, String) {
        let serving = serving();
        let err = extract_subscription_root(
            &crate::trusted_documents::AdmittedDocument::unchecked(query),
        )
        .and_then(|(_, parsed)| {
            validate_subscription_document(&parsed, Some(&serving), None, None, true)
        })
        .expect_err("this document must be refused");
        (err.code(), err.message().to_string())
    }

    fn accept(query: &str) {
        let serving = serving();
        extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(query))
            .and_then(|(_, parsed)| {
                validate_subscription_document(&parsed, Some(&serving), None, None, true)
            })
            .unwrap_or_else(|e| panic!("this document must be accepted: {}", e.message()));
    }

    /// A subscription whose fragment, inline or named, is on a type the schema does not
    /// define: § 5.5.1.2.
    const ON_AN_UNKNOWN_TYPE: [&str; 2] = [
        "subscription S { orderUpdated { id ... on Nosuch { status } } }",
        "subscription S { orderUpdated { id ...F } } fragment F on Nosuch { status }",
    ];

    /// § 5.5.1.2 on `/ws`. Before, the subscription was established and the fragment's
    /// fields were never checked against any type.
    #[test]
    fn a_fragment_on_a_type_the_schema_does_not_define_is_refused() {
        for document in ON_AN_UNKNOWN_TYPE {
            let (code, message) = refuse(document);
            assert_eq!(code, "VALIDATION_ERROR", "for: {document}");
            assert!(message.contains("Unknown type `Nosuch`"), "for {document}: {message}");
        }
    }

    /// A host that installs a schema but no executor holds the fragment against every type
    /// the schema declares.
    #[test]
    fn without_an_executor_a_schema_still_refuses_a_fragment_on_an_unknown_type() {
        let schema = schema();
        for document in ON_AN_UNKNOWN_TYPE {
            let (_, parsed) = extract_subscription_root(
                &crate::trusted_documents::AdmittedDocument::unchecked(document),
            )
            .expect("parses");
            let refused = validate_subscription_document(&parsed, None, None, Some(&schema), true)
                .expect_err("the fragment's type resolves against the schema");
            assert!(
                refused.message().contains("Unknown type `Nosuch`"),
                "for {document}: {}",
                refused.message()
            );
        }
    }

    /// [`schema`] with `ledger`, a query only functions call, and `Ledger`, the type only it
    /// returns: a type clients are not served.
    fn with_a_function_only_type() -> fraiseql_core::runtime::Executor {
        let mut schema = schema();
        let mut ledger = TypeDefinition::new("Ledger", "v_ledger");
        ledger.fields.push(FieldDefinition::new("id", FieldType::Id));
        schema.types.push(ledger);
        let mut query = QueryDefinition::new("ledger", "Ledger");
        query.expose = fraiseql_core::schema::OperationAudience::Functions;
        schema.queries.push(query);
        schema.build_indexes();
        fraiseql_core::runtime::Executor::new(
            schema,
            std::sync::Arc::new(fraiseql_test_utils::failing_adapter::FailingAdapter::new()),
        )
    }

    /// A fragment on a type only a function-only operation reaches is refused as `/graphql`
    /// refuses it: on the executor serving, and on the schema the server installs for a host
    /// without one, its public view. Neither resolves a type against the whole schema.
    #[tokio::test]
    async fn a_fragment_on_a_type_only_functions_reach_is_refused_as_graphql_refuses_it() {
        let serving = with_a_function_only_type();
        assert!(
            serving.whole_schema().find_type("Ledger").is_some(),
            "the whole schema has the type, so a refusal is the view's"
        );
        for document in [
            "subscription S { orderUpdated { id ... on Ledger { id } } }",
            "subscription S { orderUpdated { id ...F } } fragment F on Ledger { id }",
        ] {
            let graphql = serving
                .execute(document, None)
                .await
                .expect_err("the /graphql executor refuses this document")
                .to_string();
            assert!(graphql.contains("Unknown type `Ledger`"), "{graphql}");
            let (_, parsed) = extract_subscription_root(
                &crate::trusted_documents::AdmittedDocument::unchecked(document),
            )
            .expect("parses");
            let public = serving.public_schema().clone();
            for (arm, refused) in [
                (
                    "executor",
                    validate_subscription_document(&parsed, Some(&serving), None, None, true),
                ),
                (
                    "schema",
                    validate_subscription_document(&parsed, None, None, Some(&public), true),
                ),
            ] {
                let refused = refused.expect_err("a type clients are not served is unknown");
                assert_eq!(refused.message(), graphql, "{arm} arm, for: {document}");
            }
        }
    }

    /// And holds one response key's fields against the schema's types.
    #[test]
    fn without_an_executor_a_schema_still_refuses_two_fields_under_one_response_key() {
        let schema = schema();
        let (_, parsed) =
            extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(
                "subscription S { orderUpdated { a: id a: status } }",
            ))
            .expect("parses");
        let refused = validate_subscription_document(&parsed, None, None, Some(&schema), true)
            .expect_err("the fields resolve against the schema");
        assert!(refused.message().contains("Fields \"a\" conflict"), "{}", refused.message());
    }

    /// § 5.3.2 on `/ws`, which `/graphql` checks with the fragments: one response key
    /// naming two fields is refused.
    #[test]
    fn two_fields_under_one_response_key_are_refused() {
        let (code, message) = refuse("subscription S { orderUpdated { a: id a: status } }");
        assert_eq!(code, "VALIDATION_ERROR");
        assert!(message.contains("Fields \"a\" conflict"), "message was: {message}");
    }

    #[test]
    fn a_fragment_on_the_type_the_subscription_delivers_still_establishes() {
        accept("subscription S { orderUpdated { id ... on Order { status } } }");
        accept("subscription S { orderUpdated { id ...F } } fragment F on Order { status }");
    }

    /// `/graphql` refuses each of these documents in its executor, before any database
    /// work; `/ws` must refuse it with the same message.
    #[tokio::test]
    async fn graphql_and_ws_refuse_a_fragment_on_an_unknown_type_with_the_same_message() {
        for document in ON_AN_UNKNOWN_TYPE
            .into_iter()
            .chain(["subscription S { orderUpdated { a: id a: status } }"])
        {
            let http = serving()
                .execute(document, None)
                .await
                .expect_err("the /graphql executor refuses this document");
            let (_, ws) = refuse(document);
            assert_eq!(
                ws,
                http.to_string(),
                "the two surfaces must refuse `{document}` identically"
            );
        }
    }

    /// § 5.8.3 — the load-bearing one. Before this, `/ws` accepted the
    /// subscription and the argument carrying `$nope` was silently dropped.
    #[test]
    fn a_variable_the_subscription_never_defines_is_refused_as_a_validation_error() {
        let (code, message) = refuse("subscription S { orderUpdated(id: $nope) { id } }");
        assert_eq!(code, "VALIDATION_ERROR", "a well-formed document is not a parse failure");
        assert!(message.contains("$nope"), "message was: {message}");
    }

    /// § 5.8.2.
    #[test]
    fn a_variable_typed_with_a_name_the_schema_does_not_publish_is_refused() {
        let (code, message) =
            refuse("subscription S($w: NoSuchTypeAtAll) { orderUpdated(where: $w) { id } }");
        assert_eq!(code, "VALIDATION_ERROR");
        assert!(message.contains("NoSuchTypeAtAll"), "message was: {message}");
    }

    /// § 5.8.4.
    #[test]
    fn a_variable_the_subscription_never_uses_is_refused() {
        let (code, message) = refuse("subscription S($unused: ID) { orderUpdated { id } }");
        assert_eq!(code, "VALIDATION_ERROR");
        assert!(message.contains("$unused"), "message was: {message}");
    }

    #[test]
    fn a_valid_subscription_still_establishes() {
        accept("subscription S($id: ID) { orderUpdated(id: $id) { id status } }");
        accept("subscription { orderUpdated { id } }");
    }

    /// **The scope guard.** `extract_subscription_root` selects the *subscription*
    /// operation. Reaching for `parse_query` would take the document's first
    /// operation and validate `Q` — leaving `S`, the one that runs, unchecked.
    #[test]
    fn the_subscription_operation_is_validated_not_the_documents_first_operation() {
        let (code, message) = refuse(
            "query Q($ok: ID) { orders(limit: 1) { id } } \
             subscription S { orderUpdated(id: $neverDefined) { id } }",
        );
        assert_eq!(code, "VALIDATION_ERROR");
        assert!(
            message.contains("$neverDefined"),
            "the *subscription*'s variable must be the one reported: {message}"
        );
    }

    /// A subscription that parses but writes a name twice where names are unique, or a
    /// type-system definition, is refused as a validation error, as `/graphql` refuses it.
    #[test]
    fn a_document_breaking_a_rule_the_parse_enforces_is_a_validation_error() {
        for (query, rule) in [
            ("subscription { orderUpdated(id: 1, id: 2) { id } }", "5.4.2"),
            ("subscription { orderUpdated(where: {id: 1, id: 2}) { id } }", "5.6.3"),
            (
                "subscription { orderUpdated { ...F } } fragment F on Order { id } \
                 fragment F on Order { id }",
                "5.5.1.1",
            ),
            ("subscription { orderUpdated { id } } scalar S", "5.1.1"),
        ] {
            let err = extract_subscription_root(
                &crate::trusted_documents::AdmittedDocument::unchecked(query),
            )
            .map(|_| ())
            .expect_err("must be refused");
            assert_eq!(err.code(), "VALIDATION_ERROR", "for: {query}");
            assert!(err.message().contains(rule), "for: {query}: {}", err.message());
        }
    }

    /// The structural guards keep reporting a **parse** error: a document one
    /// connection operation cannot serve is not a schema disagreement.
    #[test]
    fn the_multi_operation_and_multi_root_guards_stay_parse_errors() {
        for query in [
            "subscription A { orderUpdated { id } } subscription B { orderUpdated { id } }",
            "subscription S { orderUpdated { id } orderDeleted { id } }",
            "query Q { orders { id } }",
            "subscription S { orderUpdated { id }",
        ] {
            let serving = serving();
            let err = extract_subscription_root(
                &crate::trusted_documents::AdmittedDocument::unchecked(query),
            )
            .and_then(|(_, parsed)| {
                validate_subscription_variables(&parsed, Some(&serving), None, None, true)
            })
            .expect_err("must be refused");
            assert_eq!(err.code(), "PARSE_ERROR", "for: {query}");
        }
    }

    /// A host that installs a schema but no executor resolves § 5.8.2 against every type
    /// the schema declares, as before the executor answered it per subscriber.
    #[test]
    fn without_an_executor_a_schema_still_refuses_an_unknown_type() {
        let schema = schema();
        let (_, parsed) =
            extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(
                "subscription S($w: NoSuchTypeAtAll) { orderUpdated(where: $w) { id } }",
            ))
            .expect("parses");
        let refused = validate_subscription_variables(&parsed, None, None, Some(&schema), true)
            .expect_err("§ 5.8.2 resolves against the schema");
        assert!(refused.message().contains("NoSuchTypeAtAll"), "{}", refused.message());
    }

    /// Fail-open where neither is mounted: the two schema-free rules still
    /// run, and § 5.8.2 — which needs a published surface to contradict — does
    /// not guess.
    #[test]
    fn without_a_schema_the_two_schema_free_rules_still_run() {
        let (_, parsed) =
            extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(
                "subscription S($w: NoSuchTypeAtAll) { orderUpdated(where: $w) { id } }",
            ))
            .expect("parses");
        validate_subscription_variables(&parsed, None, None, None, true)
            .expect("§ 5.8.2 cannot be adjudicated without a schema");

        let (_, parsed) =
            extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(
                "subscription S { orderUpdated(id: $nope) { id } }",
            ))
            .expect("parses");
        assert!(
            matches!(
                validate_subscription_variables(&parsed, None, None, None, true),
                Err(SubscriptionDocumentError::Validation(_))
            ),
            "§ 5.8.3 needs no schema, so it must still run"
        );
    }

    /// **The test that matters.** The two surfaces must refuse the same document
    /// with the same message — a client that moves a document from `/graphql` to
    /// `/ws` should not discover a different set of rules.
    #[test]
    fn graphql_and_ws_refuse_the_same_document_with_the_same_message() {
        use fraiseql_core::{
            graphql::parse_query,
            runtime::{
                collect_variable_references, validate_variable_types, validate_variable_uses,
                validate_variables_used,
            },
        };

        let schema = schema();
        // One document per rule, written as a subscription so both surfaces see
        // the identical operation.
        for document in [
            "subscription S { orderUpdated(id: $nope) { id } }",
            "subscription S($w: NoSuchTypeAtAll) { orderUpdated(where: $w) { id } }",
            "subscription S($unused: ID) { orderUpdated { id } }",
        ] {
            // What `/graphql` would say, through the same validators
            // `classify_query_with_parse` runs, in the same order.
            let parsed = parse_query(document).expect("parses");
            let operation_name = parsed.operation_name.as_deref();
            let defined: Vec<String> = parsed.variables.iter().map(|v| v.name.clone()).collect();
            let referenced = collect_variable_references(&parsed).expect("walk succeeds");
            let http = validate_variable_uses(operation_name, &defined, &referenced, true)
                .and_then(|()| {
                    validate_variable_types(
                        &schema,
                        &schema,
                        operation_name,
                        &parsed.variables,
                        true,
                    )
                })
                .and_then(|()| validate_variables_used(operation_name, &defined, &referenced))
                .expect_err("the /graphql surface refuses this document");

            let (code, ws) = refuse(document);
            assert_eq!(code, "VALIDATION_ERROR", "for: {document}");
            assert_eq!(
                ws,
                http.to_string(),
                "the two surfaces must refuse `{document}` identically"
            );
        }
    }
}

/// The depth, complexity and alias limits `/graphql` applies, on a subscription sent over a
/// real socket: a document over a limit is refused before the subscription is established,
/// with the message `/graphql` sends.
mod structural_limits {
    use std::fmt::Write as _;

    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

    use super::*;
    use crate::{routes::subscriptions::subscription_handler, validation::RequestValidator};

    /// `/ws` on an ephemeral port, its application under `validator`.
    async fn serve(validator: RequestValidator) -> String {
        serve_app(AppState::new(executor()).with_validator(validator)).await
    }

    /// `/ws` on an ephemeral port over `app`.
    async fn serve_app(app: AppState) -> String {
        serve_live(app, None).await
    }

    /// [`serve_app`], `live` installed as the executor serving now, as the server mounts
    /// `/ws`.
    async fn serve_live(app: AppState, live: Option<Arc<Executor>>) -> String {
        let mut schema = CompiledSchema::default();
        schema
            .subscriptions
            .push(fraiseql_core::schema::SubscriptionDefinition::new("orderChanged", "Order"));
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
        let live = live.map(|executor| -> crate::routes::subscriptions::LiveExecutor {
            Arc::new(move || Arc::clone(&executor))
        });
        let state = SubscriptionState::new(manager, app).with_live_executor(live);
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(subscription_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        format!("ws://{addr}/ws")
    }

    /// The first answer `/ws` sends a subscription to `query`, as JSON.
    async fn answer(url: &str, query: &str) -> Value {
        answer_with(url, query, None, || ()).await
    }

    /// [`answer`], on a connection naming `tenant` in `X-Tenant-ID` when given, running
    /// `acked` once the connection is acknowledged and before the subscription is sent.
    async fn answer_with(
        url: &str,
        query: &str,
        tenant: Option<&'static str>,
        acked: impl FnOnce(),
    ) -> Value {
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
        );
        if let Some(tenant) = tenant {
            request
                .headers_mut()
                .insert("x-tenant-id", tungstenite::http::HeaderValue::from_static(tenant));
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let send = |message: Value| {
            let text = message.to_string();
            async move { Message::Text(text.into()) }
        };
        socket.send(send(json!({ "type": "connection_init" })).await).await.unwrap();
        let next = |frame: Option<Result<Message, tungstenite::Error>>| match frame {
            Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(&text).unwrap(),
            other => panic!("not a text frame: {other:?}"),
        };
        let ack = next(socket.next().await);
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        acked();
        socket
            .send(
                send(json!({ "id": "1", "type": "subscribe", "payload": { "query": query } }))
                    .await,
            )
            .await
            .unwrap();
        // The first answer that is not a keepalive; `Null` when none comes, as for a
        // subscription established and waiting for its first event.
        let answer = async {
            loop {
                let frame = next(socket.next().await);
                if frame["type"] != "ping" {
                    return frame;
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), answer)
            .await
            .unwrap_or(Value::Null)
    }

    /// The subscription selecting `id` under `n` aliases.
    fn aliased(n: usize) -> String {
        let mut fields = String::new();
        for i in 0..n {
            write!(fields, "a{i}: id ").unwrap();
        }
        format!("subscription {{ orderChanged {{ {fields}}} }}")
    }

    fn refusal(answer: &Value) -> Option<&str> {
        (answer["type"] == "error")
            .then(|| answer["payload"][0]["message"].as_str())
            .flatten()
    }

    #[tokio::test]
    async fn a_subscription_over_a_limit_is_refused_as_graphql_refuses_it() {
        let wide = "subscription { orderChanged { a b c d e f g h i j } }";
        let mut accepted = Vec::new();
        for (what, validator, query, refused_for) in [
            (
                "31 aliases, default limit 30",
                RequestValidator::without_schema(),
                aliased(31),
                "alias",
            ),
            (
                "complexity over 5",
                RequestValidator::without_schema().with_max_complexity(5),
                wide.to_string(),
                "complexity",
            ),
        ] {
            let url = serve(validator).await;
            let answer = answer(&url, &query).await;
            if !refusal(&answer).is_some_and(|message| message.contains(refused_for)) {
                accepted.push(format!("{what}: {answer}"));
            }
        }
        assert!(accepted.is_empty(), "not refused for the limit: {accepted:#?}");
    }

    /// `orderChanged`, whose `items` reads a list when `list`, else one `Item`.
    fn order_executor(list: bool) -> Arc<Executor> {
        let item = json!({ "Object": "Item" });
        let items = if list {
            json!({ "List": { "item": item } })
        } else {
            item
        };
        let mut schema: CompiledSchema = serde_json::from_value(json!({
            "types": [
                {
                    "name": "Order",
                    "sql_source": "v_order",
                    "fields": [
                        { "name": "id", "field_type": "Int" },
                        { "name": "items", "field_type": items }
                    ]
                },
                {
                    "name": "Item",
                    "sql_source": "v_item",
                    "fields": [
                        { "name": "id", "field_type": "Int" },
                        { "name": "name", "field_type": "String" }
                    ]
                }
            ],
            "subscriptions": [{ "name": "orderChanged", "return_type": "Order" }]
        }))
        .unwrap();
        schema.build_indexes();
        Arc::new(Executor::new(schema, Arc::new(FailingAdapter::new())))
    }

    /// Within a cap of 50 where `items` reads one `Item`, over it where `items` reads a list
    /// of the default page.
    const ITEMS: &str = "subscription { orderChanged { items { id name } } }";

    /// The default reads `default_list`, its gate held to 50; tenant `acme` runs on
    /// `tenant`. The registry is returned, to suspend the tenant with.
    fn tenant_app(default_list: bool, tenant: bool) -> (AppState, Arc<TenantExecutorRegistry>) {
        let default = order_executor(default_list);
        let app = AppState::new(Arc::clone(&default))
            .with_validator(RequestValidator::new(default.list_shapes()).with_max_complexity(50));
        let registry = Arc::new(TenantExecutorRegistry::new(Arc::clone(&app.executor)));
        registry.upsert("acme", order_executor(tenant));
        (app.with_tenant_registry(Arc::clone(&registry)), registry)
    }

    /// A tenant's subscription is scored against the tenant's schema: its list is refused
    /// where the default schema reads one object, its one object not refused for its
    /// complexity where the default reads a list.
    #[tokio::test]
    async fn a_tenants_subscription_is_scored_against_the_tenants_schema() {
        let (app, _registry) = tenant_app(false, true);
        let url = serve_app(app).await;
        let answer = answer_with(&url, ITEMS, Some("acme"), || ()).await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(message.contains("maximum complexity"), "{answer}");

        let (app, _registry) = tenant_app(true, false);
        let url = serve_app(app).await;
        let answer = answer_with(&url, ITEMS, Some("acme"), || ()).await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(!message.contains("maximum complexity"), "{answer}");
    }

    /// A subscription for a tenant suspended since the upgrade, with a document over the
    /// cap, is refused for its tenant: the tenant is resolved before the document is scored,
    /// and the one record is the tenant's. The control: the same subscription from a
    /// registered tenant is refused for the document alone, which writes no record.
    #[tokio::test]
    async fn a_subscription_refused_for_its_tenant_and_its_document_gets_the_tenant_refusal() {
        let (app, _registry) = tenant_app(true, true);
        let url = serve_app(app).await;
        let answer = answer_with(&url, ITEMS, Some("acme"), || ()).await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(message.contains("maximum complexity"), "{answer}");
        #[cfg(feature = "auth")]
        {
            let records = crate::admission::audit::captured::take_entries();
            assert!(records.is_empty(), "the document refusal writes none: {records:?}");
        }
        let (app, registry) = tenant_app(true, true);
        let url = serve_app(app).await;
        let answer = answer_with(&url, ITEMS, Some("acme"), || {
            registry.suspend("acme").unwrap();
        })
        .await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(message.contains("is suspended"), "{answer}");
        #[cfg(feature = "auth")]
        {
            let context = crate::admission::audit::captured::take_the_tenant_refusal("dispatch");
            assert!(context.contains("requested_tenant=\"acme\""), "{context}");
        }
    }

    /// A fragment on a type the serving schema does not define is refused over the socket,
    /// with the message `/graphql` sends, before the subscription is established; one on
    /// the type the subscription delivers is not refused for it.
    #[tokio::test]
    async fn a_fragment_on_an_unknown_type_is_refused_as_graphql_refuses_it() {
        let serving = order_executor(false);
        let url = serve_live(AppState::new(Arc::clone(&serving)), Some(Arc::clone(&serving))).await;
        for query in [
            "subscription { orderChanged { id ... on Nosuch { id } } }",
            "subscription { orderChanged { id ...F } } fragment F on Nosuch { id }",
        ] {
            let answer = answer(&url, query).await;
            let graphql = serving
                .execute(query, None)
                .await
                .expect_err("the /graphql executor refuses this document")
                .to_string();
            assert!(graphql.contains("Unknown type `Nosuch`"), "{graphql}");
            assert_eq!(refusal(&answer), Some(graphql.as_str()), "{query}: {answer}");
        }
        let answer = answer(&url, "subscription { orderChanged { id ... on Order { id } } }").await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(!message.contains("Unknown type"), "{answer}");
    }

    /// The control: within the limits, the same subscription is not refused for one.
    #[tokio::test]
    async fn a_subscription_within_the_limits_is_not_refused_for_one() {
        let url = serve(RequestValidator::without_schema()).await;
        let answer = answer(&url, &aliased(30)).await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(!message.contains("alias") && !message.contains("complexity"), "{answer}");
    }
}

/// A live subscription is scoped as its subject is identified at each periodic re-check,
/// not as it was at the upgrade: a role the identity resolver stops granting stops lifting
/// the owner filter, and re-checks that find the subject unchanged are invisible to the
/// client. Each case waits on the count of finished re-checks, never on the clock.
#[cfg(feature = "auth")]
mod recheck_scoping {
    use std::time::Duration;

    use fraiseql_core::{
        runtime::subscription::{SubscriptionEvent, SubscriptionOperation},
        schema::{
            FieldDefinition, FieldType, SubscriptionDefinition, SubscriptionPolicy, TypeDefinition,
        },
        security::{AuthenticatedUser, Provenance},
    };
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

    use super::*;
    use crate::{
        identity::{
            IdentityResolver,
            tests::{SwitchableRole, flush_subject, switchable_roles_resolver},
        },
        middleware::oidc_auth::AuthUser,
        routes::subscriptions::{build_subscription_policies, subscription_handler},
    };

    /// The subscriber's subject, and the actor the resolver maps it to: its own rows are
    /// the ones whose `owner_id` is this.
    const SUBJECT: &str = "subscriber";
    const ACTOR: &str = "a-1";
    /// Another actor, whose rows only the filter-lifting role shows.
    const OTHER: &str = "someone-else";
    const QUERY: &str = "subscription { orderChanged { id } }";

    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    /// `Order` rows are owner-scoped on `owner_id`, lifted for `dispatcher`.
    fn schema() -> CompiledSchema {
        let mut schema = CompiledSchema::new();
        schema.types.push(
            TypeDefinition {
                fields: vec![
                    FieldDefinition::new("id", FieldType::Id),
                    FieldDefinition::new("owner_id", FieldType::String),
                ],
                ..TypeDefinition::new("Order", "v_order")
            }
            .with_subscription_policy(SubscriptionPolicy {
                owner_path:     "$.owner_id".to_string(),
                identity_field: "actor_id".to_string(),
                bypass_roles:   vec!["dispatcher".to_string()],
            }),
        );
        schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
        schema.build_indexes();
        schema
    }

    /// The orders the tests publish, by id, with the owner each belongs to.
    const ORDERS: &[(&str, &str)] = &[
        ("theirs-1", OTHER),
        ("theirs-2", OTHER),
        ("mine-1", ACTOR),
        ("mine-2", ACTOR),
        ("mine-3", ACTOR),
        ("mine-4", ACTOR),
    ];

    fn order(id: &str) -> Value {
        let owner = ORDERS.iter().find(|(order, _)| *order == id).unwrap().1;
        json!({ "id": id, "owner_id": owner })
    }

    struct Served {
        url:      String,
        manager:  Arc<SubscriptionManager>,
        resolver: Arc<IdentityResolver>,
        role:     Arc<SwitchableRole>,
        rechecks: tokio::sync::watch::Receiver<u64>,
    }

    /// `/ws`, its subscriber granted `role`, re-checked every 50 ms.
    async fn serve(role: &str) -> Served {
        let schema = schema();
        let (resolver, switch) = switchable_roles_resolver(json!(role));
        let rows = ORDERS
            .iter()
            .map(|(id, _)| fraiseql_core::db::types::JsonbValue::new(order(id)))
            .collect();
        let executor = Arc::new(Executor::new(
            schema.clone(),
            Arc::new(FailingAdapter::new().answering_by_id().with_response("v_order", rows)),
        ));
        let policies = Arc::new(build_subscription_policies(&schema));
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
        let planner = Arc::clone(&executor);
        let state = SubscriptionState::new(
            Arc::clone(&manager),
            AppState::new(Arc::clone(&executor)).with_identity_resolver(Arc::clone(&resolver)),
        )
        .with_live_subscription_policies(Some(Arc::new(move || Arc::clone(&policies))))
        .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
        .with_auth_recheck_interval(Duration::from_millis(50));
        let rechecks = state.rechecks_done.subscribe();
        let user = AuthenticatedUser {
            user_id:      UserId::new(SUBJECT),
            scopes:       vec![],
            expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            email:        None,
            display_name: None,
            extra_claims: HashMap::new(),
            provenance:   Provenance::BearerToken,
        };
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(subscription_handler))
            .layer(axum::Extension(AuthUser(user)))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Served {
            url: format!("ws://{addr}/ws"),
            manager,
            resolver,
            role: switch,
            rechecks,
        }
    }

    async fn send(socket: &mut Socket, message: Value) {
        socket.send(Message::Text(message.to_string().into())).await.unwrap();
    }

    /// The next frame that is not the server's keepalive.
    async fn next(socket: &mut Socket) -> Value {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .expect("a frame within 5s");
            match frame {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["type"] != "ping" {
                        return value;
                    }
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                other => panic!("not a text frame: {other:?}"),
            }
        }
    }

    /// Connect, and subscribe as operation `1`; returns once the manager holds it.
    async fn subscribed(served: &Served) -> Socket {
        let mut request = served.url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        send(&mut socket, json!({ "type": "connection_init" })).await;
        let ack = next(&mut socket).await;
        assert_eq!(ack["type"], "connection_ack", "{ack}");
        send(
            &mut socket,
            json!({ "id": "1", "type": "subscribe", "payload": { "query": QUERY } }),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while served.manager.subscription_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription is registered");
        socket
    }

    /// Publish `ids` in order, then return every frame the client receives up to and
    /// including the delivery of the last. The connection handles events in the order
    /// they were published, so whether an earlier one was delivered is settled by then.
    async fn publish(served: &Served, socket: &mut Socket, ids: &[&str]) -> Vec<Value> {
        for id in ids {
            served.manager.publish_event(SubscriptionEvent::new(
                "Order",
                *id,
                SubscriptionOperation::Create,
                order(id),
            ));
        }
        let last = ids.last().unwrap();
        let mut frames = Vec::new();
        loop {
            let frame = next(socket).await;
            let done = frame["type"] == "next" && delivered(&frame) == Some(*last);
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    /// The order id a `next` frame delivers.
    fn delivered(frame: &Value) -> Option<&str> {
        frame["payload"]["data"]["orderChanged"]["id"].as_str()
    }

    /// Wait until `n` more re-checks have finished. Two make sure one ran entirely after
    /// whatever the caller changed.
    async fn after_rechecks(served: &mut Served, n: u64) {
        let target = *served.rechecks.borrow_and_update() + n;
        tokio::time::timeout(
            Duration::from_secs(5),
            served.rechecks.wait_for(|done| *done >= target),
        )
        .await
        .expect("the periodic re-checks run")
        .unwrap();
    }

    /// The subscriber loses `dispatcher` at the resolver: from the next re-check on, its
    /// subscription sees its own rows only.
    #[tokio::test]
    async fn a_role_the_resolver_withdraws_stops_lifting_the_owner_filter() {
        let mut served = serve("dispatcher").await;
        let mut socket = subscribed(&served).await;

        // The control: while granted, the role shows another actor's row.
        let shown: Vec<_> = publish(&served, &mut socket, &["theirs-1", "mine-1"])
            .await
            .iter()
            .filter_map(|f| delivered(f).map(str::to_owned))
            .collect();
        assert_eq!(shown, ["theirs-1", "mine-1"], "the granted role lifts the owner filter");

        served.role.grant(json!("viewer"));
        flush_subject(&served.resolver, SUBJECT);
        after_rechecks(&mut served, 2).await;

        let frames = publish(&served, &mut socket, &["theirs-2", "mine-2"]).await;
        let shown: Vec<_> = frames.iter().filter_map(delivered).collect();
        assert_eq!(shown, ["mine-2"], "without the role, only the subject's own rows: {frames:?}");
    }

    /// Re-checks that find the subject as it was are invisible to the client: each event
    /// is delivered once, the operation is never ended or started again, and nothing else
    /// is sent.
    #[tokio::test]
    async fn rechecks_of_an_unchanged_subject_send_nothing() {
        let mut served = serve("viewer").await;
        let mut socket = subscribed(&served).await;

        for id in ["mine-1", "mine-2", "mine-3"] {
            after_rechecks(&mut served, 2).await;
            let frames = publish(&served, &mut socket, &[id]).await;
            assert_eq!(frames.len(), 1, "the one delivery and nothing else: {frames:?}");
            assert_eq!(frames[0]["id"], "1", "on the operation subscribed: {frames:?}");
        }
        after_rechecks(&mut served, 2).await;
        // Anything the re-checks sent was written before the count moved, so it precedes
        // the answer to this ping.
        send(&mut socket, json!({ "type": "ping" })).await;
        let answer = next(&mut socket).await;
        assert_eq!(answer["type"], "pong", "nothing between the last delivery and the pong");
        assert_eq!(served.manager.subscription_count(), 1, "the operation still runs");
        let frames = publish(&served, &mut socket, &["mine-4"]).await;
        assert_eq!(frames.len(), 1, "still delivered once: {frames:?}");
    }

    /// Each subscription is admitted as its subject is identified at that moment, from the
    /// principal the auth layer produced, as `/graphql` identifies each request: a subject the
    /// resolver denies, or cannot answer for, after the upgrade is refused the subscription
    /// whatever roles it carries, and a role the resolver withdraws is not applied to it.
    mod at_subscribe {
        use fraiseql_core::security::EnrichmentOutcome;

        use super::*;
        use crate::identity::tests::{SubjectAnswer, switchable_subject_resolver};

        /// The subscriber as the upgrade admits it: what the resolver grants, and the roles
        /// its token carries.
        #[derive(Clone, Copy, Debug)]
        enum Shape {
            /// No owner (the resolver grants roles only), and no role that lifts the filter.
            NoOwner,
            /// Its own actor, and no role that lifts the filter.
            Owner,
            /// Its own actor, and the filter-lifting role in its token.
            TokenRole,
            /// Its own actor, and the filter-lifting role from the resolver.
            ResolvedRole,
        }

        /// A re-check interval no test outlives.
        const NEVER: Duration = Duration::from_secs(3600);

        impl Shape {
            fn grants(self) -> SubjectAnswer {
                let role = match self {
                    Self::NoOwner | Self::Owner | Self::TokenRole => "viewer",
                    Self::ResolvedRole => "dispatcher",
                };
                SubjectAnswer::Grants {
                    actor_id: json!(ACTOR),
                    role:     json!(role),
                }
            }

            fn token_roles(self) -> Value {
                match self {
                    Self::TokenRole => json!(["dispatcher"]),
                    _ => json!([]),
                }
            }
        }

        struct Subscriber {
            url:     String,
            manager: Arc<SubscriptionManager>,
            subject: Arc<crate::identity::tests::SwitchableSubject>,
            reload:  tokio::sync::watch::Sender<u64>,
        }

        /// `/ws` admitting `shape`, re-checked every `recheck` (zero: never).
        async fn serve_subscriber(shape: Shape, recheck: Duration) -> Subscriber {
            let schema = schema();
            let maps_owner = !matches!(shape, Shape::NoOwner);
            let (resolver, subject) = switchable_subject_resolver(shape.grants(), maps_owner);
            let rows = ORDERS
                .iter()
                .map(|(id, _)| fraiseql_core::db::types::JsonbValue::new(order(id)))
                .collect();
            let executor = Arc::new(Executor::new(
                schema.clone(),
                Arc::new(FailingAdapter::new().answering_by_id().with_response("v_order", rows)),
            ));
            let policies = Arc::new(build_subscription_policies(&schema));
            let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
            let planner = Arc::clone(&executor);
            let (reload, reloads) = tokio::sync::watch::channel(0);
            let state = SubscriptionState::new(
                Arc::clone(&manager),
                AppState::new(Arc::clone(&executor)).with_identity_resolver(Arc::clone(&resolver)),
            )
            .with_live_subscription_policies(Some(Arc::new(move || Arc::clone(&policies))))
            .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
            .with_policy_reload(Some(reloads))
            .with_auth_recheck_interval(recheck);
            let user = AuthenticatedUser {
                user_id:      UserId::new(SUBJECT),
                scopes:       vec![],
                expires_at:   fraiseql_core::fraiseql_time::Timestamp::now()
                    + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
                email:        None,
                display_name: None,
                extra_claims: HashMap::from([("roles".to_string(), shape.token_roles())]),
                provenance:   Provenance::BearerToken,
            };
            let app = axum::Router::new()
                .route("/ws", axum::routing::get(subscription_handler))
                .layer(axum::Extension(AuthUser(user)))
                .with_state(state);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
                )
                .await
                .unwrap();
            });
            Subscriber {
                url: format!("ws://{addr}/ws"),
                manager,
                subject,
                reload,
            }
        }

        /// Connected and acknowledged: the upgrade has admitted the subscriber.
        async fn acknowledged(subscriber: &Subscriber) -> Socket {
            let mut request = subscriber.url.as_str().into_client_request().unwrap();
            request.headers_mut().insert(
                "sec-websocket-protocol",
                tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
            );
            let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
            send(&mut socket, json!({ "type": "connection_init" })).await;
            let ack = next(&mut socket).await;
            assert_eq!(ack["type"], "connection_ack", "{ack}");
            socket
        }

        async fn subscribe(socket: &mut Socket, id: &str) {
            send(socket, json!({ "id": id, "type": "subscribe", "payload": { "query": QUERY } }))
                .await;
        }

        /// The one record written since the last take: `refusal`'s, at the `identify` step,
        /// from the subscriber, as `/graphql` records it.
        fn take_the_identify_refusal(refusal: &crate::admission::Refusal) {
            let entries = crate::admission::audit::captured::take_entries();
            assert_eq!(entries.len(), 1, "one record for one refusal: {entries:?}");
            let entry = &entries[0];
            assert_eq!(entry.operation, crate::admission::audit::IDENTIFY, "{entry:?}");
            assert_eq!(entry.error_message.as_deref(), Some(refusal.audit_reason()), "{entry:?}");
            assert_eq!(entry.subject.as_deref(), Some(SUBJECT), "{entry:?}");
        }

        /// The refusals, by the answer that gives them: the error code and words of
        /// `/graphql`.
        const REFUSALS: [(&str, &str); 2] = [
            ("FORBIDDEN", EnrichmentOutcome::DENIED_MESSAGE),
            ("SERVICE_UNAVAILABLE", EnrichmentOutcome::UNAVAILABLE_MESSAGE),
        ];

        fn refusal(code: &str) -> crate::admission::Refusal {
            if code == "FORBIDDEN" {
                crate::admission::Refusal::IdentityDenied
            } else {
                crate::admission::Refusal::IdentityUnavailable
            }
        }

        fn refusing(code: &str) -> SubjectAnswer {
            if code == "FORBIDDEN" {
                SubjectAnswer::Denies
            } else {
                SubjectAnswer::Fails
            }
        }

        /// The subscription's answer is `/graphql`'s refusal, and the operation never runs.
        async fn assert_refused(
            subscriber: &Subscriber,
            socket: &mut Socket,
            code: &str,
            message: &str,
            what: &str,
        ) {
            let answer = next(socket).await;
            assert_eq!(answer["type"], "error", "{what}: {answer}");
            assert_eq!(answer["id"], "1", "{what}: {answer}");
            assert_eq!(answer["payload"][0]["extensions"]["code"], code, "{what}: {answer}");
            assert_eq!(answer["payload"][0]["message"], message, "{what}: {answer}");
            assert_eq!(subscriber.manager.subscription_count(), 0, "{what}: never runs");
        }

        /// `shape`, refused at subscribe with `code` when the resolver answers so after the
        /// upgrade, and recorded once as `/graphql` records it; no re-check runs in between.
        async fn refused_at_subscribe(shape: Shape, code: &str, recheck: Duration) {
            let message = refusal(code).message().unwrap();
            let what = format!("{shape:?} / {code}");
            let subscriber = serve_subscriber(shape, recheck).await;
            let mut socket = acknowledged(&subscriber).await;
            drop(crate::admission::audit::captured::take_entries());
            subscriber.subject.answer(refusing(code));
            subscribe(&mut socket, "1").await;
            assert_refused(&subscriber, &mut socket, code, message, &what).await;
            take_the_identify_refusal(&refusal(code));
        }

        #[tokio::test]
        async fn no_owner_denied_is_refused() {
            refused_at_subscribe(Shape::NoOwner, "FORBIDDEN", NEVER).await;
        }

        #[tokio::test]
        async fn no_owner_unanswered_is_refused() {
            refused_at_subscribe(Shape::NoOwner, "SERVICE_UNAVAILABLE", NEVER).await;
        }

        #[tokio::test]
        async fn an_owner_denied_is_refused() {
            refused_at_subscribe(Shape::Owner, "FORBIDDEN", NEVER).await;
        }

        #[tokio::test]
        async fn an_owner_unanswered_is_refused() {
            refused_at_subscribe(Shape::Owner, "SERVICE_UNAVAILABLE", NEVER).await;
        }

        #[tokio::test]
        async fn a_token_role_denied_is_refused() {
            refused_at_subscribe(Shape::TokenRole, "FORBIDDEN", NEVER).await;
        }

        #[tokio::test]
        async fn a_token_role_unanswered_is_refused() {
            refused_at_subscribe(Shape::TokenRole, "SERVICE_UNAVAILABLE", NEVER).await;
        }

        #[tokio::test]
        async fn a_resolved_role_denied_is_refused() {
            refused_at_subscribe(Shape::ResolvedRole, "FORBIDDEN", NEVER).await;
        }

        #[tokio::test]
        async fn a_resolved_role_unanswered_is_refused() {
            refused_at_subscribe(Shape::ResolvedRole, "SERVICE_UNAVAILABLE", NEVER).await;
        }

        /// With the periodic re-check off, a subscription is still refused for a subject
        /// the resolver refuses after the upgrade: nothing waits for a re-check.
        #[tokio::test]
        async fn with_no_periodic_recheck_a_refused_subject_is_still_refused() {
            for shape in [Shape::TokenRole, Shape::ResolvedRole] {
                for (code, _) in REFUSALS {
                    refused_at_subscribe(shape, code, Duration::ZERO).await;
                }
            }
        }

        /// A filter-lifting role the resolver withdraws after the upgrade does not lift a new
        /// subscription's filter, though the resolver still admits the subject: the
        /// subscription sees its own rows only.
        #[tokio::test]
        async fn a_role_withdrawn_after_the_upgrade_does_not_lift_a_new_subscription() {
            let subscriber = serve_subscriber(Shape::ResolvedRole, NEVER).await;
            let mut socket = acknowledged(&subscriber).await;
            subscriber.subject.answer(Shape::Owner.grants());
            subscribe(&mut socket, "1").await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while subscriber.manager.subscription_count() != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the subscription is registered");
            for id in ["theirs-1", "mine-1"] {
                subscriber.manager.publish_event(SubscriptionEvent::new(
                    "Order",
                    id,
                    SubscriptionOperation::Create,
                    order(id),
                ));
            }
            let frame = next(&mut socket).await;
            assert_eq!(delivered(&frame), Some("mine-1"), "its own rows only: {frame}");
        }

        /// A policy reload derives each running subscription again as its subject is
        /// identified then: a subject the resolver now refuses has every subscription ended
        /// with `/graphql`'s refusal, recorded once.
        #[tokio::test]
        async fn a_reload_ends_the_subscriptions_of_a_subject_refused_since() {
            for (code, message) in REFUSALS {
                let subscriber = serve_subscriber(Shape::ResolvedRole, NEVER).await;
                let mut socket = acknowledged(&subscriber).await;
                subscribe(&mut socket, "1").await;
                subscribe(&mut socket, "2").await;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while subscriber.manager.subscription_count() != 2 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("both subscriptions are registered");
                drop(crate::admission::audit::captured::take_entries());
                subscriber.subject.answer(refusing(code));
                subscriber.reload.send_modify(|n| *n += 1);
                let mut ended = Vec::new();
                for _ in 0..2 {
                    let answer = next(&mut socket).await;
                    assert_eq!(answer["type"], "error", "{code}: {answer}");
                    assert_eq!(answer["payload"][0]["extensions"]["code"], code, "{answer}");
                    assert_eq!(answer["payload"][0]["message"], message, "{answer}");
                    ended.push(answer["id"].as_str().unwrap().to_owned());
                }
                ended.sort();
                assert_eq!(ended, ["1", "2"], "{code}: every subscription ends");
                assert_eq!(subscriber.manager.subscription_count(), 0, "{code}: none runs");
                take_the_identify_refusal(&refusal(code));
            }
        }

        /// A subject refused at a new subscription is refused for the connection's running
        /// ones too: each ends with the same refusal, recorded once, and the connection
        /// stays open for a subscription the subject is admitted to later.
        #[tokio::test]
        async fn a_refusal_at_subscribe_ends_the_connections_other_subscriptions() {
            for (code, message) in REFUSALS {
                let subscriber = serve_subscriber(Shape::ResolvedRole, NEVER).await;
                let mut socket = acknowledged(&subscriber).await;
                subscribe(&mut socket, "1").await;
                subscribe(&mut socket, "2").await;
                registered(&subscriber, 2).await;
                drop(crate::admission::audit::captured::take_entries());
                subscriber.subject.answer(refusing(code));
                subscribe(&mut socket, "3").await;
                let mut ended = Vec::new();
                for _ in 0..3 {
                    let answer = next(&mut socket).await;
                    assert_eq!(answer["type"], "error", "{code}: {answer}");
                    assert_eq!(answer["payload"][0]["extensions"]["code"], code, "{answer}");
                    assert_eq!(answer["payload"][0]["message"], message, "{answer}");
                    ended.push(answer["id"].as_str().unwrap().to_owned());
                }
                ended.sort();
                assert_eq!(ended, ["1", "2", "3"], "{code}: refused, and the others end");
                assert_eq!(subscriber.manager.subscription_count(), 0, "{code}: none runs");
                take_the_identify_refusal(&refusal(code));

                subscriber.subject.answer(Shape::ResolvedRole.grants());
                subscribe(&mut socket, "4").await;
                registered(&subscriber, 1).await;
            }
        }

        /// Wait until `count` subscriptions are registered.
        async fn registered(subscriber: &Subscriber, count: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while subscriber.manager.subscription_count() != count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{count} subscription(s) registered"));
        }
    }
}

/// An upgrade the handler refuses for want of a principal is recorded as the auth layer
/// records a request with no credential where one is required: one `auth_failure` at
/// `authenticate`, from the client's address.
#[cfg(feature = "auth")]
mod unauthenticated_upgrades {
    use std::collections::BTreeMap;

    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    use super::*;
    use crate::{
        admission::audit::captured,
        middleware::oidc_auth::{ABSENT, STEP},
        routes::subscriptions::subscription_handler,
        service_account::{ServiceAccountAuthenticator, ServiceAccountConfig},
    };

    /// `/ws` on an ephemeral port over `state`.
    async fn serve(state: SubscriptionState) -> String {
        let app = axum::Router::new()
            .route("/ws", axum::routing::get(subscription_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        format!("ws://{addr}/ws")
    }

    fn subscription_state() -> SubscriptionState {
        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        SubscriptionState::new(manager, AppState::new(executor()))
    }

    /// One account, whose secret is `s3cret`, read from `x-api-key`.
    fn service_accounts() -> Option<Arc<ServiceAccountAuthenticator>> {
        let accounts = BTreeMap::from([(
            "reconciler".to_string(),
            ServiceAccountConfig {
                secret_env:      "SA_SECRET".to_string(),
                roles:           vec![],
                scopes:          vec![],
                tenant:          None,
                static_enriched: BTreeMap::new(),
            },
        )]);
        ServiceAccountAuthenticator::from_config(&accounts, |env| {
            (env == "SA_SECRET").then(|| "s3cret".to_string())
        })
    }

    /// The status `/ws` answers an upgrade carrying `api_key` in `x-api-key`, if given.
    async fn upgrade(url: &str, api_key: Option<&'static str>) -> u16 {
        let mut request = url.into_client_request().unwrap();
        if let Some(api_key) = api_key {
            request
                .headers_mut()
                .insert("x-api-key", tungstenite::http::HeaderValue::from_static(api_key));
        }
        match tokio_tungstenite::connect_async(request).await {
            Ok((_, response)) => response.status().as_u16(),
            Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
            Err(other) => panic!("no answer to the upgrade: {other:?}"),
        }
    }

    /// The one record the refused upgrade wrote.
    fn the_absent_credential() {
        let entries = captured::take_entries();
        assert_eq!(entries.len(), 1, "one record: {entries:?}");
        let entry = &entries[0];
        assert_eq!(entry.event_type.as_str(), "auth_failure", "{entry:?}");
        assert_eq!(entry.operation, STEP, "{entry:?}");
        assert_eq!(entry.error_message.as_deref(), Some(ABSENT), "{entry:?}");
        let context = entry.context.as_deref().unwrap_or_default();
        assert!(context.contains("peer_ip=\"127.0.0.1\""), "{context}");
    }

    /// A secret no account matches is refused and recorded; the control, an anonymous
    /// upgrade where none is required, is served and writes no record.
    #[tokio::test]
    async fn an_upgrade_with_a_secret_no_account_matches_is_recorded() {
        let url =
            serve(subscription_state().with_service_account_authenticator(service_accounts()))
                .await;
        assert_eq!(upgrade(&url, None).await, 101);
        let entries = captured::take_entries();
        assert!(entries.is_empty(), "an upgrade served writes none: {entries:?}");

        assert_eq!(upgrade(&url, Some("wrong")).await, 401);
        the_absent_credential();
    }

    /// Where subscriptions require a principal, an anonymous upgrade is refused and
    /// recorded.
    #[tokio::test]
    async fn an_anonymous_upgrade_where_one_is_required_is_recorded() {
        let url = serve(subscription_state().with_require_auth(true)).await;
        assert_eq!(upgrade(&url, None).await, 401);
        the_absent_credential();
    }
}

/// An upgrade's principal is identified as a `/graphql` request's is, before a connection
/// is opened: a subject the resolver denies, or cannot answer for, is refused the upgrade
/// with `/graphql`'s status, not served until a subscribe refuses it.
#[cfg(feature = "auth")]
mod identified_upgrades {
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    use super::*;
    use crate::{
        identity::{
            IdentityResolver,
            tests::{resolver_returning, resolver_unavailable},
        },
        middleware::{
            oidc_auth::AuthUser,
            stream_auth::closes::{HOUR, bearer},
        },
        routes::subscriptions::subscription_handler,
    };

    /// The status `/ws` answers an authenticated upgrade with, its subject resolved by
    /// `resolver`.
    async fn upgrade_resolved_by(resolver: IdentityResolver) -> u16 {
        let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
        let app = AppState::new(executor()).with_identity_resolver(Arc::new(resolver));
        let router = axum::Router::new()
            .route("/ws", axum::routing::get(subscription_handler))
            .layer(axum::Extension(AuthUser(bearer(HOUR))))
            .with_state(SubscriptionState::new(manager, app));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let request = format!("ws://{addr}/ws").into_client_request().unwrap();
        match tokio_tungstenite::connect_async(request).await {
            Ok((_, response)) => response.status().as_u16(),
            Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
            Err(other) => panic!("no answer to the upgrade: {other:?}"),
        }
    }

    /// The control: a subject the resolver answers for is served.
    #[tokio::test]
    async fn a_subject_the_resolver_answers_for_is_served() {
        let resolver = resolver_returning(&[
            ("actor_id", serde_json::json!("a-1")),
            ("actor_role", serde_json::json!("viewer")),
        ]);
        assert_eq!(upgrade_resolved_by(resolver).await, 101);
    }

    #[tokio::test]
    async fn a_subject_the_resolver_denies_is_refused_the_upgrade() {
        assert_eq!(upgrade_resolved_by(resolver_returning(&[])).await, 403);
    }

    #[tokio::test]
    async fn a_subject_the_resolver_cannot_answer_for_is_refused_the_upgrade() {
        assert_eq!(upgrade_resolved_by(resolver_unavailable()).await, 503);
    }
}

/// A connection closed because its principal may no longer be served is recorded once, at
/// `recheck`: an expired token at a re-check, before a client message and at delivery as
/// `auth_failure`, a revoked one as `auth_failure`, a subject identified as no one as
/// `admission_refused`. A connection that ends normally writes no record.
#[cfg(feature = "auth")]
mod stream_closes {
    use std::time::Duration;

    use fraiseql_core::{
        fraiseql_time::jiff::SignedDuration,
        runtime::subscription::{SubscriptionEvent, SubscriptionOperation},
        schema::{FieldDefinition, FieldType, SubscriptionDefinition, TypeDefinition},
    };
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::{self, Message, client::IntoClientRequest};

    use super::*;
    use crate::{
        admission::{TOKEN_EXPIRED, TOKEN_REVOKED},
        middleware::{
            oidc_auth::AuthUser,
            stream_auth::closes::{
                HOUR, assert_no_record, bearer, claims, revoked, take_the_close, unrevoked,
            },
        },
        routes::subscriptions::subscription_handler,
        token_revocation::TokenRevocationManager,
    };

    type Socket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    const QUERY: &str = "subscription { orderChanged { id } }";
    /// The re-check interval of a connection a re-check closes.
    const OFTEN: Duration = Duration::from_millis(50);
    /// The re-check interval of a connection a re-check must not close first.
    const NEVER: Duration = Duration::from_secs(3600);

    /// What a connection is served with.
    struct Serving {
        /// The principal's token expires this long from now.
        expires_in: SignedDuration,
        /// The revocation store the re-check consults, with the token's claims.
        revocation: Option<Arc<TokenRevocationManager>>,
        recheck:    Duration,
    }

    struct Served {
        url:     String,
        manager: Arc<SubscriptionManager>,
    }

    /// `/ws` on an ephemeral port, its connection authenticated as `serving` says.
    async fn serve(serving: Serving) -> Served {
        let mut schema = CompiledSchema::new();
        schema.types.push(TypeDefinition {
            fields: vec![FieldDefinition::new("id", FieldType::Id)],
            ..TypeDefinition::new("Order", "v_order")
        });
        schema.subscriptions.push(SubscriptionDefinition::new("orderChanged", "Order"));
        schema.build_indexes();
        let executor = Arc::new(Executor::new(schema.clone(), Arc::new(FailingAdapter::new())));
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
        let planner = Arc::clone(&executor);
        let state = SubscriptionState::new(Arc::clone(&manager), AppState::new(executor))
            .with_live_executor(Some(Arc::new(move || Arc::clone(&planner))))
            .with_revocation_manager(serving.revocation.clone())
            .with_auth_recheck_interval(serving.recheck);
        let mut app = axum::Router::new()
            .route("/ws", axum::routing::get(subscription_handler))
            .layer(axum::Extension(AuthUser(bearer(serving.expires_in))));
        if serving.revocation.is_some() {
            app = app.layer(axum::Extension(claims()));
        }
        let app = app.with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        Served {
            url: format!("ws://{addr}/ws"),
            manager,
        }
    }

    async fn send(socket: &mut Socket, message: Value) {
        socket.send(Message::Text(message.to_string().into())).await.unwrap();
    }

    /// The next frame that is not a keepalive: a text frame as JSON, a close as its code
    /// and reason.
    async fn next(socket: &mut Socket) -> Result<Value, (u16, String)> {
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
                .await
                .expect("a frame within 5s");
            match frame {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text).unwrap();
                    if value["type"] != "ping" {
                        return Ok(value);
                    }
                },
                Some(Ok(Message::Close(Some(close)))) => {
                    return Err((close.code.into(), close.reason.to_string()));
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                other => panic!("not a text or close frame: {other:?}"),
            }
        }
    }

    /// Connect, without a client message.
    async fn connect(served: &Served) -> Socket {
        let mut request = served.url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
        );
        tokio_tungstenite::connect_async(request).await.unwrap().0
    }

    /// Connect and be acknowledged.
    async fn acknowledged(served: &Served) -> Socket {
        let mut socket = connect(served).await;
        send(&mut socket, json!({ "type": "connection_init" })).await;
        let ack = next(&mut socket).await;
        assert_eq!(ack.as_ref().map(|ack| &ack["type"]), Ok(&json!("connection_ack")));
        socket
    }

    /// [`acknowledged`], subscribed as operation `1` once the manager holds it.
    async fn subscribed(served: &Served) -> Socket {
        let mut socket = acknowledged(served).await;
        send(
            &mut socket,
            json!({ "id": "1", "type": "subscribe", "payload": { "query": QUERY } }),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while served.manager.subscription_count() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription is registered");
        socket
    }

    fn publish(served: &Served, id: &str) {
        served.manager.publish_event(SubscriptionEvent::new(
            "Order",
            id,
            SubscriptionOperation::Create,
            json!({ "id": id }),
        ));
    }

    /// The close frame `socket` gets next, skipping no delivery.
    async fn closed(socket: &mut Socket) -> (u16, String) {
        next(socket).await.expect_err("the connection is closed")
    }

    /// A token that expires while the connection is idle closes it at the next re-check.
    #[tokio::test]
    async fn a_token_that_expires_is_recorded_at_the_recheck_that_closes() {
        let served = serve(Serving {
            expires_in: SignedDuration::from_millis(500),
            revocation: None,
            recheck:    OFTEN,
        })
        .await;
        let mut socket = acknowledged(&served).await;
        assert_eq!(closed(&mut socket).await, (4401, TOKEN_EXPIRED.to_string()));
        let context = take_the_close("auth_failure", TOKEN_EXPIRED);
        assert!(context.contains("peer_ip=\"127.0.0.1\""), "{context}");
    }

    /// A revoked token closes the connection at the next re-check, and the close is
    /// recorded once: re-checks due after it and an event published after it add none.
    #[tokio::test]
    async fn a_revoked_token_is_recorded_once_at_the_recheck_that_closes() {
        let served = serve(Serving {
            expires_in: HOUR,
            revocation: Some(revoked().await),
            recheck:    OFTEN,
        })
        .await;
        let mut socket = subscribed(&served).await;
        assert_eq!(closed(&mut socket).await, (4401, TOKEN_REVOKED.to_string()));
        tokio::time::sleep(OFTEN * 4).await;
        publish(&served, "after-the-close");
        tokio::time::sleep(OFTEN).await;
        let context = take_the_close("auth_failure", TOKEN_REVOKED);
        assert!(context.contains("peer_ip=\"127.0.0.1\""), "{context}");
    }

    /// A client message on an expired token closes the connection before it is served:
    /// the subscription after the acknowledgement.
    #[tokio::test]
    async fn a_token_expired_before_a_client_message_is_recorded() {
        let served = serve(Serving {
            expires_in: -HOUR,
            revocation: None,
            recheck:    NEVER,
        })
        .await;
        let mut socket = acknowledged(&served).await;
        send(
            &mut socket,
            json!({ "id": "1", "type": "subscribe", "payload": { "query": QUERY } }),
        )
        .await;
        assert_eq!(closed(&mut socket).await, (4401, TOKEN_EXPIRED.to_string()));
        let context = take_the_close("auth_failure", TOKEN_EXPIRED);
        assert!(context.contains("peer_ip=\"127.0.0.1\""), "{context}");
    }

    /// An event for a connection whose token has expired since the last re-check closes
    /// it instead of being delivered.
    #[tokio::test]
    async fn a_token_expired_at_delivery_is_recorded() {
        let expires_in = SignedDuration::from_millis(1500);
        let served = serve(Serving {
            expires_in,
            revocation: None,
            recheck: NEVER,
        })
        .await;
        let mut socket = subscribed(&served).await;
        tokio::time::sleep(Duration::from_millis(1600)).await;
        publish(&served, "after-expiry");
        assert_eq!(closed(&mut socket).await, (4401, TOKEN_EXPIRED.to_string()));
        let context = take_the_close("auth_failure", TOKEN_EXPIRED);
        assert!(context.contains("peer_ip=\"127.0.0.1\""), "{context}");
    }

    /// The control: a connection whose token stays valid and unrevoked is re-checked,
    /// answered, and closed by its client, and writes no record.
    #[tokio::test]
    async fn a_connection_that_ends_normally_writes_no_record() {
        let served = serve(Serving {
            expires_in: HOUR,
            revocation: Some(unrevoked()),
            recheck:    OFTEN,
        })
        .await;
        let mut socket = subscribed(&served).await;
        tokio::time::sleep(OFTEN * 4).await;
        send(&mut socket, json!({ "type": "ping" })).await;
        let answer = next(&mut socket).await.expect("answered, not closed");
        assert_eq!(answer["type"], "pong", "{answer}");
        send(&mut socket, json!({ "id": "1", "type": "complete" })).await;
        socket.close(None).await.unwrap();
        tokio::time::sleep(OFTEN * 2).await;
        assert_no_record("a connection that ends normally");
    }
}
