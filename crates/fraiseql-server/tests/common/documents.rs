//! Request documents written the way the engine binds them.

use serde_json::Value;

/// `body` with its document `{ root ... }` declaring each of its variables and writing it
/// as the root field's argument of that name: a root field's arguments are the ones its
/// document writes, so a request that means a variable to reach an argument writes it there.
///
/// # Panics
///
/// When `body` has no `query` of that shape, or its `variables` are not an object.
pub fn writing_each_variable(body: &Value) -> Value {
    let mut body = body.clone();
    let names: Vec<String> = body.get("variables").map_or_default(|v| {
        v.as_object().expect("an object of variables").keys().cloned().collect()
    });
    if names.is_empty() {
        return body;
    }
    let document = body["query"].as_str().expect("a query").to_string();
    let rest = document.trim_start().strip_prefix('{').expect("a document `{ root ... }`");
    let rest = rest.trim_start();
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
    let (root, rest) = rest.split_at(end);
    assert!(
        !rest.trim_start().starts_with('('),
        "the root writes no arguments yet: {document}"
    );
    let declared: Vec<String> = names.iter().map(|n| format!("${n}: JSON")).collect();
    let written: Vec<String> = names.iter().map(|n| format!("{n}: ${n}")).collect();
    body["query"] = Value::String(format!(
        "query({}) {{ {root}({}){rest}",
        declared.join(", "),
        written.join(", ")
    ));
    body
}
