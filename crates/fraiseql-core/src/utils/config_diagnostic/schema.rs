//! A configuration file's generated JSON Schema: the keys a loader refuses by name written
//! into it, and the walk that finds a key it does not take.
//!
//! A configuration file's schema is generated from the type that reads it, so a key the type
//! refuses only by name (a retired spelling, another file's spelling) is absent from it,
//! and an editor reports it as unknown, without the loader's words. Each such key is
//! written into the schema as `"not": {}`, so an editor flags it, with `"deprecated": true`
//! and the loader's own refusal as its description.

use serde_json::Value;

use super::{ConfigDiagnostic, DiagnosticCode};

/// Whether `node` is a key a loader refuses by name.
#[must_use]
pub fn is_refused(node: &Value) -> bool {
    node.get("not").is_some()
}

/// The JSON pointer of the object schema `pointer` stands for: every `$ref` followed, and an
/// `Option`'s value arm taken.
fn object_at(root: &Value, mut pointer: String) -> String {
    // A cycle of references would be a schemars bug; the bound keeps it from hanging.
    for _ in 0..64 {
        let Some(node) = root.pointer(&pointer) else {
            return pointer;
        };
        if let Some(name) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/$defs/"))
        {
            pointer = format!("/$defs/{}", escape(name));
            continue;
        }
        let arm = ["anyOf", "oneOf"].into_iter().find_map(|combinator| {
            let arms = node.get(combinator)?.as_array()?;
            let index = arms
                .iter()
                .position(|arm| arm.get("type").and_then(Value::as_str) != Some("null"))?;
            Some(format!("{pointer}/{combinator}/{index}"))
        });
        match arm {
            Some(arm) => pointer = arm,
            None => return pointer,
        }
    }
    pointer
}

fn escape(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

/// The property `name` of the object at `pointer`, made when the schema has none.
fn property(root: &mut Value, pointer: &str, name: &str) -> String {
    let object = object_at(root, pointer.to_owned());
    if let Some(Value::Object(node)) = root.pointer_mut(&object) {
        let properties = node
            .entry("properties")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Value::Object(properties) = properties {
            properties.entry(name).or_insert_with(|| Value::Object(serde_json::Map::new()));
        }
    }
    format!("{object}/properties/{}", escape(name))
}

/// Write `key` of the dotted `section` into `schema` as refused, with `message`.
///
/// With `key` empty the section itself is refused. Any value is refused, the key is marked
/// deprecated and described by `message`. A refused table keeps the keys under it, so each
/// is still described.
pub fn mark_refused(schema: &mut Value, section: &str, key: &str, message: &str) {
    let mut pointer = String::new();
    for part in section.split('.').filter(|part| !part.is_empty()) {
        pointer = property(schema, &pointer, part);
    }
    if !key.is_empty() {
        pointer = property(schema, &pointer, key);
    }
    let kept = schema
        .pointer(&pointer)
        .and_then(|node| node.get("properties"))
        .filter(|_| key.is_empty())
        .cloned();
    let mut node = serde_json::json!({
        "not": {},
        "deprecated": true,
        "description": message,
    });
    if let Some(kept) = kept {
        node["properties"] = kept;
    }
    if let Some(target) = schema.pointer_mut(&pointer) {
        *target = node;
    }
}

/// Set `name` to `value` on the schema of the dotted `path`'s key, through every `$ref` and
/// `Option` on the way. A key the schema does not describe is left undescribed: an
/// annotation never adds a key.
pub fn annotate(schema: &mut Value, path: &str, name: &str, value: Value) {
    let mut pointer = String::new();
    for part in path.split('.').filter(|part| !part.is_empty()) {
        let object = object_at(schema, pointer);
        let exists = schema
            .pointer(&object)
            .and_then(|node| node.get("properties"))
            .and_then(|properties| properties.get(part))
            .is_some();
        if !exists {
            return;
        }
        pointer = format!("{object}/properties/{}", escape(part));
    }
    if let Some(Value::Object(node)) = schema.pointer_mut(&pointer) {
        node.insert(name.to_owned(), value);
    }
}

/// A key the file's grammar does not take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownKey {
    /// Where it was written: the table, dotted (`caching.rules`), in a TOML file; the
    /// object, with its array indices (`types[0].fields[1]`), in a JSON document. Empty at
    /// the top level.
    pub table:    String,
    /// The key as written.
    pub key:      String,
    /// Every key that table takes.
    pub accepted: Vec<String>,
}

/// The first key in `file` that no table of `schema` takes, if any: the first of
/// [`unknown_keys`].
#[must_use]
pub fn unknown_key(schema: &Value, file: &toml::Table) -> Option<UnknownKey> {
    unknown_keys(schema, file).into_iter().next()
}

/// Every key in `file` that no table of `schema` takes, in the order the file is walked.
///
/// The walk is a second reader of the file, so it refuses only where the schema says a table
/// is closed; a shape it cannot judge is left to serde, which refuses it in prose.
#[must_use]
pub fn unknown_keys(schema: &Value, file: &toml::Table) -> Vec<UnknownKey> {
    let walk = Walk {
        root:               schema,
        render:             dotted,
        refused_is_unknown: false,
    };
    walk.object(schema, file.iter().map(|(key, value)| (key.as_str(), value)), &mut Vec::new())
}

/// Every key in the JSON `document` that no object of `schema` takes, in document order,
/// each where it is written (`types[0].fields[1]`).
///
/// The same walk as [`unknown_keys`], over a JSON document: it refuses only where the schema
/// says an object is closed. A key the schema marks refused (`"not": {}`) is reported too,
/// for the document's reader does not take it either. A document that is not an object is
/// left to serde.
#[must_use]
pub fn unknown_json_keys(schema: &Value, document: &Value) -> Vec<UnknownKey> {
    let Value::Object(object) = document else {
        return Vec::new();
    };
    let walk = Walk {
        root:               schema,
        render:             indexed,
        refused_is_unknown: true,
    };
    walk.object(schema, object.iter().map(|(key, value)| (key.as_str(), value)), &mut Vec::new())
}

/// The refusal of `unknown`, written in the file `file_name` names: the accepted spelling
/// nearest to it as the replacement, when one is near, and otherwise every key its table
/// takes.
#[must_use]
pub fn unknown_key_diagnostic(file_name: &str, unknown: &UnknownKey) -> ConfigDiagnostic {
    let accepted: Vec<&str> = unknown.accepted.iter().map(String::as_str).collect();
    let near = crate::runtime::suggest_similar(&unknown.key, &accepted).first().copied();
    let spelling = if unknown.table.is_empty() {
        format!("`{}`", unknown.key)
    } else {
        format!("`[{}] {}`", unknown.table, unknown.key)
    };
    let message = match near {
        Some(near) => format!("{file_name} takes no {spelling}; did you mean `{near}`?"),
        None => format!(
            "{file_name} takes no {spelling}; remove it. That table takes: {}",
            accepted.join(", ")
        ),
    };
    let diagnostic =
        ConfigDiagnostic::new(DiagnosticCode::UnknownKey, &unknown.table, &unknown.key, message);
    match near {
        Some(near) => diagnostic.with_replacement(&format!("`{near}`")),
        None => diagnostic,
    }
}

/// `node` with every `$ref` followed.
fn follow<'a>(root: &'a Value, mut node: &'a Value) -> &'a Value {
    // A cycle of references would be a schemars bug; the bound keeps it from hanging.
    for _ in 0..64 {
        let Some(name) = node
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|r| r.strip_prefix("#/$defs/"))
        else {
            return node;
        };
        node = &root["$defs"][name];
    }
    node
}

/// A parsed file the walk reads: a TOML file's values, or a JSON document's.
trait Document: Sized {
    /// The entries of a table or object.
    fn entries(&self) -> Option<Vec<(&str, &Self)>>;
    /// The items of an array.
    fn items(&self) -> Option<&[Self]>;
    /// The string, when the value is one.
    fn string(&self) -> Option<&str>;
}

impl Document for toml::Value {
    fn entries(&self) -> Option<Vec<(&str, &Self)>> {
        self.as_table()
            .map(|table| table.iter().map(|(k, v)| (k.as_str(), v)).collect())
    }

    fn items(&self) -> Option<&[Self]> {
        self.as_array().map(Vec::as_slice)
    }

    fn string(&self) -> Option<&str> {
        self.as_str()
    }
}

impl Document for Value {
    fn entries(&self) -> Option<Vec<(&str, &Self)>> {
        self.as_object()
            .map(|object| object.iter().map(|(k, v)| (k.as_str(), v)).collect())
    }

    fn items(&self) -> Option<&[Self]> {
        self.as_array().map(Vec::as_slice)
    }

    fn string(&self) -> Option<&str> {
        self.as_str()
    }
}

/// Whether `value` is of a kind `arm` declares: an object for an arm whose `type` does not
/// name `object` is not that arm, so an arm of strings cannot take a table by finding no key
/// in it to refuse. An arm that names no `type`, and a value that is neither a table nor an
/// array, are left to the arm.
fn kind_admits<D: Document>(arm: &Value, value: &D) -> bool {
    let wanted = if value.entries().is_some() {
        "object"
    } else if value.items().is_some() {
        "array"
    } else {
        return true;
    };
    match arm.get("type") {
        Some(Value::String(kind)) => kind == wanted,
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == wanted),
        _ => true,
    }
}

/// One step of the walk into a file: a key, or an array's index.
enum Step {
    Key(String),
    Index(usize),
}

/// A TOML table's name: its keys, dotted. An array of tables is named as the array.
fn dotted(path: &[Step]) -> String {
    let keys: Vec<&str> = path
        .iter()
        .filter_map(|step| match step {
            Step::Key(key) => Some(key.as_str()),
            Step::Index(_) => None,
        })
        .collect();
    keys.join(".")
}

/// A JSON object's path: its keys, dotted, with each array index (`types[0].fields[1]`).
fn indexed(path: &[Step]) -> String {
    let mut rendered = String::new();
    for step in path {
        match step {
            Step::Key(key) => {
                if !rendered.is_empty() {
                    rendered.push('.');
                }
                rendered.push_str(key);
            },
            Step::Index(index) => {
                rendered.push('[');
                rendered.push_str(&index.to_string());
                rendered.push(']');
            },
        }
    }
    rendered
}

/// The walk of one file against one schema, naming where a key is as `render` writes it.
struct Walk<'s> {
    root:               &'s Value,
    render:             fn(&[Step]) -> String,
    /// Whether a key the schema marks refused is reported, rather than left to the loader
    /// that refuses it by name.
    refused_is_unknown: bool,
}

impl Walk<'_> {
    fn value<D: Document>(&self, node: &Value, value: &D, path: &mut Vec<Step>) -> Vec<UnknownKey> {
        let node = follow(self.root, node);
        for combinator in ["anyOf", "oneOf"] {
            if let Some(arms) = node.get(combinator).and_then(Value::as_array) {
                return self.arms(arms, value, path);
            }
        }
        if let Some(all) = node.get("allOf").and_then(Value::as_array) {
            // A member that says which keys must be present (two spellings of one key, one
            // of them written) says nothing of which keys are taken. Any other member is not
            // a shape a grammar generates today; serde judges it.
            let constrains_keys =
                |member: &Value| member.get("properties").is_some() || member.get("$ref").is_some();
            if all.iter().any(constrains_keys) {
                return Vec::new();
            }
        }
        if let Some(entries) = value.entries() {
            return self.object(node, entries.into_iter(), path);
        }
        match (value.items(), node.get("items")) {
            (Some(items), Some(item_schema)) => {
                let mut found = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    path.push(Step::Index(index));
                    found.extend(self.value(item_schema, item, path));
                    path.pop();
                }
                found
            },
            _ => Vec::new(),
        }
    }

    /// A value under `anyOf` / `oneOf` is refused only when every arm that could hold it
    /// refuses it; the refusals are then the first arm's, each naming every key any of those
    /// arms takes in its table.
    ///
    /// An arm of an internally tagged enum names its tag as a `const` (`source = "jwt"`). A
    /// table writing another tag cannot be that arm, as serde reads it, so the arm is not
    /// consulted: otherwise its refusal of the written arm's own key (`header`, under
    /// `source = "header"`) would be reported instead of the key no arm takes. A tag no arm
    /// writes is left to serde. Nor is an arm of another kind consulted ([`kind_admits`]).
    fn arms<D: Document>(
        &self,
        arms: &[Value],
        value: &D,
        path: &mut Vec<Step>,
    ) -> Vec<UnknownKey> {
        let arms = arms
            .iter()
            .filter(|arm| {
                follow(self.root, arm).get("type").and_then(Value::as_str) != Some("null")
            })
            .filter(|arm| kind_admits(follow(self.root, arm), value))
            .filter(|arm| self.tag_admits(arm, value));
        let mut refused: Option<Vec<UnknownKey>> = None;
        for arm in arms {
            let unknown = self.value(arm, value, path);
            if unknown.is_empty() {
                // An arm takes the value.
                return Vec::new();
            }
            match &mut refused {
                None => refused = Some(unknown),
                Some(first) => {
                    for found in first.iter_mut() {
                        let in_table = unknown.iter().filter(|other| other.table == found.table);
                        for key in in_table.flat_map(|other| &other.accepted) {
                            if !found.accepted.contains(key) {
                                found.accepted.push(key.clone());
                            }
                        }
                    }
                },
            }
        }
        refused.unwrap_or_default()
    }

    /// Whether `value` could be `arm`: false when the arm's tag (a property with a string
    /// `const`) is written in `value` as another string.
    fn tag_admits<D: Document>(&self, arm: &Value, value: &D) -> bool {
        let (Some(properties), Some(entries)) = (
            follow(self.root, arm).get("properties").and_then(Value::as_object),
            value.entries(),
        ) else {
            return true;
        };
        properties.iter().all(|(key, schema)| {
            let written = entries.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.string());
            match (schema.get("const"), written) {
                (Some(Value::String(tag)), Some(written)) => tag == written,
                _ => true,
            }
        })
    }

    fn object<'v, D: Document + 'v>(
        &self,
        node: &Value,
        entries: impl Iterator<Item = (&'v str, &'v D)>,
        path: &mut Vec<Step>,
    ) -> Vec<UnknownKey> {
        let node = follow(self.root, node);
        let properties = node.get("properties").and_then(Value::as_object);
        let additional = node.get("additionalProperties");
        let mut found = Vec::new();
        for (key, value) in entries {
            let unknown = || UnknownKey {
                table:    (self.render)(path),
                key:      key.to_owned(),
                accepted: properties.map_or_default(|p| {
                    p.iter()
                        .filter(|(_, schema)| !is_refused(schema))
                        .map(|(key, _)| key.clone())
                        .collect()
                }),
            };
            let schema = match (properties.and_then(|p| p.get(key)), additional) {
                (Some(schema), _) if self.refused_is_unknown && is_refused(schema) => {
                    found.push(unknown());
                    continue;
                },
                (Some(schema), _) | (None, Some(schema @ Value::Object(_))) => schema,
                (None, Some(Value::Bool(false))) => {
                    found.push(unknown());
                    continue;
                },
                // An open table, or one this walk cannot judge: serde reads it.
                (None, _) => continue,
            };
            path.push(Step::Key(key.to_owned()));
            found.extend(self.value(schema, value, path));
            path.pop();
        }
        found
    }
}

#[cfg(test)]
mod tests;
