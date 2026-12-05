#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use crate::{
    error::Result,
    schema::{SessionVariableMapping, SessionVariableSource, SessionVariablesConfig},
    security::SecurityContext,
};

/// The resolver as the executor calls it, under the default tenant claim.
fn resolve_session_variables(
    config: &SessionVariablesConfig,
    ctx: &SecurityContext,
) -> Result<Vec<(String, String)>> {
    super::support::security::resolve_session_variables(
        config,
        Some(ctx),
        crate::schema::security_config::DEFAULT_TENANT_CLAIM,
        super::support::security::SessionPurpose::Write,
    )
}

fn make_context() -> SecurityContext {
    let mut attributes = std::collections::HashMap::new();
    attributes.insert("tenant_id".to_string(), serde_json::json!("tenant-abc"));
    attributes.insert("x-tenant-id".to_string(), serde_json::json!("header-tenant"));
    attributes.insert("region".to_string(), serde_json::json!("eu-west-1"));
    SecurityContext {
        user_id: crate::types::UserId::new("user-42"),
        roles: vec!["admin".to_string()],
        tenant_id: Some(crate::types::TenantId::new("tenant-123")),
        scopes: vec![],
        attributes,
        request_id: "req-test".to_string(),
        ip_address: None,
        authenticated_at: fraiseql_time::Timestamp::now(),
        expires_at: fraiseql_time::Timestamp::now(),
        issuer: None,
        audience: None,
        email: None,
        display_name: None,
    }
}

#[test]
fn resolve_session_variables_jwt_claim() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.tenant_id".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "tenant_id".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    // tenant_id is in attributes
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].0, "app.tenant_id");
    assert_eq!(vars[0].1, "tenant-abc");
}

/// The session-variable resolver and the inject resolver answer `jwt:<claim>`
/// identically (#1388): the tenant answers the configured tenant claim only, never
/// another name the token does not carry.
#[test]
fn a_jwt_session_variable_never_reads_the_tenant_under_another_claim_name() {
    let ctx = make_context(); // tenant set, no `org_id` claim
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.org".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "org_id".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert!(vars.is_empty(), "an absent claim sets nothing, got {vars:?}");
}

#[test]
fn resolve_session_variables_jwt_well_known_sub() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.user_id".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "sub".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].0, "app.user_id");
    assert_eq!(vars[0].1, "user-42");
}

#[test]
fn resolve_session_variables_literal() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.locale".to_string(),
            source: SessionVariableSource::Literal {
                value: "en".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].0, "app.locale");
    assert_eq!(vars[0].1, "en");
}

#[test]
fn inject_started_at_prepended() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.locale".to_string(),
            source: SessionVariableSource::Literal {
                value: "en".to_string(),
            },
        }],
        inject_started_at: true,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    // started_at must come first
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0].0, fraiseql_db::STARTED_AT_VAR);
    // It carries the clock-timestamp directive (DB-clock-stamped at apply
    // time), NOT an app-clock literal — see resolve_session_variables.
    assert_eq!(vars[0].1, fraiseql_db::CLOCK_TIMESTAMP_DIRECTIVE);
    assert_eq!(vars[1].0, "app.locale");
}

#[test]
fn inject_started_at_disabled() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert!(vars.is_empty(), "{vars:?}");
    assert!(!vars.iter().any(|(k, _)| k == "fraiseql.started_at"));
}

#[test]
fn resolve_session_variables_header() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.tenant".to_string(),
            source: SessionVariableSource::Header {
                header: "x-tenant-id".to_string(),
            },
        }],
        inject_started_at: false,
    };
    // The context carries a *claim* named `x-tenant-id`; the request sent the header.
    let headers = crate::runtime::SessionHeaders::resolve(&config, &|name| {
        if name == "x-tenant-id" {
            vec![Some("sent".to_string())]
        } else {
            vec![]
        }
    })
    .unwrap();
    let vars = crate::runtime::with_session_headers_sync(headers, || {
        resolve_session_variables(&config, &ctx).unwrap()
    });
    assert_eq!(vars, vec![("app.tenant".to_string(), "sent".to_string())]);
}

#[test]
fn a_header_source_never_reads_a_claim_of_the_same_name() {
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.tenant".to_string(),
            source: SessionVariableSource::Header {
                header: "x-tenant-id".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let session_variables = resolve_session_variables(&config, &ctx).unwrap();
    assert!(session_variables.is_empty(), "{session_variables:?}");
}

#[test]
fn resolve_session_variables_jwt_email() {
    let mut ctx = make_context();
    ctx.email = Some("user@corp.com".to_string());
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.email".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "email".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].0, "app.email");
    assert_eq!(vars[0].1, "user@corp.com");
}

#[test]
fn resolve_session_variables_jwt_display_name() {
    let mut ctx = make_context();
    ctx.display_name = Some("Jane Doe".to_string());
    let config = SessionVariablesConfig {
        variables:         vec![
            SessionVariableMapping {
                name:   "app.name".to_string(),
                source: SessionVariableSource::Jwt {
                    claim: "name".to_string(),
                },
            },
            SessionVariableMapping {
                name:   "app.display_name".to_string(),
                source: SessionVariableSource::Jwt {
                    claim: "display_name".to_string(),
                },
            },
        ],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0].1, "Jane Doe");
    assert_eq!(vars[1].1, "Jane Doe");
}

#[test]
fn resolve_session_variables_missing_email_skipped() {
    let ctx = make_context(); // email is None
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.email".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "email".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert!(vars.is_empty(), "missing email should be silently skipped");
}

/// A `jwt:roles` session variable answers the token's `roles` claim, never the
/// context's role list: roles the server adds (assigned through RBAC, or granted
/// by identity enrichment) do not reach SQL this way. An application that needs
/// them there maps the column through `[identity.enrichment] map` as well.
#[test]
fn a_jwt_roles_session_variable_never_reads_the_contexts_roles() {
    let ctx = make_context(); // roles = ["admin"], no `roles` claim
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.roles".to_string(),
            source: SessionVariableSource::Jwt {
                claim: "roles".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert!(vars.is_empty(), "the claim is absent, whatever the context holds: {vars:?}");
}

#[test]
fn resolve_session_variables_enrichment_reads_namespace() {
    let mut ctx = make_context();
    // A resolved enriched field, merged by the server under the reserved
    // namespace (the extractor strips `fraiseql.` claims, so a token can't
    // forge this key).
    ctx.attributes
        .insert("fraiseql.enriched.actor_role".to_string(), serde_json::json!("manager"));
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.actor_role".to_string(),
            source: SessionVariableSource::Enrichment {
                field: "actor_role".to_string(),
            },
        }],
        inject_started_at: false,
    };
    let vars = resolve_session_variables(&config, &ctx).unwrap();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].0, "app.actor_role");
    assert_eq!(vars[0].1, "manager");
}

#[test]
fn resolve_session_variables_enrichment_missing_field_errors() {
    // Enrichment declared but the field is absent from the namespace: a
    // hard error, never a silently-skipped/empty GUC (DESIGN §3.2, §5.2).
    let ctx = make_context();
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.actor_role".to_string(),
            source: SessionVariableSource::Enrichment {
                field: "actor_role".to_string(),
            },
        }],
        inject_started_at: false,
    };
    assert!(resolve_session_variables(&config, &ctx).is_err());
}

#[test]
fn resolve_session_variables_enrichment_does_not_fall_back_to_raw_claim() {
    // A raw claim of the same name is present in attributes, but the
    // Enrichment source reads ONLY the reserved namespace — so it must still
    // fail, never impersonate a DB-derived field with an attacker-influenced
    // claim (the security property `Enrichment` exists for).
    let mut ctx = make_context();
    ctx.attributes.insert("actor_role".to_string(), serde_json::json!("admin"));
    let config = SessionVariablesConfig {
        variables:         vec![SessionVariableMapping {
            name:   "app.actor_role".to_string(),
            source: SessionVariableSource::Enrichment {
                field: "actor_role".to_string(),
            },
        }],
        inject_started_at: false,
    };
    assert!(
        resolve_session_variables(&config, &ctx).is_err(),
        "Enrichment must not fall back to a raw JWT claim"
    );
}
