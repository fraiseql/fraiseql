//! `CollectFields` over a parsed operation, into a [`SelectionTree`].
//!
//! The algorithm is graphql-js 17's (`collectFields`, `collectSubfields`, `buildExecutionPlan`),
//! which the oracle (`tools/oracle/collect-fields`) holds this to, case by case.

use std::collections::HashMap;

use serde_json::Value;

use super::{
    Children, DeferId, DeferUsage, Member, NormaliseError, SchemaTypes, SelectionNode,
    SelectionTree,
};
use crate::graphql::{Directive, FieldSelection, FragmentDefinition, value_json};

/// Collect `selections`, an operation's root selection set on `root_type`, for `variables`
/// (the request's, with the operation's defaults applied).
///
/// # Errors
///
/// [`NormaliseError`] for a selection validation refuses: see its variants.
#[allow(clippy::implicit_hasher)]
// Reason: the variables map is built by the runtime with the default hasher (as
// `selection_set::filter`).
pub fn normalise(
    selections: &[FieldSelection],
    fragments: &[FragmentDefinition],
    root_type: &str,
    variables: &HashMap<String, Value>,
    types: &impl SchemaTypes,
) -> Result<SelectionTree, NormaliseError> {
    if types.possible_types(root_type).as_deref() != Some(&[root_type.to_string()][..]) {
        return Err(NormaliseError::UnknownType(root_type.to_string()));
    }
    let mut collector = Collector {
        fragments,
        variables,
        types,
        defers: Vec::new(),
        origins: Vec::new(),
        spreading: Vec::new(),
    };
    let fields = collector.fields(root_type, &[(selections, None)])?;
    Ok(SelectionTree {
        root_type: root_type.to_string(),
        fields,
        defers: collector.defers,
    })
}

/// Where a `@defer` is written: the address of the selection carrying it, and its place among
/// that selection's directives. Two spreads of one fragment under the same `@defer` are read
/// once; under two different ones, once each (graphql-js keys this on the directive's node).
type Origin = (usize, usize);

/// One occurrence of a response key: the field as written, and the `@defer` it is read under.
struct Occurrence<'d> {
    field: &'d FieldSelection,
    defer: Option<DeferId>,
}

/// A selection set to collect, and the `@defer` it is read under.
type Set<'d> = (&'d [FieldSelection], Option<DeferId>);

struct Collector<'d, 'v, T> {
    fragments: &'d [FragmentDefinition],
    variables: &'v HashMap<String, Value>,
    types:     &'v T,
    defers:    Vec<DeferUsage>,
    /// Where each of `defers` is written, by the same index.
    origins:   Vec<Origin>,
    /// The fragments being read in, outermost first.
    spreading: Vec<&'d str>,
}

impl<'d, T: SchemaTypes> Collector<'d, '_, T> {
    /// The fields `sets` select on a value of the object type `object`, in response order.
    fn fields(
        &mut self,
        object: &str,
        sets: &[Set<'d>],
    ) -> Result<Vec<SelectionNode>, NormaliseError> {
        let mut grouped: Vec<(&'d str, Vec<Occurrence<'d>>)> = Vec::new();
        let mut visited: HashMap<&'d str, Vec<Option<Origin>>> = HashMap::new();
        for &(set, defer) in sets {
            self.visit(object, set, defer, &mut grouped, &mut visited)?;
        }
        grouped
            .into_iter()
            .map(|(key, occurrences)| self.node(object, key, &occurrences))
            .collect()
    }

    /// Read `set` into `grouped` for a value of `object`, under `defer`.
    fn visit(
        &mut self,
        object: &str,
        set: &'d [FieldSelection],
        defer: Option<DeferId>,
        grouped: &mut Vec<(&'d str, Vec<Occurrence<'d>>)>,
        visited: &mut HashMap<&'d str, Vec<Option<Origin>>>,
    ) -> Result<(), NormaliseError> {
        for selection in set {
            if !self.included(&selection.directives)? {
                continue;
            }
            if let Some(condition) = selection.name.strip_prefix("...on ") {
                if !self.applies(condition, object)? {
                    continue;
                }
                let below = match self.defer_of(&selection.directives)? {
                    Some((at, enabled)) => {
                        Some(self.usage(enabled.label, defer, (address(selection), at)))
                    },
                    None => defer,
                };
                self.visit(object, &selection.nested_fields, below, grouped, visited)?;
            } else if let Some(name) = selection.name.strip_prefix("...") {
                let fragment = self
                    .fragments
                    .iter()
                    .find(|f| f.name == name)
                    .ok_or_else(|| NormaliseError::UnknownFragment(name.to_string()))?;
                if !self.applies(&fragment.type_condition, object)? {
                    continue;
                }
                let own = self.defer_of(&selection.directives)?;
                let key = match &own {
                    Some((at, _)) => Some((address(selection), *at)),
                    None => defer.map(|d| self.origins[d.0]),
                };
                let seen = visited.entry(name).or_default();
                if seen.contains(&None) || (key.is_some() && seen.contains(&key)) {
                    continue;
                }
                seen.push(key);
                let below = match own {
                    Some((at, enabled)) => {
                        Some(self.usage(enabled.label, defer, (address(selection), at)))
                    },
                    None => defer,
                };
                if self.spreading.contains(&name) {
                    return Err(NormaliseError::FragmentCycle(name.to_string()));
                }
                self.spreading.push(name);
                self.visit(object, &fragment.selections, below, grouped, visited)?;
                self.spreading.pop();
            } else {
                // A `@defer` on a field is its fragment's, carried there when the parser read
                // the fragment into its set: outermost first, each inside the one before.
                let mut below = defer;
                for (at, directive) in selection.directives.iter().enumerate() {
                    if directive.name == "defer" {
                        if let Some(enabled) = self.defer_enabled(directive)? {
                            below =
                                Some(self.usage(enabled.label, below, (address(selection), at)));
                        }
                    }
                }
                let key = selection.response_key();
                let occurrence = Occurrence {
                    field: selection,
                    defer: below,
                };
                match grouped.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, occurrences)) => occurrences.push(occurrence),
                    None => grouped.push((key, vec![occurrence])),
                }
            }
        }
        Ok(())
    }

    /// The node for the response key `key` of `object`, read from its `occurrences`.
    fn node(
        &mut self,
        object: &str,
        key: &str,
        occurrences: &[Occurrence<'d>],
    ) -> Result<SelectionNode, NormaliseError> {
        let first = occurrences[0].field;
        let leaf_error = || NormaliseError::SelectionOnLeaf {
            object: object.to_string(),
            field:  first.name.clone(),
        };
        let kind = if first.name == "__typename" {
            super::FieldKind::Leaf
        } else {
            self.types.field_kind(object, &first.name).ok_or_else(|| {
                NormaliseError::UnknownField {
                    object: object.to_string(),
                    field:  first.name.clone(),
                }
            })?
        };
        let children = match kind {
            super::FieldKind::Leaf => {
                if occurrences.iter().any(|o| !o.field.nested_fields.is_empty()) {
                    return Err(leaf_error());
                }
                Children::Leaf
            },
            super::FieldKind::Composite(type_name) => {
                let possible = self
                    .types
                    .possible_types(&type_name)
                    .ok_or_else(|| NormaliseError::UnknownType(type_name.clone()))?;
                let sets: Vec<Set<'d>> =
                    occurrences.iter().map(|o| (&o.field.nested_fields[..], o.defer)).collect();
                if possible.len() == 1 && possible[0] == type_name {
                    let fields = self.fields(&type_name, &sets)?;
                    Children::Object { type_name, fields }
                } else {
                    let mut members = Vec::with_capacity(possible.len());
                    for member in possible {
                        let fields = self.fields(&member, &sets)?;
                        members.push(Member {
                            type_name: member,
                            fields,
                        });
                    }
                    Children::Abstract { type_name, members }
                }
            },
        };
        Ok(SelectionNode {
            response_key: key.to_string(),
            field: first.name.clone(),
            arguments: first.arguments.clone(),
            directives: first
                .directives
                .iter()
                .filter(|d| !matches!(d.name.as_str(), "skip" | "include" | "defer"))
                .cloned()
                .collect(),
            defer: self.delivered_under(occurrences),
            children,
        })
    }

    /// The `@defer`s a key is delivered under: none when some occurrence is under none, else
    /// each occurrence's, less any inside another of them (graphql-js's
    /// `getFilteredDeferUsageSet`).
    fn delivered_under(&self, occurrences: &[Occurrence<'_>]) -> Vec<DeferId> {
        let mut set: Vec<DeferId> = Vec::with_capacity(occurrences.len());
        for occurrence in occurrences {
            let Some(defer) = occurrence.defer else {
                return Vec::new();
            };
            if !set.contains(&defer) {
                set.push(defer);
            }
        }
        let inside_another = |defer: DeferId| {
            let mut parent = self.defers[defer.0].parent;
            while let Some(p) = parent {
                if set.contains(&p) {
                    return true;
                }
                parent = self.defers[p.0].parent;
            }
            false
        };
        let mut filtered: Vec<DeferId> =
            set.iter().copied().filter(|d| !inside_another(*d)).collect();
        filtered.sort_unstable();
        filtered
    }

    /// A new `@defer` usage, inside `parent`.
    fn usage(&mut self, label: Option<String>, parent: Option<DeferId>, origin: Origin) -> DeferId {
        self.defers.push(DeferUsage { label, parent });
        self.origins.push(origin);
        DeferId(self.defers.len() - 1)
    }

    /// Whether a fragment on `condition` applies to a value of the object type `object`
    /// (§ 6.3.2, `DoesFragmentTypeApply`). An untyped inline fragment never reaches here: the
    /// parser splices its fields into the enclosing set, under its directives.
    fn applies(&self, condition: &str, object: &str) -> Result<bool, NormaliseError> {
        let possible = self
            .types
            .possible_types(condition)
            .ok_or_else(|| NormaliseError::UnknownType(condition.to_string()))?;
        Ok(possible.iter().any(|t| t == object))
    }

    /// Whether `directives` let their selection through: every `@skip` false, every `@include`
    /// true. A selection read in from a fragment carries the fragment's too.
    fn included(&self, directives: &[Directive]) -> Result<bool, NormaliseError> {
        for directive in directives {
            match directive.name.as_str() {
                "skip" if self.condition(directive)? => return Ok(false),
                "include" if !self.condition(directive)? => return Ok(false),
                _ => {},
            }
        }
        Ok(true)
    }

    /// The first `@defer` among a fragment's `directives` that is enabled: its place among
    /// them and its label.
    fn defer_of(
        &self,
        directives: &[Directive],
    ) -> Result<Option<(usize, Enabled)>, NormaliseError> {
        let Some((at, directive)) = directives.iter().enumerate().find(|(_, d)| d.name == "defer")
        else {
            return Ok(None);
        };
        Ok(self.defer_enabled(directive)?.map(|enabled| (at, enabled)))
    }

    /// The `@defer` `directive`, when it is enabled: its `if` is absent, true or null.
    fn defer_enabled(&self, directive: &Directive) -> Result<Option<Enabled>, NormaliseError> {
        match self.argument(directive, "if")? {
            None | Some(Value::Null | Value::Bool(true)) => {},
            Some(Value::Bool(false)) => return Ok(None),
            Some(_) => {
                return Err(NormaliseError::Condition {
                    directive: directive.name.clone(),
                });
            },
        }
        Ok(Some(Enabled {
            label: match self.argument(directive, "label")? {
                Some(Value::String(label)) => Some(label),
                _ => None,
            },
        }))
    }

    /// The value of the `if` of `@skip` or `@include`.
    fn condition(&self, directive: &Directive) -> Result<bool, NormaliseError> {
        match self.argument(directive, "if")? {
            Some(Value::Bool(value)) => Ok(value),
            _ => Err(NormaliseError::Condition {
                directive: directive.name.clone(),
            }),
        }
    }

    /// The argument `name` of `directive`, its variables substituted.
    fn argument(&self, directive: &Directive, name: &str) -> Result<Option<Value>, NormaliseError> {
        directive
            .arguments
            .get(name)
            .map(|argument| {
                value_json::decode_resolved(&argument.value_json, self.variables)
                    .map_err(|e| NormaliseError::Argument(e.to_string()))
            })
            .transpose()
    }
}

/// An enabled `@defer`.
struct Enabled {
    /// Its `label`, when it has one.
    label: Option<String>,
}

/// The address of `selection`, which identifies it within one collection.
fn address(selection: &FieldSelection) -> usize {
    std::ptr::from_ref(selection) as usize
}
