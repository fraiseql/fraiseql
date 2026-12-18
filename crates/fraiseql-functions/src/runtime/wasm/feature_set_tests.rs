#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable
//! The Wasm feature set the runtime accepts: a component that needs Wasm GC, a GC-heap
//! reference such as `externref`, typed function references, exceptions or the async
//! component ABI is refused when it is loaded, naming what it needs, and every committed
//! guest still loads.

use std::path::PathBuf;

use crate::{EventPayload, FunctionModule, host::NoopHostContext, runtime::FunctionRuntime};

/// Invokes the component written as `wat` and returns the refusal's text.
async fn refusal(name: &str, wat: &str) -> String {
    let runtime = super::WasmRuntime::new(&super::WasmConfig::default()).unwrap();
    let module = FunctionModule::from_bytecode(
        name.to_string(),
        bytes::Bytes::from(wat.as_bytes().to_vec()),
    );
    let event = EventPayload {
        trigger_type: "test".to_string(),
        entity:       "Test".to_string(),
        event_kind:   "created".to_string(),
        data:         serde_json::json!({}),
        timestamp:    fraiseql_time::Timestamp::now(),
    };
    let host = NoopHostContext::new(event.clone());
    runtime
        .invoke(&module, event, &host, crate::types::ResourceLimits::default())
        .await
        .expect_err("the component must be refused")
        .to_string()
}

/// Asserts the refusal happened at load and names `needs`.
fn assert_refused_at_load(refused: &str, needs: &str) {
    assert!(
        refused.contains("Failed to load WASM component"),
        "the component was not refused at load: {refused}"
    );
    assert!(refused.contains(needs), "the refusal does not name `{needs}`: {refused}");
}

#[tokio::test]
async fn a_component_using_wasm_gc_is_refused_at_load() {
    let refused = refusal("gc", "(component (core module (type (struct (field i32)))))").await;
    assert_refused_at_load(&refused, "gc");
}

#[tokio::test]
async fn a_component_using_externref_is_refused_at_load() {
    let refused = refusal("externref", "(component (core module (func (param externref))))").await;
    assert_refused_at_load(&refused, "requires gc");
}

#[tokio::test]
async fn a_component_using_typed_function_references_is_refused_at_load() {
    let refused = refusal(
        "function-references",
        "(component (core module (type $t (func)) (func (param (ref $t)))))",
    )
    .await;
    assert_refused_at_load(&refused, "function references");
}

#[tokio::test]
async fn a_component_using_exceptions_is_refused_at_load() {
    let refused =
        refusal("exceptions", "(component (core module (tag $e) (func (throw $e))))").await;
    assert_refused_at_load(&refused, "exceptions");
}

#[tokio::test]
async fn a_component_using_the_async_component_abi_is_refused_at_load() {
    let refused =
        refusal("async-abi", "(component (type $f (future u32)) (export \"t\" (type $f)))").await;
    assert_refused_at_load(&refused, "async");
}

#[test]
fn every_committed_guest_still_loads() {
    let runtime = super::WasmRuntime::new(&super::WasmConfig::default()).unwrap();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/functions");
    let mut guests: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "wasm"))
        .collect();
    guests.sort();
    assert_eq!(guests.len(), 6, "the committed guests changed: {guests:?}");
    for guest in guests {
        let bytes = std::fs::read(&guest).unwrap();
        if let Err(e) = wasmtime::component::Component::new(&runtime.engine, &bytes) {
            panic!("{} no longer loads: {e:#}", guest.display());
        }
    }
}
