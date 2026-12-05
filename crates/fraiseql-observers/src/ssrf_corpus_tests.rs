use fraiseql_guard::net::vectors::{
    MUST_ALLOW, MUST_ALLOW_HOSTS, MUST_BLOCK, MUST_BLOCK_HOSTS, url_host,
};

use super::validate_outbound_url;
use crate::ssrf_test_env::with_ssrf_env_cleared;

// These went through a local `engaged()` helper that cleared
// `FRAISEQL_OBSERVERS_ALLOW_INSECURE` and friends with `temp_env`. That was the
// right mechanism once, and stopped being it: the bypass decision now comes from
// the injectable `insecure_guard::test_override`, which env does not reach. So
// `engaged()` took no lock, and the `queue`/`actions` tests that pin the bypass
// ON with `force(true)` ran straight through it — under `--all-features`, these
// rejection assertions saw the bypass active and failed (#1165).
//
// `with_ssrf_env_cleared` is the one way to call a guard from a test: it pins the
// decision OFF and holds the same lock every other pin takes.

#[test]
fn refuses_every_blocked_address_in_the_corpus() {
    with_ssrf_env_cleared(|| {
        for (addr, why) in MUST_BLOCK {
            let url = format!("https://{}/hook", url_host(addr));
            assert!(validate_outbound_url(&url).is_err(), "must refuse {addr} ({why})");
        }
    });
}

#[test]
fn refuses_every_blocked_host_in_the_corpus() {
    with_ssrf_env_cleared(|| {
        for (host, why) in MUST_BLOCK_HOSTS {
            let url = format!("https://{host}/hook");
            assert!(validate_outbound_url(&url).is_err(), "must refuse {host} ({why})");
        }
    });
}

#[test]
fn permits_every_allowed_address_in_the_corpus() {
    // Green throughout, in both directions — a pinned-ON bypass permits
    // everything, so this one could never have caught the race. It earns its
    // place only now that the pin is OFF: it is what stops the guard from
    // refusing traffic it must carry.
    with_ssrf_env_cleared(|| {
        for addr in MUST_ALLOW {
            let url = format!("https://{}/hook", url_host(addr));
            assert!(validate_outbound_url(&url).is_ok(), "must permit {addr}");
        }
        // The hostname counterweight (#1280): MUST_ALLOW is all IP literals.
        for host in MUST_ALLOW_HOSTS {
            let url = format!("https://{host}/hook");
            assert!(validate_outbound_url(&url).is_ok(), "must permit {host}");
        }
    });
}
