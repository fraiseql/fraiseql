//! A function root's parameters filled from the request's `where`.
//!
//! A query read from a function (`sql_source_kind: "function"`) is called with its
//! arguments, and the client's `where` filters the rows the call returns. A read computed
//! over a range needs the range itself, to clamp its edges and to bound its scan by an
//! indexed column. A [`WhereBoundParameter`] is a parameter of the function filled from
//! one operand of the request's `where`, such as `date.gte`. The `where` still filters the
//! rows the function returns.

use serde::{Deserialize, Serialize};

use super::argument::ArgumentDefinition;

/// The comparison a [`WhereBoundParameter`] reads from the request's `where`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BoundOperator {
    /// `eq`.
    Eq,
    /// `gt`.
    Gt,
    /// `gte`.
    Gte,
    /// `lt`.
    Lt,
    /// `lte`.
    Lte,
}

impl BoundOperator {
    /// Every operator a parameter can be bound to.
    pub const ALL: [Self; 5] = [Self::Eq, Self::Gt, Self::Gte, Self::Lt, Self::Lte];

    /// The operator's key in a `where` input, e.g. `gte`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Eq => "eq",
            Self::Gt => "gt",
            Self::Gte => "gte",
            Self::Lt => "lt",
            Self::Lte => "lte",
        }
    }

    /// The operator named `key`, if a parameter can be bound to it.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.key() == key)
    }
}

/// A parameter of a function root filled from one operand of the request's `where`:
/// `field.operator` at the top level of the filter.
///
/// It is not a GraphQL argument: a client sets it only through `where`. It is bound to
/// the function's parameter at [`position`](Self::position) among the query's own
/// parameters (its arguments, auto-params left out, and these), before the inject
/// params. Absent from the request, it binds its argument's default, else `NULL`; a
/// non-nullable one with no default is then refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhereBoundParameter {
    /// The parameter as authored: its name, type, nullability and default.
    pub argument: ArgumentDefinition,
    /// The field of the query's return type whose operand fills it.
    pub field:    String,
    /// The operand's comparison.
    pub operator: BoundOperator,
    /// Its place among the function's parameters, counted from zero, before the inject
    /// params.
    pub position: usize,
}

impl WhereBoundParameter {
    /// `field.operator`, as authored in `from_where`.
    #[must_use]
    pub fn operand(&self) -> String {
        format!("{}.{}", self.field, self.operator.key())
    }
}
