#![allow(clippy::unwrap_used)] // Reason: test code, panics acceptable
//! `fraiseql doctor --server` through the real binary: the tenants a running server holds,
//! read from its admin API, each reported with the check that refused it.
//!
//! **Execution engine:** none · **Infrastructure:** none · **Parallelism:** safe

use std::{
    io::{Read, Write},
    process::Command,
    sync::mpsc,
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Answer one request at a local address with `body`; the request's text arrives on the
/// receiver.
fn serve_once(body: String) -> (String, mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0_u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = sent.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (url, received)
}

#[test]
fn doctor_reports_each_tenant_the_server_holds_with_its_reason() {
    let held = json!({
        "tenants": ["acme"],
        "count": 1,
        "held": [{ "key": "acme", "reason": "its stored quota does not verify",
                   "retried": false, "since_unix_secs": 1_700_000_000_u64 }],
    });
    let (url, request) = serve_once(held.to_string());
    let dir = TempDir::new().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_fraiseql-cli"))
        .args([
            "doctor",
            "--json",
            "--server",
            &url,
            "--admin-token",
            "ro-token",
        ])
        .env_remove("DATABASE_URL")
        .current_dir(dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let checks: Value = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    let held_checks: Vec<&Value> = checks
        .as_array()
        .map_or_default(|checks| checks.iter().filter(|c| c["name"] == "Held tenants").collect());
    assert_eq!(
        held_checks.len(),
        1,
        "one check per held tenant: {stdout} {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(held_checks[0]["status"], "fail", "{stdout}");
    let detail = held_checks[0]["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("acme"), "{stdout}");
    assert!(detail.contains("its stored quota does not verify"), "{stdout}");
    let request = request.recv_timeout(Duration::from_secs(5)).unwrap_or_default();
    assert!(
        request.to_ascii_lowercase().contains("authorization: bearer ro-token"),
        "{request}"
    );
    assert_eq!(out.status.code(), Some(1), "a held tenant a check refused fails the run");
}
