//! A mutation answered by a `request:mutation` function.
//!
//! The engine runs the mutation's own gates, then asks the function for the field's data
//! and serves it as the written entity. Driven through the executor with a stub resolver,
//! as the function-backed query's tests are: what is owed to the function on the way in,
//! and to the caller on the way out, is the engine's.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics acceptable

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::{
    error::{FraiseQLError, Result},
    runtime::{
        Executor, QueryFunctionRequest, QueryFunctionResolver, RequestFunctionKind, RuntimeConfig,
        executor::test_support::MockAdapter,
    },
    schema::{
        ArgumentDefinition, CompiledSchema, FieldDefinition, FieldType, MutationDefinition,
        TypeDefinition,
    },
    security::{BeforeMutationGate, BeforeMutationOutcome, BeforeMutationRequest},
};

/// What one invocation was handed.
#[derive(Debug, Clone, PartialEq)]
struct Invocation {
    kind:      RequestFunctionKind,
    function:  String,
    field:     String,
    arguments: serde_json::Value,
}

/// Answers with `answer`, or, given `nested`, first sends that document through the bridge
/// — once, so a nested call the bridge let through would be answered rather than recurse —
/// and fails with what it answered.
struct Stub {
    answer: serde_json::Value,
    nested: Mutex<Option<&'static str>>,
    calls:  Mutex<Vec<Invocation>>,
}

impl Stub {
    fn answering(answer: serde_json::Value) -> Arc<Self> {
        Arc::new(Self {
            answer,
            nested: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn sending(nested: &'static str) -> Arc<Self> {
        Arc::new(Self {
            answer: serde_json::json!({ "id": "o-1", "label": "A-1" }),
            nested: Mutex::new(Some(nested)),
            calls:  Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<Invocation> {
        self.calls.lock().unwrap().clone()
    }
}

impl QueryFunctionResolver for Stub {
    fn resolve<'a>(
        &'a self,
        request: QueryFunctionRequest<'a>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<serde_json::Value>> + Send + 'a>>
    {
        self.calls.lock().unwrap().push(Invocation {
            kind:      request.kind,
            function:  request.function.to_string(),
            field:     request.field.to_string(),
            arguments: request.arguments.clone(),
        });
        let nested = self.nested.lock().unwrap().take();
        Box::pin(async move {
            if let Some(document) = nested {
                request.reader.query(document, None).await?;
            }
            Ok(self.answer.clone())
        })
    }
}

/// Refuses every write it is asked about, recording the mutation's name.
struct Refuses(Mutex<Vec<String>>);

#[async_trait]
impl BeforeMutationGate for Refuses {
    async fn before_mutation(
        &self,
        request: &BeforeMutationRequest<'_>,
    ) -> Result<BeforeMutationOutcome> {
        self.0.lock().unwrap().push(request.mutation.to_string());
        Ok(BeforeMutationOutcome::Abort {
            reason: "orders are closed".to_string(),
        })
    }
}

/// An `Order` type, and `placeOrder(label)` answered by the function `place`.
fn schema(requires_role: Option<&str>) -> CompiledSchema {
    let mut schema = CompiledSchema::new();
    schema.types.push(TypeDefinition {
        fields: vec![
            FieldDefinition::new("id", FieldType::Id),
            FieldDefinition::new("label", FieldType::String),
        ],
        ..TypeDefinition::new("Order", "")
    });
    schema.mutations.push(MutationDefinition {
        function: Some("place".to_string()),
        arguments: vec![ArgumentDefinition::new("label", FieldType::String)],
        requires_role: requires_role.map(str::to_string),
        ..MutationDefinition::new("placeOrder", "Order")
    });
    schema.build_indexes();
    schema
}

fn executor(schema: CompiledSchema, config: RuntimeConfig) -> Executor {
    Executor::with_config(schema, Arc::new(MockAdapter::new(vec![])), config)
}

const PLACE: &str = r#"mutation { placeOrder(label: "A-1") { label } }"#;

/// The function is asked as a mutation's, with the arguments, and its document is served
/// through the selection.
#[tokio::test]
async fn the_function_answers_the_mutation_through_its_selection() {
    let stub = Stub::answering(serde_json::json!({ "id": "o-1", "label": "A-1" }));
    let executor = executor(
        schema(None),
        RuntimeConfig::default().with_query_function_resolver(Arc::clone(&stub) as _),
    );
    let answer = executor.execute(PLACE, None).await.unwrap();
    assert_eq!(answer["data"]["placeOrder"], serde_json::json!({ "label": "A-1" }));
    assert_eq!(
        stub.calls(),
        [Invocation {
            kind:      RequestFunctionKind::Mutation,
            function:  "place".to_string(),
            field:     "placeOrder".to_string(),
            arguments: serde_json::json!({ "label": "A-1" }),
        }]
    );
}

/// The mutation's role gate refuses before the function is asked.
#[tokio::test]
async fn the_mutations_role_gate_runs_before_the_function() {
    let stub = Stub::answering(serde_json::json!({ "id": "o-1", "label": "A-1" }));
    let executor = executor(
        schema(Some("clerk")),
        RuntimeConfig::default().with_query_function_resolver(Arc::clone(&stub) as _),
    );
    executor.execute(PLACE, None).await.expect_err("the caller lacks the role");
    assert!(stub.calls().is_empty(), "the function is never asked");
}

/// The mutation's own `before:mutation` chain refuses before the function is asked.
#[tokio::test]
async fn the_mutations_before_mutation_chain_runs_before_the_function() {
    let stub = Stub::answering(serde_json::json!({ "id": "o-1", "label": "A-1" }));
    let gate = Arc::new(Refuses(Mutex::new(Vec::new())));
    let executor = executor(
        schema(None),
        RuntimeConfig::default()
            .with_query_function_resolver(Arc::clone(&stub) as _)
            .with_before_mutation_gate(Arc::clone(&gate) as _),
    );
    let error = executor.execute(PLACE, None).await.expect_err("the chain refuses");
    assert!(error.to_string().contains("orders are closed"), "{error}");
    assert_eq!(*gate.0.lock().unwrap(), ["placeOrder"]);
    assert!(stub.calls().is_empty(), "the function is never asked");
}

/// A function may not call a mutation another function answers through its bridge.
#[tokio::test]
async fn the_bridge_refuses_a_mutation_a_function_answers() {
    let stub = Stub::sending(r#"mutation { placeOrder(label: "again") { id } }"#);
    let executor = executor(
        schema(None),
        RuntimeConfig::default().with_query_function_resolver(Arc::clone(&stub) as _),
    );
    let error = executor.execute(PLACE, None).await.expect_err("the nested call is refused");
    assert!(
        error.to_string().contains("may not be invoked from inside another one"),
        "{error}"
    );
    assert_eq!(stub.calls().len(), 1, "the function ran once, and its nested call never did");
    assert!(
        error.to_string().contains("`placeOrder` is backed by the function `place`"),
        "the refusal names the nested root: {error}"
    );
}

/// A batch of a function-answered mutation is refused: it could not commit all or none.
#[tokio::test]
async fn a_batch_of_a_function_answered_mutation_is_refused() {
    let stub = Stub::answering(serde_json::json!({ "id": "o-1", "label": "A-1" }));
    let executor = executor(
        schema(None),
        RuntimeConfig::default().with_query_function_resolver(Arc::clone(&stub) as _),
    );
    let items = [serde_json::json!({ "label": "A-1" })];
    let error = executor.execute_mutation_batch("placeOrder", &items, None).await.unwrap_err();
    assert!(matches!(error, FraiseQLError::Validation { .. }), "{error:?}");
    assert!(error.to_string().contains("answered by a function"), "{error}");
    assert!(stub.calls().is_empty(), "the function is never asked");
}

/// With no resolver wired, the mutation is refused by name.
#[tokio::test]
async fn with_no_resolver_the_mutation_is_refused_by_name() {
    let executor = executor(schema(None), RuntimeConfig::default());
    let error = executor.execute(PLACE, None).await.expect_err("nothing can answer it");
    assert!(
        error.to_string().contains("`placeOrder` is answered by the function `place`"),
        "{error}"
    );
}
