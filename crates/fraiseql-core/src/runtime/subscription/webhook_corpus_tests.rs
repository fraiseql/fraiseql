use fraiseql_guard::net::vectors::{
    MUST_ALLOW, MUST_ALLOW_HOSTS, MUST_BLOCK, MUST_BLOCK_HOSTS, url_host,
};

use super::validate_webhook_url;

#[test]
fn refuses_every_blocked_corpus_entry() {
    for (addr, why) in MUST_BLOCK {
        let url = format!("https://{}/hook", url_host(addr));
        assert!(validate_webhook_url(&url).is_err(), "must refuse {addr} ({why})");
    }
    for (host, why) in MUST_BLOCK_HOSTS {
        let url = format!("https://{host}/hook");
        assert!(validate_webhook_url(&url).is_err(), "must refuse {host} ({why})");
    }
}

#[test]
fn permits_every_allowed_corpus_entry() {
    for addr in MUST_ALLOW {
        let url = format!("https://{}/hook", url_host(addr));
        assert!(validate_webhook_url(&url).is_ok(), "must permit {addr}");
    }
    // The hostname counterweight (#1280): without it, refusing every name
    // passes this test.
    for host in MUST_ALLOW_HOSTS {
        let url = format!("https://{host}/hook");
        assert!(validate_webhook_url(&url).is_ok(), "must permit {host}");
    }
}
