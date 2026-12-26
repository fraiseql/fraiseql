//! The engine's boundary inside this crate.
//!
//! The engine modules (listed in [`ENGINE`]) live in `fraiseql-core` until they can stand
//! as a crate of their own. They can stand alone only while the rest of the crate does
//! not depend back on them through anything they depend on. This test holds both halves:
//!
//! - **What the engine uses** outside itself is a complete list ([`OUT`]): each module it reaches,
//!   with the reason. An unlisted one fails, and so does a listed one it no longer reaches.
//! - **Nothing it uses uses it.** No module the engine reaches, directly or through others, may
//!   reach back into the engine. A direct pair and a longer cycle both fail. [`BACK`] lists any
//!   that remain, and may only shrink.
//! - **What it reaches** through what it uses is counted ([`CLOSURE`]), so a use that brings in
//!   much more of the crate is seen when it is added, not when the engine is moved out.
//!
//! **What counts as a use.** Every module file the crate declares, reached from
//! `src/lib.rs` through `mod` declarations (`#[path]` too) the way the compiler reaches
//! them, **whatever their `cfg`**: a module compiled only under a feature, or only under
//! `test`, is read all the same, so a build without that feature still sees it. In each
//! module:
//!
//! - every `use` (a glob as a use of its module);
//! - every path in code, a type or a pattern that starts at `crate`, `super` or `self`, or goes
//!   through a name the module imports or declares;
//! - every such path written inside a macro's input, and inside the body of a `macro_rules!` this
//!   crate defines (read as a use of the module that invokes it, and of the one that defines it);
//! - every such path in an attribute, a string that names one included (`#[serde(with =
//!   "crate::...")]`).
//!
//! A path is counted against the module that **defines** what it names: a name a module
//! re-exports (`pub use`) is followed to where it is defined. A `mod` declaration is not a
//! use, and neither is a comment or a doc comment, or any other string.
//!
//! **What it cannot see** is what a macro from another crate does with its input
//! beyond the paths written there. Every such macro the engine invokes is listed in
//! [`UNCHECKED_MACROS`], so a new one is a reviewed change.

#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code, panics are acceptable

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::{
    Attribute, Item, Meta, UseTree,
    visit::{self, Visit},
};

/// The engine's modules, each with every module below it.
const ENGINE: &[&str] = &["crate::graphql::selection_tree"];

/// Every module outside the engine that the engine uses, and why.
const OUT: &[(&str, &str)] = &[
    ("crate::error", "a refused selection is a `FraiseQLError::Validation`"),
    (
        "crate::graphql::defer",
        "a deferred group is delivered as the `DeferredPayload` the transports already send",
    ),
    (
        "crate::graphql::types",
        "the parsed document it collects: `FieldSelection`, `FragmentDefinition`, `Directive`, \
         `Arguments`",
    ),
    (
        "crate::graphql::value_json",
        "a directive's `if` and `label`, decoded as the parser stored them",
    ),
];

/// How many modules the engine reaches, directly or through others: what a crate of its own
/// would have to carry. A change is a reviewed one.
const CLOSURE: usize = 10;

/// Modules the engine reaches that reach back into it, and why the cycle stays for now.
/// It may only shrink.
const BACK: &[(&str, &str)] = &[];

/// Macros from outside this crate that the engine invokes, which the test reads only the
/// input of.
const UNCHECKED_MACROS: &[(&str, &str)] = &[
    ("format", "std: builds a string from its arguments"),
    ("matches", "std: a pattern test"),
    ("vec", "std: a vector of its arguments"),
];

/// A module's path, `crate::a::b`, as its segments.
type ModPath = Vec<String>;

fn render(path: &[String]) -> String {
    path.join("::")
}

/// What one module declares and imports.
#[derive(Default)]
struct Module {
    /// The names it defines: items and child modules.
    defined: BTreeSet<String>,
    /// Each name it imports, and the path it was imported from, as written.
    aliases: BTreeMap<String, Vec<String>>,
    /// The modules it imports every name of, as written.
    globs:   Vec<Vec<String>>,
}

/// A path written in a module, as written, and where.
struct Written {
    module: ModPath,
    path:   Vec<String>,
    file:   String,
}

/// Everything the walk reads.
#[derive(Default)]
struct Crate {
    modules:     BTreeMap<ModPath, Module>,
    written:     Vec<Written>,
    /// Each `macro_rules!` this crate defines: its name, the module defining it, and the
    /// paths in its body.
    macro_rules: Vec<(String, ModPath, Vec<Vec<String>>)>,
    /// Each macro invoked: the invoking module, the macro's name, and the file.
    invoked:     Vec<(ModPath, String, String)>,
}

/// The value of a `#[path = "..."]` attribute.
fn path_attribute(attrs: &[Attribute]) -> Option<String> {
    attrs.iter().find(|attr| attr.path().is_ident("path")).and_then(|attr| {
        let Meta::NameValue(value) = &attr.meta else {
            return None;
        };
        let syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(path),
            ..
        }) = &value.value
        else {
            return None;
        };
        Some(path.value())
    })
}

/// The paths a token stream writes that start at `crate`, `$crate`, `super` or `self`, with
/// `$crate` read as `crate`. A path in a string does not count.
fn token_paths(tokens: TokenStream, out: &mut Vec<Vec<String>>) {
    let tokens: Vec<TokenTree> = tokens.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        if let TokenTree::Group(group) = &tokens[i] {
            token_paths(group.stream(), out);
            i += 1;
            continue;
        }
        let dollar = matches!(&tokens[i], TokenTree::Punct(p) if p.as_char() == '$');
        let start = if dollar { i + 1 } else { i };
        let Some(TokenTree::Ident(head)) = tokens.get(start) else {
            i += 1;
            continue;
        };
        let head = head.to_string();
        let rooted = if dollar {
            head == "crate"
        } else {
            ["crate", "super", "self"].contains(&head.as_str())
        };
        if !rooted {
            i += 1;
            continue;
        }
        let mut path = vec![head];
        let mut j = start + 1;
        while let (
            Some(TokenTree::Punct(first)),
            Some(TokenTree::Punct(second)),
            Some(TokenTree::Ident(segment)),
        ) = (tokens.get(j), tokens.get(j + 1), tokens.get(j + 2))
        {
            if first.as_char() != ':'
                || first.spacing() != Spacing::Joint
                || second.as_char() != ':'
            {
                break;
            }
            path.push(segment.to_string());
            j += 3;
        }
        if path.len() > 1 {
            out.push(path);
        }
        i = j.max(i + 1);
    }
}

/// The paths a string literal in an attribute names: a whole string that reads as a path
/// starting at `crate`, `super` or `self`.
fn string_paths(tokens: TokenStream, out: &mut Vec<Vec<String>>) {
    for token in tokens {
        match token {
            TokenTree::Group(group) => string_paths(group.stream(), out),
            TokenTree::Literal(literal) => {
                let Ok(text) = syn::parse_str::<syn::LitStr>(&literal.to_string()) else {
                    continue;
                };
                let text = text.value();
                let path: Vec<String> = text.split("::").map(str::to_string).collect();
                if path.len() > 1
                    && ["crate", "super", "self"].contains(&path[0].as_str())
                    && path[1..].iter().all(|s| syn::parse_str::<syn::Ident>(s).is_ok())
                {
                    out.push(path);
                }
            },
            TokenTree::Ident(_) | TokenTree::Punct(_) => {},
        }
    }
}

/// Every import of a `use` tree: (the name it brings in, the path), and its globs.
fn flatten(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    names: &mut Vec<(String, Vec<String>)>,
    globs: &mut Vec<Vec<String>>,
) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            flatten(&path.tree, prefix, names, globs);
            prefix.pop();
        },
        UseTree::Name(name) if name.ident == "self" => {
            if let Some(last) = prefix.last() {
                names.push((last.clone(), prefix.clone()));
            }
        },
        UseTree::Name(name) => {
            let mut path = prefix.clone();
            path.push(name.ident.to_string());
            names.push((name.ident.to_string(), path));
        },
        UseTree::Rename(rename) => {
            let mut path = prefix.clone();
            if rename.ident != "self" {
                path.push(rename.ident.to_string());
            }
            names.push((rename.rename.to_string(), path));
        },
        UseTree::Glob(_) => globs.push(prefix.clone()),
        UseTree::Group(group) => {
            for tree in &group.items {
                flatten(tree, prefix, names, globs);
            }
        },
    }
}

/// The paths one module's items write, outside its `use`s and its child modules.
struct Paths<'a> {
    module: &'a ModPath,
    file:   &'a str,
    krate:  &'a mut Crate,
}

impl Paths<'_> {
    fn write(&mut self, path: Vec<String>) {
        self.krate.written.push(Written {
            module: self.module.clone(),
            path,
            file: self.file.to_string(),
        });
    }
}

impl<'ast> Visit<'ast> for Paths<'_> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.leading_colon.is_none() && path.segments.len() > 1 {
            self.write(path.segments.iter().map(|s| s.ident.to_string()).collect());
        }
        visit::visit_path(self, path);
    }

    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        if attr.path().is_ident("doc") {
            return;
        }
        let tokens = match &attr.meta {
            Meta::Path(_) => TokenStream::new(),
            Meta::List(list) => list.tokens.clone(),
            Meta::NameValue(value) => quote_expr(&value.value),
        };
        let mut found = Vec::new();
        token_paths(tokens.clone(), &mut found);
        string_paths(tokens, &mut found);
        for path in found {
            self.write(path);
        }
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = mac.path.segments.last().map_or_else(String::new, |s| s.ident.to_string());
        let mut found = Vec::new();
        token_paths(mac.tokens.clone(), &mut found);
        if name == "macro_rules" {
            // A definition, recorded by the item visit below; its body is not an invocation.
        } else {
            self.krate.invoked.push((self.module.clone(), name, self.file.to_string()));
            for path in found {
                self.write(path);
            }
        }
        visit::visit_macro(self, mac);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if item.mac.path.is_ident("macro_rules") {
            let mut found = Vec::new();
            token_paths(item.mac.tokens.clone(), &mut found);
            if let Some(name) = &item.ident {
                self.krate
                    .macro_rules
                    .push((name.to_string(), self.module.clone(), found.clone()));
            }
            for path in found {
                self.write(path);
            }
            for attr in &item.attrs {
                self.visit_attribute(attr);
            }
            return;
        }
        visit::visit_item_macro(self, item);
    }

    // A `use` at the top of a module is read by the walk as well, as one of its names; one
    // inside a function is read only here.
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let mut names = Vec::new();
        let mut globs = Vec::new();
        flatten(&item.tree, &mut Vec::new(), &mut names, &mut globs);
        for path in names.into_iter().map(|(_, path)| path).chain(globs) {
            self.write(path);
        }
    }
}

/// An attribute's value as tokens.
fn quote_expr(expr: &syn::Expr) -> TokenStream {
    let mut tokens = TokenStream::new();
    quote::ToTokens::to_tokens(expr, &mut tokens);
    tokens
}

/// The name an item defines in its module, if it defines one.
fn defined_name(item: &Item) -> Option<String> {
    let ident = match item {
        Item::Const(i) => &i.ident,
        Item::Enum(i) => &i.ident,
        Item::Fn(i) => &i.sig.ident,
        Item::Mod(i) => &i.ident,
        Item::Static(i) => &i.ident,
        Item::Struct(i) => &i.ident,
        Item::Trait(i) => &i.ident,
        Item::TraitAlias(i) => &i.ident,
        Item::Type(i) => &i.ident,
        Item::Union(i) => &i.ident,
        Item::Macro(i) => i.ident.as_ref()?,
        _ => return None,
    };
    Some(ident.to_string())
}

/// Read the module `path`, whose items are `items`. `dir` is where a plain `mod name;` in
/// it resolves; `file_dir` is the directory of the file holding `items`, where a `#[path]`
/// outside an inline module resolves.
fn read_module(
    krate: &mut Crate,
    root: &Path,
    path: &ModPath,
    items: &[Item],
    file: &Path,
    dir: &Path,
    inline: bool,
) {
    let file_dir = file.parent().unwrap();
    let relative = file.strip_prefix(root).unwrap_or(file).display().to_string();
    let mut module = Module::default();
    for item in items {
        if let Some(name) = defined_name(item) {
            module.defined.insert(name);
        }
        if let Item::Use(item_use) = item {
            let mut names = Vec::new();
            flatten(&item_use.tree, &mut Vec::new(), &mut names, &mut module.globs);
            for (name, target) in names {
                if name != "_" {
                    module.aliases.insert(name, target);
                }
            }
        }
    }
    for target in module.aliases.values() {
        krate.written.push(Written {
            module: path.clone(),
            path:   target.clone(),
            file:   relative.clone(),
        });
    }
    for glob in &module.globs {
        krate.written.push(Written {
            module: path.clone(),
            path:   glob.clone(),
            file:   relative.clone(),
        });
    }
    krate.modules.insert(path.clone(), module);
    for item in items {
        if let Item::Mod(_) = item {
            continue;
        }
        Paths {
            module: path,
            file:   &relative,
            krate:  &mut *krate,
        }
        .visit_item(item);
    }
    for item in items {
        let Item::Mod(child) = item else {
            continue;
        };
        for attr in &child.attrs {
            Paths {
                module: path,
                file:   &relative,
                krate:  &mut *krate,
            }
            .visit_attribute(attr);
        }
        let name = child.ident.to_string();
        let mut child_path = path.clone();
        child_path.push(name.clone());
        let at = path_attribute(&child.attrs);
        if let Some((_, items)) = &child.content {
            let inner = at.map_or_else(|| dir.join(&name), |at| dir.join(at));
            read_module(krate, root, &child_path, items, file, &inner, true);
            continue;
        }
        let child_file = if let Some(at) = &at {
            if inline {
                dir.join(at)
            } else {
                file_dir.join(at)
            }
        } else {
            let flat = dir.join(format!("{name}.rs"));
            if flat.exists() {
                flat
            } else {
                dir.join(&name).join("mod.rs")
            }
        };
        assert!(
            child_file.exists(),
            "module `{}` declared in {relative} has no file",
            render(&child_path)
        );
        let own_dir = if at.is_some() || child_file.file_name().is_some_and(|f| f == "mod.rs") {
            child_file.parent().unwrap().to_path_buf()
        } else {
            child_file.with_extension("")
        };
        let source = std::fs::read_to_string(&child_file).unwrap();
        let parsed = syn::parse_file(&source)
            .unwrap_or_else(|e| panic!("{} does not parse: {e}", child_file.display()));
        read_module(krate, root, &child_path, &parsed.items, &child_file, &own_dir, false);
    }
}

/// Read the crate rooted at `src/lib.rs` under `root`.
fn read_crate(root: &Path) -> Crate {
    let lib = root.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib).unwrap();
    let parsed = syn::parse_file(&source).unwrap();
    let mut krate = Crate::default();
    let top = vec!["crate".to_string()];
    read_module(&mut krate, root, &top, &parsed.items, &lib, &root.join("src"), false);
    krate
}

impl Crate {
    /// `path`, written in `module`, as a path from the crate root. `None` when it starts
    /// in another crate.
    fn absolute(&self, module: &ModPath, path: &[String], depth: usize) -> Option<Vec<String>> {
        if depth > 16 || path.is_empty() {
            return None;
        }
        let mut at = module.clone();
        let mut rest = path;
        match rest[0].as_str() {
            "crate" => return Some(path.to_vec()),
            "self" => rest = &rest[1..],
            "super" => {
                while rest.first().is_some_and(|s| s == "super") {
                    at.pop()?;
                    rest = &rest[1..];
                }
            },
            first => {
                let here = self.modules.get(module)?;
                if let Some(target) = here.aliases.get(first) {
                    let mut target = self.absolute(module, target, depth + 1)?;
                    target.extend_from_slice(&rest[1..]);
                    return Some(target);
                }
                if !here.defined.contains(first) {
                    return None;
                }
            },
        }
        at.extend_from_slice(rest);
        Some(at)
    }

    /// The module that defines what the absolute `path` names.
    fn defining(&self, path: &[String], depth: usize) -> ModPath {
        let mut split = path.len();
        while split > 1 && !self.modules.contains_key(&path[..split]) {
            split -= 1;
        }
        let module = path[..split].to_vec();
        let Some(name) = path.get(split) else {
            return module;
        };
        let Some(info) = self.modules.get(&module) else {
            return module;
        };
        if depth > 16 || info.defined.contains(name) {
            return module;
        }
        if let Some(target) = info.aliases.get(name) {
            if let Some(mut target) = self.absolute(&module, target, 0) {
                target.extend_from_slice(&path[split + 1..]);
                return self.defining(&target, depth + 1);
            }
            return module;
        }
        for glob in &info.globs {
            let Some(from) = self.absolute(&module, glob, 0) else {
                continue;
            };
            let inner = self.defining(&from, depth + 1);
            if self.modules.get(&inner).is_some_and(|m| m.defined.contains(name)) {
                let mut target = inner;
                target.extend_from_slice(&path[split..]);
                return self.defining(&target, depth + 1);
            }
        }
        module
    }

    /// Every use of one module by another: (user, used) to the first place it is written.
    fn edges(&self) -> BTreeMap<(ModPath, ModPath), String> {
        let mut edges = BTreeMap::new();
        let mut add = |from: &ModPath, to: ModPath, at: String| {
            if *from != to {
                edges.entry((from.clone(), to)).or_insert(at);
            }
        };
        for written in &self.written {
            let Some(absolute) = self.absolute(&written.module, &written.path, 0) else {
                continue;
            };
            let to = self.defining(&absolute, 0);
            add(
                &written.module,
                to,
                format!("{} writes `{}`", written.file, render(&written.path)),
            );
        }
        for (module, name, file) in &self.invoked {
            for (defined, defining, paths) in &self.macro_rules {
                if defined != name {
                    continue;
                }
                add(module, defining.clone(), format!("{file} invokes `{name}!`"));
                for path in paths {
                    let to = self.defining(path, 0);
                    add(
                        module,
                        to,
                        format!("{file} invokes `{name}!`, which writes `{}`", render(path)),
                    );
                }
            }
        }
        edges
    }
}

fn in_engine(module: &ModPath, engine: &[ModPath]) -> bool {
    engine.iter().any(|e| module.starts_with(e))
}

fn parse_path(text: &str) -> ModPath {
    text.split("::").map(str::to_string).collect()
}

/// What breaks the boundary in the crate at `root`: one line each.
fn violations(
    root: &Path,
    engine: &[&str],
    out: &[(&str, &str)],
    back: &[(&str, &str)],
    unchecked: &[(&str, &str)],
) -> (Vec<String>, usize, usize) {
    let krate = read_crate(root);
    let engine: Vec<ModPath> = engine.iter().map(|e| parse_path(e)).collect();
    for module in &engine {
        assert!(
            krate.modules.contains_key(module),
            "engine module `{}` is not in the crate",
            render(module)
        );
    }
    let edges = krate.edges();
    let mut wrong = Vec::new();

    // Rule 1: what the engine uses outside itself is the listed set.
    let mut used: BTreeMap<ModPath, &String> = BTreeMap::new();
    for ((from, to), at) in &edges {
        if in_engine(from, &engine) && !in_engine(to, &engine) {
            used.entry(to.clone()).or_insert(at);
        }
    }
    let listed: BTreeSet<ModPath> = out.iter().map(|(m, _)| parse_path(m)).collect();
    for (module, at) in &used {
        if !listed.contains(module) {
            wrong.push(format!(
                "the engine uses `{}`, which OUT does not list: {at}",
                render(module)
            ));
        }
    }
    for module in &listed {
        if !used.contains_key(module) {
            wrong.push(format!("OUT lists `{}`, which the engine no longer uses", render(module)));
        }
    }

    // Rule 2: nothing the engine reaches reaches back into it.
    let mut via: BTreeMap<ModPath, ModPath> = BTreeMap::new();
    let mut queue: VecDeque<ModPath> = used.keys().cloned().collect();
    let mut seen: BTreeSet<ModPath> = queue.iter().cloned().collect();
    let mut back_found: BTreeMap<ModPath, String> = BTreeMap::new();
    while let Some(module) = queue.pop_front() {
        for ((from, to), at) in edges.range((module.clone(), Vec::new())..) {
            if *from != module {
                break;
            }
            if in_engine(to, &engine) {
                let mut chain = vec![render(&module)];
                let mut step = &module;
                while let Some(prev) = via.get(step) {
                    chain.push(render(prev));
                    step = prev;
                }
                chain.reverse();
                back_found.entry(module.clone()).or_insert_with(|| {
                    format!("engine → {} → `{}`: {at}", chain.join(" → "), render(to))
                });
            } else if seen.insert(to.clone()) {
                via.insert(to.clone(), module.clone());
                queue.push_back(to.clone());
            }
        }
    }
    let back_listed: BTreeSet<ModPath> = back.iter().map(|(m, _)| parse_path(m)).collect();
    for (module, chain) in &back_found {
        if !back_listed.contains(module) {
            wrong.push(format!("`{}` reaches back into the engine: {chain}", render(module)));
        }
    }
    for module in &back_listed {
        if !back_found.contains_key(module) {
            wrong.push(format!(
                "BACK lists `{}`, which no longer reaches back: remove it",
                render(module)
            ));
        }
    }

    // Macros the engine invokes that this crate does not define: read only their input.
    let local: BTreeSet<&String> = krate.macro_rules.iter().map(|(name, ..)| name).collect();
    let mut invoked: BTreeMap<&String, &String> = BTreeMap::new();
    for (module, name, file) in &krate.invoked {
        if in_engine(module, &engine) && !local.contains(name) {
            invoked.entry(name).or_insert(file);
        }
    }
    let unchecked: BTreeSet<&str> = unchecked.iter().map(|(name, _)| *name).collect();
    for (name, file) in &invoked {
        if !unchecked.contains(name.as_str()) {
            wrong.push(format!(
                "the engine invokes `{name}!` ({file}), a macro from outside the crate that \
                 UNCHECKED_MACROS does not list"
            ));
        }
    }
    for name in &unchecked {
        if !invoked.keys().any(|n| n.as_str() == *name) {
            wrong.push(format!(
                "UNCHECKED_MACROS lists `{name}!`, which the engine no longer invokes"
            ));
        }
    }
    (wrong, krate.modules.len(), seen.len())
}

#[test]
fn the_engine_uses_only_what_it_lists_and_nothing_it_uses_uses_it() {
    for (module, why) in OUT.iter().chain(BACK).chain(UNCHECKED_MACROS) {
        assert!(!why.is_empty(), "`{module}` is listed without a reason");
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let (wrong, modules, closure) = violations(root, ENGINE, OUT, BACK, UNCHECKED_MACROS);
    assert!(modules > 300, "the module walk reached {modules} modules: it lost the crate");
    assert!(wrong.is_empty(), "the engine's boundary:\n{}", wrong.join("\n"));
    assert_eq!(
        closure, CLOSURE,
        "the engine reaches {closure} modules outside itself, directly or through others, not \
         {CLOSURE}"
    );
}

/// The check's own red capability, on small crates written for each case.
mod capability {
    use super::*;

    /// A crate of `files` (path under `src/`, source), checked with the engine at
    /// `crate::engine`.
    fn check(
        files: &[(&str, &str)],
        out: &[(&str, &str)],
        back: &[(&str, &str)],
        unchecked: &[(&str, &str)],
    ) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        for (path, source) in files {
            let path: PathBuf = dir.path().join("src").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        }
        violations(dir.path(), &["crate::engine"], out, back, unchecked).0
    }

    const LIB: &str = "pub mod engine;\npub mod types;\npub mod runtime;\n";
    const TYPES: &str = "pub struct Field;\n";
    const RUNTIME: &str = "pub fn run() {}\n";
    const OUT_TYPES: &[(&str, &str)] = &[("crate::types", "fields")];

    fn base(engine: &str) -> Vec<(&'static str, String)> {
        vec![
            ("lib.rs", LIB.to_string()),
            ("types.rs", TYPES.to_string()),
            ("runtime.rs", RUNTIME.to_string()),
            ("engine/mod.rs", engine.to_string()),
        ]
    }

    fn run(files: &[(&'static str, String)], out: &[(&str, &str)]) -> Vec<String> {
        let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (*p, s.as_str())).collect();
        check(&files, out, &[], &[])
    }

    fn with(
        mut files: Vec<(&'static str, String)>,
        path: &'static str,
        source: &str,
    ) -> Vec<(&'static str, String)> {
        files.retain(|(p, _)| *p != path);
        files.push((path, source.to_string()));
        files
    }

    #[test]
    fn a_listed_use_passes() {
        assert_eq!(run(&base("use crate::types::Field;\n"), OUT_TYPES), Vec::<String>::new());
    }

    #[test]
    fn an_unlisted_use_fails() {
        let wrong = run(&base("use crate::types::Field;\nuse crate::runtime::run;\n"), OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }

    #[test]
    fn a_listed_use_that_is_gone_fails() {
        let wrong = run(&base("pub fn f() {}\n"), OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("no longer uses")), "{wrong:?}");
    }

    #[test]
    fn a_fully_qualified_path_with_no_use_counts() {
        let wrong = run(
            &base("use crate::types::Field;\npub fn f() { crate::runtime::run() }\n"),
            OUT_TYPES,
        );
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }

    #[test]
    fn a_path_in_a_comment_or_a_string_does_not_count() {
        let engine = "use crate::types::Field;\n/// See [`crate::runtime::run`].\n\
                      pub fn f() -> &'static str { // crate::runtime::run\n\"crate::runtime::run\" }\n";
        assert_eq!(run(&base(engine), OUT_TYPES), Vec::<String>::new());
    }

    #[test]
    fn a_path_inside_a_macro_input_counts() {
        let engine =
            "use crate::types::Field;\npub fn f() { drop(vec![crate::runtime::run()]); }\n";
        let files = base(engine);
        let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (*p, s.as_str())).collect();
        let wrong = check(&files, OUT_TYPES, &[], &[("vec", "std")]);
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }

    #[test]
    fn a_path_inside_a_local_macro_rules_body_counts_for_its_invoker() {
        let lib = "#[macro_use]\nmod macros;\npub mod engine;\npub mod types;\npub mod runtime;\n";
        let macros = "macro_rules! run_it { () => { $crate::runtime::run() }; }\n";
        let files = with(
            with(base("use crate::types::Field;\npub fn f() { run_it!() }\n"), "lib.rs", lib),
            "macros.rs",
            macros,
        );
        let wrong = run(&files, OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }

    #[test]
    fn a_new_outside_macro_fails_until_listed() {
        let engine = "use crate::types::Field;\npub fn f() { other_crate::magic!(); }\n";
        let wrong = run(&base(engine), OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("`magic!`")), "{wrong:?}");
    }

    #[test]
    fn a_reexport_is_followed_to_where_the_name_is_defined() {
        let lib = "pub mod engine;\npub mod types;\npub mod runtime;\npub use runtime::run;\n";
        let files =
            with(base("use crate::types::Field;\npub fn f() { crate::run() }\n"), "lib.rs", lib);
        let wrong = run(&files, OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }

    #[test]
    fn a_direct_way_back_fails() {
        let files = with(
            base("use crate::types::Field;\n"),
            "types.rs",
            "pub struct Field;\nuse crate::engine::*;\n",
        );
        let wrong = run(&files, OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("`crate::types` reaches back")), "{wrong:?}");
    }

    #[test]
    fn a_way_back_through_another_module_fails() {
        let files = with(
            with(
                base("use crate::types::Field;\n"),
                "types.rs",
                "pub struct Field;\npub fn g() { crate::runtime::run() }\n",
            ),
            "runtime.rs",
            "pub fn run() { let _ = crate::engine::f; }\n",
        );
        let files = with(files, "engine/mod.rs", "use crate::types::Field;\npub fn f() {}\n");
        let wrong = run(&files, OUT_TYPES);
        assert!(
            wrong.iter().any(|w| w.contains("`crate::runtime` reaches back")
                && w.contains("crate::types → crate::runtime")),
            "{wrong:?}"
        );
    }

    #[test]
    fn a_way_back_under_a_feature_or_test_cfg_fails() {
        // `types` calls into its `pg` module, compiled only with `postgres`; `pg` uses the
        // engine. The check is built without the feature, and still sees it. The same under
        // `cfg(test)`.
        for cfg in ["feature = \"postgres\"", "test"] {
            let types = format!(
                "pub struct Field;\n#[cfg({cfg})]\npub mod pg;\npub fn h() {{ pg::p() }}\n"
            );
            let files = with(base("use crate::types::Field;\n"), "types.rs", &types);
            let files = with(files, "types/pg.rs", "pub fn p() {}\nuse crate::engine::*;\n");
            let wrong = run(&files, OUT_TYPES);
            assert!(
                wrong.iter().any(|w| w.contains("`crate::types::pg` reaches back")),
                "{cfg}: {wrong:?}"
            );
        }
    }

    #[test]
    fn a_way_back_that_is_listed_passes_and_a_stale_one_fails() {
        let files = with(
            base("use crate::types::Field;\n"),
            "types.rs",
            "pub struct Field;\nuse crate::engine::*;\n",
        );
        let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (*p, s.as_str())).collect();
        assert_eq!(
            check(&files, OUT_TYPES, &[("crate::types", "kept")], &[]),
            Vec::<String>::new()
        );
        let clean = base("use crate::types::Field;\n");
        let clean: Vec<(&str, &str)> = clean.iter().map(|(p, s)| (*p, s.as_str())).collect();
        let wrong = check(&clean, OUT_TYPES, &[("crate::types", "kept")], &[]);
        assert!(wrong.iter().any(|w| w.contains("no longer reaches back")), "{wrong:?}");
    }

    #[test]
    fn a_path_in_an_attribute_string_counts() {
        let engine =
            "use crate::types::Field;\n#[serde(with = \"crate::runtime\")]\npub struct S;\n";
        let wrong = run(&base(engine), OUT_TYPES);
        assert!(wrong.iter().any(|w| w.contains("uses `crate::runtime`")), "{wrong:?}");
    }
}
