//! Arrow Flight signs its session tokens with `FLIGHT_SESSION_SECRET`. Without a
//! non-empty one it could open no session, so it is not started: the server serves on
//! without it, `/health` reports it not started, its port accepts nothing, and the log
//! names the variable and how to make one.
//!
//! Every server this binary boots reads the variable, so it is set (or unset) in a child
//! process only: this test binary, run again for the one ignored test below.

#![allow(clippy::unwrap_used, clippy::print_stdout, clippy::print_stderr)] // Reason: test code; the parent reads the child's output

/// Set in the child's environment only, naming the case it runs.
const CHILD_CASE: &str = "FRAISEQL_TEST_FLIGHT_SECRET_CASE";

fn boot_in_a_child(case: &str, secret: Option<&str>) {
    // The child's path as libtest names it: this module's, without the crate.
    let module = module_path!().split_once("::").unwrap().1;
    let child = format!("{module}::flight_without_a_secret_child");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            child.as_str(),
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_CASE, case);
    match secret {
        Some(value) => command.env("FLIGHT_SESSION_SECRET", value),
        None => command.env_remove("FLIGHT_SESSION_SECRET"),
    };
    let out = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{case}: the child run failed:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains("test result: ok. 1 passed")
            && stdout.contains(&format!("flight not started: {case}")),
        "{case}: the child checked nothing, so this proves nothing:\n{stdout}\n{stderr}"
    );
    let log = format!("{stdout}{stderr}");
    assert!(
        log.contains("FLIGHT_SESSION_SECRET") && log.contains("openssl rand"),
        "{case}: the log names the variable and how to make one:\n{log}"
    );
}

#[test]
fn flight_is_not_started_with_an_empty_session_secret() {
    boot_in_a_child("empty", Some(""));
}

#[test]
fn flight_is_not_started_without_a_session_secret() {
    boot_in_a_child("unset", None);
}

/// The boot the tests above run in a child process. Ignored: run alone, without the
/// case set, it has nothing to check and says so.
#[tokio::test]
#[ignore = "run by the flight session secret tests, in a child process"]
async fn flight_without_a_secret_child() {
    use std::{sync::Arc, time::Duration};

    use fraiseql_core::schema::CompiledSchema;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{Server, server_config::ServerConfig};

    let Ok(case) = std::env::var(CHILD_CASE) else {
        eprintln!("SKIP: run by its parent test, with {CHILD_CASE} set");
        return;
    };
    let _ = tracing_subscriber::fmt().with_writer(std::io::stderr).try_init();
    // A port no socket holds now: the one Flight would bind. Freed before the boot, so a
    // Flight that starts binds it.
    let flight_addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        flight_bind_addr: flight_addr,
        ..ServerConfig::default()
    };
    let server = Box::pin(Server::new(
        config,
        CompiledSchema::new(),
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .unwrap();
    let starting = server.starting_message();
    assert!(
        !starting.contains("Arrow Flight"),
        "{case}: the start line claims Flight: {starting}"
    );
    let starts = Arc::clone(&server.capability_starts);
    let bound = Arc::clone(&server.flight_bound_addr);
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_with_shutdown(async {
        let _ = stopped.await;
    }));
    // The start is recorded once Flight's capability has run, bound or not.
    let recorded = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(started) = starts.started("arrow_flight") {
                return started;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Flight's start is recorded");

    assert!(!recorded, "{case}: Flight is reported not started");
    assert_eq!(bound.get(), None, "{case}: Flight bound nothing");
    assert!(
        tokio::net::TcpStream::connect(flight_addr).await.is_err(),
        "{case}: the Flight port accepts nothing"
    );
    let _ = stop.send(());
    serving.await.unwrap().unwrap();
    println!("flight not started: {case}");
}
