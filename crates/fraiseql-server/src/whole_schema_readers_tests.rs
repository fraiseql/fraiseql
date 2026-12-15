//! Who reads the whole compiled schema.
//!
//! An executor serves clients its public view: the schema without the operations only
//! functions call ([`OperationAudience::Functions`](fraiseql_core::schema::OperationAudience)).
//! Three names reach past it:
//!
//! - `Executor::for_functions`, the executor that serves the whole schema, which only the function
//!   query bridge may run requests through;
//! - `Executor::whole_schema`, the whole schema itself;
//! - `CompiledSchema::from_json_with_function_operations`, the loader that keeps it whole.
//!
//! Each read is a place a function-only operation can reach a client, so each is listed
//! here with the function it is in, how many times that function names it, and why it
//! reads the whole schema. A read nobody listed fails, and so does a listed one that is
//! gone: the list is the complete set, and a change to it is a reviewed change.
//!
//! A function inside an `impl` or `trait` is named with its owner: `Type::method`,
//! `<Type as Trait>::method`, `Trait::method`. So the one caller of `for_functions` is
//! pinned to `<RunAsQueryExecutor as QueryExecutor>::execute_query`, not to any
//! `execute_query`.
//!
//! **What is scanned.** Every crate under `crates/`, from its roots (`src/lib.rs`,
//! `src/main.rs`, `src/bin/*`), through its `mod` declarations (`#[path]` included), the
//! way the compiler reaches its files. A file no module declaration reaches is not
//! compiled, so not scanned. A name counts as a method call, as a path (a call through
//! the type, or a bare reference to the function), and as an identifier inside a macro's
//! input. Comments and strings do not count.
//!
//! **What is not.** A module whose attributes include a `cfg` that holds only under
//! `test` (`cfg(test)`, or `cfg(all(test, ...))`), with every module it declares; and the
//! crates' `tests/` directories, which no root reaches. Nothing is exempt by file name.

#![allow(clippy::unwrap_used)] // Reason: test code, panics are acceptable

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use proc_macro2::{TokenStream, TokenTree};
use syn::{
    Attribute, Item, Meta, Token,
    punctuated::Punctuated,
    visit::{self, Visit},
};

/// The names that reach past the public view.
const SYMBOLS: [&str; 3] = [
    "for_functions",
    "whole_schema",
    "from_json_with_function_operations",
];

/// One read: the file (under `crates/`), the function it is in, the name, how many times
/// that function names it, and why it reads the whole schema.
type Entry = (&'static str, &'static str, &'static str, usize, &'static str);

/// Every read of the whole schema outside test code.
const ALLOWED: &[Entry] = &[
    (
        "fraiseql-cli/src/commands/compile.rs",
        "refuse_what_a_server_would_not_load",
        "from_json_with_function_operations",
        1,
        "compile refuses the artifact a server would refuse to load, and the server loads it whole",
    ),
    (
        "fraiseql-cli/src/commands/doctor.rs",
        "load_compiled_schema",
        "from_json_with_function_operations",
        1,
        "doctor checks the artifact against the database every function-only source included",
    ),
    (
        "fraiseql-cli/src/commands/generate_capture_triggers.rs",
        "run",
        "from_json_with_function_operations",
        1,
        "a function-only mutation's writes are captured like any other",
    ),
    (
        "fraiseql-cli/src/commands/generate_views.rs",
        "run",
        "from_json_with_function_operations",
        1,
        "a type only functions reach still needs its view",
    ),
    (
        "fraiseql-cli/src/commands/sources/mod.rs",
        "run",
        "from_json_with_function_operations",
        1,
        "sources are provisioned for every operation, function-only ones included",
    ),
    (
        "fraiseql-core/src/runtime/executor/core.rs",
        "Executor::reconfigured",
        "whole_schema",
        1,
        "a rebuild keeps the functions view; rebuilding from the public view would drop it",
    ),
    (
        "fraiseql-core/src/schema/compiled/schema_serde.rs",
        "CompiledSchema::from_json",
        "from_json_with_function_operations",
        1,
        "loads whole, then answers the public view",
    ),
    (
        "fraiseql-server/src/observers/handlers.rs",
        "check_updated_observer",
        "whole_schema",
        1,
        "an observer watches writes from every caller, functions included",
    ),
    (
        "fraiseql-server/src/observers/handlers.rs",
        "create_observer",
        "whole_schema",
        4,
        "an observer watches writes from every caller, functions included",
    ),
    (
        "fraiseql-server/src/observers/handlers.rs",
        "update_observer",
        "whole_schema",
        1,
        "an observer watches writes from every caller, functions included",
    ),
    (
        "fraiseql-server/src/query_bridge.rs",
        "<RunAsQueryExecutor as QueryExecutor>::execute_query",
        "for_functions",
        1,
        "the function query bridge: the one caller that runs requests through the functions view",
    ),
    (
        "fraiseql-server/src/routes/api/admin.rs",
        "reload_schema_handler",
        "from_json_with_function_operations",
        1,
        "validates the file a reload will load, and a reload loads it whole",
    ),
    (
        "fraiseql-server/src/routes/api/admin.rs",
        "view_of_entity_type",
        "whole_schema",
        1,
        "cache eviction by entity type: a type only functions reach has cached reads too",
    ),
    (
        "fraiseql-server/src/routes/api/tenant_admin.rs",
        "check_registration",
        "from_json_with_function_operations",
        1,
        "registration runs the schema gates on the whole schema, and reads its tenancy mode; \
         the boot reload of a stored tenant runs the same checks",
    ),
    (
        "fraiseql-server/src/routes/api/tenant_reload.rs",
        "isolating_schema",
        "from_json_with_function_operations",
        1,
        "reads a held tenant's tenancy mode from its stored schema, to name the schema \
         deleting it leaves behind",
    ),
    (
        "fraiseql-server/src/routes/graphql/app_state.rs",
        "AppState::reload_schema",
        "from_json_with_function_operations",
        1,
        "a reload serves the whole schema: its executor splits the views",
    ),
    (
        "fraiseql-server/src/routes/graphql/app_state.rs",
        "AppState::reload_schema_from_json",
        "from_json_with_function_operations",
        1,
        "a reload serves the whole schema: its executor splits the views",
    ),
    (
        "fraiseql-server/src/routes/graphql/app_state.rs",
        "AppState::swap_in_schema",
        "whole_schema",
        3,
        "a reload compares, warns on and reconciles observers against the whole running schema",
    ),
    (
        "fraiseql-server/src/schema/loader.rs",
        "Artifact::from_json",
        "from_json_with_function_operations",
        1,
        "boot serves the whole schema: its executor splits the views",
    ),
    (
        "fraiseql-server/src/server/functions_setup.rs",
        "Server::prepare_functions_runtime",
        "whole_schema",
        1,
        "functions' static_enriched fields are checked against everything functions can call",
    ),
    (
        "fraiseql-server/src/tenancy/pool_factory.rs",
        "create_tenant_executor_with_adapter",
        "from_json_with_function_operations",
        1,
        "a tenant serves its whole schema: its executor splits the views",
    ),
    (
        "fraiseql-server/src/tenancy/pool_factory.rs",
        "create_tenant_executor_with_adapter",
        "whole_schema",
        1,
        "the live schema gates judge the tenant's whole schema",
    ),
];

/// The `crates/` directory.
fn crates_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf()
}

/// Whether `meta` holds only when `test` does.
fn test_only(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("all") => list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .is_ok_and(|parts| parts.iter().any(test_only)),
        _ => false,
    }
}

/// Whether `attrs` compile their item only under `test`.
fn is_test_code(attrs: &[Attribute]) -> bool {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .any(|attr| attr.parse_args::<Meta>().is_ok_and(|meta| test_only(&meta)))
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

/// The reads one file holds, keyed by (file, function, name).
struct Reads<'a> {
    file:      &'a str,
    /// The `impl` or `trait` the visit is in, as its methods are named: `Type`,
    /// `<Type as Trait>` or `Trait`.
    owners:    Vec<String>,
    functions: Vec<String>,
    found:     &'a mut BTreeMap<(String, String, String), usize>,
}

impl Reads<'_> {
    fn record(&mut self, name: &str) {
        if let Some(symbol) = SYMBOLS.iter().find(|symbol| **symbol == name) {
            let function = self.functions.last().cloned().unwrap_or_else(|| "<item>".to_string());
            *self
                .found
                .entry((self.file.to_string(), function, (*symbol).to_string()))
                .or_default() += 1;
        }
    }

    fn tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => self.record(&ident.to_string()),
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Punct(_) | TokenTree::Literal(_) => {},
            }
        }
    }

    /// Run `visit` within `function`, named `Owner::function` inside an `impl` or `trait`.
    fn within(&mut self, function: &syn::Ident, visit: impl FnOnce(&mut Self)) {
        let name = self
            .owners
            .last()
            .map_or_else(|| function.to_string(), |owner| format!("{owner}::{function}"));
        self.functions.push(name);
        visit(self);
        self.functions.pop();
    }
}

impl<'ast> Visit<'ast> for Reads<'_> {
    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        self.within(&item.sig.ident, |reads| visit::visit_item_fn(reads, item));
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        self.within(&item.sig.ident, |reads| visit::visit_impl_item_fn(reads, item));
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.within(&item.sig.ident, |reads| visit::visit_trait_item_fn(reads, item));
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        let last = |path: &syn::Path| {
            path.segments
                .last()
                .map_or_else(String::new, |segment| segment.ident.to_string())
        };
        let ty = match &*item.self_ty {
            syn::Type::Path(path) => last(&path.path),
            other => quote::ToTokens::to_token_stream(other).to_string(),
        };
        let owner = item
            .trait_
            .as_ref()
            .map_or_else(|| ty.clone(), |(_, path, _)| format!("<{ty} as {}>", last(path)));
        self.owners.push(owner);
        visit::visit_item_impl(self, item);
        self.owners.pop();
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.owners.push(item.ident.to_string());
        visit::visit_item_trait(self, item);
        self.owners.pop();
    }

    /// Test modules are not scanned; a module in another file is scanned as its file.
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !is_test_code(&item.attrs) && item.content.is_some() {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.record(&call.method.to_string());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, path: &'ast syn::ExprPath) {
        if let Some(last) = path.path.segments.last() {
            self.record(&last.ident.to_string());
        }
        visit::visit_expr_path(self, path);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.tokens(mac.tokens.clone());
    }
}

/// The files `items` declare as modules: (`file`, the directory its own modules resolve
/// in). `dir` is where a plain `mod name;` here resolves; `file_dir` is the directory of
/// the file holding `items`, where a `#[path]` outside an inline module resolves.
fn declared_modules(
    items: &[Item],
    dir: &Path,
    file_dir: &Path,
    inline: bool,
    out: &mut Vec<(PathBuf, PathBuf)>,
) {
    for item in items {
        let Item::Mod(module) = item else {
            continue;
        };
        if is_test_code(&module.attrs) {
            continue;
        }
        let name = module.ident.to_string();
        let path = path_attribute(&module.attrs);
        if let Some((_, items)) = &module.content {
            let inner = path.map_or_else(|| dir.join(&name), |path| dir.join(path));
            declared_modules(items, &inner, file_dir, true, out);
            continue;
        }
        let file = if let Some(path) = path {
            if inline {
                dir.join(path)
            } else {
                file_dir.join(path)
            }
        } else {
            let flat = dir.join(format!("{name}.rs"));
            if flat.exists() {
                flat
            } else {
                dir.join(&name).join("mod.rs")
            }
        };
        assert!(file.exists(), "module `{name}` declared from {} has no file", dir.display());
        let own_dir = if module.attrs.iter().any(|attr| attr.path().is_ident("path"))
            || file.file_name().is_some_and(|f| f == "mod.rs")
        {
            file.parent().unwrap().to_path_buf()
        } else {
            file.with_extension("")
        };
        out.push((file, own_dir));
    }
}

/// Scan `file` and every module file it declares.
fn scan(
    file: &Path,
    dir: &Path,
    found: &mut BTreeMap<(String, String, String), usize>,
    scanned: &mut usize,
) {
    let source = std::fs::read_to_string(file).unwrap();
    let parsed = syn::parse_file(&source);
    assert!(
        parsed.is_ok(),
        "{} does not parse: {:?}",
        file.display(),
        parsed.as_ref().err().map(ToString::to_string)
    );
    let parsed = parsed.unwrap();
    let relative = file.strip_prefix(crates_dir()).unwrap().display().to_string();
    Reads {
        file:      &relative,
        owners:    Vec::new(),
        functions: Vec::new(),
        found:     &mut *found,
    }
    .visit_file(&parsed);
    *scanned += 1;
    let mut modules = Vec::new();
    declared_modules(&parsed.items, dir, file.parent().unwrap(), false, &mut modules);
    for (module, own_dir) in modules {
        scan(&module, &own_dir, found, scanned);
    }
}

/// Every read of the [`SYMBOLS`] outside test code in the workspace's crates, and how
/// many files were scanned.
fn reads() -> (BTreeMap<(String, String, String), usize>, usize) {
    let mut found = BTreeMap::new();
    let mut scanned = 0;
    let mut crates: Vec<PathBuf> = std::fs::read_dir(crates_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.join("Cargo.toml").exists())
        .collect();
    crates.sort();
    for krate in crates {
        let src = krate.join("src");
        let mut roots: Vec<PathBuf> = ["lib.rs", "main.rs"]
            .iter()
            .map(|root| src.join(root))
            .filter(|p| p.exists())
            .collect();
        if let Ok(bins) = std::fs::read_dir(src.join("bin")) {
            for bin in bins {
                let bin = bin.unwrap().path();
                if bin.extension().is_some_and(|e| e == "rs") {
                    roots.push(bin);
                } else if bin.join("main.rs").exists() {
                    roots.push(bin.join("main.rs"));
                }
            }
        }
        roots.sort();
        for root in roots {
            let dir = root.parent().unwrap().to_path_buf();
            scan(&root, &dir, &mut found, &mut scanned);
        }
    }
    (found, scanned)
}

/// The function query bridge is the only caller of `for_functions`, and every other read
/// of the whole schema is one listed with its reason.
#[test]
fn every_read_of_the_whole_schema_is_listed() {
    let (found, scanned) = reads();
    assert!(scanned > 500, "the module walk reached the workspace's files: {scanned}");
    let mut listed: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for (file, function, symbol, count, reason) in ALLOWED {
        assert!(!reason.is_empty(), "{file} {function} {symbol}: a listed read says why");
        let key = ((*file).to_string(), (*function).to_string(), (*symbol).to_string());
        assert!(
            listed.insert(key, *count).is_none(),
            "{file} {function} {symbol} is listed twice"
        );
    }
    let mut wrong = Vec::new();
    for (key, count) in &found {
        match listed.get(key) {
            Some(expected) if expected == count => {},
            Some(expected) => wrong.push(format!(
                "{} fn {} names `{}` {count} time(s), listed {expected}",
                key.0, key.1, key.2
            )),
            None => wrong.push(format!(
                "{} fn {} names `{}` {count} time(s), and is not listed",
                key.0, key.1, key.2
            )),
        }
    }
    for (key, expected) in &listed {
        if !found.contains_key(key) {
            wrong.push(format!(
                "{} fn {} is listed for `{}` {expected} time(s), and names it nowhere",
                key.0, key.1, key.2
            ));
        }
    }
    assert!(wrong.is_empty(), "reads of the whole schema:\n{}", wrong.join("\n"));
}
