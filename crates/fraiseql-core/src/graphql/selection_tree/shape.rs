//! Answering a value through a [`SelectionTree`].

use serde_json::{Map, Value};

use super::{Children, DeferId, SelectionNode, SelectionTree};
use crate::graphql::DeferredPayload;

/// A value answered through a tree: what is delivered at once, and what later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shaped {
    /// The initial payload's `data`.
    pub data:     Value,
    /// Each deferred group, in the order its first field was met.
    pub deferred: Vec<DeferredPayload>,
}

/// Answer `root`, a value of the tree's root type whose objects hold each field under its
/// name (and, at an abstract position, their type under `__typename`), through `tree`.
///
/// A field missing from its object is answered `null`. A deferred field is delivered in the
/// payload of the object holding it, under the label of the `@defer` among those it is
/// delivered under that stands inside the fewest others, so it leaves as early as one of them
/// can release it; between two as deep, the first met.
///
/// # Errors
///
/// A message naming the value at an abstract position whose type is missing or is no member.
pub fn shape(tree: &SelectionTree, root: &Value) -> Result<Shaped, String> {
    let mut walk = Walk {
        tree,
        deferred: Vec::new(),
        path: Vec::new(),
    };
    let data = walk.object(&tree.fields, &tree.root_type, root, &[])?;
    Ok(Shaped {
        data,
        deferred: walk.deferred,
    })
}

struct Walk<'t> {
    tree:     &'t SelectionTree,
    deferred: Vec<DeferredPayload>,
    /// The response path of the value being answered.
    path:     Vec<Value>,
}

impl Walk<'_> {
    /// A value of the object type `type_name`, answered with `fields`, in a response delivered
    /// under `delivered` (the `@defer`s its own payload stands for; none at once).
    fn object(
        &mut self,
        fields: &[SelectionNode],
        type_name: &str,
        source: &Value,
        delivered: &[DeferId],
    ) -> Result<Value, String> {
        let mut out = Map::with_capacity(fields.len());
        for node in fields {
            let value = if node.field == "__typename" {
                Value::String(type_name.to_string())
            } else {
                let held = source.get(&node.field).unwrap_or(&Value::Null);
                self.path.push(Value::String(node.response_key.clone()));
                let value = self.field(node, held);
                self.path.pop();
                value?
            };
            let later = !node.defer.is_empty() && node.defer != delivered;
            if later {
                let label = self.tree.defers[self.earliest(&node.defer).0].label.clone();
                self.defer(label, &node.response_key, value);
            } else {
                out.insert(node.response_key.clone(), value);
            }
        }
        Ok(Value::Object(out))
    }

    /// The value `held` of `node`'s field, answered with what `node` selects below it.
    fn field(&mut self, node: &SelectionNode, held: &Value) -> Result<Value, String> {
        match held {
            Value::Null => Ok(Value::Null),
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    self.path.push(Value::from(index));
                    let value = self.field(node, item);
                    self.path.pop();
                    out.push(value?);
                }
                Ok(Value::Array(out))
            },
            _ => match &node.children {
                Children::Leaf => Ok(held.clone()),
                Children::Object { type_name, fields } => {
                    self.object(fields, type_name, held, &node.defer)
                },
                Children::Abstract { type_name, members } => {
                    let concrete = held.get("__typename").and_then(Value::as_str);
                    let member = members
                        .iter()
                        .find(|m| Some(m.type_name.as_str()) == concrete)
                        .ok_or_else(|| {
                            format!(
                                "the value at {} is a `{type_name}` whose type, {concrete:?}, is \
                                 none of its object types",
                                Value::Array(self.path.clone())
                            )
                        })?;
                    self.object(&member.fields, &member.type_name, held, &node.defer)
                },
            },
        }
    }

    /// Of `defers` (ascending, not empty), the one inside the fewest others; the first on a tie.
    fn earliest(&self, defers: &[DeferId]) -> DeferId {
        let depth = |defer: DeferId| {
            let mut n = 0_usize;
            let mut parent = self.tree.defers[defer.0].parent;
            while let Some(p) = parent {
                n += 1;
                parent = self.tree.defers[p.0].parent;
            }
            n
        };
        defers.iter().copied().min_by_key(|&d| depth(d)).unwrap_or(defers[0])
    }

    /// Deliver `value` under `key` later, in the payload of the object at the current path.
    fn defer(&mut self, label: Option<String>, key: &str, value: Value) {
        let path = &self.path;
        if let Some(payload) =
            self.deferred.iter_mut().find(|p| p.path == *path && p.label == label)
        {
            payload.data.insert(key.to_string(), value);
            return;
        }
        let mut data = Map::new();
        data.insert(key.to_string(), value);
        self.deferred.push(DeferredPayload {
            path: path.clone(),
            label,
            data,
        });
    }
}
