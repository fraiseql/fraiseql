//! The `FRAISEQL_TEST_REQUIRE_<SERVICE>` switches: where one is set, the run binds that
//! service, so its getter fails instead of returning `None`, and a test that would have
//! skipped fails rather than reading as a pass.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

/// Runs one of this module's `#[ignore]`d probes in a child process with `env` applied
/// (`None` removes the variable). A child is how the real getter meets a real
/// environment: this process cannot change its own without racing its other tests.
pub(super) fn in_child(name: &str, env: &[(&str, Option<&str>)]) -> (bool, String) {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        name,
        "--ignored",
        "--test-threads=1",
        "--nocapture",
    ]);
    for (key, value) in env {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    let out = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

pub(super) fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
#[ignore = "a probe: run by the tests below, in a child with the environment they set"]
fn probe_redis() {
    let _ = block_on(super::redis());
}

/// Nothing listens on port 1.
const UNREACHABLE_REDIS: &str = "redis://127.0.0.1:1";
const REDIS: &str = "services::require_tests::probe_redis";

#[test]
fn redis_fails_where_redis_is_required_and_unset() {
    let (ok, out) = in_child(REDIS, &[("REDIS_URL", None), (super::REQUIRE_REDIS_ENV, Some("1"))]);
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(
        out.contains("REDIS_URL is not set or unreachable, but FRAISEQL_TEST_REQUIRE_REDIS"),
        "{out}"
    );
}

#[test]
fn redis_fails_where_redis_is_required_and_unreachable() {
    let (ok, out) = in_child(
        REDIS,
        &[
            ("REDIS_URL", Some(UNREACHABLE_REDIS)),
            (super::REQUIRE_REDIS_ENV, Some("1")),
        ],
    );
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(out.contains("but FRAISEQL_TEST_REQUIRE_REDIS is set"), "{out}");
}

/// Without the switch a run with no Redis still skips: a developer's checkout is not a
/// leg that promised one.
#[test]
fn redis_still_skips_where_redis_is_not_required() {
    for url in [None, Some(UNREACHABLE_REDIS)] {
        let (ok, out) = in_child(REDIS, &[("REDIS_URL", url), (super::REQUIRE_REDIS_ENV, None)]);
        assert!(ok, "REDIS_URL={url:?} failed without the switch:\n{out}");
    }
}

#[test]
#[ignore = "a probe: run by the tests below, in a child with the environment they set"]
fn probe_minio() {
    let _ = block_on(super::minio());
}

/// Nothing listens on port 1.
const UNREACHABLE_S3: &str = "http://127.0.0.1:1";
const MINIO: &str = "services::require_tests::probe_minio";

#[test]
fn minio_fails_where_s3_is_required_and_unset() {
    let (ok, out) =
        in_child(MINIO, &[("MINIO_ENDPOINT", None), (super::REQUIRE_S3_ENV, Some("1"))]);
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(
        out.contains("MINIO_ENDPOINT is not set or unreachable, but FRAISEQL_TEST_REQUIRE_S3"),
        "{out}"
    );
}

#[test]
fn minio_fails_where_s3_is_required_and_unreachable() {
    let (ok, out) = in_child(
        MINIO,
        &[
            ("MINIO_ENDPOINT", Some(UNREACHABLE_S3)),
            (super::REQUIRE_S3_ENV, Some("1")),
        ],
    );
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(out.contains("but FRAISEQL_TEST_REQUIRE_S3 is set"), "{out}");
}

/// Without the switch a run with no S3 still skips.
#[test]
fn minio_still_skips_where_s3_is_not_required() {
    for url in [None, Some(UNREACHABLE_S3)] {
        let (ok, out) = in_child(MINIO, &[("MINIO_ENDPOINT", url), (super::REQUIRE_S3_ENV, None)]);
        assert!(ok, "MINIO_ENDPOINT={url:?} failed without the switch:\n{out}");
    }
}

#[test]
#[ignore = "a probe: run by the tests below, in a child with the environment they set"]
fn probe_tls_postgres() {
    let _ = super::tls_postgres();
}

/// Nothing listens on port 1.
const UNREACHABLE_PG: &str = "postgresql://fraiseql@127.0.0.1:1/none";
const TLS_PG: &str = "services::require_tests::probe_tls_postgres";

#[test]
fn tls_postgres_fails_where_the_rig_is_required_and_unset() {
    let (ok, out) = in_child(
        TLS_PG,
        &[
            ("TLS_DATABASE_URL", None),
            ("TLS_TEST_CA_CERT", None),
            (super::REQUIRE_TLS_POSTGRES_ENV, Some("1")),
        ],
    );
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(
        out.contains(
            "TLS_DATABASE_URL is not set or unreachable, but FRAISEQL_TEST_REQUIRE_TLS_POSTGRES"
        ),
        "{out}"
    );
}

#[test]
fn tls_postgres_fails_where_the_rig_is_required_and_unreachable() {
    let (ok, out) = in_child(
        TLS_PG,
        &[
            ("TLS_DATABASE_URL", Some(UNREACHABLE_PG)),
            ("TLS_TEST_CA_CERT", Some("/nonexistent/ca.crt")),
            (super::REQUIRE_TLS_POSTGRES_ENV, Some("1")),
        ],
    );
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(out.contains("but FRAISEQL_TEST_REQUIRE_TLS_POSTGRES is set"), "{out}");
}

/// Without the switch a run with no rig still skips; a half-configured rig fails either way.
#[test]
fn tls_postgres_skips_unless_required_and_refuses_half_a_rig() {
    for (url, ca) in [
        (None, None),
        (Some(UNREACHABLE_PG), Some("/nonexistent/ca.crt")),
    ] {
        let (ok, out) = in_child(
            TLS_PG,
            &[
                ("TLS_DATABASE_URL", url),
                ("TLS_TEST_CA_CERT", ca),
                (super::REQUIRE_TLS_POSTGRES_ENV, None),
            ],
        );
        assert!(ok, "TLS_DATABASE_URL={url:?} failed without the switch:\n{out}");
    }
    let (ok, out) = in_child(
        TLS_PG,
        &[
            ("TLS_DATABASE_URL", Some(UNREACHABLE_PG)),
            ("TLS_TEST_CA_CERT", None),
            (super::REQUIRE_TLS_POSTGRES_ENV, None),
        ],
    );
    assert!(!ok, "a half-configured rig returned:\n{out}");
    assert!(out.contains("the TLS rig is half-configured"), "{out}");
}

#[test]
#[ignore = "a probe: run by the tests below, in a child with the environment they set"]
fn probe_federation() {
    let _ = super::federation();
}

const FEDERATION: &str = "services::require_tests::probe_federation";
const UNREACHABLE_GQL: &str = "http://127.0.0.1:1/graphql";
const FEDERATION_VARS: [&str; 4] = [
    "FEDERATION_ROUTER_URL",
    "FEDERATION_USERS_URL",
    "FEDERATION_ORDERS_URL",
    "FEDERATION_PRODUCTS_URL",
];

/// `in_child` with the four stack variables set to `url` (or removed) and the switch as
/// `require` says; `half` leaves the last one unset.
fn probe_stack(url: Option<&str>, require: bool, half: bool) -> (bool, String) {
    let mut env: Vec<(&str, Option<&str>)> =
        FEDERATION_VARS.iter().map(|name| (*name, url)).collect();
    if half {
        env[3].1 = None;
    }
    env.push((super::REQUIRE_FEDERATION_ENV, require.then_some("1")));
    in_child(FEDERATION, &env)
}

#[test]
fn federation_fails_where_the_stack_is_required_and_unset() {
    let (ok, out) = probe_stack(None, true, false);
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(
        out.contains(
            "the federation stack (FEDERATION_*_URL) is not set or unreachable, but \
             FRAISEQL_TEST_REQUIRE_FEDERATION"
        ),
        "{out}"
    );
}

#[test]
fn federation_fails_where_the_stack_is_required_and_unreachable() {
    let (ok, out) = probe_stack(Some(UNREACHABLE_GQL), true, false);
    assert!(!ok, "the child returned instead of failing:\n{out}");
    assert!(out.contains("but FRAISEQL_TEST_REQUIRE_FEDERATION is set"), "{out}");
}

/// Without the switch a run with no stack still skips; a half-described one fails either way.
#[test]
fn federation_skips_unless_required_and_refuses_half_a_stack() {
    for url in [None, Some(UNREACHABLE_GQL)] {
        let (ok, out) = probe_stack(url, false, false);
        assert!(ok, "FEDERATION_*_URL={url:?} failed without the switch:\n{out}");
    }
    let (ok, out) = probe_stack(Some(UNREACHABLE_GQL), false, true);
    assert!(!ok, "a half-described stack returned:\n{out}");
    assert!(out.contains("the federation stack is half-configured"), "{out}");
    assert!(out.contains("FEDERATION_PRODUCTS_URL is unset"), "{out}");
}
