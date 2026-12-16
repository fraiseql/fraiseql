//! Which host a request names, and what the tenancy runtime answers an anonymous request
//! that names no tenant on it.

#![allow(clippy::unwrap_used)] // Reason: test code

use std::collections::HashSet;

use axum::http::{HeaderMap, HeaderValue};
use fraiseql_error::FraiseQLError;

use super::key::{DomainRegistry, TenantKeyResolver, normalise_bare_host, normalise_host};
use crate::server_config::{TenancyRuntimeConfig, UnmappedHost};

fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        let name: axum::http::HeaderName = name.parse().unwrap();
        map.insert(name, HeaderValue::from_str(value).unwrap());
    }
    map
}

fn registry(unmapped: UnmappedHost, default_hosts: &[&str]) -> DomainRegistry {
    let hosts = default_hosts.iter().map(|h| normalise_host(h).unwrap()).collect::<HashSet<_>>();
    let registry = DomainRegistry::with_default_hosts(unmapped, hosts);
    registry.register("acme.example.com", "acme").unwrap();
    registry
}

/// What an anonymous request with `pairs` resolves to under the runtime.
fn resolve(
    registry: &DomainRegistry,
    pairs: &[(&str, &str)],
) -> Result<Option<String>, FraiseQLError> {
    TenantKeyResolver::resolve(None, &headers(pairs), Some(registry), false, true)
}

fn misdirected(result: &Result<Option<String>, FraiseQLError>) -> bool {
    matches!(result, Err(FraiseQLError::Misdirected))
}

#[test]
fn a_host_is_compared_without_its_case_port_or_trailing_dot() {
    for host in [
        "api.example.com",
        "API.Example.COM",
        "api.example.com.",
        "api.example.com:443",
        "Api.Example.com.:8080",
    ] {
        assert_eq!(normalise_host(host).as_deref(), Some("api.example.com"), "{host}");
    }
}

#[test]
fn an_ipv6_literal_keeps_its_brackets_and_loses_its_port() {
    assert_eq!(normalise_host("[::1]").as_deref(), Some("[::1]"));
    assert_eq!(normalise_host("[2001:DB8::1]:8080").as_deref(), Some("[2001:db8::1]"));
}

#[test]
fn what_is_not_a_host_names_no_host() {
    for host in [
        "",
        ".",
        ":443",
        "a.example.com:",
        "a.example.com:x",
        "a.example.com:123456",
        "a:b:c",
        "::1",
        "[::1",
        "[::1]x",
        "[::1]:",
        "[]",
    ] {
        assert_eq!(normalise_host(host), None, "{host:?}");
    }
}

#[test]
fn a_configured_default_host_is_a_bare_host_name() {
    assert_eq!(normalise_bare_host("API.example.com.").as_deref(), Some("api.example.com"));
    for entry in [
        "api.example.com:443",
        "https://api.example.com",
        "api.example.com/x",
        "user@api.example.com",
        "api example.com",
        "",
    ] {
        assert_eq!(normalise_bare_host(entry), None, "{entry:?}");
    }
}

#[test]
fn a_malformed_default_host_refuses_the_config_naming_it() {
    let config = TenancyRuntimeConfig {
        enabled:       true,
        unmapped_host: UnmappedHost::Refuse,
        default_hosts: vec![
            "api.example.com".to_string(),
            "api.example.com:443".to_string(),
        ],
    };
    let error = config.normalised_default_hosts().unwrap_err();
    assert!(error.contains("\"api.example.com:443\""), "{error}");
    // And the server's own validation, which the boot runs, refuses it.
    let server = crate::server_config::ServerConfig {
        tenancy: crate::server_config::TenancyServerConfig {
            runtime: config,
            ..Default::default()
        },
        ..Default::default()
    };
    let error = server.validate().unwrap_err();
    assert!(error.contains("\"api.example.com:443\""), "{error}");
}

#[test]
fn the_default_is_to_refuse_an_unmapped_host() {
    let config: TenancyRuntimeConfig = toml::from_str("enabled = true").unwrap();
    assert_eq!(config.unmapped_host, UnmappedHost::Refuse);
    assert_eq!(config.default_hosts, Vec::<String>::new());
    assert!(misdirected(&resolve(&DomainRegistry::new(), &[("Host", "api.example.com")])));
}

#[test]
fn a_mapped_host_is_its_tenant_whatever_its_case_port_or_dot() {
    let registry = registry(UnmappedHost::Refuse, &[]);
    for host in ["acme.example.com", "ACME.example.com.:443"] {
        assert_eq!(
            resolve(&registry, &[("Host", host)]).unwrap().as_deref(),
            Some("acme"),
            "{host}"
        );
    }
}

#[test]
fn an_unmapped_host_is_misdirected() {
    let registry = registry(UnmappedHost::Refuse, &["api.example.com"]);
    assert!(misdirected(&resolve(&registry, &[("Host", "gone.example.com")])));
    assert!(misdirected(&resolve(&registry, &[("Host", "a:b:c")])));
}

#[test]
fn no_host_at_all_is_misdirected() {
    let registry = registry(UnmappedHost::Refuse, &["api.example.com"]);
    assert!(misdirected(&resolve(&registry, &[])));
}

#[test]
fn a_default_host_is_the_default_tenants() {
    let registry = registry(UnmappedHost::Refuse, &["api.example.com"]);
    for host in ["api.example.com", "API.example.com.:443"] {
        assert_eq!(resolve(&registry, &[("Host", host)]).unwrap(), None, "{host}");
    }
}

#[test]
fn the_default_policy_serves_an_unmapped_host_from_the_default_tenant() {
    let registry = registry(UnmappedHost::Default, &[]);
    assert_eq!(resolve(&registry, &[("Host", "gone.example.com")]).unwrap(), None);
    assert_eq!(resolve(&registry, &[]).unwrap(), None);
}

/// An `X-Tenant-ID` is a hint, resolved as before whatever the host: the registry, not the
/// host rule, decides whether its tenant exists.
#[test]
fn an_anonymous_tenant_header_on_an_unmapped_host_keeps_its_handling() {
    let registry = registry(UnmappedHost::Refuse, &[]);
    let resolved = resolve(&registry, &[("X-Tenant-ID", "acme"), ("Host", "gone.example.com")]);
    assert_eq!(resolved.unwrap().as_deref(), Some("acme"));
}

/// Without the runtime there is no default tenant to protect: the rule is not applied.
#[test]
fn without_the_runtime_an_unmapped_host_is_not_refused() {
    let registry = registry(UnmappedHost::Refuse, &[]);
    let resolved = TenantKeyResolver::resolve(
        None,
        &headers(&[("Host", "gone.example.com")]),
        Some(&registry),
        false,
        false,
    );
    assert_eq!(resolved.unwrap(), None);
}

/// An authenticated request is served its token's tenant; the host rule is for anonymous
/// requests only.
#[test]
fn an_authenticated_request_is_not_held_to_the_host_rule() {
    let registry = registry(UnmappedHost::Refuse, &[]);
    let ctx = fraiseql_core::security::SecurityContext {
        user_id:          fraiseql_core::types::UserId::new("u-1"),
        roles:            vec![],
        tenant_id:        None,
        scopes:           vec![],
        attributes:       std::collections::HashMap::new(),
        request_id:       "req-1".to_string(),
        ip_address:       None,
        authenticated_at: fraiseql_core::fraiseql_time::Timestamp::now(),
        expires_at:       fraiseql_core::fraiseql_time::Timestamp::now(),
        issuer:           None,
        audience:         None,
        email:            None,
        display_name:     None,
    };
    let resolved =
        TenantKeyResolver::resolve(Some(&ctx), &headers(&[]), Some(&registry), false, true);
    assert_eq!(resolved.unwrap(), None);
}

/// A domain is the same domain whatever its case or dot: registering it again replaces
/// its mapping, as registering an identical spelling always has.
#[test]
fn registering_a_domain_in_another_spelling_replaces_its_mapping() {
    let registry = DomainRegistry::new();
    assert_eq!(registry.register("acme.com", "first").as_deref(), Some("acme.com"));
    assert_eq!(registry.register("Acme.com.", "second").as_deref(), Some("acme.com"));
    assert_eq!(registry.domains(), vec![("acme.com".to_string(), "second".to_string())]);
    assert_eq!(registry.lookup("ACME.COM:8443").as_deref(), Some("second"));
    assert!(registry.remove("acme.COM."));
    assert!(registry.is_empty());
}

#[test]
fn a_domain_that_is_not_a_host_name_is_not_registered() {
    let registry = DomainRegistry::new();
    assert_eq!(registry.register("a:b:c", "acme"), None);
    assert!(registry.is_empty());
}

/// The JSON log events `emit` writes.
fn log_events(emit: impl FnOnce()) -> Vec<serde_json::Value> {
    use std::sync::{Arc, Mutex};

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
    fraiseql_test_support::tracing_capture::with_default(subscriber, emit);
    let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    log.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn the_policy_and_its_default_hosts_are_reported_at_boot() {
    let events = log_events(|| {
        registry(UnmappedHost::Refuse, &["B.example.com", "a.example.com."]).report_policy();
    });
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["level"], "INFO");
    assert_eq!(events[0]["fields"]["unmapped_host"], "Refuse");
    assert_eq!(events[0]["fields"]["default_hosts"], r#"["a.example.com", "b.example.com"]"#);
}

#[test]
fn refusing_with_no_default_host_is_warned_at_boot() {
    let events = log_events(|| registry(UnmappedHost::Refuse, &[]).report_policy());
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1]["level"], "WARN");
    let message = events[1]["fields"]["message"].as_str().unwrap();
    assert!(message.contains("default_hosts is empty"), "{message}");
    // Serving unmapped hosts from the default tenant needs no default host.
    let events = log_events(|| registry(UnmappedHost::Default, &[]).report_policy());
    assert_eq!(events.len(), 1, "{events:?}");
}
