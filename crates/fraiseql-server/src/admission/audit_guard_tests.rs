//! Every refusal admission returns is recorded: a guard on the source.
//!
//! Each function of `admission/mod.rs`, of the bearer step and of the
//! [`Admitter`](super::Admitter) that returns a [`Refusal`](super::Refusal) or a
//! [`BearerRefusal`](super::bearer::BearerRefusal) is
//! classified below, and the classification is checked against what its body calls. A new
//! step that returns a refusal fails [`every_step_that_refuses_is_classified`] until it is
//! classified, and a step classified as recording fails
//! [`each_step_routes_its_refusal_as_classified`] once it stops calling the recorder.
#![allow(clippy::unwrap_used, clippy::panic)] // Reason: test code

use std::collections::BTreeMap;

use syn::visit::Visit;

/// How a step's refusal reaches the record.
#[derive(Debug, Clone, Copy)]
enum Routed {
    /// The step records it itself: its body calls `audit::refused` or `self.refused`.
    Records,
    /// The step returns the refusal of the named step, which records it.
    Delegates(&'static str),
    /// A private part of the named function, which records what it returns.
    Inner(&'static str),
    /// The step returns the refusals of these steps, each of which records its own.
    DelegatesEach(&'static [&'static str]),
}

use Routed::{Delegates, DelegatesEach, Inner, Records};

/// The functions of `admission/mod.rs`, `bearer.rs` and `admitter.rs` that return a refusal,
/// and how each is recorded.
const STEPS: &[(&str, Routed)] = &[
    ("service_account", Records),
    // The body records once, as `TokenRevoked` at the step this one names.
    ("identify", Delegates("identify_from")),
    ("identify_from", Records),
    ("authenticate_api_key", Inner("identify_from")),
    ("enrich_identity", Inner("identify_from")),
    ("tenant", Delegates("Tenant::of")),
    ("of", Records),
    ("executor", Records),
    ("dispatch", Records),
    ("charge", Records),
    ("refused", Records),
    ("admit", DelegatesEach(&["identify", ".tenant", ".dispatch"])),
    // The bearer step: the token validated and its session checked, each refusal recorded.
    ("authenticate", Delegates("admit_validated")),
    ("admit_validated", Records),
    // The admitter a transport mounted beside the server holds: each step is one above.
    ("authenticate_bearer", Delegates("bearer::authenticate")),
    ("identify_call", Delegates("identify_from")),
    // `/ws` mounted without the application identifies a subscription's principal.
    ("enrich_for_policy", Delegates("identify_from")),
    // A caller stored with deferred work, identified again when the work runs.
    ("identify_stored", Delegates("identify_from")),
];

/// A function: whether it is `pub`, whether it returns a refusal, and what it calls.
struct Function {
    public:  bool,
    refuses: bool,
    calls:   Vec<String>,
}

/// The calls a block makes: each path call's segments joined by `::`, each method call as
/// `.name`. Closures inside it count.
#[derive(Default)]
struct Calls(Vec<String>);

impl<'ast> Visit<'ast> for Calls {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*call.func {
            let path: Vec<String> = p.path.segments.iter().map(|s| s.ident.to_string()).collect();
            self.0.push(path.join("::"));
        }
        syn::visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.0.push(format!(".{}", call.method));
        syn::visit::visit_expr_method_call(self, call);
    }
}

/// Every function of a file outside its test modules, with its name, in source order.
#[derive(Default)]
struct Functions(Vec<(String, Function)>);

impl Functions {
    fn add(&mut self, sig: &syn::Signature, vis: &syn::Visibility, block: &syn::Block) {
        let output = quote::ToTokens::to_token_stream(&sig.output).to_string();
        let mut calls = Calls::default();
        calls.visit_block(block);
        self.0.push((
            sig.ident.to_string(),
            Function {
                public:  !matches!(vis, syn::Visibility::Inherited),
                refuses: output
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|t| t == "Refusal" || t == "BearerRefusal"),
                calls:   calls.0,
            },
        ));
    }

    fn get(&self, name: &str) -> Option<&Function> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, f)| f)
    }

    /// The names defined more than once.
    fn repeated(&self) -> Vec<&str> {
        let mut seen = BTreeMap::new();
        for (name, _) in &self.0 {
            *seen.entry(name.as_str()).or_insert(0) += 1;
        }
        seen.into_iter().filter(|(_, n)| *n > 1).map(|(name, _)| name).collect()
    }
}

impl<'ast> Visit<'ast> for Functions {
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        let test_only = m.attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && quote::ToTokens::to_token_stream(attr).to_string().contains("test")
        });
        if !test_only {
            syn::visit::visit_item_mod(self, m);
        }
    }

    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        self.add(&f.sig, &f.vis, &f.block);
    }

    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        self.add(&f.sig, &f.vis, &f.block);
    }
}

fn functions_of(path: &std::path::Path) -> Functions {
    let src = std::fs::read_to_string(path).unwrap();
    let mut functions = Functions::default();
    functions.visit_file(&syn::parse_file(&src).unwrap());
    functions
}

fn admission() -> Functions {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/admission");
    let mut functions = functions_of(&dir.join("mod.rs"));
    functions.0.extend(functions_of(&dir.join("admitter.rs")).0);
    functions.0.extend(functions_of(&dir.join("bearer.rs")).0);
    let repeated = functions.repeated();
    assert!(repeated.is_empty(), "defined twice, so not classifiable by name: {repeated:?}");
    functions
}

fn calls_recorder(function: &Function) -> bool {
    function.calls.iter().any(|call| call == "audit::refused" || call == ".refused")
}

/// Where a function's refusal is not routed as `routed` says, if anywhere.
fn misrouted(functions: &Functions, name: &str, routed: Routed) -> Option<String> {
    let function = functions.get(name)?;
    match routed {
        Records => (!calls_recorder(function)).then(|| "calls no recorder".to_string()),
        Delegates(step) => (!function.calls.iter().any(|call| call.ends_with(step)))
            .then(|| format!("does not call `{step}`")),
        DelegatesEach(steps) => {
            let missing: Vec<&str> = steps
                .iter()
                .filter(|step| !function.calls.iter().any(|call| call == *step))
                .copied()
                .collect();
            (!missing.is_empty()).then(|| format!("does not call {missing:?}"))
        },
        Inner(caller) => {
            if function.public {
                return Some("is public, so a transport can take its refusal unrecorded".into());
            }
            let callers: Vec<&str> = functions
                .0
                .iter()
                .filter(|(_, f)| f.calls.iter().any(|call| call == name))
                .map(|(n, _)| n.as_str())
                .collect();
            (callers != [caller]).then(|| format!("is called by {callers:?}, not `{caller}` alone"))
        },
    }
}

#[test]
fn every_step_that_refuses_is_classified() {
    let functions = admission();
    let unclassified: Vec<&String> = functions
        .0
        .iter()
        .filter(|(name, f)| f.refuses && !STEPS.iter().any(|(step, _)| step == name))
        .map(|(name, _)| name)
        .collect();
    assert!(
        unclassified.is_empty(),
        "admission functions return a refusal and are not classified in `STEPS`: say how \
         each refusal is recorded: {unclassified:?}"
    );
    for (step, _) in STEPS {
        let function = functions.get(step).unwrap_or_else(|| panic!("`{step}` is gone"));
        assert!(function.refuses, "`{step}` returns no refusal: remove it from `STEPS`");
    }
}

#[test]
fn each_step_routes_its_refusal_as_classified() {
    let functions = admission();
    let misrouted: Vec<String> = STEPS
        .iter()
        .filter_map(|(step, routed)| {
            misrouted(&functions, step, *routed).map(|why| format!("`{step}` {why}"))
        })
        .collect();
    assert!(misrouted.is_empty(), "{}", misrouted.join("\n"));
}

/// The guard fails on a step that stops calling the recorder, on an inner part a second
/// function calls, and on a composition that skips a step it names.
#[test]
fn a_step_that_stops_recording_is_reported() {
    let src = r"
        pub fn dispatch() -> Result<(), Refusal> { inner() }
        fn inner() -> Result<(), Refusal> { Ok(()) }
        fn other() { inner(); }
        pub async fn admit() -> Result<(), Refusal> { identify().await?; tenant.dispatch() }
    ";
    let mut functions = Functions::default();
    functions.visit_file(&syn::parse_file(src).unwrap());
    assert_eq!(misrouted(&functions, "dispatch", Records).unwrap(), "calls no recorder");
    let why = misrouted(&functions, "inner", Inner("dispatch")).unwrap();
    assert!(why.contains("other"), "{why}");
    let why = misrouted(&functions, "admit", DelegatesEach(&["identify", ".tenant", ".dispatch"]));
    assert_eq!(why.unwrap(), r#"does not call [".tenant"]"#);
}

/// No transport makes a bearer token's refusal itself: each validates the token through
/// admission's bearer step, which records the refusal where it makes it. The scan is not
/// vacuous: it finds that step's refusal, recorded, inside admission.
#[test]
fn a_token_refusal_is_made_in_admission_alone() {
    fn walk(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, files);
            } else if path.extension().is_some_and(|e| e == "rs")
                && !path.file_name().unwrap().to_string_lossy().ends_with("tests.rs")
            {
                files.push(path);
            }
        }
    }
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    walk(&src, &mut files);
    let (mut inside, mut outside) = (Vec::new(), Vec::new());
    for file in &files {
        let text = std::fs::read_to_string(file).unwrap();
        if !text.contains("Refusal::from_token_error") {
            continue;
        }
        let mut functions = Functions::default();
        functions.visit_file(&syn::parse_file(&text).unwrap());
        for (name, function) in &functions.0 {
            if function.calls.iter().any(|call| call == "Refusal::from_token_error") {
                let recorded = function.calls.iter().any(|call| call.ends_with("audit::refused"));
                let site = format!("{}: `{name}` recorded={recorded}", file.display());
                if file.starts_with(src.join("admission")) {
                    inside.push(site);
                } else {
                    outside.push(site);
                }
            }
        }
    }
    assert!(
        inside
            .iter()
            .any(|site| site.contains("bearer.rs: `admit_validated` recorded=true")),
        "the bearer step makes and records the refusal: {inside:?}"
    );
    assert!(
        outside.is_empty(),
        "token refusals made outside admission:\n{}",
        outside.join("\n")
    );
}

/// The calls that resolve, dispatch or charge a tenant, and can refuse it. Outside
/// admission they refuse unrecorded.
const TENANT_CALLS: &[&str] = &[
    "executor_for_tenant",
    "executor_for",
    "resolve_tenant_key",
    "dispatch_to_tenant",
    "charge_cost_budget",
    "charge_tenant_cost",
];

/// The functions outside admission that make a [`TENANT_CALLS`] call, by file under
/// `src/`, and why each may.
const TENANT_CALLERS: &[(&str, &str, &str)] = &[
    (
        "function_storage.rs",
        "object_tenant",
        "checks the tenant a function's storage call names is registered and active; it \
         runs and charges nothing, and the refusal is the guest's error",
    ),
    (
        "query_bridge.rs",
        "execute_query",
        "a function's query runs as the function's declared identity, admitted when the \
         function was; it records a tenant it cannot dispatch to or charge, from the \
         function",
    ),
    (
        "query_bridge.rs",
        "executor_for",
        "the bridge's executor source, called only by `execute_query`",
    ),
    (
        "function_dispatch.rs",
        "sweep_executors",
        "a background sweep: a tenant it cannot dispatch to is skipped until it resumes",
    ),
    (
        "routes/after_mutation/mod.rs",
        "run_recorded",
        "runs after a mutation its request was admitted for; nothing is refused here",
    ),
    (
        "routes/after_mutation/mod.rs",
        "record_and_run_capture",
        "settles a dispatch after the admitted mutation; nothing is refused here",
    ),
    (
        "routes/api/tenant_admin.rs",
        "upsert_domain_handler",
        "the operator checks a tenant key is registered; no tenant's request is refused",
    ),
    (
        "routes/graphql/app_state.rs",
        "executor_for_tenant",
        "defines the registry lookup admission calls",
    ),
];

/// The `TENANT_CALLS` calls in `src`, as `(function, call)`.
fn tenant_calls(src: &str) -> Vec<(String, String)> {
    let mut functions = Functions::default();
    functions.visit_file(&syn::parse_file(src).unwrap());
    let mut found = Vec::new();
    for (name, function) in &functions.0 {
        for call in &function.calls {
            let callee = call.rsplit(['.', ':']).next().unwrap_or(call);
            if TENANT_CALLS.contains(&callee) {
                found.push((name.clone(), callee.to_string()));
            }
        }
    }
    found
}

/// The `.rs` files under `dir` that are not test files, relative to `root`.
fn sources(root: &std::path::Path, dir: &std::path::Path, files: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(root, &path, files);
        } else if path.extension().is_some_and(|e| e == "rs")
            && !path.file_name().unwrap().to_string_lossy().ends_with("tests.rs")
        {
            files.push(path.strip_prefix(root).unwrap().to_string_lossy().into_owned());
        }
    }
}

/// Whether `file` is the tenant seam itself: admission, and the dispatch module it calls.
fn is_seam(file: &str) -> bool {
    file.starts_with("admission/") || file == "tenancy/dispatch.rs"
}

/// Where a tenant call is made outside the seam and not classified in `TENANT_CALLERS`.
fn unclassified_tenant_calls(file: &str, src: &str) -> Vec<String> {
    tenant_calls(src)
        .into_iter()
        .filter(|(function, _)| {
            !TENANT_CALLERS.iter().any(|(f, name, _)| *f == file && name == function)
        })
        .map(|(function, call)| format!("{file}: `{function}` calls `{call}`"))
        .collect()
}

/// A tenant is resolved, dispatched and charged through admission, which records each
/// refusal; a direct call refuses unrecorded. Each direct call outside admission is
/// classified, with why it may.
#[test]
fn a_tenant_is_resolved_and_charged_only_through_admission() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &root, &mut files);
    files.sort();
    let mut direct = Vec::new();
    let mut classified_seen = Vec::new();
    for file in files.iter().filter(|file| !is_seam(file)) {
        let src = std::fs::read_to_string(root.join(file)).unwrap();
        direct.extend(unclassified_tenant_calls(file, &src));
        for (function, _) in tenant_calls(&src) {
            classified_seen.push((file.clone(), function));
        }
    }
    assert!(
        direct.is_empty(),
        "a tenant call outside admission refuses unrecorded: go through admission, or \
         classify it in `TENANT_CALLERS` with why:\n{}",
        direct.join("\n")
    );
    let stale: Vec<String> = TENANT_CALLERS
        .iter()
        .filter(|(file, name, _)| !classified_seen.iter().any(|(f, n)| f == file && n == name))
        .map(|(file, name, _)| format!("{file}: `{name}`"))
        .collect();
    assert!(stale.is_empty(), "classified, and no longer calling: {stale:?}");
    for (file, name, why) in TENANT_CALLERS {
        assert!(why.len() > 20, "{file}: `{name}`: a classification says why");
    }
}

/// The tenant-call guard reports a handler that resolves its tenant's executor directly.
#[test]
fn a_direct_tenant_call_is_reported() {
    let src = r"
        async fn submit(state: AppState) -> Response {
            let executor = state.app.executor_for_tenant(key);
            charge(state)
        }
        fn charge(state: AppState) { dispatch::charge_cost_budget(state, None, None, None); }
    ";
    let found = unclassified_tenant_calls("routes/injected.rs", src);
    assert_eq!(
        found,
        [
            "routes/injected.rs: `submit` calls `executor_for_tenant`",
            "routes/injected.rs: `charge` calls `charge_cost_budget`",
        ]
    );
}
