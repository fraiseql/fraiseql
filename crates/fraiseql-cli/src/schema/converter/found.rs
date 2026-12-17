//! What the converter refuses, each refusal a coded diagnostic, so that one run reports
//! every refusal it can find.
//!
//! A refusal is a [`Refused`] error carrying its diagnostics, each pathed from the item it
//! was found in (`rest.path`, `fields[2]`). The loop over the items prefixes each path with
//! the item's place in the document (`types[3]`), so the path a tool reads is the full one
//! (`types[3].fields[2]`).
//!
//! A refusal stops only what reads the item it refuses: the loop goes on to the next item.
//! An error that is not refused input (an I/O error, a defect) is returned at once.

use fraiseql_core::utils::config_diagnostic::DiagnosticCode;

use crate::diagnostic::{Diagnostic, Refused};

/// What a refused conversion's message calls the input it refused.
pub(super) const WHAT: &str = "Schema conversion";

/// The error refusing one thing: `code`, at `path` from the item it is found in.
pub(super) fn refusal(
    code: DiagnosticCode,
    path: impl Into<String>,
    message: impl Into<String>,
) -> anyhow::Error {
    Refused {
        what:        WHAT,
        diagnostics: vec![Diagnostic::error(code, path, message)],
    }
    .into()
}

/// `Ok(())` when `found` is empty; otherwise the error refusing every diagnostic in it.
///
/// # Errors
///
/// Returns the refusal of `found` when it holds a diagnostic.
pub(super) fn unless_found(found: Vec<Diagnostic>) -> anyhow::Result<()> {
    Ok(Refused::unless_empty(WHAT, found)?)
}

/// `path` under `prefix`: `fields[2]` under `types[3]` is `types[3].fields[2]`.
pub(super) fn joined(prefix: &str, path: &str) -> String {
    match (prefix, path) {
        ("", path) => path.to_owned(),
        (prefix, "") => prefix.to_owned(),
        (prefix, path) if path.starts_with('[') => format!("{prefix}{path}"),
        (prefix, path) => format!("{prefix}.{path}"),
    }
}

/// The diagnostics `error` refuses, each pathed under `prefix`. A context the refusal was
/// given on its way (`Type 'Order': inject param 'tenant_id'`) leads each message.
///
/// # Errors
///
/// Returns `error` itself when it is not a refusal.
pub(super) fn refused_under(prefix: &str, error: anyhow::Error) -> anyhow::Result<Vec<Diagnostic>> {
    let mut context = Vec::new();
    let mut refused = None;
    for cause in error.chain() {
        if let Some(found) = cause.downcast_ref::<Refused>() {
            refused = Some(found);
            break;
        }
        context.push(cause.to_string());
    }
    let Some(refused) = refused else {
        return Err(error);
    };
    Ok(refused
        .diagnostics
        .iter()
        .map(|diagnostic| Diagnostic {
            path: joined(prefix, &diagnostic.path),
            message: context.iter().rev().fold(diagnostic.message.clone(), |message, context| {
                format!("{context}: {message}")
            }),
            ..diagnostic.clone()
        })
        .collect())
}

/// `result`'s value; a refusal's diagnostics go to `found`, pathed under `prefix`, and
/// leave `None`.
///
/// # Errors
///
/// Returns an error that is not a refusal.
pub(super) fn keep<T>(
    found: &mut Vec<Diagnostic>,
    prefix: &str,
    result: anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            found.extend(refused_under(prefix, error)?);
            Ok(None)
        },
    }
}

/// `convert` run on every item of `section` (each with its index in the document), the
/// values of those it converts kept in order. Each item's refusal goes to `found`, under
/// `<section>[<index>]`, and the next item is converted.
///
/// # Errors
///
/// Returns the first error that is not a refusal.
pub(super) fn each<T, U>(
    found: &mut Vec<Diagnostic>,
    section: &str,
    items: impl IntoIterator<Item = (usize, T)>,
    mut convert: impl FnMut(T) -> anyhow::Result<U>,
) -> anyhow::Result<Vec<U>> {
    let mut converted = Vec::new();
    for (index, item) in items {
        if let Some(value) = keep(found, &format!("{section}[{index}]"), convert(item))? {
            converted.push(value);
        }
    }
    Ok(converted)
}

#[cfg(test)]
mod tests;
