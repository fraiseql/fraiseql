//! A request's credential and identity are read through admission, and nowhere else: a
//! guard on the workspace's source.
//!
//! The rules are `tools/check-admission-calls.py`'s, which runs them where no Rust
//! toolchain does; this guard reads the same allowlist, `tools/admission-calls.allow`, with
//! `syn`, and both are held to one fixture, `tools/tests/admission_calls/`. The shapes the
//! rules do not read are listed in the script's docstring, under LIMITS.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::path::{Path, PathBuf};

use syn::visit::Visit;

/// The functions whose every reference is a site.
const NAMES: &[&str] = &[
    "check_token",
    "check_revocation",
    "resolve_request_identity",
    "resolve_tenant_key",
    "dispatch_to_tenant",
    "bearer_credential",
    "extract_real_ip",
    "registry_cost_meter",
    "tenant_cost_meter",
    "check_claims",
    "validate_token",
    "from_admission",
    "from_run_as",
    "not_identified",
];

/// The methods that read a header by name, and the ones that write one.
const READS: &[&str] = &["get", "get_all", "contains_key"];
const WRITES: &[&str] = &["insert", "append", "header"];

/// The crates that hold test support only.
const SKIPPED_CRATES: &[&str] = &["fraiseql-test-support", "fraiseql-test-utils"];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Whether `attrs` hold `#[cfg(test)]`.
fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr.meta.require_list().is_ok_and(|list| list.tokens.to_string() == "test")
    })
}

/// The header an expression names: `authorization` or `cookie` for a path ending in
/// `AUTHORIZATION` or `COOKIE` or for a literal naming either, `x-api-key` for a path ending
/// in `SERVICE_ACCOUNT_HEADER` or for that literal, `header_name` for a header-name field or
/// a `.header_name()` call.
fn header_named(expr: &syn::Expr) -> Option<String> {
    match expr {
        syn::Expr::Reference(r) => header_named(&r.expr),
        syn::Expr::Paren(p) => header_named(&p.expr),
        syn::Expr::Path(p) => {
            let last = p.path.segments.last()?.ident.to_string();
            match last.as_str() {
                "AUTHORIZATION" | "COOKIE" => Some(last.to_lowercase()),
                "SERVICE_ACCOUNT_HEADER" => Some("x-api-key".to_string()),
                "header_name" if p.path.segments.len() == 1 => Some(last),
                _ => None,
            }
        },
        syn::Expr::Field(f) => match &f.member {
            syn::Member::Named(name) if name == "header_name" => Some(name.to_string()),
            _ => None,
        },
        syn::Expr::MethodCall(call) if call.method == "header_name" && call.args.is_empty() => {
            Some("header_name".to_string())
        },
        syn::Expr::Lit(syn::ExprLit {
            lit: syn::Lit::Str(s),
            ..
        }) => {
            let value = s.value().to_lowercase();
            ["authorization", "cookie", "x-api-key"]
                .contains(&value.as_str())
                .then_some(value)
        },
        _ => None,
    }
}

/// Whether `expr` is a path naming the `Authorization` or `Cookie` header.
fn header_path(expr: &syn::Expr) -> bool {
    match expr {
        syn::Expr::Reference(r) => header_path(&r.expr),
        syn::Expr::Path(p) => p
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "AUTHORIZATION" || s.ident == "COOKIE"),
        _ => false,
    }
}

/// The sites of one file, as `(function, site)`, outside its test items.
#[derive(Default)]
struct Sites {
    within: Vec<String>,
    found:  Vec<(String, String)>,
}

impl Sites {
    fn add(&mut self, site: String) {
        let function = self.within.last().cloned().unwrap_or_else(|| "-".to_string());
        self.found.push((function, site));
    }

    fn function(&mut self, name: &syn::Ident, attrs: &[syn::Attribute], body: &syn::Block) {
        if test_only(attrs) {
            return;
        }
        self.within.push(name.to_string());
        self.visit_block(body);
        self.within.pop();
    }

    /// A macro's arguments: as expressions when they parse as such, else each identifier
    /// among its tokens that names a site.
    fn tokens(&mut self, tokens: proc_macro2::TokenStream) {
        use syn::parse::Parser as _;
        let parser = syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated;
        if let Ok(exprs) = parser.parse2(tokens.clone()) {
            for expr in &exprs {
                self.visit_expr(expr);
            }
            return;
        }
        for tree in tokens {
            match tree {
                proc_macro2::TokenTree::Group(group) => self.tokens(group.stream()),
                proc_macro2::TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    if NAMES.contains(&name.as_str()) {
                        self.add(name);
                    } else if name == "AUTHORIZATION" || name == "COOKIE" {
                        self.add(format!("name:{}", name.to_lowercase()));
                    }
                },
                _ => {},
            }
        }
    }
}

impl<'ast> Visit<'ast> for Sites {
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        if !test_only(&m.attrs) {
            syn::visit::visit_item_mod(self, m);
        }
    }

    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        if !test_only(&i.attrs) {
            syn::visit::visit_item_impl(self, i);
        }
    }

    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        self.function(&f.sig.ident, &f.attrs, &f.block);
    }

    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        self.function(&f.sig.ident, &f.attrs, &f.block);
    }

    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        if let Some(body) = &f.default {
            self.function(&f.sig.ident, &f.attrs, body);
        }
    }

    fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
        if let Some(last) = p.path.segments.last() {
            let name = last.ident.to_string();
            if NAMES.contains(&name.as_str()) {
                self.add(name);
            } else if name == "AUTHORIZATION" || name == "COOKIE" {
                self.add(format!("name:{}", name.to_lowercase()));
            }
        }
        syn::visit::visit_expr_path(self, p);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let method = call.method.to_string();
        if NAMES.contains(&method.as_str()) {
            self.add(method.clone());
        }
        let first = call.args.first();
        let taken = if READS.contains(&method.as_str()) {
            first
                .and_then(header_named)
                .map(|header| self.add(format!("{method}:{header}")))
        } else if WRITES.contains(&method.as_str()) {
            first.filter(|arg| header_path(arg)).map(|_| ())
        } else {
            None
        };
        self.visit_expr(&call.receiver);
        for (index, arg) in call.args.iter().enumerate() {
            if index > 0 || taken.is_none() {
                self.visit_expr(arg);
            }
        }
    }

    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        self.tokens(m.tokens.clone());
    }
}

/// The sites of `src`.
fn sites_of(src: &str) -> Vec<(String, String)> {
    let mut sites = Sites::default();
    sites.visit_file(&syn::parse_file(src).unwrap());
    sites.found
}

/// One allowlist row: an owner (a directory ending in `/`, or one file) and the sites every
/// function in it may hold, or one function's site.
#[derive(Debug)]
enum Row {
    Owner {
        dir:   String,
        sites: Vec<String>,
    },
    Site {
        file:     String,
        function: String,
        site:     String,
        line:     usize,
    },
}

/// Whether the owner `dir`, a directory ending in `/` or one file, holds `file`.
fn owns(dir: &str, file: &str) -> bool {
    if dir.ends_with('/') {
        file.starts_with(dir)
    } else {
        file == dir
    }
}

fn allowlist(path: &Path) -> Vec<Row> {
    let text = std::fs::read_to_string(path).unwrap();
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split('|').map(str::trim).collect();
        let why = match fields.as_slice() {
            ["owner", dir, sites, why] => {
                rows.push(Row::Owner {
                    dir:   (*dir).to_string(),
                    sites: sites.split(',').map(str::to_string).collect(),
                });
                why
            },
            ["site", file, function, site, why] => {
                rows.push(Row::Site {
                    file:     (*file).to_string(),
                    function: (*function).to_string(),
                    site:     (*site).to_string(),
                    line:     index + 1,
                });
                why
            },
            _ => panic!("{}:{}: not an `owner` or `site` row", path.display(), index + 1),
        };
        assert!(
            why.len() >= 20,
            "{}:{}: a row says why it may read there",
            path.display(),
            index + 1
        );
    }
    rows
}

/// The `.rs` files under `root/crates/*/src`, relative to `root`, that are not test files.
fn sources(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, files);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    for krate in std::fs::read_dir(root.join("crates")).unwrap() {
        let krate = krate.unwrap().path();
        let src = krate.join("src");
        let name = krate.file_name().unwrap().to_string_lossy().into_owned();
        if src.is_dir() && !SKIPPED_CRATES.contains(&name.as_str()) {
            walk(&src, &mut files);
        }
    }
    let mut relative: Vec<String> = files
        .iter()
        .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"))
        .filter(|p| {
            let parts: Vec<&str> = p.split('/').collect();
            let name = parts.last().unwrap();
            !parts.contains(&"tests") && *name != "tests.rs" && !name.ends_with("_tests.rs")
        })
        .collect();
    relative.sort();
    relative
}

/// What the guard reports under `root`: each site neither owned nor listed as
/// `file | function | site`, and each listed site that no longer exists as
/// `stale | file | function | site`. Also the count of sites found.
fn report(root: &Path, allow: &Path) -> (Vec<String>, usize) {
    let rows = allowlist(allow);
    let mut seen = Vec::new();
    let mut problems = Vec::new();
    let mut total = 0;
    for file in sources(root) {
        let src = std::fs::read_to_string(root.join(&file)).unwrap();
        for (function, site) in sites_of(&src) {
            total += 1;
            let owned = rows.iter().any(|row| {
                matches!(row, Row::Owner { dir, sites } if owns(dir, &file) && sites.contains(&site))
            });
            if owned {
                continue;
            }
            let listed = rows.iter().position(|row| {
                matches!(row, Row::Site { file: f, function: n, site: s, .. } if *f == file && *n == function && *s == site)
            });
            match listed {
                Some(index) => seen.push(index),
                None => problems.push(format!("{file} | {function} | {site}")),
            }
        }
    }
    for (index, row) in rows.iter().enumerate() {
        if let Row::Site {
            file,
            function,
            site,
            line,
        } = row
        {
            if !seen.contains(&index) {
                problems
                    .push(format!("stale | {file} | {function} | {site} (allowlist line {line})"));
            }
        }
    }
    (problems, total)
}

/// Every site in the workspace is its owner's or listed, with why, and every listed site
/// still exists.
#[test]
fn a_credential_is_read_only_through_admission() {
    let root = workspace();
    let (problems, total) = report(&root, &root.join("tools/admission-calls.allow"));
    assert!(total > 0, "no site found under crates/: the shape this guard reads has moved");
    assert!(
        problems.is_empty(),
        "read through `admission::credential` (or `fraiseql_core::security`), or list the \
         site in tools/admission-calls.allow with why it may read there:\n{}",
        problems.join("\n")
    );
}

/// On the fixture both checkers share, the guard reports exactly the sites its
/// `expected.txt` names: each shape, and none of the twins beside it.
#[test]
fn the_fixture_reports_what_the_shell_gate_reports() {
    let fixture = workspace().join("tools/tests/admission_calls");
    let (problems, _) = report(&fixture, &fixture.join("admission-calls.allow"));
    let mut got: Vec<String> = problems
        .iter()
        .map(|p| p.split(" (allowlist line").next().unwrap().to_string())
        .collect();
    got.sort();
    let expected = std::fs::read_to_string(fixture.join("expected.txt")).unwrap();
    let mut want: Vec<String> = expected.lines().map(str::to_string).collect();
    want.sort();
    assert_eq!(got, want);
}
