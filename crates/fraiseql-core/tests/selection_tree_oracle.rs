//! The selection normaliser answers every case as graphql-js does.
//!
//! `tools/oracle/collect-fields/expected.json` holds documents from graphql-js's own tests of
//! `CollectFields`, field merging, `@skip`/`@include` and `@defer` (vendored under their MIT
//! licence), and FraiseQL's own, each answered by graphql-js (`generate.mjs`): a root value per
//! member choice and per combination of Boolean variables, and what graphql-js delivers for it,
//! at once and deferred.
//!
//! Each valid case is parsed by FraiseQL's parser, collected by
//! [`selection_tree::normalise`] and answered by [`selection_tree::shape`] over the same root
//! value. The initial `data` must equal graphql-js's to the byte, its key order included, and
//! the deferred payloads must be the same set of `(path, label, data)`.
//!
//! **One relaxation**, for a field graphql-js's own execution plan puts under two or more
//! `@defer`s (`shared` in `expected.json`, from `buildExecutionPlan`, never from this crate):
//! graphql-js delivers it with whichever of them is released first, which depends on when each
//! one's other fields complete. `defer#42` is that case: `id` is under `C1` and `C2`, as deep as
//! each other, and graphql-js sends it with `C2` because `C1`'s `friends` list resolves later.
//! A run that differs from graphql-js is compared again with each such field taken out of both
//! answers, and passes only when the field is delivered exactly once, under one of graphql-js's
//! groups for it, with graphql-js's value, and everything else is byte for byte the same. The
//! cases that pass only that way are pinned ([`RELAXED`]), so the relaxation cannot spread.
//!
//! What the oracle holds is pinned too: the number of cases, of valid ones, of runs, and of
//! skipped ones by category ([`SKIPPED`]). A case dropped from `expected.json` fails here.
//!
//! **Execution engine:** none (pure) · **Infrastructure:** none · **Parallelism:** safe
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{collections::HashMap, fmt::Write as _};

use fraiseql_core::graphql::{
    DeferredPayload, parse_query_with_operation_name,
    selection_tree::{self, FieldKind, SchemaTypes},
    value_json,
};
use serde_json::Value;

/// The cases in `expected.json`, the valid ones, and the runs made of them.
const CASES: usize = 200;
const VALID: usize = 110;
const RUNS: usize = 141;

/// The cases no run is made for, by the category `generate.mjs` gives each.
const SKIPPED: &[(&str, usize)] = &[
    // graphql-js does not parse them: fragment arguments, an experimental syntax.
    ("unparsed", 20),
    // Introspection, which FraiseQL answers outside the normaliser.
    ("introspection", 1),
    ("subscription", 0),
];

/// The cases that agree with graphql-js only through the relaxation for shared deferred fields.
const RELAXED: &[&str] = &["defer#42"];

/// A deferred payload: its path, label and data.
type Payload = (Value, Option<String>, Value);

/// A schema's types, as `generate.mjs` writes them.
struct JsonTypes<'a>(&'a Value);

impl SchemaTypes for JsonTypes<'_> {
    fn possible_types(&self, name: &str) -> Option<Vec<String>> {
        if self.0["objects"].get(name).is_some() {
            return Some(vec![name.to_string()]);
        }
        let members = self.0["abstracts"].get(name)?.as_array()?;
        Some(members.iter().map(|m| m.as_str().unwrap().to_string()).collect())
    }

    fn field_kind(&self, object: &str, field: &str) -> Option<FieldKind> {
        match self.0["objects"].get(object)?.get(field)? {
            Value::Null => Some(FieldKind::Leaf),
            Value::String(named) => Some(FieldKind::Composite(named.clone())),
            other => panic!("expected.json types `{object}.{field}` as {other}"),
        }
    }
}

/// Deferred payloads as a set: sorted by path, then label.
fn canonical(mut deferred: Vec<Payload>) -> Vec<Payload> {
    deferred.sort_by(|a, b| (a.0.to_string(), &a.1).cmp(&(b.0.to_string(), &b.1)));
    deferred
}

fn expected_deferred(run: &Value) -> Vec<Payload> {
    run["deferred"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["path"].clone(), d["label"].as_str().map(String::from), d["data"].clone()))
        .collect()
}

fn got_deferred(deferred: Vec<DeferredPayload>) -> Vec<Payload> {
    deferred
        .into_iter()
        .map(|d| (Value::Array(d.path), d.label, Value::Object(d.data)))
        .collect()
}

/// Take `key` out of every payload at `path`: the label and value of each it was in.
fn take(deferred: &mut [Payload], path: &Value, key: &str) -> Vec<(Option<String>, Value)> {
    let mut out = Vec::new();
    for payload in deferred.iter_mut().filter(|p| p.0 == *path) {
        if let Some(value) = payload.2.as_object_mut().unwrap().remove(key) {
            out.push((payload.1.clone(), value));
        }
    }
    out
}

/// Whether the initial `data` holds `key` in the object at `path`.
fn at_once(data: &Value, path: &Value, key: &str) -> bool {
    let mut value = data;
    for step in path.as_array().unwrap() {
        let next = match step {
            Value::String(name) => value.get(name.as_str()),
            Value::Number(index) => value.get(usize::try_from(index.as_u64().unwrap()).unwrap()),
            _ => None,
        };
        let Some(next) = next else { return false };
        value = next;
    }
    value.get(key).is_some()
}

/// `got` against `want` with each of graphql-js's shared deferred fields taken out of both: why
/// they still differ, if they do.
fn relaxed(
    run: &Value,
    data: &Value,
    mut got: Vec<Payload>,
    mut want: Vec<Payload>,
) -> Result<(), String> {
    let Some(shared) = run["shared"].as_array() else {
        return Err("expected.json records no `shared` for this run".to_string());
    };
    for shared in shared {
        let path = &shared["path"];
        let key = shared["key"].as_str().unwrap();
        let labels: Vec<Option<String>> = shared["labels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().map(String::from))
            .collect();
        let theirs = take(&mut want, path, key);
        let ours = take(&mut got, path, key);
        let [(_, expected)] = theirs.as_slice() else {
            return Err(format!("graphql-js delivers `{key}` at {path} {} times", theirs.len()));
        };
        let [(label, value)] = ours.as_slice() else {
            return Err(format!("`{key}` at {path} is delivered {} times, not once", ours.len()));
        };
        if at_once(data, path, key) {
            return Err(format!("`{key}` at {path} is delivered at once as well as later"));
        }
        if !labels.contains(label) {
            return Err(format!(
                "`{key}` at {path} is delivered under {label:?}, none of {labels:?}"
            ));
        }
        if value != expected {
            return Err(format!("`{key}` at {path} is {value}, not {expected}"));
        }
    }
    let rest = |payloads: Vec<Payload>| {
        canonical(
            payloads
                .into_iter()
                .filter(|p| p.2.as_object().is_some_and(|o| !o.is_empty()))
                .collect(),
        )
    };
    let (got, want) = (rest(got), rest(want));
    if got == want {
        Ok(())
    } else {
        Err(format!("the rest differs\n    got      {got:?}\n    expected {want:?}"))
    }
}

/// Every run of `case` that FraiseQL does not answer as graphql-js does, one line each, and
/// whether some run agrees only through the relaxation for shared deferred fields.
fn disagreements(case: &Value, types: &JsonTypes<'_>, roots: &Value) -> (Vec<String>, bool) {
    let id = case["id"].as_str().unwrap();
    let document = case["document"].as_str().unwrap();
    let mut out = Vec::new();
    let mut through_relaxation = false;
    for (n, run) in case["runs"].as_array().unwrap().iter().enumerate() {
        let at = format!("{id} run {n} ({})", run["variables"]);
        let parsed = match parse_query_with_operation_name(document, run["operationName"].as_str())
        {
            Ok(parsed) => parsed,
            Err(e) => {
                out.push(format!("{at}: FraiseQL's parser refuses it: {e}"));
                continue;
            },
        };
        let Some(root_type) = roots[parsed.operation_type.as_str()].as_str() else {
            out.push(format!("{at}: the schema has no {} type", parsed.operation_type));
            continue;
        };
        let mut variables: HashMap<String, Value> = run["variables"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (name, default) in value_json::variable_defaults(&parsed.variables).unwrap() {
            variables.entry(name).or_insert(default);
        }
        let tree = match selection_tree::normalise(
            &parsed.selections,
            &parsed.fragments,
            root_type,
            &variables,
            types,
        ) {
            Ok(tree) => tree,
            Err(e) => {
                out.push(format!("{at}: normalise refuses it: {e}"));
                continue;
            },
        };
        let shaped = match selection_tree::shape(&tree, &run["root"]) {
            Ok(shaped) => shaped,
            Err(e) => {
                out.push(format!("{at}: shape refuses it: {e}"));
                continue;
            },
        };
        let want = run["data"].to_string();
        let got = shaped.data.to_string();
        if got != want {
            out.push(format!("{at}: data\n    got      {got}\n    expected {want}"));
        }
        let want = canonical(expected_deferred(run));
        let got = canonical(got_deferred(shaped.deferred));
        if got != want {
            match relaxed(run, &shaped.data, got.clone(), want.clone()) {
                Ok(()) => through_relaxation = true,
                Err(why) => out.push(format!(
                    "{at}: deferred ({why})\n    got      {got:?}\n    expected {want:?}"
                )),
            }
        }
    }
    (out, through_relaxation)
}

/// What `expected.json` holds: the case and run counts, and each skipped case's category.
fn holdings(cases: &[Value]) -> Vec<String> {
    let mut wrong = Vec::new();
    let valid = cases.iter().filter(|c| c["valid"].as_bool().unwrap()).count();
    let runs: usize = cases.iter().map(|c| c["runs"].as_array().unwrap().len()).sum();
    for (what, got, want) in [
        ("cases", cases.len(), CASES),
        ("valid cases", valid, VALID),
        ("runs", runs, RUNS),
    ] {
        if got != want {
            wrong.push(format!("expected.json holds {got} {what}, not {want}"));
        }
    }
    for &(category, want) in SKIPPED {
        let got = cases.iter().filter(|c| c["skip"]["category"] == category).count();
        if got != want {
            wrong.push(format!("{got} case(s) are skipped as `{category}`, not {want}"));
        }
    }
    for case in cases.iter().filter(|c| !c["skip"].is_null()) {
        let category = case["skip"]["category"].as_str().unwrap_or_default();
        if !SKIPPED.iter().any(|&(c, _)| c == category) {
            wrong.push(format!("{} is skipped as `{category}`, which is no category", case["id"]));
        }
        if case["skip"]["reason"].as_str().is_none_or(str::is_empty) {
            wrong.push(format!("{} is skipped without a reason", case["id"]));
        }
        if !case["runs"].as_array().unwrap().is_empty() {
            wrong.push(format!("{} is skipped and still has runs", case["id"]));
        }
    }
    wrong
}

#[test]
fn every_case_is_answered_as_graphql_js_answers_it() {
    let path =
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/oracle/collect-fields/expected.json");
    let expected: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = expected["cases"].as_array().unwrap();
    let held = holdings(cases);
    assert!(held.is_empty(), "the oracle does not hold what it should:\n{}", held.join("\n"));

    let mut report = String::new();
    let mut failing = 0;
    let mut relaxed_cases = Vec::new();
    for case in cases {
        if !case["valid"].as_bool().unwrap() || !case["skip"].is_null() {
            continue;
        }
        let types = &expected["types"][case["schema"].as_str().unwrap()];
        let (wrong, through_relaxation) = disagreements(case, &JsonTypes(types), types);
        if !wrong.is_empty() {
            failing += 1;
            let _ = writeln!(report, "{} — {}", case["id"], case["title"]);
            for line in wrong {
                let _ = writeln!(report, "  {line}");
            }
        } else if through_relaxation {
            relaxed_cases.push(case["id"].as_str().unwrap());
        }
    }
    assert!(failing == 0, "{failing} case(s) disagree with graphql-js:\n{report}");
    assert_eq!(
        relaxed_cases, RELAXED,
        "the cases that agree only through the relaxation for shared deferred fields"
    );
}
