use super::*;
use crate::ssrf_test_env::with_ssrf_env_cleared;

// Coverage retained when the drifted `dispatch.rs` copy was deleted and the
// webhook dispatch path converged onto this canonical guard.
//
// Every rejection assertion goes through `with_ssrf_env_cleared`: the guard
// reads `FRAISEQL_OBSERVERS_ALLOW_INSECURE` from the process environment on
// every call, and other test modules set it inside `temp_env` closures that
// run concurrently with this binary — a bare call can observe the bypass
// active and watch its rejection assertion fail (see `ssrf_test_env`).

/// A password no refusal may show.
const PASSWORD: &str = "pw-OUTBOUND-SENTINEL";

#[test]
fn a_refused_url_is_named_by_its_host_never_its_user_info() {
    with_ssrf_env_cleared(|| {
        for (url, shown) in [
            // Unparseable: nothing of it is shown.
            (format!("http://app:{PASSWORD}@exa mple.com/hook"), None),
            // Parsed, with no host.
            (format!("data:app:{PASSWORD}@x"), None),
            // A refused host.
            (
                format!("https://app:{PASSWORD}@10.0.0.1:8443/hook?k={PASSWORD}"),
                Some("10.0.0.1"),
            ),
        ] {
            let message = validate_outbound_url(&url).unwrap_err().to_string();
            assert!(!message.contains(PASSWORD), "{message}");
            if let Some(host) = shown {
                assert!(message.contains(host), "{message}");
            }
        }
    });
}

#[test]
fn rejects_localhost_dot_prefix_alias() {
    with_ssrf_env_cleared(|| {
        // `localhost.evil.com` and similar `localhost.` prefix aliases must
        // be rejected — this check existed only in the deleted dispatch.rs
        // copy.
        let result = validate_outbound_url("https://localhost.evil.com/hook");
        assert!(
            result.is_err(),
            "localhost.evil.com must be rejected as a loopback alias: {result:?}"
        );
    });
}

#[test]
fn rejects_localhost_suffix_and_bare() {
    with_ssrf_env_cleared(|| {
        assert!(validate_outbound_url("https://localhost/hook").is_err());
        assert!(validate_outbound_url("https://api.localhost/hook").is_err());
    });
}

#[test]
fn rejects_zero_network_range() {
    with_ssrf_env_cleared(|| {
        // 0.0.0.0/8 "this network" — the dispatch.rs copy blocked the whole
        // /8 via `o[0] == 0`; the canonical guard previously only blocked
        // the exact 0.0.0.0 address.
        assert!(validate_outbound_url("https://0.0.0.0/hook").is_err());
        assert!(
            validate_outbound_url("https://0.1.2.3/hook").is_err(),
            "0.0.0.0/8 range must be blocked, not just the unspecified address"
        );
    });
}

#[test]
fn allows_public_host_and_ip() {
    assert!(validate_outbound_url("https://api.example.com/hook").is_ok());
    assert!(validate_outbound_url("https://8.8.8.8/hook").is_ok());
}

/// The dispatch-time check every webhook and Slack send runs, through the shared
/// resolve-and-check (#1360): blocked literals, mapped-private literals and the
/// loopback and metadata aliases are refused; an allowed literal passes without DNS.
#[test]
fn the_dispatch_time_check_refuses_a_blocked_destination() {
    with_ssrf_env_cleared(|| {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for url in [
            "https://127.0.0.1/hook",
            "https://[::ffff:10.0.0.1]/hook",
            "https://localhost.evil.com/hook",
            "http://metadata.google.internal/",
        ] {
            assert!(rt.block_on(dns_resolve_and_check(url)).is_err(), "must refuse {url}");
        }
        rt.block_on(dns_resolve_and_check("https://8.8.8.8/hook"))
            .expect("an allowed literal passes without a lookup");
    });
}

#[test]
fn rejects_private_and_loopback_ips() {
    with_ssrf_env_cleared(|| {
        assert!(validate_outbound_url("https://127.0.0.1/hook").is_err());
        assert!(validate_outbound_url("https://10.0.0.1/hook").is_err());
        assert!(validate_outbound_url("https://192.168.1.1/hook").is_err());
        assert!(validate_outbound_url("https://169.254.169.254/hook").is_err());
        assert!(validate_outbound_url("https://[::1]/hook").is_err());
    });
}
