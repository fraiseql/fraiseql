//! Request documents written the way the engine binds them.

#![allow(dead_code)] // Reason: each integration test binary uses only a subset of helpers
#![allow(clippy::string_slice)] // Reason: test code, a panic fails the test

use fraiseql_core::{runtime::published_argument_type, schema::CompiledSchema};
use serde_json::Value;

/// `document`, `{ root ... }` or `mutation { root ... }`, declaring each of `variables` and
/// writing it as the root field's argument of that name, after any the root already writes.
/// A variable may not share its name with an argument the root writes: the root would then
/// give that argument twice, which a document may not (GraphQL § 5.4.2).
///
/// A root field's arguments are the ones its document writes, so a request that means a
/// variable to reach an argument declares it and writes it there, at the type the argument
/// publishes in `schema`. An argument the root does not declare (an auto-parameter such as
/// `where` or `limit`) is declared `JSON`.
///
/// # Panics
///
/// When `document` is not of that shape, `variables` is not an object, or a variable is named
/// like an argument the root already writes.
#[must_use]
pub fn writing_each_variable(schema: &CompiledSchema, document: &str, variables: &Value) -> String {
    let names: Vec<&String> =
        variables.as_object().expect("an object of variables").keys().collect();
    if names.is_empty() {
        return document.to_string();
    }
    let trimmed = document.trim_start();
    let (keyword, body) = ["mutation", "query"]
        .iter()
        .find_map(|k| trimmed.strip_prefix(k).map(|rest| (*k, rest)))
        .unwrap_or(("query", trimmed));
    let body = body.trim_start().strip_prefix('{').expect("a document `{ root ... }`");
    let body = body.trim_start();
    let end = body.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(body.len());
    let (root, rest) = body.split_at(end);
    let arguments = if keyword == "mutation" {
        schema.find_mutation(root).map(|m| m.arguments.as_slice())
    } else {
        schema.find_query(root).map(|q| q.arguments.as_slice())
    }
    .unwrap_or_default();
    let declared: Vec<String> = names
        .iter()
        .map(|n| {
            let published = arguments.iter().find(|a| &a.name == *n);
            format!(
                "${n}: {}",
                published.map_or_else(|| "JSON".to_string(), published_argument_type)
            )
        })
        .collect();
    let written: Vec<String> = names.iter().map(|n| format!("{n}: ${n}")).collect();
    let rest = rest.trim_start();
    let (arguments, rest) = match rest.strip_prefix('(') {
        Some(inner) => {
            let close = inner.find(')').expect("the root's arguments close");
            let own = &inner[..close];
            for name in &names {
                assert!(
                    !own.split(',').any(|a| a.split(':').next().map(str::trim) == Some(name)),
                    "`{root}` already writes `{name}`: a variable of that name would give it \
                     twice: {document}"
                );
            }
            (format!("{own} {}", written.join(", ")), &inner[close + 1..])
        },
        None => (written.join(", "), rest),
    };
    format!("{keyword}({}) {{ {root}({arguments}) {rest}", declared.join(", "))
}
