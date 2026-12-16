//! One diagnostic envelope for refused input: a refused schema document and a refused
//! configuration are reported in the same shape.
//!
//! A [`Diagnostic`] carries a stable code from the one registry ([`DiagnosticCode`]), a
//! severity, where it is, what is wrong and what to do. A configuration refusal keeps its
//! [`ConfigDiagnostic`] as `config`: its file, table, key and replacement are not lost.
//!
//! [`Refused`] is the error a command returns when its input is refused. The runner finds it
//! in the error chain, exits 2, and prints its diagnostics.

use std::fmt;

use fraiseql_core::utils::config_diagnostic::{ConfigDiagnostic, DiagnosticCode};
use serde::Serialize;

use crate::schema::validator::{ErrorSeverity, ValidationError};

/// How bad a diagnostic is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The input is refused.
    Error,
    /// The input is taken; something in it may not do what its author meant.
    Warning,
}

/// One finding about refused input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    /// The finding's kind, as tools match on it.
    pub code:       DiagnosticCode,
    /// Whether it refuses the input.
    pub severity:   Severity,
    /// Where it is: a path into the schema document (`queries[1].name`), or a dotted table
    /// and key of a configuration file (`project.nmae`).
    pub path:       String,
    /// The finding as a person reads it.
    pub message:    String,
    /// What to write instead, when there is something to suggest.
    pub suggestion: Option<String>,
    /// For a configuration refusal, its file, table, key and replacement.
    pub config:     Option<ConfigDiagnostic>,
}

impl Diagnostic {
    /// An error at `path`, with no suggestion yet.
    #[must_use]
    pub fn error(
        code: DiagnosticCode,
        path: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            code,
            severity: Severity::Error,
            path: path.into(),
            message: message.into(),
            suggestion: None,
            config: None,
        }
    }

    /// The same diagnostic, suggesting `suggestion`.
    #[must_use]
    pub fn suggesting(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }
}

impl From<&ConfigDiagnostic> for Diagnostic {
    fn from(refusal: &ConfigDiagnostic) -> Self {
        let path = match (refusal.table.as_str(), refusal.key.as_deref()) {
            (table, None) => table.to_owned(),
            ("", Some(key)) => key.to_owned(),
            (table, Some(key)) => format!("{table}.{key}"),
        };
        Self {
            code: refusal.code,
            severity: Severity::Error,
            path,
            message: refusal.message.clone(),
            suggestion: refusal.replacement.clone(),
            config: Some(refusal.clone()),
        }
    }
}

impl From<&ValidationError> for Diagnostic {
    fn from(error: &ValidationError) -> Self {
        Self {
            code:       error.code,
            severity:   match error.severity {
                ErrorSeverity::Error => Severity::Error,
                ErrorSeverity::Warning => Severity::Warning,
            },
            path:       error.path.clone(),
            message:    error.message.clone(),
            suggestion: error.suggestion.clone(),
            config:     None,
        }
    }
}

/// Input refused, with every diagnostic found: at least one is an error.
///
/// Displays as the errors in prose, so a caller that reads only the message (an embedder,
/// `fraiseql run`) still reads each of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// What the input was, for the prose (`Schema validation`).
    pub what:        &'static str,
    /// Every diagnostic found, errors and warnings, in the order found.
    pub diagnostics: Vec<Diagnostic>,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let errors: Vec<&Diagnostic> =
            self.diagnostics.iter().filter(|d| d.severity == Severity::Error).collect();
        write!(f, "{} failed with {} error(s):", self.what, errors.len())?;
        for error in errors {
            write!(f, "\n  - {} ({})", error.message, error.path)?;
        }
        Ok(())
    }
}

impl std::error::Error for Refused {}

impl Refused {
    /// `Ok` when `diagnostics` is empty, else the input refused with every one of them.
    ///
    /// # Errors
    ///
    /// Returns the [`Refused`] when there is a diagnostic.
    pub fn unless_empty(what: &'static str, diagnostics: Vec<Diagnostic>) -> Result<(), Self> {
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(Self { what, diagnostics })
        }
    }
}

/// The diagnostics `error` carries at any depth of its chain: a [`Refused`]'s, or the one a
/// [`ConfigDiagnostic`] makes. Empty when the error is not refused input.
#[must_use]
pub fn diagnostics_of(error: &anyhow::Error) -> Vec<Diagnostic> {
    error
        .chain()
        .find_map(|cause| {
            cause
                .downcast_ref::<Refused>()
                .map(|refused| refused.diagnostics.clone())
                .or_else(|| {
                    cause.downcast_ref::<ConfigDiagnostic>().map(|c| vec![Diagnostic::from(c)])
                })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
