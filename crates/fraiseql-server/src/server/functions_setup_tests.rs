//! What `prepare_functions_runtime` resolves from the deployment: where modules load from,
//! and the hosts guests may call.

#![allow(clippy::unwrap_used)] // Reason: test code

/// The boot resolves `[egress]` once and hands it to the hooks every function and source
/// connector host is built from.
#[cfg(feature = "functions-runtime")]
#[tokio::test]
#[allow(clippy::future_not_send)] // Reason: `temp_env`'s lock guard is not `Send`.
async fn the_functions_runtime_carries_the_egress_list() {
    // Booting reads the functions directories from the environment, which a sibling
    // test sets inside a `temp_env` window: hold its lock with them unset.
    let unset = fraiseql_functions::modules::dirs::DIR_ENV_VARS.map(|var| (var, None::<&str>));
    Box::pin(temp_env::async_with_vars(unset, async {
        use std::sync::Arc;

        use fraiseql_core::schema::CompiledSchema;
        use fraiseql_test_utils::failing_adapter::FailingAdapter;

        use crate::{
            Server,
            server_config::{EgressConfig, ServerConfig},
        };

        let modules = tempfile::tempdir().unwrap();
        std::fs::write(modules.path().join("onOrder.wasm"), b"\0asm\x01\0\0\0").unwrap();
        let functions: crate::schema::loader::FunctionsConfig =
            serde_json::from_value(serde_json::json!({
                "module_dir": modules.path(),
                "definitions": [
                    { "name": "onOrder", "trigger": "after:mutation:Order", "runtime": "Wasm" }
                ]
            }))
            .unwrap();
        let config = ServerConfig {
            cors_enabled: false,
            egress: EgressConfig {
                allowed_domains: vec!["api.example.com".to_owned()],
            },
            ..ServerConfig::default()
        };
        let mut server = Box::pin(Server::new(
            config,
            crate::Artifact {
                schema:    CompiledSchema::new(),
                functions: Some(functions),
            },
            Arc::new(FailingAdapter::new()),
            None,
        ))
        .await
        .unwrap();

        server.prepare_functions_runtime().await.unwrap();

        let hooks = server.functions_hooks.as_ref().expect("the runtime was prepared");
        assert_eq!(&*hooks.egress, ["api.example.com".to_owned()]);
    }))
    .await;
}

/// #1989: a function's `run_as` presenting an enriched field the served schema never reads
/// is refused before any module loads.
#[cfg(feature = "functions-runtime")]
#[tokio::test]
async fn the_functions_runtime_refuses_an_unproduced_static_enriched_field() {
    use std::sync::Arc;

    use fraiseql_core::schema::CompiledSchema;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{Server, server_config::ServerConfig};

    let functions: crate::schema::loader::FunctionsConfig =
        serde_json::from_value(serde_json::json!({
            "module_dir": "functions",
            "definitions": [{
                "name": "expireSessions", "trigger": "cron:*/5 * * * *", "runtime": "Deno",
                "run_as": { "roles": ["maintenance"], "static_enriched": { "agent_role": "manager" } }
            }]
        }))
        .unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let mut server = Box::pin(Server::new(
        config,
        crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions),
        },
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .unwrap();

    let error = server.prepare_functions_runtime().await.expect_err("refused").to_string();
    assert!(
        error.contains("function `expireSessions` declares `agent_role`"),
        "refused by the static_enriched check, got: {error}"
    );
}

/// The twin of the refusal above: the field is read, by a query only functions may call.
/// The check reads the whole schema the runtime is built from, not the public view, which
/// does not hold that query. The resolver is `[identity]`, which only `auth` builds.
#[cfg(all(feature = "functions-runtime", feature = "auth"))]
#[tokio::test]
async fn a_static_enriched_field_read_only_by_a_function_only_query_is_not_refused() {
    use std::sync::Arc;

    use fraiseql_core::schema::{
        CompiledSchema, InjectedParamSource, OperationAudience, QueryDefinition, TypeDefinition,
    };
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{Server, server_config::ServerConfig};

    let functions: crate::schema::loader::FunctionsConfig =
        serde_json::from_value(serde_json::json!({
            "module_dir": "functions",
            "definitions": [{
                "name": "expireSessions", "trigger": "cron:*/5 * * * *", "runtime": "Deno",
                "run_as": { "roles": ["maintenance"], "static_enriched": { "agent_role": "manager" } }
            }]
        }))
        .unwrap();
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition::new("Session", "v_session"));
    let mut expiring = QueryDefinition::new("expiringSessions", "Session");
    expiring.sql_source = Some("v_session".to_string());
    expiring.expose = OperationAudience::Functions;
    expiring
        .inject_params
        .insert("role".to_string(), InjectedParamSource::Enrichment("agent_role".to_string()));
    schema.queries.push(expiring);
    schema.build_indexes();
    // The query's read needs a resolver at boot, whichever view holds it.
    let config = ServerConfig {
        cors_enabled: false,
        identity: Some(
            serde_json::from_value(serde_json::json!({
                "enrichment": {
                    "enabled": true,
                    "query": "SELECT actor_id FROM app.actor WHERE sub = $sub",
                    "map": {"actor_id": "actor_id"}
                }
            }))
            .unwrap(),
        ),
        ..ServerConfig::default()
    };
    let mut server = Box::pin(Server::new(
        config,
        crate::Artifact {
            schema,
            functions: Some(functions),
        },
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .unwrap();

    if let Err(error) = server.prepare_functions_runtime().await {
        let error = error.to_string();
        assert!(!error.contains("declares `agent_role`"), "refused by the check: {error}");
    }
}

/// The value the child run of [`a_sources_switch_that_is_not_a_boolean_refuses_boot_child`]
/// is given, in its own environment only.
#[cfg(all(feature = "functions-runtime", feature = "sources"))]
const NOT_A_BOOLEAN: &str = "disabled";

/// `FRAISEQL_SOURCES_ENABLED` decides which source connectors load with the functions, so
/// a value that is neither true nor false refuses boot here rather than switching the
/// scheduler on.
///
/// Every server this binary boots reads the variable, so it is set in a child process
/// only: this test binary, run again for the one ignored test below. A value set here,
/// even under the `temp_env` lock, would refuse the boot of any sibling test that read it
/// meanwhile.
#[cfg(all(feature = "functions-runtime", feature = "sources"))]
#[test]
fn a_sources_switch_that_is_not_a_boolean_refuses_boot() {
    // The child's path as libtest names it: this module's, without the crate.
    let module = module_path!().split_once("::").unwrap().1;
    let child = format!("{module}::a_sources_switch_that_is_not_a_boolean_refuses_boot_child");
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            child.as_str(),
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FRAISEQL_SOURCES_ENABLED", NOT_A_BOOLEAN);
    for var in fraiseql_functions::modules::dirs::DIR_ENV_VARS {
        command.env_remove(var);
    }
    let out = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the child run failed:\n{stdout}\n{stderr}");
    assert!(
        stdout.contains("test result: ok. 1 passed") && stdout.contains("boot refused: "),
        "the child ran no refusal, so this proves nothing:\n{stdout}\n{stderr}"
    );
}

/// The boot [`a_sources_switch_that_is_not_a_boolean_refuses_boot`] runs in a child
/// process, `FRAISEQL_SOURCES_ENABLED` set there. Ignored: run alone, without the
/// variable, it has nothing to check and says so.
#[cfg(all(feature = "functions-runtime", feature = "sources"))]
#[tokio::test]
#[ignore = "run by a_sources_switch_that_is_not_a_boolean_refuses_boot, in a child process"]
#[allow(clippy::print_stdout, clippy::print_stderr)] // Reason: the parent reads the child's output
async fn a_sources_switch_that_is_not_a_boolean_refuses_boot_child() {
    use std::sync::Arc;

    use fraiseql_core::schema::CompiledSchema;
    use fraiseql_test_utils::failing_adapter::FailingAdapter;

    use crate::{Server, server_config::ServerConfig};

    if std::env::var("FRAISEQL_SOURCES_ENABLED").as_deref() != Ok(NOT_A_BOOLEAN) {
        eprintln!("SKIP: run by its parent test, with FRAISEQL_SOURCES_ENABLED set");
        return;
    }
    let modules = tempfile::tempdir().unwrap();
    let functions: crate::schema::loader::FunctionsConfig =
        serde_json::from_value(serde_json::json!({ "module_dir": modules.path() })).unwrap();
    let config = ServerConfig {
        cors_enabled: false,
        ..ServerConfig::default()
    };
    let mut server = Box::pin(Server::new(
        config,
        crate::Artifact {
            schema:    CompiledSchema::new(),
            functions: Some(functions),
        },
        Arc::new(FailingAdapter::new()),
        None,
    ))
    .await
    .unwrap();

    let refusal = server.prepare_functions_runtime().await.unwrap_err().to_string();
    assert!(refusal.contains("FRAISEQL_SOURCES_ENABLED"), "{refusal}");
    println!("boot refused: {refusal}");
}
