use std::net::IpAddr;

use fraiseql_guard::net::vectors::{
    MUST_ALLOW, MUST_ALLOW_HOSTS, MUST_BLOCK, MUST_BLOCK_HOSTS, url_host,
};

use super::{is_ssrf_blocked_ip, validate_subgraph_url};

#[test]
fn refuses_every_blocked_corpus_entry() {
    for (addr, why) in MUST_BLOCK {
        let ip: IpAddr = addr.parse().expect("corpus entry parses");
        assert!(is_ssrf_blocked_ip(&ip), "must refuse {addr} ({why})");
    }
}

#[test]
fn permits_every_allowed_corpus_entry() {
    for addr in MUST_ALLOW {
        let ip: IpAddr = addr.parse().expect("corpus entry parses");
        assert!(!is_ssrf_blocked_ip(&ip), "must permit {addr}");
    }
}

// `is_ssrf_blocked_ip` takes an `IpAddr`, so no HOSTNAME can reach it and the
// two tests above cannot answer for the hostname half at all.
// `validate_subgraph_url` is this crate's URL entry point — and the one a
// caller may use as its whole SSRF control — so the corpus
// is pointed there too. It needs no network: the host rule runs before any
// lookup, and `dns_resolve_and_check` is a separate function.

#[test]
fn the_url_guard_refuses_every_blocked_corpus_entry() {
    for (addr, why) in MUST_BLOCK {
        let url = format!("https://{}/graphql", url_host(addr));
        assert!(validate_subgraph_url(&url).is_err(), "must refuse {addr} ({why})");
    }
    for (host, why) in MUST_BLOCK_HOSTS {
        let url = format!("https://{host}/graphql");
        assert!(validate_subgraph_url(&url).is_err(), "must refuse {host} ({why})");
    }
}

#[test]
fn the_url_guard_permits_every_allowed_corpus_entry() {
    for addr in MUST_ALLOW {
        let url = format!("https://{}/graphql", url_host(addr));
        assert!(validate_subgraph_url(&url).is_ok(), "must permit {addr}");
    }
    for host in MUST_ALLOW_HOSTS {
        let url = format!("https://{host}/graphql");
        assert!(validate_subgraph_url(&url).is_ok(), "must permit {host}");
    }
}
