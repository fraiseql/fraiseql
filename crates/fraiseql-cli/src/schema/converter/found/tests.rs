#![allow(clippy::unwrap_used)] // Reason: test code

use super::*;

#[test]
fn a_path_joins_under_its_prefix() {
    assert_eq!(joined("types[3]", "fields[2]"), "types[3].fields[2]");
    assert_eq!(joined("types[3]", "[2]"), "types[3][2]");
    assert_eq!(joined("types[3]", ""), "types[3]");
    assert_eq!(joined("", "rest.path"), "rest.path");
}

#[test]
fn each_item_is_converted_and_each_refusal_is_kept_under_its_place() {
    let mut found = Vec::new();
    let converted = each(&mut found, "types", [(0, 1), (1, 2), (2, 3)], |n| {
        if n % 2 == 1 {
            Err(refusal(DiagnosticCode::InvalidValue, "name", format!("{n} is odd")))
        } else {
            Ok(n)
        }
    })
    .unwrap();
    assert_eq!(converted, vec![2]);
    let paths: Vec<&str> = found.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(paths, ["types[0].name", "types[2].name"]);
}

#[test]
fn an_error_that_is_not_a_refusal_is_returned_at_once() {
    let mut found = Vec::new();
    let mut seen = Vec::new();
    let error = each(&mut found, "types", [(0, 0), (1, 1)], |n| {
        seen.push(n);
        Err::<(), _>(anyhow::anyhow!("disk full"))
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "disk full");
    assert_eq!(seen, [0]);
    assert_eq!(found, Vec::<Diagnostic>::new());
}

#[test]
fn a_refusal_under_context_is_still_found() {
    use anyhow::Context as _;
    let error = Err::<(), _>(refusal(DiagnosticCode::Missing, "a", "m"))
        .context("while converting")
        .unwrap_err();
    let diagnostics = refused_under("types[1]", error).unwrap();
    assert_eq!(diagnostics[0].path, "types[1].a");
    assert_eq!(diagnostics[0].message, "while converting: m");
}
