//! The audit record's context: quoted values, so a value cannot add a field.
#![allow(clippy::unwrap_used)] // Reason: test code
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use super::context;

/// Parse a context back into its fields, as a reader of the record would: `name="value"`
/// pairs joined by `; `, each value a JSON string.
fn fields(context: &str) -> Vec<(String, String)> {
    let mut fields = Vec::new();
    let mut rest = context;
    while !rest.is_empty() {
        let (name, after) = rest.split_once('=').unwrap();
        let mut stream = serde_json::Deserializer::from_str(after).into_iter::<String>();
        let value = stream.next().unwrap().unwrap();
        let consumed = stream.byte_offset();
        fields.push((name.to_string(), value));
        rest = after[consumed..].strip_prefix("; ").unwrap_or(&after[consumed..]);
    }
    fields
}

#[test]
fn each_present_field_is_named_and_quoted() {
    let context = context(&[
        ("peer_ip", Some("198.51.100.7")),
        ("tenant", None),
        ("requested_tenant", Some("acme")),
    ]);
    assert_eq!(context, r#"peer_ip="198.51.100.7"; requested_tenant="acme""#);
}

#[test]
fn a_value_naming_another_field_stays_one_value() {
    let hostile = r#"x"; tenant="p1844b"; requested_tenant=y\"#;
    let context = context(&[
        ("peer_ip", Some("198.51.100.7")),
        ("tenant", Some("p1844a")),
        ("requested_tenant", Some(hostile)),
    ]);
    assert_eq!(
        fields(&context),
        [
            ("peer_ip".to_string(), "198.51.100.7".to_string()),
            ("tenant".to_string(), "p1844a".to_string()),
            ("requested_tenant".to_string(), hostile.to_string()),
        ],
        "{context}"
    );
}

#[test]
fn a_long_value_is_cut_on_a_character_boundary() {
    let long = "é".repeat(200);
    let context = context(&[("requested_tenant", Some(long.as_str()))]);
    let [(_, value)] = fields(&context).try_into().unwrap();
    assert!(value.len() <= super::MAX_VALUE_LEN && long.starts_with(&value), "{value}");
}

#[test]
fn a_bounded_context_keeps_a_value_to_its_own_bound() {
    let statement = "x".repeat(super::MAX_VALUE_LEN * 2);
    let context = super::context_bounded(&[("sql", Some(statement.as_str()))], 1024);
    let [(_, value)] = fields(&context).try_into().unwrap();
    assert_eq!(value, statement);
    let cut = super::context_bounded(&[("sql", Some(statement.as_str()))], 10);
    let [(_, value)] = fields(&cut).try_into().unwrap();
    assert_eq!(value, "x".repeat(10));
}

/// An origin whose address is read only when asked for names the client as one given its
/// address does, compares equal to it, and differs from an origin that a record would name
/// differently.
mod origin {
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr},
    };

    use axum::http::HeaderMap;
    use fraiseql_core::security::{AuthenticatedUser, Provenance, SecurityContext};

    use super::super::Origin;
    use crate::middleware::ClientAddress;

    const PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7));

    fn deferred_from(peer: IpAddr) -> Origin {
        Origin::deferred(ClientAddress::default().deferred(&HeaderMap::new(), Some(peer)))
    }

    fn principal(subject: &str, provenance: Provenance) -> SecurityContext {
        let user = AuthenticatedUser {
            user_id: fraiseql_core::types::UserId::new(subject),
            scopes: Vec::new(),
            expires_at: fraiseql_core::fraiseql_time::Timestamp::now()
                + fraiseql_core::fraiseql_time::jiff::SignedDuration::from_hours(1),
            email: None,
            display_name: None,
            extra_claims: HashMap::new(),
            provenance,
        };
        SecurityContext::from_user(&user, "req-1".to_string())
    }

    #[test]
    fn a_deferred_address_is_read_as_the_given_one() {
        let deferred = deferred_from(PEER);
        // A clone taken before the address is read reads it too.
        let early_clone = deferred.clone();
        assert_eq!(deferred.address(), "198.51.100.7");
        assert_eq!(early_clone.address(), "198.51.100.7");
        assert_eq!(deferred, Origin::new("198.51.100.7".to_string(), None));
    }

    #[test]
    fn origins_a_record_names_differently_are_not_equal() {
        let caller = principal("u-1", Provenance::BearerToken);
        let base = deferred_from(PEER).as_principal(Some(&caller));
        assert_eq!(base, Origin::new("198.51.100.7".to_string(), Some(&caller)));
        // Another address.
        assert_ne!(
            base,
            deferred_from(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 8))).as_principal(Some(&caller))
        );
        // Another subject.
        let other = principal("u-2", Provenance::BearerToken);
        assert_ne!(base, deferred_from(PEER).as_principal(Some(&other)));
        // Another credential.
        let keyed = principal("u-1", Provenance::ApiKey);
        assert_ne!(base, deferred_from(PEER).as_principal(Some(&keyed)));
        // Another tenant.
        assert_ne!(base, base.clone().bound_to("acme".to_string()));
    }

    #[test]
    fn a_tenant_bound_to_an_anonymous_origin_names_no_subject() {
        let bound = deferred_from(PEER).bound_to("acme".to_string());
        assert_eq!(
            bound,
            Origin::new("198.51.100.7".to_string(), None).bound_to("acme".to_string())
        );
        assert_ne!(bound, deferred_from(PEER));
    }

    /// The record a deferred origin writes is the one a given address writes.
    #[cfg(feature = "auth")]
    #[test]
    fn a_record_from_a_deferred_origin_names_the_client_address() {
        let caller = principal("u-1", Provenance::BearerToken);
        let _ = super::super::captured::take_contexts();
        super::super::record(
            super::super::Kind::AuthFailure,
            "token_invalid",
            &deferred_from(PEER).as_principal(Some(&caller)),
            "authenticate",
            Some("acme"),
        );
        super::super::record(
            super::super::Kind::AuthFailure,
            "token_invalid",
            &Origin::new("198.51.100.7".to_string(), Some(&caller)),
            "authenticate",
            Some("acme"),
        );
        let contexts = super::super::captured::take_contexts();
        assert_eq!(contexts.len(), 2, "{contexts:?}");
        assert_eq!(contexts[0], contexts[1]);
        assert_eq!(
            contexts[0],
            r#"peer_ip="198.51.100.7"; tenant="(default)"; requested_tenant="acme""#
        );
    }
}
