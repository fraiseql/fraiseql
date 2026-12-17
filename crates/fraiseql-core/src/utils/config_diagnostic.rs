//! A refused configuration, as data: a stable code, the file, the table and key it names,
//! and what to write instead.
//!
//! The project configuration (`fraiseql.toml`) and the server's configuration file refuse
//! a spelling with the same codes, so a tool driving `fraiseql` can tell a refused
//! configuration from any other failure, and find the key, without parsing the message.
//!
//! [`DiagnosticCode`] is the one registry of diagnostic codes: those of a refused
//! configuration (`E-CONFIG-*`), those `fraiseql compile` gives a schema document
//! (`E-SCHEMA-*` for an error, `W-SCHEMA-*` for a warning), and those of a row-isolated
//! schema that leaves a root unscoped (`E-TENANCY-*`).

use std::fmt;

use serde::Serialize;

/// The kind of a diagnostic: a configuration refusal, or an error or warning in a schema
/// document. Stable: tools match on [`Self::as_str`], and a code is never renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DiagnosticCode {
    /// A spelling the file no longer takes; the replacement names the one it takes.
    #[serde(rename = "E-CONFIG-RETIRED")]
    Retired,
    /// A key nothing reads: refused rather than accepted and ignored. No replacement.
    #[serde(rename = "E-CONFIG-UNREAD")]
    Unread,
    /// A key a command never applied.
    #[serde(rename = "E-CONFIG-UNAPPLIED")]
    Unapplied,
    /// A setting written in the wrong file or table.
    #[serde(rename = "E-CONFIG-MISPLACED")]
    Misplaced,
    /// Two sources declare one setting and differ.
    #[serde(rename = "E-CONFIG-DISAGREES")]
    Disagrees,
    /// A key the file's grammar does not take; the replacement names the accepted spelling
    /// nearest to it, when one is near.
    #[serde(rename = "E-CONFIG-UNKNOWN-KEY")]
    UnknownKey,
    /// One setting made in two files that are read together, whether or not the two values
    /// agree: neither could win without a rule nobody wrote down. `also_in` names the other.
    #[serde(rename = "E-CONFIG-SET-TWICE")]
    SetTwice,
    /// Two declarations of one kind share a name, or two sources share a cursor.
    #[serde(rename = "E-SCHEMA-DUPLICATE-NAME")]
    DuplicateName,
    /// A reference to a type, enum or scalar nobody declared.
    #[serde(rename = "E-SCHEMA-UNKNOWN-TYPE")]
    UnknownType,
    /// A reference to a field the type does not have.
    #[serde(rename = "E-SCHEMA-UNKNOWN-FIELD")]
    UnknownField,
    /// A name that is not a usable SQL identifier, or a reserved character in a name.
    #[serde(rename = "E-SCHEMA-INVALID-IDENTIFIER")]
    InvalidIdentifier,
    /// A value outside what its key takes.
    #[serde(rename = "E-SCHEMA-INVALID-VALUE")]
    InvalidValue,
    /// A declaration lacks something it cannot work without.
    #[serde(rename = "E-SCHEMA-MISSING")]
    Missing,
    /// A list query names no view to read from.
    #[serde(rename = "W-SCHEMA-NO-SOURCE")]
    NoSource,
    /// A mutation injects parameters, which its function must declare last.
    #[serde(rename = "W-SCHEMA-INJECT-ORDER")]
    InjectOrder,
    /// An observer's retry settings make it never run, or retry at once.
    #[serde(rename = "W-SCHEMA-RETRY")]
    Retry,
    /// A source or function runs with more authority than it may need.
    #[serde(rename = "W-SCHEMA-RUN-AS")]
    RunAs,
    /// A schema document key under a spelling the compiler does not read: another SDK's,
    /// the other authoring surface's, or one removed. The suggestion names the key it reads.
    #[serde(rename = "E-SCHEMA-RETIRED")]
    SchemaRetired,
    /// A schema document key where the document does not take it.
    #[serde(rename = "E-SCHEMA-MISPLACED")]
    SchemaMisplaced,
    /// Row isolation's tenant claim made optional: a caller without it would read unscoped.
    #[serde(rename = "E-TENANCY-OPTIONAL-CLAIM")]
    OptionalTenantClaim,
    /// Row isolation is configured and no type carries `@tenant_id`: nothing is scoped.
    #[serde(rename = "E-TENANCY-NOTHING-SCOPED")]
    NothingScoped,
    /// An explicit injection that leaves out the tenant a returned type is scoped by.
    #[serde(rename = "E-TENANCY-MISSING-INJECT")]
    MissingTenantInject,
    /// A type listed as shared by every tenant that also carries `@tenant_id`.
    #[serde(rename = "E-TENANCY-SHARED-AND-SCOPED")]
    SharedAndScoped,
    /// A type a root returns that carries no `@tenant_id` and is not listed as shared.
    #[serde(rename = "E-TENANCY-UNDECLARED-TYPE")]
    UndeclaredTenancy,
    /// Two settings of one declaration that cannot be combined, or a setting that needs
    /// another turned on that is off.
    #[serde(rename = "E-SCHEMA-CONFLICT")]
    SchemaConflict,
}

impl DiagnosticCode {
    /// Every code, in the order the documentation lists them.
    pub const ALL: [Self; 25] = [
        Self::Retired,
        Self::Unread,
        Self::Unapplied,
        Self::Misplaced,
        Self::Disagrees,
        Self::UnknownKey,
        Self::SetTwice,
        Self::DuplicateName,
        Self::UnknownType,
        Self::UnknownField,
        Self::InvalidIdentifier,
        Self::InvalidValue,
        Self::Missing,
        Self::NoSource,
        Self::InjectOrder,
        Self::Retry,
        Self::RunAs,
        Self::SchemaRetired,
        Self::SchemaMisplaced,
        Self::OptionalTenantClaim,
        Self::NothingScoped,
        Self::MissingTenantInject,
        Self::SharedAndScoped,
        Self::UndeclaredTenancy,
        Self::SchemaConflict,
    ];

    /// The code as tools see it, such as `E-CONFIG-RETIRED`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retired => "E-CONFIG-RETIRED",
            Self::Unread => "E-CONFIG-UNREAD",
            Self::Unapplied => "E-CONFIG-UNAPPLIED",
            Self::Misplaced => "E-CONFIG-MISPLACED",
            Self::Disagrees => "E-CONFIG-DISAGREES",
            Self::UnknownKey => "E-CONFIG-UNKNOWN-KEY",
            Self::SetTwice => "E-CONFIG-SET-TWICE",
            Self::DuplicateName => "E-SCHEMA-DUPLICATE-NAME",
            Self::UnknownType => "E-SCHEMA-UNKNOWN-TYPE",
            Self::UnknownField => "E-SCHEMA-UNKNOWN-FIELD",
            Self::InvalidIdentifier => "E-SCHEMA-INVALID-IDENTIFIER",
            Self::InvalidValue => "E-SCHEMA-INVALID-VALUE",
            Self::Missing => "E-SCHEMA-MISSING",
            Self::NoSource => "W-SCHEMA-NO-SOURCE",
            Self::InjectOrder => "W-SCHEMA-INJECT-ORDER",
            Self::Retry => "W-SCHEMA-RETRY",
            Self::RunAs => "W-SCHEMA-RUN-AS",
            Self::SchemaRetired => "E-SCHEMA-RETIRED",
            Self::SchemaMisplaced => "E-SCHEMA-MISPLACED",
            Self::OptionalTenantClaim => "E-TENANCY-OPTIONAL-CLAIM",
            Self::NothingScoped => "E-TENANCY-NOTHING-SCOPED",
            Self::MissingTenantInject => "E-TENANCY-MISSING-INJECT",
            Self::SharedAndScoped => "E-TENANCY-SHARED-AND-SCOPED",
            Self::UndeclaredTenancy => "E-TENANCY-UNDECLARED-TYPE",
            Self::SchemaConflict => "E-SCHEMA-CONFLICT",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The other place a setting is made: the file, and the key as that file spells it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlsoIn {
    /// The other file.
    pub file: String,
    /// The key there, dotted when it sits in a table.
    pub key:  String,
}

/// A configuration refusal. Displays as its message, so the prose is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigDiagnostic {
    /// What kind of refusal this is.
    pub code:        DiagnosticCode,
    /// The file refused, once the loader that read it knows its path.
    pub file:        Option<String>,
    /// The table, dotted (`security.rate_limiting`); empty for the top level.
    pub table:       String,
    /// The key, or `None` when the whole table is refused.
    pub key:         Option<String>,
    /// What to write instead, when there is something to write.
    pub replacement: Option<String>,
    /// For a misplaced setting, the file it belongs in, when that is another file.
    pub belongs_in:  Option<String>,
    /// For a setting made twice, the other file and its key.
    pub also_in:     Option<AlsoIn>,
    /// The refusal as a person reads it.
    #[serde(skip)]
    pub message:     String,
}

impl ConfigDiagnostic {
    /// A refusal of `table` (and `key`, when not empty), with no file yet.
    #[must_use]
    pub fn new(code: DiagnosticCode, table: &str, key: &str, message: String) -> Self {
        Self {
            code,
            file: None,
            table: table.to_owned(),
            key: (!key.is_empty()).then(|| key.to_owned()),
            replacement: None,
            belongs_in: None,
            also_in: None,
            message,
        }
    }

    /// The same refusal, naming what to write instead.
    #[must_use]
    pub fn with_replacement(mut self, replacement: &str) -> Self {
        self.replacement = Some(replacement.to_owned());
        self
    }

    /// The same refusal, naming the file the setting belongs in.
    #[must_use]
    pub fn with_belongs_in(mut self, file: &str) -> Self {
        self.belongs_in = Some(file.to_owned());
        self
    }
}

impl ConfigDiagnostic {
    /// The same refusal, naming the other file the setting is made in, and its key there.
    #[must_use]
    pub fn with_also_in(mut self, file: &str, key: &str) -> Self {
        self.also_in = Some(AlsoIn {
            file: file.to_owned(),
            key:  key.to_owned(),
        });
        self
    }
}

impl fmt::Display for ConfigDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigDiagnostic {}

pub mod schema;

#[cfg(test)]
mod tests;
