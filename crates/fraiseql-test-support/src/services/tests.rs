#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use super::{host_port, normalize, postgres, redis};

/// The port the unreachable-URL tests probe: port 0, which no socket listens on, because
/// binding it binds an ephemeral port instead. A connection to it is refused on every run,
/// whatever other tests bind meanwhile. A port bound and released is not: the next ephemeral
/// bind anywhere may take it.
const fn unreachable_port() -> u16 {
    0
}

/// Runs `postgres()` or `redis()` in a child with `env` applied, and what it found: the URL,
/// or `none`. In a child, because these tests set the variable the getter reads, and this
/// process's other tests read it too: a value set here could be what a sibling reads.
fn found_by(child: &str, env: &[(&str, Option<&str>)]) -> String {
    let (ok, out) = super::require_tests::in_child(&format!("services::tests::{child}"), env);
    assert!(ok, "the child failed:\n{out}");
    let found = out.split_whitespace().find_map(|word| word.strip_prefix("found="));
    assert!(found.is_some(), "the child printed no `found=`:\n{out}");
    found.unwrap().to_owned()
}

#[allow(clippy::print_stdout)] // Reason: the child's answer is read by its parent from stdout
fn report(found: Option<&super::Service>) {
    println!("found={}", found.map_or("none", super::Service::url));
}

#[test]
#[ignore = "run by the tests below, in a child with the environment they set"]
fn child_postgres_found() {
    report(super::require_tests::block_on(postgres()).as_ref());
}

#[test]
#[ignore = "run by the tests below, in a child with the environment they set"]
fn child_redis_found() {
    report(super::require_tests::block_on(redis()).as_ref());
}

/// #879: "available" must mean *reachable*, not merely *configured*. A
/// `DATABASE_URL` pointing at a closed port must read as no-database so the
/// documented skip path skips instead of hard-failing in test setup. The skip path is the
/// one a run that binds no database takes, so the switch saying it binds one is unset.
#[test]
fn postgres_with_unreachable_url_reads_as_unavailable() {
    let url = format!("postgresql://u:p@127.0.0.1:{}/db", unreachable_port());
    let found = found_by(
        "child_postgres_found",
        &[
            ("DATABASE_URL", Some(url.as_str())),
            (crate::db::REQUIRE_POSTGRES_ENV, None),
        ],
    );
    assert_eq!(found, "none", "postgres() returned Some for an unreachable DATABASE_URL");
}

/// The positive direction: a URL whose host:port accepts TCP connections is
/// returned as-is (the probe checks reachability, not protocol).
#[test]
fn postgres_with_reachable_url_is_returned() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("postgresql://u:p@{}/db", listener.local_addr().unwrap());
    let found = found_by("child_postgres_found", &[("DATABASE_URL", Some(url.as_str()))]);
    assert_eq!(found, url, "a reachable DATABASE_URL must resolve to itself");
}

/// The siblings share the policy: an unreachable `REDIS_URL` also skips, in a run that
/// does not say it binds Redis.
#[test]
fn redis_with_unreachable_url_reads_as_unavailable() {
    let url = format!("redis://127.0.0.1:{}", unreachable_port());
    let found = found_by(
        "child_redis_found",
        &[
            ("REDIS_URL", Some(url.as_str())),
            (super::REQUIRE_REDIS_ENV, None),
        ],
    );
    assert_eq!(found, "none", "redis() returned Some for an unreachable REDIS_URL");
}

#[test]
fn host_port_explicit_port() {
    assert_eq!(
        host_port("postgresql://u:p@db.example:5433/test_fraiseql"),
        Ok(("db.example".to_string(), 5433))
    );
}

#[test]
fn host_port_scheme_defaults() {
    assert_eq!(host_port("postgres://u@h/db"), Ok(("h".to_string(), 5432)));
    assert_eq!(host_port("redis://h"), Ok(("h".to_string(), 6379)));
    assert_eq!(host_port("nats://h"), Ok(("h".to_string(), 4222)));
    assert_eq!(host_port("http://minio"), Ok(("minio".to_string(), 80)));
    assert_eq!(host_port("https://gcs"), Ok(("gcs".to_string(), 443)));
}

#[test]
fn host_port_ipv6_literal() {
    assert_eq!(host_port("postgresql://u:p@[::1]:5433/db"), Ok(("::1".to_string(), 5433)));
    assert_eq!(host_port("redis://[::1]"), Ok(("::1".to_string(), 6379)));
}

#[test]
fn host_port_query_only_url() {
    assert_eq!(
        host_port("http://azurite:10000/devstoreaccount1?sslmode=disable"),
        Ok(("azurite".to_string(), 10000))
    );
}

#[test]
fn host_port_rejects_unparseable() {
    assert!(host_port("not-a-url").is_err(), "URL without scheme must be an error");
    assert!(host_port("postgresql://u:p@:5432/db").is_err(), "empty host must be an error");
    assert!(host_port("postgresql://h:notaport/db").is_err(), "bad port must be an error");
    assert!(
        host_port("weird://h/db").is_err(),
        "unknown scheme without port must be an error"
    );
}

#[test]
fn normalize_drops_empty() {
    assert_eq!(normalize(Some(String::new())), None);
}

#[test]
fn normalize_drops_whitespace_only() {
    assert_eq!(normalize(Some("   \t ".to_string())), None);
}

#[test]
fn normalize_keeps_real_value() {
    assert_eq!(
        normalize(Some("postgresql://x".to_string())),
        Some("postgresql://x".to_string())
    );
}

#[test]
fn normalize_passes_through_none() {
    assert_eq!(normalize(None), None);
}

#[path = "unreachable_port_tests.rs"]
mod unreachable_port;
