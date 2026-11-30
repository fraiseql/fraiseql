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
use crate::{
    admission::Refusal,
    routes::graphql::{AppState, TenantExecutorRegistry},
};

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
        app.domain_registry().register(*host, *key);
    }
    let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
    SubscriptionState::new(manager).with_app(app.with_tenant_registry(Arc::new(registry)))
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
    admit_upgrade(state, ctx, h)
        .map(|tenant| tenant.and_then(|tenant| tenant.key().map(str::to_owned)))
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

#[test]
fn no_tenant_sources_resolves_to_none() {
    let resolved = admitted(&state(false, &[]), None, &HeaderMap::new()).unwrap();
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
        crate::routes::graphql::tenant_registry::TenantQuota {
            max_concurrent: Some(1),
            ..Default::default()
        },
    );
    let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
    let state =
        SubscriptionState::new(manager).with_app(app.with_tenant_registry(Arc::new(registry)));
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
            let identity = crate::identity::RequestIdentity::default()
                .with_resolver(Arc::new(crate::identity::tests::resolver_granting_roles(role)));
            identity.refresh_role_names(&schema);
            let manager = Arc::new(SubscriptionManager::new(Arc::new(CompiledSchema::default())));
            SubscriptionState::new(manager)
                .with_live_subscription_policies(Some(Arc::clone(&policies)))
                .with_identity(identity)
        };
        let alice = principal("alice", &[], &[]);

        let dispatcher = state_granting(serde_json::json!("dispatcher"));
        let lifted =
            resolve_subscription_rls(&dispatcher, None, "orderUpdated", Some(&alice)).await;
        assert_eq!(lifted.expect("bypass → ok"), Vec::new(), "the table's role bypasses");

        let viewer = state_granting(serde_json::json!("viewer"));
        let scoped = resolve_subscription_rls(&viewer, None, "orderUpdated", Some(&alice)).await;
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
        let state = SubscriptionState::new(manager).with_live_subscription_policies(Some(live));

        // Before the reload: no policy → unscoped (deliver-all), even for an anonymous sub.
        let before = resolve_subscription_rls(&state, None, "orderUpdated", None).await;
        assert_eq!(before.expect("no policy → ok"), Vec::new());

        // Reload adds a policy for orderUpdated.
        let mut reloaded = HashMap::new();
        reloaded.insert("orderUpdated".to_string(), policy());
        live_swap.store(Arc::new(reloaded));

        // A NEW anonymous subscription now sees the added policy → refused (fail-closed),
        // NOT deliver-all. This is the layer-1 guarantee that closes the fail-open window.
        let after = resolve_subscription_rls(&state, None, "orderUpdated", None).await;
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
        let state = SubscriptionState::new(manager)
            .with_subscription_policies(Arc::new(snapshot))
            .with_live_subscription_policies(Some(live_empty));

        // The live (empty) source wins over the snapshot → unscoped, not the snapshot's refuse.
        let r = resolve_subscription_rls(&state, None, "orderUpdated", None).await;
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
        let state = SubscriptionState::new(manager).with_subscription_policies(Arc::new(snapshot));

        let r = resolve_subscription_rls(&state, None, "orderUpdated", None).await;
        assert!(r.is_err(), "snapshot policy still fails closed for an anonymous sub: {r:?}");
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
        SubscriptionDocumentError, extract_subscription_root, validate_subscription_variables,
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
            validate_subscription_variables(&parsed, Some(&serving), None, None, true)
        })
        .expect_err("this document must be refused");
        (err.code(), err.message().to_string())
    }

    fn accept(query: &str) {
        let serving = serving();
        extract_subscription_root(&crate::trusted_documents::AdmittedDocument::unchecked(query))
            .and_then(|(_, parsed)| {
                validate_subscription_variables(&parsed, Some(&serving), None, None, true)
            })
            .unwrap_or_else(|e| panic!("this document must be accepted: {}", e.message()));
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
        let mut schema = CompiledSchema::default();
        schema
            .subscriptions
            .push(fraiseql_core::schema::SubscriptionDefinition::new("orderChanged", "Order"));
        let manager = Arc::new(SubscriptionManager::new(Arc::new(schema)));
        let state = SubscriptionState::new(manager)
            .with_app(AppState::new(executor()).with_validator(validator));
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
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert(
            "sec-websocket-protocol",
            tungstenite::http::HeaderValue::from_static("graphql-transport-ws"),
        );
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
            ("31 aliases, default limit 30", RequestValidator::new(), aliased(31), "alias"),
            (
                "complexity over 5",
                RequestValidator::new().with_max_complexity(5),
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

    /// The control: within the limits, the same subscription is not refused for one.
    #[tokio::test]
    async fn a_subscription_within_the_limits_is_not_refused_for_one() {
        let url = serve(RequestValidator::new()).await;
        let answer = answer(&url, &aliased(30)).await;
        let message = refusal(&answer).unwrap_or_default();
        assert!(!message.contains("alias") && !message.contains("complexity"), "{answer}");
    }
}
