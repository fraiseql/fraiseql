//! Compile-time validation of the `functions` section (#1325).
//!
//! Every check here used to run at **server boot** or not at all. A declaration
//! that can never fire — a `before:mutation:` naming no mutation, an
//! `after:mutation:` naming a type no mutation returns, a function whose module is
//! not on disk — produced a clean `✓ Schema compiled successfully` and then either
//! a boot failure in production or, worse, a server that started fine and silently
//! never ran the function.
//!
//! There are three kinds of check here, and where each one *can* live differs:
//!
//! * **Trigger grammar, `when` predicates, and the `http:` / `after:storage` refusals** are
//!   [`TriggerRegistry::validate_definitions`] — one rule, called here at compile time and again by
//!   the server's schema loader. The server keeps calling it because a compiled schema is an input
//!   it does not produce: a hand-written or stale artifact must still fail at boot. That is two
//!   *call sites*, not two copies; the loader's own `VALID_TRIGGER_PREFIXES` list was a copy, and
//!   it had already fallen two trigger kinds behind.
//! * **Cross-references into the schema** can only run here. The server never sees the authored
//!   names — by the time it loads, `after:mutation:Order` is just a string, and the only evidence
//!   that no mutation returns an `Order` is the function that never fires.
//! * **The module on disk** is checked at both ends, but on different evidence: the compiler sees
//!   the project layout and the server sees the deployment one, and they need not be the same
//!   directory. See `modules_are_present` below.

use fraiseql_core::{schema::CompiledSchema, utils::config_diagnostic::DiagnosticCode};
use fraiseql_functions::{
    FunctionsConfig, RuntimeType,
    triggers::registry::{
        MutationFunctionBinding, ParsedTrigger, QueryFunctionBinding, TriggerRegistry, Unpaired,
    },
};

use super::Places;
use crate::diagnostic::Diagnostic;

/// Refuse each declaration of the compiled `functions` section the schema it ships
/// with cannot run.
///
/// Reports **every** failing declaration rather than the first, so one compile names
/// the full list — a project adding five functions at once should not need five
/// round trips. A trigger that does not parse is the exception: the other checks read
/// the parsed triggers, so it is refused alone.
///
/// `functions` is an `Option` because one of the checks is about the schema's side
/// of the pairing: a query declaring `function = "<name>"` in a project with **no**
/// functions section is precisely the case a `Some`-only call site waves through,
/// and it is the one an author reaches by deleting a function and forgetting the
/// query (#1329).
pub(super) fn refusals(
    functions: Option<&FunctionsConfig>,
    schema: &CompiledSchema,
    places: &Places,
) -> Vec<Diagnostic> {
    let definitions: &[fraiseql_functions::FunctionDefinition] =
        functions.map_or(&[], |f| f.definitions.as_slice());
    let function_at = |name: &str| {
        definitions
            .iter()
            .position(|d| d.name == name)
            .map_or_else(|| "functions".to_owned(), |index| format!("functions[{index}]"))
    };

    // The shared rule first: a trigger that does not parse cannot be cross-referenced,
    // and its diagnosis is more useful than a follow-on "names no mutation".
    if let Err(error) = TriggerRegistry::validate_definitions(definitions) {
        return vec![Diagnostic::error(
            DiagnosticCode::InvalidValue,
            "functions",
            error.message,
        )];
    }

    let mut found: Vec<Diagnostic> = Vec::new();
    let mut unpaired = |failure: Unpaired, field_at: String| {
        let at = match &failure {
            Unpaired::Field { .. } => field_at,
            Unpaired::Function { name, .. } => function_at(name),
        };
        found.push(Diagnostic::error(DiagnosticCode::Missing, at, failure.message()));
    };

    // The query ↔ `request:query` pairing, in both directions (#1329). The same
    // rule the server's loader applies at boot, from its one implementation.
    let bindings: Vec<QueryFunctionBinding<'_>> = query_function_bindings(schema);
    for failure in TriggerRegistry::query_binding_failures(&bindings, definitions) {
        let field_at = match &failure {
            Unpaired::Field { name, .. } => schema
                .queries
                .iter()
                .position(|q| q.name == *name)
                .map_or_else(|| "queries".to_owned(), |index| places.of_query(index)),
            Unpaired::Function { .. } => String::new(),
        };
        unpaired(failure, format!("{field_at}.function"));
    }
    // And the mutation ↔ `request:mutation` pairing, by the same rule.
    let mutation_bindings: Vec<MutationFunctionBinding<'_>> = schema
        .mutations
        .iter()
        .filter_map(|mutation| {
            mutation.function.as_deref().map(|function| MutationFunctionBinding {
                mutation: mutation.name.as_str(),
                function,
            })
        })
        .collect();
    for failure in TriggerRegistry::mutation_binding_failures(&mutation_bindings, definitions) {
        let field_at = match &failure {
            Unpaired::Field { name, .. } => schema
                .mutations
                .iter()
                .position(|m| m.name == *name)
                .map_or_else(|| "mutations".to_owned(), |index| places.of_mutation(index)),
            Unpaired::Function { .. } => String::new(),
        };
        unpaired(failure, format!("{field_at}.function"));
    }

    let mut refuse = |at: String, message: &str| {
        found.push(Diagnostic::error(DiagnosticCode::InvalidValue, at, message.trim_start()));
    };
    for (index, definition) in definitions.iter().enumerate() {
        let at = format!("functions[{index}]");
        for message in undeclarable_operations(definition, schema) {
            refuse(format!("{at}.operations"), &message);
        }

        // `validate_definitions` above already proved every trigger parses.
        let Ok(parsed) = ParsedTrigger::parse(&definition.trigger) else {
            continue;
        };

        match parsed {
            ParsedTrigger::BeforeMutation { mutation_name }
                if !schema.mutations.iter().any(|m| m.name == mutation_name) =>
            {
                refuse(
                    format!("{at}.trigger"),
                    &format!(
                        "function `{}`: trigger `{}` names no declared mutation. The chain runs \
                         keyed on the mutation's name; declared mutations are: {}",
                        definition.name,
                        definition.trigger,
                        name_list(schema.mutations.iter().map(|m| m.name.as_str())),
                    ),
                );
            },
            ParsedTrigger::BeforeMutation { .. } => {},
            ParsedTrigger::AfterMutation { entity_type, .. } => {
                // The engine reports the entity a write produced: a type its success can be
                // served as (`StampContract::success`, the contract the runner enforces). So
                // an `auto_error_union` wrapper or a cascade payload does not rename it
                // (#1340). A trigger naming anything else is dead.
                let written: Vec<String> = schema
                    .mutations
                    .iter()
                    .flat_map(|m| fraiseql_core::runtime::StampContract::of(schema, m).success)
                    .collect();
                if !written.contains(&entity_type) {
                    refuse(
                        format!("{at}.trigger"),
                        &format!(
                            "function `{}`: trigger `{}` names `{entity_type}`, which no \
                             declared mutation writes — the trigger would never fire. \
                             after:mutation matches the entity a mutation writes (its return \
                             type, or the success member of its result union), not its name; \
                             entities written by a mutation are: {}",
                            definition.name,
                            definition.trigger,
                            name_list(written.iter().map(String::as_str)),
                        ),
                    );
                } else {
                    for message in unknown_predicate_fields(definition, &entity_type, schema) {
                        refuse(format!("{at}.when"), &message);
                    }
                }
            },
            // `after:capture` targets a `@subscribable` entity written outside
            // FraiseQL, `cron` names no schema object, and `after:ingest` names an
            // inbound source — none of them cross-reference the schema. `http:` and
            // `after:storage` never reach here: `validate_definitions` refuses them.
            // `request:query` and `request:mutation` do cross-reference the schema, and
            // are checked above by `validate_query_bindings` and
            // `validate_mutation_bindings` — in the other direction as well, which this
            // loop's shape (one pass over the definitions) cannot express.
            _ => {},
        }
    }

    if let Some(functions) = functions {
        for (index, message) in modules_are_present(functions) {
            refuse(format!("functions[{index}]"), &message);
        }
        for message in super::shared_dir::failures(functions) {
            refuse("functions.shared_dir".to_owned(), &message);
        }
    }
    for (index, message) in unloadable_connectors(functions, schema) {
        refuse(format!("sources[{index}].function"), &message);
    }
    found
}

/// The `operations` a function declares name queries and mutations, once each.
///
/// The bridge admits a document only when every root field is in the list, so a name
/// that is no operation is one the function is refused every time it sends it. A
/// subscription is refused by name: a function sends one document and reads one
/// answer, and cannot hold a stream open. The schema here is the whole one, so an
/// operation only functions may call is found like any other.
fn undeclarable_operations(
    definition: &fraiseql_functions::FunctionDefinition,
    schema: &CompiledSchema,
) -> Vec<String> {
    let Some(operations) = &definition.operations else {
        return Vec::new();
    };
    let mut failures = Vec::new();
    for (index, name) in operations.iter().enumerate() {
        let declared = schema.queries.iter().any(|q| &q.name == name)
            || schema.mutations.iter().any(|m| &m.name == name);
        if operations[..index].contains(name) {
            failures.push(format!(
                "  function `{}`: operation `{name}` is listed twice in `operations`",
                definition.name,
            ));
        } else if declared {
            // A query or a mutation, of either audience.
        } else if schema.subscriptions.iter().any(|s| &s.name == name) {
            failures.push(format!(
                "  function `{}`: operation `{name}` is a subscription. A function sends one \
                 document and reads one answer; list queries and mutations only",
                definition.name,
            ));
        } else {
            failures.push(format!(
                "  function `{}`: operation `{name}` names no query or mutation. Declared \
                 queries are: {}; declared mutations are: {}",
                definition.name,
                name_list(schema.queries.iter().map(|q| q.name.as_str())),
                name_list(schema.mutations.iter().map(|m| m.name.as_str())),
            ));
        }
    }
    failures
}

/// The `when` predicates name keys the triggering entity holds.
///
/// A predicate is evaluated against the row image, which on this path is the entity the
/// mutation's function returned, as it returned it: the dispatcher reads the predicate's
/// `field` from it as written. That entity is keyed as a stored document is, so a field
/// published as `reviewStatus` is held under `review_status`
/// ([`FieldDefinition::stored_key`](fraiseql_core::schema::FieldDefinition::stored_key),
/// the key the engine reads the field from). A predicate naming any other key never
/// matches, and a function that never fires looks exactly like one whose condition was not
/// met (#1664: the published name used to be the one accepted, and it is not a key).
///
/// Scoped to `after:mutation` deliberately. `after:capture` images come from the
/// change-log reader and are keyed by database column, which the compiled type does not
/// describe — a check written against the wrong one would refuse correct declarations.
fn unknown_predicate_fields(
    definition: &fraiseql_functions::FunctionDefinition,
    entity_type: &str,
    schema: &CompiledSchema,
) -> Vec<String> {
    let Some(type_def) = schema.types.iter().find(|t| t.name == entity_type) else {
        // The trigger named a type no mutation returns — already reported, or the
        // type is synthesized. Either way there is nothing to check fields against.
        return Vec::new();
    };
    // Two fields may read one key: the predicate names the key, whichever field reads it.
    let keys: Vec<String> = type_def
        .fields
        .iter()
        .map(fraiseql_core::schema::FieldDefinition::stored_key)
        .collect();

    definition
        .when
        .iter()
        .filter(|predicate| !keys.contains(&predicate.field))
        .map(|predicate| {
            // The published spelling of a field is the mistake worth answering by name.
            let published = type_def
                .fields
                .iter()
                .find(|f| f.name.as_str() == predicate.field)
                .map_or_default(|f| {
                    format!(
                        " `{}` is the name the field is published under; the entity holds it \
                         under `{}`.",
                        predicate.field,
                        f.stored_key()
                    )
                });
            format!(
                "  function `{}`: `when` predicate names field `{}`, which is not a key of the \
                 `{entity_type}` its trigger fires on — the predicate can never match, so the \
                 function would never fire.{published} `{entity_type}` holds: {}",
                definition.name,
                predicate.field,
                name_list(keys.iter().map(String::as_str)),
            )
        })
        .collect()
}

/// Every declared function has a module file its runtime can load.
///
/// **Only when `module_dir` is present at compile time.** The compiler is then
/// looking at the real project layout, and a missing module is a typo it can name.
/// When the directory is absent the compiler is plainly not looking at the
/// deployment layout — a CI job compiling before the `.wasm` artifacts are fetched,
/// say — and refusing would block a legitimate workflow over a fact it cannot
/// observe. This is the same trade `--database` makes for column validation.
fn modules_are_present(functions: &FunctionsConfig) -> Vec<(usize, String)> {
    if !functions.module_dir.is_dir() {
        tracing::warn!(
            module_dir = %functions.module_dir.display(),
            "functions module_dir does not exist at compile time — module presence and \
             runtime/extension agreement are unverified; the server checks them at boot"
        );
        return Vec::new();
    }

    functions
        .definitions
        .iter()
        .enumerate()
        .filter(|(_, definition)| definition.resolve_module_path(&functions.module_dir).is_none())
        .map(|(index, definition)| {
            let message = format!(
                "  function `{}`: no module for the {:?} runtime at {} — the server loads \
                 `<module_dir>/<name>.<ext>`, so the file name must match the declared function \
                 name and the extension must match the declared runtime",
                definition.name,
                definition.runtime,
                definition.module_path_pattern(&functions.module_dir),
            );
            (index, message)
        })
        .collect()
}

/// Every enabled source's connector can be loaded (#1399).
///
/// A connector is a Deno module bound by name — `<module_dir>/<function>.<ext>`, the
/// rule the server's loader applies, from [`RuntimeType::resolve_module_path`] — or a
/// declared function of that name. With no `functions` section there is no
/// `module_dir` at all, so the source can never run. The file itself is checked only
/// when `module_dir` exists at compile time, for the reason [`modules_are_present`]
/// gives.
fn unloadable_connectors(
    functions: Option<&FunctionsConfig>,
    schema: &CompiledSchema,
) -> Vec<(usize, String)> {
    let enabled = schema.sources.iter().enumerate().filter(|(_, source)| source.enabled);
    let Some(functions) = functions else {
        return enabled
            .map(|(index, source)| {
                let message = format!(
                    "  source `{}`: runs the connector `{}`, but there is no `functions` \
                     section to load it from — declare `[functions] module_dir` with `{}.ts` \
                     in it, or disable the source",
                    source.name, source.function, source.function,
                );
                (index, message)
            })
            .collect();
    };
    if !functions.module_dir.is_dir() {
        return Vec::new();
    }
    let runtime = RuntimeType::Deno;
    enabled
        .filter(|(_, source)| !functions.definitions.iter().any(|d| d.name == source.function))
        .filter(|(_, source)| {
            runtime.resolve_module_path(&functions.module_dir, &source.function).is_none()
        })
        .map(|(index, source)| {
            let message = format!(
                "  source `{}`: no connector module at {} — the server loads a source's \
                 connector from `<module_dir>/<function>.<ext>`, so the file name must match \
                 the source's `function`",
                source.name,
                runtime.module_path_pattern(&functions.module_dir, &source.function),
            );
            (index, message)
        })
        .collect()
}

/// The function-backed queries in a compiled schema, as bindings to check (#1329).
///
/// Built from the **compiled** schema rather than the intermediate one, so it sees
/// the same `function` value the server will read at boot — the two call sites of
/// `validate_query_bindings` are then answering a question about the same bytes.
fn query_function_bindings(schema: &CompiledSchema) -> Vec<QueryFunctionBinding<'_>> {
    schema
        .queries
        .iter()
        .filter_map(|query| {
            query.function.as_deref().map(|function| QueryFunctionBinding {
                query: query.name.as_str(),
                function,
            })
        })
        .collect()
}

/// Render a de-duplicated, sorted name list for a diagnostic, or say there are none.
fn name_list<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let mut names: Vec<&str> = names.collect();
    names.sort_unstable();
    names.dedup();
    if names.is_empty() {
        "(none declared)".to_string()
    } else {
        names.join(", ")
    }
}
