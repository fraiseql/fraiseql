#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable
#![allow(clippy::panic)] // Reason: test code, panics are the failure mechanism
//! #1325 — a bad function declaration fails `fraiseql compile`, not server boot.
//!
//! One test per check, each built from **the exact declaration it must reject**.
//! That framing matters: a test that asserts "some error" passes when an unrelated
//! check fires, and every one of these declarations is rejected by *something*
//! eventually — the question each test asks is whether the compiler rejects it, and
//! for the stated reason.
//!
//! Where each check lived before:
//!
//! | check | before | now |
//! |---|---|---|
//! | trigger grammar | server boot (`validate_functions_config`, its own prefix list) | `TriggerRegistry::validate_definitions`, called by compiler **and** loader |
//! | `when` / `changed_to` | server boot (`load_from_definitions`) | same rule, called at compile time first |
//! | `http:` / `after:storage` | server boot (#871) | same |
//! | `before:mutation:` names a mutation | **nowhere** | compile time |
//! | `after:mutation:` names a returned type | **nowhere** | compile time |
//! | module present, extension matches runtime | server boot | compile time when `module_dir` exists |
//!
//! The grammar checks are two call sites of one rule, not two copies: the server
//! keeps validating because a compiled schema is an input it does not produce, and
//! a hand-written or stale artifact must still fail at boot.
//!
//! **Execution engine:** in-memory · **Infrastructure:** none · **Parallelism:** safe

use fraiseql_cli::schema::{ConvertOptions, SchemaConverter, intermediate::IntermediateSchema};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A schema with one type, one mutation returning it, and the given function.
fn schema_with_function(function: Value) -> Value {
    let mut schema = json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "is_input": false,
            "fields": [{"name": "id", "type": "ID", "nullable": false},
                       {"name": "status", "type": "String", "nullable": false}]
        }],
        "mutations": [{
            "name": "updateOrder",
            "return_type": "Order",
            "sql_source": "fn_update_order",
            "operation": "update",
            "invalidates_views": ["v_order"],
            "arguments": []
        }],
    });
    // Assigned rather than interpolated: `json!` reads an interpolated value by
    // reference, and a by-value parameter it never consumes is a clippy error.
    schema["functions"] = Value::Array(vec![function]);
    schema
}

/// Compile the corpus and return the error message, failing if it compiled.
fn refusal(corpus: Value) -> String {
    let intermediate: IntermediateSchema =
        serde_json::from_value(corpus).expect("the corpus must deserialize");
    match SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default()) {
        Ok(_) => panic!("this declaration must not compile"),
        Err(error) => format!("{error:#}"),
    }
}

/// Compile the corpus, expecting success.
fn accepts(corpus: Value) {
    let intermediate: IntermediateSchema =
        serde_json::from_value(corpus).expect("the corpus must deserialize");
    SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .expect("this declaration must compile");
}

// ── Absence, in both spellings ───────────────────────────────────────────────

/// An empty `functions` list produces **no** compiled section.
///
/// Two producers reach this, and the second is the load-bearing one:
///
/// * SDKs disagree about how to say "nothing here" — F#'s record has no optional fields, so it
///   emits `"functions": []` where Python omits the key.
/// * `seam::empty_accumulator` seeds **every** array section with `[]`, so *every* TOML-workflow
///   compile hands the converter an empty list whether or not the project has ever heard of
///   functions. Without this rule, every such artifact in the repository grew a `"functions":
///   {"module_dir": "functions", "definitions": []}` section — which is how this was found: two
///   gitignored example artifacts had one after a compile.
///
/// The conformance suite cannot see either case: an empty list and an absent key both project
/// to `{}`.
#[test]
fn an_empty_functions_list_produces_no_compiled_section() {
    let corpus = json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "is_input": false,
            "fields": [{"name": "id", "type": "ID", "nullable": false}]
        }],
        "functions": []
    });
    let intermediate: IntermediateSchema =
        serde_json::from_value(corpus).expect("the corpus must deserialize");
    let artifact = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .expect("an empty list must compile");

    assert!(
        artifact.functions.is_none(),
        "an empty list is absence, not an empty section; got {:?}",
        artifact.functions
    );
}

// ── The trigger grammar ──────────────────────────────────────────────────────

#[test]
fn an_unparseable_trigger_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "notify",
        "trigger": "whenever:something:happens",
        "runtime": "Deno"
    })));
    assert!(
        message.contains("whenever:something:happens") && message.contains("notify"),
        "the refusal must name the function and its trigger; got: {message}"
    );
}

/// The grammar the compiler enforces is the dispatcher's, not a summary of it.
///
/// The server's loader used to keep its own prefix list, and it had fallen two
/// trigger kinds behind. A compiler that copied *that* list would refuse a valid
/// declaration — so this asserts the two kinds the stale copy lost.
#[test]
fn capture_and_ingest_triggers_compile() {
    for trigger in ["after:capture:Order:update", "after:ingest:email"] {
        accepts(schema_with_function(json!({
            "name": "notify",
            "trigger": trigger,
            "runtime": "Deno"
        })));
    }
}

// ── `when` predicates (#597) ─────────────────────────────────────────────────

#[test]
fn changed_to_on_a_non_update_trigger_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:insert",
        "runtime": "Deno",
        "when": [{"field": "status", "changed_to": "approved"}]
    })));
    assert!(
        message.contains("changed_to"),
        "the refusal must name the predicate operator; got: {message}"
    );
}

// ── #871: triggers nothing mounts ────────────────────────────────────────────

#[test]
fn an_http_trigger_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "webhook",
        "trigger": "http:POST:/hooks/stripe",
        "runtime": "Deno"
    })));
    assert!(
        message.contains("http triggers are not mounted"),
        "the refusal must carry the #871 message; got: {message}"
    );
}

#[test]
fn an_after_storage_trigger_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "thumbnail",
        "trigger": "after:storage:uploads:upload",
        "runtime": "Deno"
    })));
    assert!(
        message.contains("after:storage"),
        "the refusal must name the trigger kind; got: {message}"
    );
}

// ── Cross-references into the schema (checked nowhere before) ────────────────

/// `before:mutation:` matches the mutation **name**, so one that names no declared
/// mutation is a gate that never runs — on a hook whose stated purpose is
/// enforcement (#1327).
#[test]
fn a_before_mutation_trigger_naming_no_mutation_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "authorize",
        "trigger": "before:mutation:deleteOrder",
        "runtime": "Deno"
    })));
    assert!(
        message.contains("names no declared mutation") && message.contains("updateOrder"),
        "the refusal must say what is wrong and list the real mutations; got: {message}"
    );
}

/// `after:mutation:` matches the mutation's **return type** — the dispatcher builds
/// its entity event from `definition.return_type`. Naming the mutation instead is
/// the natural mistake, and it produces a function that simply never fires.
#[test]
fn an_after_mutation_trigger_naming_a_mutation_rather_than_its_return_type_fails() {
    let message = refusal(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:updateOrder",
        "runtime": "Deno"
    })));
    assert!(
        message.contains("no declared mutation writes") && message.contains("Order"),
        "the refusal must explain that after:mutation matches the return type, and name the \
         types that are returned; got: {message}"
    );
}

/// #1340: `auto_error_union` rewrites `updateOrder -> Order` to `-> UpdateOrderResult`,
/// but the mutation still writes an `Order`, and that is what the trigger names. Both
/// features on, the trigger compiles — and the dispatcher matches it on the same rule
/// (`CompiledSchema::success_types`).
#[test]
fn an_after_mutation_trigger_compiles_with_auto_error_union_on() {
    let intermediate: IntermediateSchema = serde_json::from_value(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno"
    })))
    .unwrap();
    let artifact = SchemaConverter::convert_artifact(
        intermediate,
        &ConvertOptions {
            auto_error_union: true,
        },
    )
    .expect("after:mutation:Order must compile when Order is wrapped in an error union");
    let mutation = artifact.schema.mutations.iter().find(|m| m.name == "updateOrder").unwrap();
    assert_ne!(mutation.return_type, "Order", "precondition: the union wrapped the return type");
    assert_eq!(artifact.schema.success_types(&mutation.return_type), ["Order"]);
}

/// A cascade mutation returns a synthesized payload around the entity it writes. The
/// trigger names the entity, which is what the engine reports, and it compiles (#1340).
#[test]
fn an_after_mutation_trigger_on_a_cascade_mutation_names_the_entity() {
    let mut corpus = schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno"
    }));
    corpus["mutations"][0]["cascade"] = json!(true);
    let intermediate: IntermediateSchema = serde_json::from_value(corpus).unwrap();
    let artifact = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .expect("after:mutation:Order must compile on a cascade mutation writing an Order");
    let mutation = artifact.schema.mutations.iter().find(|m| m.name == "updateOrder").unwrap();
    assert_ne!(mutation.return_type, "Order", "precondition: a payload wraps the entity");
}

#[test]
fn an_after_mutation_trigger_naming_a_returned_type_compiles() {
    accepts(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno"
    })));
}

/// A `when` predicate naming a key the entity does not hold fails the compile.
///
/// The predicate is evaluated against the row image — the entity the mutation's
/// function returned — so a misspelled field simply never matches, and a
/// function that never fires is indistinguishable from one whose condition held
/// false. This is the shape #597 left open: the operator was validated, the field
/// was not.
#[test]
fn a_when_predicate_naming_an_unknown_field_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno",
        "when": [{"field": "statuss", "changed_to": "approved"}]
    })));
    assert!(
        message.contains("statuss") && message.contains("status"),
        "the refusal must name the bad field and list the real ones; got: {message}"
    );
}

#[test]
fn a_when_predicate_naming_a_real_field_compiles() {
    accepts(schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno",
        "when": [{"field": "status", "changed_to": "approved"}]
    })));
}

// ── The name space of a `when` field (#1664) ─────────────────────────────────

/// A `Ticket` whose `reviewStatus` field is published camelCase, as an SDK emits it, a
/// mutation that writes it, and `function`.
fn ticket_schema_with_function(function: Value) -> Value {
    let mut schema = schema_with_function(function);
    schema["types"] = json!([{
        "name": "Ticket",
        "sql_source": "v_ticket",
        "is_input": false,
        "fields": [{"name": "id", "type": "ID", "nullable": false},
                   {"name": "reviewStatus", "type": "String", "nullable": false}]
    }]);
    schema["mutations"][0]["name"] = json!("updateTicket");
    schema["mutations"][0]["return_type"] = json!("Ticket");
    schema["mutations"][0]["sql_source"] = json!("fn_update_ticket");
    schema["mutations"][0]["invalidates_views"] = json!(["v_ticket"]);
    schema
}

/// The function of the issue, firing on `field`.
fn purge_on(field: &str) -> Value {
    json!({
        "name": "purge_on_approval",
        "trigger": "after:mutation:Ticket:update",
        "runtime": "Deno",
        "when": [{"field": field, "changed_to": "approved"}]
    })
}

/// A `when` field names a key of the entity the mutation's function returns, and that
/// entity is keyed `snake_case`: `reviewStatus` is held under `review_status`.
#[test]
fn a_when_predicate_names_the_key_the_entity_holds() {
    accepts(ticket_schema_with_function(purge_on("review_status")));
}

/// The published spelling is not a key of the entity. It compiled, and the function never
/// fired; it is refused, and the refusal names the key to write.
#[test]
fn a_when_predicate_spelled_as_the_published_name_is_refused_naming_the_key() {
    let message = refusal(ticket_schema_with_function(purge_on("reviewStatus")));

    assert!(message.contains("purge_on_approval"), "names the function: {message}");
    assert!(message.contains("`reviewStatus`"), "names what was written: {message}");
    assert!(message.contains("`review_status`"), "and the key to write instead: {message}");
}

/// The keys a refusal lists are the ones a predicate may name: the entity's, not the
/// published names.
#[test]
fn a_refusal_lists_the_keys_the_entity_holds() {
    let message = refusal(ticket_schema_with_function(purge_on("review_statuss")));
    let listed = message.split("holds:").nth(1).unwrap_or_else(|| panic!("{message}"));

    assert!(listed.contains("review_status"), "{message}");
    assert!(!listed.contains("reviewStatus"), "{message}");
}

/// Two fields may read one key (`fooBar` and `foo_bar` both read `foo_bar`). A predicate
/// names the key, which holds one value whichever field reads it, so it is not ambiguous.
#[test]
fn a_when_predicate_on_a_key_two_fields_read_compiles() {
    let mut schema = ticket_schema_with_function(purge_on("foo_bar"));
    let fields = schema["types"][0]["fields"].as_array_mut().unwrap();
    fields.push(json!({"name": "fooBar", "type": "String", "nullable": true}));
    fields.push(json!({"name": "foo_bar", "type": "String", "nullable": true}));

    accepts(schema);
}

/// The check and the dispatcher agree, which is the whole point: the predicate the compiler
/// accepts holds on an entity keyed the way the engine reads one, and the engine does read
/// that entity's field from that key.
#[test]
fn the_predicate_the_compiler_accepts_matches_the_entity_the_engine_reads() {
    let intermediate: IntermediateSchema =
        serde_json::from_value(ticket_schema_with_function(purge_on("review_status"))).unwrap();
    let artifact = SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .expect("the predicate names the entity's key");
    let functions = artifact.functions.expect("the function is compiled");
    let predicate = &functions.definitions[0].when[0];
    let field = artifact
        .schema
        .find_type("Ticket")
        .unwrap()
        .fields
        .iter()
        .find(|f| f.name.as_str() == "reviewStatus")
        .unwrap();

    // The entity a mutation's function returns, keyed as stored.
    let entity = json!({ "id": "t1", field.stored_key(): "approved" });

    // The dispatcher reads the predicate's field from that entity as written.
    assert_eq!(predicate.field, field.stored_key());
    assert!(predicate.matches(None, Some(&entity)), "the function fires on {entity}");
    // And the engine serves the published field from the same key.
    let selection = fraiseql_core::graphql::FieldSelection {
        name:          "reviewStatus".to_string(),
        alias:         None,
        arguments:     fraiseql_core::graphql::Arguments::default(),
        nested_fields: vec![],
        directives:    vec![],
    };
    let served =
        fraiseql_core::runtime::project_entity(&entity, "Ticket", &[selection], &artifact.schema);
    assert_eq!(served["reviewStatus"], json!("approved"), "{served}");
}

// ── The module on disk ───────────────────────────────────────────────────────

/// With `module_dir` present, a function whose module is missing — or present under
/// an extension its runtime cannot load — fails the compile.
///
/// The server resolves `<module_dir>/<name>.<ext>` and aborts startup when it finds
/// nothing. Catching it here turns a production boot failure into a compile error
/// that names the paths tried.
#[test]
fn a_declared_module_that_is_not_on_disk_fails_the_compile() {
    let dir = TempDir::new().unwrap();
    let modules = dir.path().join("mods");
    std::fs::create_dir(&modules).unwrap();
    // A Deno module is present, but the declaration says WASM — the runtime and the
    // extension disagree, which is the same failure as a missing file.
    std::fs::write(modules.join("notify.ts"), "export default () => {};\n").unwrap();

    let mut corpus = schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Wasm"
    }));
    corpus["functions_config"] = json!({"module_dir": modules.to_str().unwrap()});

    let message = refusal(corpus);
    assert!(
        message.contains("no module for the Wasm runtime") && message.contains("notify"),
        "the refusal must name the function and the runtime it cannot load; got: {message}"
    );
}

#[test]
fn a_module_present_under_a_supported_extension_compiles() {
    let dir = TempDir::new().unwrap();
    let modules = dir.path().join("mods");
    std::fs::create_dir(&modules).unwrap();
    std::fs::write(modules.join("notify.ts"), "export default () => {};\n").unwrap();

    let mut corpus = schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Deno"
    }));
    corpus["functions_config"] = json!({"module_dir": modules.to_str().unwrap()});

    accepts(corpus);
}

/// A `module_dir` the compiler cannot see is not a compile error.
///
/// A CI job that compiles before fetching build artifacts is a legitimate workflow,
/// and the compiler cannot tell that layout from a typo — it can only observe that
/// the directory is not there. The server still checks at boot. This is the same
/// trade `--database` makes for column validation, and it is the arm that would
/// silently invert if the check were written as "path exists".
#[test]
fn an_absent_module_dir_does_not_fail_the_compile() {
    let mut corpus = schema_with_function(json!({
        "name": "notify",
        "trigger": "after:mutation:Order:update",
        "runtime": "Wasm"
    }));
    corpus["functions_config"] = json!({"module_dir": "no/such/directory"});

    accepts(corpus);
}

// ── A source's connector (#1399) ─────────────────────────────────────────────

/// A schema with one type and one enabled source bound to the `pollOrders` connector.
fn schema_with_source() -> Value {
    json!({
        "types": [{
            "name": "Order",
            "sql_source": "v_order",
            "is_input": false,
            "fields": [{"name": "id", "type": "ID", "nullable": false}]
        }],
        "sources": [{"name": "orders", "schedule": "*/5 * * * *", "function": "pollOrders"}]
    })
}

fn compile(corpus: Value) -> fraiseql_cli::schema::CompiledArtifact {
    let intermediate: IntermediateSchema =
        serde_json::from_value(corpus).expect("the corpus must deserialize");
    SchemaConverter::convert_artifact(intermediate, &ConvertOptions::default())
        .expect("this declaration must compile")
}

/// The documented layout: the connector is the only code in `module_dir`, with no
/// function definition. It compiles, and the compiled `functions` section survives
/// with no definitions so the server knows where to load the connector from. The
/// compiler used to refuse the `[functions]` table here as configuring nothing.
#[test]
fn a_connector_with_no_function_definition_compiles_and_keeps_module_dir() {
    let dir = TempDir::new().unwrap();
    let modules = dir.path().join("mods");
    std::fs::create_dir(&modules).unwrap();
    std::fs::write(modules.join("pollOrders.ts"), "export default async () => {};\n").unwrap();

    let mut corpus = schema_with_source();
    corpus["functions_config"] = json!({"module_dir": modules.to_str().unwrap()});

    let functions = compile(corpus).functions.expect("a connector needs the functions section");
    assert_eq!(functions.module_dir, modules);
    assert!(functions.definitions.is_empty(), "{:?}", functions.definitions);
}

/// With `module_dir` present, a connector that is not on disk fails the compile,
/// naming the source and the paths tried.
#[test]
fn a_connector_that_is_not_on_disk_fails_the_compile() {
    let dir = TempDir::new().unwrap();
    let modules = dir.path().join("mods");
    std::fs::create_dir(&modules).unwrap();

    let mut corpus = schema_with_source();
    corpus["functions_config"] = json!({"module_dir": modules.to_str().unwrap()});

    let message = refusal(corpus);
    assert!(
        message.contains("source `orders`") && message.contains("pollOrders.{js,ts,mjs,mts}"),
        "{message}"
    );
}

/// With no `[functions]` table at all, the section defaults like a function's does,
/// so the connector has somewhere to load from.
#[test]
fn a_connector_with_no_functions_table_gets_the_default_module_dir() {
    let functions = compile(schema_with_source())
        .functions
        .expect("a connector needs the functions section");
    assert_eq!(functions.module_dir, std::path::PathBuf::from("functions"));
}

/// A disabled source runs no connector, so it needs no section and keeps a stray
/// `[functions]` table refused.
#[test]
fn a_disabled_source_does_not_justify_a_functions_table() {
    let mut corpus = schema_with_source();
    corpus["sources"][0]["enabled"] = json!(false);
    corpus["functions_config"] = json!({"module_dir": "functions"});
    let message = refusal(corpus);
    assert!(message.contains("no enabled source"), "{message}");
}

/// A setting a `before:mutation` hook cannot apply fails the compile, naming the function
/// and the setting, rather than compiling a ceiling that bounds nothing.
#[test]
fn run_as_on_a_before_mutation_hook_fails_the_compile() {
    let message = refusal(schema_with_function(json!({
        "name": "authorize",
        "trigger": "before:mutation:updateOrder",
        "runtime": "Deno",
        "run_as": {"roles": ["auditor"]}
    })));
    assert!(
        message.contains("`authorize`") && message.contains("`run_as` cannot be declared"),
        "the refusal must name the function and the setting; got: {message}"
    );
}

// ── The operations a function declares it calls ─────────────────────────────

/// `orders` is public, `dueOrders` is for functions, `updateOrder` is a mutation and
/// `orderChanged` a subscription; the function declares `operations`.
fn schema_with_operations(operations: Value) -> Value {
    let mut schema = schema_with_function(json!({
        "name": "nightly",
        "trigger": "cron:0 3 * * *",
        "runtime": "Deno"
    }));
    schema["functions"][0]["operations"] = operations;
    schema["queries"] = json!([
        {"name": "orders", "return_type": "Order", "returns_list": true, "sql_source": "v_order"},
        {"name": "dueOrders", "return_type": "Order", "returns_list": true,
         "sql_source": "v_order", "expose": "functions"}
    ]);
    schema["subscriptions"] = json!([{"name": "orderChanged", "return_type": "Order"}]);
    schema
}

/// A name that is no query or mutation fails the compile, naming the function and the
/// name: the function would be refused it at run time, every time.
#[test]
fn an_operation_naming_nothing_fails_the_compile() {
    let message = refusal(schema_with_operations(json!(["ordres"])));
    assert!(
        message.contains("`nightly`") && message.contains("`ordres`"),
        "the refusal must name the function and the operation; got: {message}"
    );
    assert!(message.contains("no query or mutation"), "{message}");
}

/// A name listed twice fails the compile: the list is a set, and a repeat is a typo
/// for some other name.
#[test]
fn an_operation_listed_twice_fails_the_compile() {
    let message = refusal(schema_with_operations(json!(["orders", "updateOrder", "orders"])));
    assert!(
        message.contains("`nightly`") && message.contains("`orders`") && message.contains("twice"),
        "the refusal must name the function and the repeated operation; got: {message}"
    );
}

/// A subscription fails the compile by name: a function sends one document and reads
/// one answer, so it cannot hold a stream open.
#[test]
fn a_subscription_as_an_operation_fails_the_compile() {
    let message = refusal(schema_with_operations(json!(["orderChanged"])));
    assert!(
        message.contains("`nightly`")
            && message.contains("`orderChanged`")
            && message.contains("subscription"),
        "the refusal must name the function and the subscription; got: {message}"
    );
}

/// All three faults in one declaration are reported by one compile.
#[test]
fn every_faulty_operation_is_reported_in_one_compile() {
    let message =
        refusal(schema_with_operations(json!(["ordres", "orderChanged", "orders", "orders"])));
    for name in ["`ordres`", "`orderChanged`", "`orders`"] {
        assert!(message.contains(name), "{name} is missing from: {message}");
    }
}

/// Public and function-only queries and mutations all compile, and the compiled
/// definition carries the list as declared.
#[test]
fn queries_and_mutations_of_either_audience_compile_as_declared() {
    let functions = compile(schema_with_operations(json!(["orders", "dueOrders", "updateOrder"])))
        .functions
        .expect("the function is compiled");
    assert_eq!(
        functions.definitions[0].operations,
        Some(vec![
            "orders".to_string(),
            "dueOrders".to_string(),
            "updateOrder".to_string()
        ])
    );
}

/// An empty list compiles and stays an empty list: it means "no operation", which is
/// the opposite of an absent list.
#[test]
fn an_empty_list_compiles_and_stays_distinct_from_absence() {
    let functions = compile(schema_with_operations(json!([])))
        .functions
        .expect("the function is compiled");
    assert_eq!(functions.definitions[0].operations, Some(Vec::new()));

    let functions = compile(schema_with_function(json!({
        "name": "nightly",
        "trigger": "cron:0 3 * * *",
        "runtime": "Deno"
    })))
    .functions
    .expect("the function is compiled");
    assert_eq!(functions.definitions[0].operations, None);
}
