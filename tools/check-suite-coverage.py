#!/usr/bin/env python3
"""The no-orphan-suites gate: every test suite maps to a CI leg that executes it.

"Execution coverage must be a checked artifact, not an inference" — the
2026-07-27 remediation program's retrospective, rule 1. This gate makes it so:

1. **Discover what exists** — every `tests/*.rs` integration binary (with its
   `[[test]] required-features`) and every feature-gated lib test module under
   `src/`, per workspace crate.
2. **Discover what runs** — every `cargo test` / `cargo nextest` invocation in
   `.dagger/main.go`, attributed to its leg function, with feature lists
   resolved and the leg's bound services (DATABASE_URL etc.) recorded; and
   every such invocation in a `run:` block under `.github/workflows/`,
   attributed as `<workflow>:<job>`, for the suites that need a networked
   runner and so cannot live in an offline Dagger leg (#1120). The gate reads
   the SAME files CI executes, so gate and CI cannot drift.

   The workflow side is held to a stricter standard, because a workflow can
   look like coverage and provide none: a `workflow_dispatch:`-only trigger, a
   `working-directory` in another Cargo workspace, `--bench`, or a `paths:`
   filter that the suite's own source does not match. Each is resolved in full
   and then discounted with a printed reason — and an invocation the parser
   cannot resolve is fatal rather than dropped, since a parser that quietly
   drops what it cannot read reports coverage that does not exist, which is
   worse than the exemption it replaced.
3. **Fail loud** when a suite is claimed by no leg:
   - a test binary no invocation runs (feature-gated out, crate excluded, or
     simply never named);
   - a binary whose backing services (`postgres`, `redis`, …) are bound by NO
     leg that runs it — a self-skipping suite executing only in service-less
     legs reads green forever without asserting anything (#960's shape);
   - a feature-gated lib test module compiled out of, or filtered out of,
     every lib invocation (#981's shape);
   - a test of an ungated lib module that reads a service (itself, or through a
     helper of its file) selected by no invocation in a leg binding that service:
     the module compiles with every lib run, so a leg binding none was credited
     with a test that there returns before it asserts anything;
   - the reverse direction: an invocation naming a `--test` binary that no
     longer exists (#883's lesson).

Exemptions are opt-out with a published reason: tools/suite-coverage-exemptions.toml.

Runs in preflight ShellGates (python3, stdlib only) and locally via
`make lint-suite-coverage`.
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path
from typing import NamedTuple

REPO = Path(__file__).resolve().parent.parent
DAGGER_MAIN = REPO / ".dagger" / "main.go"
EXEMPTIONS = REPO / "tools" / "suite-coverage-exemptions.toml"

# Service-need detection: if a test source READS the service's env var (or
# calls the test-support getter), its assertions need that backing service, so
# only a leg binding one of the group's env vars counts as covering it. The
# patterns match read shapes, not name mentions — an error-message test that
# merely names DATABASE_URL is not a database test.
ENV_READ = r'(?:var|var_os|env!)\(\s*"{name}"'
SERVICES = {
    "postgres": {
        "detect": re.compile(
            r"(?:test_support|services)::postgres\(|\bfresh_database\(|try_database_url\(|\bdatabase_url\(\)|"
            + ENV_READ.format(name="(?:TLS_)?DATABASE_URL")
        ),
        "satisfied_by": {"DATABASE_URL", "TLS_DATABASE_URL"},
    },
    # A streaming standby is a *distinct* service from the primary (#957): a leg
    # can bind Postgres and still have no replica to read from, which is exactly
    # how `tenant_schema_isolation_e2e_pg` reached the `server` suite needing a
    # standby that suite never bound. `standby_database_url()` panics rather than
    # skipping, so it failed loudly — but only once the leg ran, and no gate said
    # so first. `\b` before `standby_database_url` keeps the failover getter (whose
    # name ends with it) out of this group.
    "pg_standby": {
        "detect": re.compile(
            r"\bstandby_database_url\(\)|" + ENV_READ.format(name="STANDBY_DATABASE_URL")
        ),
        "satisfied_by": {"STANDBY_DATABASE_URL"},
    },
    # The second standby, which exists to be promoted and destroyed. A leg binding
    # the read-only standby does not satisfy a test that needs one to `pg_promote()`.
    "pg_failover_standby": {
        "detect": re.compile(
            r"failover_standby_database_url\(\)|"
            + ENV_READ.format(name="FAILOVER_STANDBY_DATABASE_URL")
        ),
        "satisfied_by": {"FAILOVER_STANDBY_DATABASE_URL"},
    },
    "redis": {
        "detect": re.compile(
            r"(?:test_support|services)::redis\(|" + ENV_READ.format(name="REDIS_URL")
        ),
        "satisfied_by": {"REDIS_URL"},
    },
    "nats": {
        "detect": re.compile(
            r"(?:test_support|services)::nats\(|" + ENV_READ.format(name="NATS_URL")
        ),
        "satisfied_by": {"NATS_URL"},
    },
    "minio": {
        "detect": re.compile(
            r"(?:test_support|services)::minio\(|" + ENV_READ.format(name="MINIO_ENDPOINT")
        ),
        "satisfied_by": {"MINIO_ENDPOINT"},
    },
    "azure_blob": {
        "detect": re.compile(
            r"(?:test_support|services)::azure_blob\(|"
            + ENV_READ.format(name="AZURE_BLOB_ENDPOINT")
        ),
        "satisfied_by": {"AZURE_BLOB_ENDPOINT"},
    },
    "gcs": {
        "detect": re.compile(
            r"(?:test_support|services)::gcs\(|" + ENV_READ.format(name="GCS_ENDPOINT")
        ),
        "satisfied_by": {"GCS_ENDPOINT"},
    },
    "vault": {
        "detect": re.compile(
            r"(?:test_support|services)::vault\(|" + ENV_READ.format(name="VAULT_ADDR")
        ),
        "satisfied_by": {"VAULT_ADDR"},
    },
    # #975 outbound CDC sinks. Added *before* the suites that need them: without a
    # group here a suite reading KAFKA_BOOTSTRAP satisfies this gate merely by
    # being named in some leg — including one that binds no broker, which is
    # precisely the #960 shape the gate exists to catch.
    "kafka": {
        "detect": re.compile(
            r"(?:test_support|services)::kafka\(|" + ENV_READ.format(name="KAFKA_BOOTSTRAP")
        ),
        "satisfied_by": {"KAFKA_BOOTSTRAP"},
    },
    "kinesis": {
        "detect": re.compile(
            r"(?:test_support|services)::kinesis\(|" + ENV_READ.format(name="KINESIS_ENDPOINT")
        ),
        "satisfied_by": {"KINESIS_ENDPOINT"},
    },
}

ALL_FEATURES = object()  # sentinel: --all-features

# crate -> {feature: [features it implies]}, filled by discover(). Needed because a leg
# naming `observers-nats` also enables `observers`, so a suite gated on `observers` IS
# covered by it — and a subset test over the literal `--features` list would report a
# false ORPHAN (#1082).
FEATURE_GRAPH: dict[str, dict[str, list[str]]] = {}

# Every feature a crate defines: its `[features]` keys, plus the implicit feature of each
# optional dependency that no feature names as `dep:<name>`. `--all-features` turns on
# these and nothing else, so a suite gated on any other name is built by no invocation.
DEFINED_FEATURES: dict[str, set[str]] = {}

# A file-level inner attribute gating the WHOLE test binary, e.g.
#   #![cfg(feature = "functions-runtime")]
#   #![cfg(all(feature = "auth", feature = "rest"))]
#   #![cfg(all(feature = "arrow", not(feature = "some-feature")))]
# Anchored to the start of a line so an attribute inside a string or a nested item
# cannot match. `#![cfg(test)]` and other non-feature predicates yield nothing.
FILE_CFG = re.compile(r"^#!\[cfg\((.*)\)\]\s*$", re.M)
NOT_FEATURE = re.compile(r'not\s*\(\s*feature\s*=\s*"([^"]+)"\s*\)')
ANY_PREDICATE = re.compile(r"\bany\s*\(")


def parse_file_level_cfg(src: str) -> tuple[set[str], set[str]]:
    """(features that must be ON, features that must be OFF) for the whole file.

    `discover_binaries` learned a binary's feature requirement from
    `[[test]] required-features` and from nowhere else. 67 of the 68 test binaries
    that gate themselves with a file-level `#![cfg(feature = "…")]` declare no such
    key, so the gate treated them as feature-free: any leg naming one satisfied
    coverage whether or not it enabled the feature, and an inner `cfg` under a leg
    that omits it compiles to an empty binary reporting `test result: ok. 0 passed`
    (#1082).

    `any(...)` is deliberately not modelled: "one of these features" cannot be
    expressed as a required set, and guessing would either over- or under-credit.
    No file in the tree uses it; if one appears, it is reported rather than
    silently mis-read.
    """
    required: set[str] = set()
    forbidden: set[str] = set()
    for m in FILE_CFG.finditer(src):
        pred = m.group(1)
        if ANY_PREDICATE.search(pred):
            die(
                "a file-level #![cfg(any(...))] is not modelled by this gate; it would "
                f"be silently mis-credited. Predicate: cfg({pred})"
            )
        for feat in NOT_FEATURE.findall(pred):
            forbidden.add(feat)
        negated = NOT_FEATURE.sub("", pred)
        required.update(re.findall(r'feature\s*=\s*"([^"]+)"', negated))
    return required, forbidden


def expand_features(crate: str, feats: set[str], with_defaults: bool) -> set[str]:
    """Close a `--features` list over the crate's own [features] table.

    `observers-nats = ["observers", "dep:async-nats"]` means a leg passing
    `--features observers-nats` has `observers` on too. Entries naming another crate
    (`dep:x`, `other-crate/feature`) are not features of this crate and are dropped.
    """
    table = FEATURE_GRAPH.get(crate, {})
    seen: set[str] = set()
    stack = list(feats)
    if with_defaults and "default" in table:
        stack.append("default")
    while stack:
        f = stack.pop()
        if f in seen or "/" in f or f.startswith("dep:"):
            continue
        seen.add(f)
        stack.extend(table.get(f, []))
    return seen


def defined_features(manifest: dict) -> set[str]:
    """The features `--all-features` turns on for this crate (see DEFINED_FEATURES)."""
    table = manifest.get("features", {})
    named_as_dep = {
        i.removeprefix("dep:")
        for implies in table.values()
        if isinstance(implies, list)
        for i in implies
        if i.startswith("dep:")
    }
    sections = [manifest.get("dependencies", {}), manifest.get("build-dependencies", {})]
    for target in manifest.get("target", {}).values():
        sections += [target.get("dependencies", {}), target.get("build-dependencies", {})]
    optional = {
        name
        for section in sections
        for name, spec in section.items()
        if isinstance(spec, dict) and spec.get("optional")
    }
    return set(table) | (optional - named_as_dep)


def die(msg: str) -> None:
    print(f"suite-coverage: FATAL: {msg}", file=sys.stderr)
    sys.exit(2)


# ── Phase A: discover what exists ─────────────────────────────────────────────


class TestBinary:
    def __init__(self, crate: str, name: str, path: Path):
        self.crate = crate
        self.name = name
        self.path = path
        self.required_features: set[str] = set()
        # Features that must be OFF for this binary to hold any tests. A file-level
        # `#![cfg(all(feature = "arrow", not(feature = "some-feature")))]` compiles to
        # an EMPTY binary under `--all-features`, so a leg enabling the forbidden
        # feature does not cover it however many other boxes it ticks (#1082).
        self.forbidden_features: set[str] = set()
        self.needs: set[str] = set()  # service-group names from SERVICES
        self.n_tests = 0
        self.n_ignored = 0

    @property
    def ignored_only(self) -> bool:
        return self.n_tests > 0 and self.n_ignored >= self.n_tests

    @property
    def target_id(self) -> str:
        return f"{self.crate}::{self.name}"


class LibTestModule:
    def __init__(
        self,
        crate: str,
        module_path: str,
        features: set[str],
        path: Path,
        forbidden: frozenset[str] = frozenset(),
        any_groups: tuple[frozenset[str], ...] = (),
        label: str = "",
        site_tests: tuple[tuple[str, ...], ...] = (),
    ):
        self.crate = crate
        self.module_path = module_path  # e.g. "inbound::email::tracking::tests"
        self.features = features  # gating features (all must be enabled)
        self.path = path
        # A `#[cfg(not(feature = "x"))]` item compiles only where x is OFF. Under
        # `--all-features` it compiles to nothing, so a crate whose only lib
        # invocation is `--all-features` never executes its feature-OFF arms —
        # the #1227 class one level over, and how #1179's refusal-path assertions
        # went unrun while its parquet tests ran fine (#1179).
        self.forbidden = forbidden
        # Each group is an `any(feature = …, feature = …)`: at least one must be on.
        self.any_groups = any_groups
        # Distinguishes the virtual inner-gate targets from the module itself.
        self.label = label
        # For a virtual target, the full test paths that run each of its gated sites
        # (see `InnerGate.site_tests`), so a filter naming a test fn can cover it.
        self.site_tests = site_tests
        # The two questions `covers_binary` asked and `covers_module` did not
        # (#1297). Without them any leg that merely COMPILES a module with the
        # right features was credited with covering it, including one that binds
        # no service and one that runs none of its `#[ignore]`d tests — the #960
        # shape one level down, where a suite is credited to a leg that cannot
        # execute it.
        self.needs: set[str] = set()  # service-group names from SERVICES
        self.n_tests = 0
        self.n_ignored = 0
        # One test fn of an ungated module that reads a service (see `service_fns`):
        # its path is the test's, and only a leg binding that service covers it.
        self.single_test = False

    @property
    def ignored_only(self) -> bool:
        return self.n_tests > 0 and self.n_ignored >= self.n_tests

    @property
    def target_id(self) -> str:
        return f"{self.crate}::lib::{self.module_path}{self.label}"


def parse_cargo_toml(crate_dir: Path) -> dict:
    with open(crate_dir / "Cargo.toml", "rb") as f:
        return tomllib.load(f)


_RAW_STR_OPEN = re.compile(r'r(#*)"')
_CHAR_LIT = re.compile(r"'(?:\\.|[^\\'])'")


def scrub_source(src: str, blank_strings: bool = False) -> str:
    """Blank comments — and optionally string literals — preserving every offset.

    Length- and line-preserving on purpose: two scrubs of the same source index
    identically, so a span found in one can be sliced out of the other. The
    structural scan wants strings gone (a `"{"` would desynchronise brace
    counting); the content scan wants them kept (`var("REDIS_URL")` IS the
    service evidence).

    The states are not independent, which is why this is one pass rather than two
    regexes. `#[ignore = "requires Redis — set REDIS_URL=redis://localhost:6379"]`
    is the case that forced it: splitting each line at the first `//` truncated
    that attribute mid-string, leaving an unclosed `[` that swallowed everything
    the following brace scan tried to read. It also counted the `#[ignore]d` inside
    a string on line 1347 of the same file as a real attribute. Rust block comments
    nest, so their depth is counted rather than searched for a terminator.
    """
    out: list[str] = []
    i, n = 0, len(src)

    def blanked(seg: str) -> str:
        return "".join(ch if ch == "\n" else " " for ch in seg)

    while i < n:
        c = src[i]
        if c == "/" and src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(blanked(src[i:j]))
            i = j
            continue
        if c == "/" and src.startswith("/*", i):
            depth, j = 0, i
            while j < n:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                    if depth == 0:
                        break
                else:
                    j += 1
            out.append(blanked(src[i:j]))
            i = j
            continue
        if c == "r" and (mr := _RAW_STR_OPEN.match(src, i)):
            close = '"' + mr.group(1)
            j = src.find(close, mr.end())
            j = n if j < 0 else j + len(close)
            out.append(blanked(src[i:j]) if blank_strings else src[i:j])
            i = j
            continue
        if c == '"':
            j = i + 1
            while j < n:
                if src[j] == "\\":
                    j += 2
                    continue
                if src[j] == '"':
                    j += 1
                    break
                j += 1
            out.append(blanked(src[i:j]) if blank_strings else src[i:j])
            i = j
            continue
        if c == "'" and (mc := _CHAR_LIT.match(src, i)):
            out.append(blanked(mc.group(0)) if blank_strings else mc.group(0))
            i = mc.end()
            continue
        out.append(c)
        i += 1
    return "".join(out)


def submodule_sources(entry: Path, src: str, _seen: set[Path] | None = None) -> str:
    """Concatenate the sources of every `mod x;` the binary declares, recursively.

    Rust resolves `mod x;` from `tests/<stem>/x.rs` or `tests/<stem>/x/mod.rs` for an
    entry file `tests/<stem>.rs`, and relative to its own directory for a nested one.
    Both layouts are checked. Cycles are impossible in valid Rust but `_seen` guards
    the walk anyway, because this gate must not hang on malformed input.

    Inline `mod x { … }` blocks need no handling: their bodies are already in `src`.
    """
    seen = _seen if _seen is not None else set()
    parent = entry.parent
    stem_dir = parent / entry.stem
    out = []
    for name in MOD_DECL.findall(src):
        for cand in (stem_dir / f"{name}.rs", stem_dir / name / "mod.rs",
                     parent / f"{name}.rs", parent / name / "mod.rs"):
            if not cand.is_file() or cand in seen or cand == entry:
                continue
            seen.add(cand)
            sub = cand.read_text(encoding="utf-8", errors="replace")
            out.append(sub)
            out.append(submodule_sources(cand, sub, seen))
            break
    return "\n".join(out)


def discover_binaries(crate_dir: Path, crate: str, manifest: dict) -> list[TestBinary]:
    tests_dir = crate_dir / "tests"
    if not tests_dir.is_dir():
        return []
    declared = {
        t["name"]: set(t.get("required-features", []))
        for t in manifest.get("test", [])
        if "name" in t
    }
    binaries = []
    for f in sorted(tests_dir.glob("*.rs")):
        b = TestBinary(crate, f.stem, f)
        b.required_features = set(declared.get(f.stem, set()))
        src = f.read_text(encoding="utf-8", errors="replace")
        # A file-level `#![cfg(feature = "…")]` gates the binary exactly as
        # `required-features` does, but cargo cannot see it: it builds the target and
        # produces an empty one. Fold it in so `covers_binary` demands a leg that
        # actually enables the feature (#1082).
        cfg_required, cfg_forbidden = parse_file_level_cfg(src)
        b.required_features |= cfg_required
        b.forbidden_features |= cfg_forbidden
        # Count the binary's own tests BEFORE appending shared-harness sources:
        # a helper-only file with zero tests is not a suite.
        #
        # Counted over the code, not the comments: a module doc that explains the
        # suite self-skips "(no `#[ignore]`)" is prose, and counting it made a
        # single-test suite look entirely #[ignore]d — a false ORPHAN. Attributes
        # never legitimately live in a comment, so stripping them is lossless here.
        # Service detection below deliberately still scans the raw source: over-
        # detecting a service need is the fail-closed direction.
        code = scrub_source(src, blank_strings=True)
        own_tests = len(re.findall(r"#\[(?:tokio::)?test[\]\(]", code))
        # A binary's tests may live in submodules rather than in the entry file.
        # `crates/fraiseql-server/tests/security.rs` is fourteen lines of
        # `mod security { mod auth_bypass_detection_test; … }` and holds zero
        # `#[test]` attributes of its own — while the six files it aggregates hold
        # 100, including the JWT-validation and OIDC-provider suites. Counting only
        # the entry file scored it `n_tests == 0`, the `continue` below dropped the
        # binary from every coverage check, and the gate printed `OK … all covered`
        # over a suite no leg runs (#1029). Submodule sources are folded in first, so
        # `n_tests == 0` means what it says: nothing to execute.
        code += "\n" + scrub_source(submodule_sources(f, src), blank_strings=True)
        b.n_tests = len(re.findall(r"#\[(?:tokio::)?test[\]\(]", code))
        b.n_ignored = len(re.findall(r"#\[ignore\b", code))
        # Shared harness modules can hold the service getter for the binary.
        if re.search(r"^\s*(pub\s+)?mod common\b", src, re.M):
            for cf in sorted((tests_dir / "common").glob("**/*.rs")):
                src += cf.read_text(encoding="utf-8", errors="replace")
        # …and so can an aggregator's submodules. Service detection read only the
        # entry file, so an aggregator whose DB-touching tests live in submodules
        # scored `[plain]` and could be wired into a database-free leg, where the
        # `try_database_url()` guard turns each of them into a silent skip that reads
        # exactly like a pass (#1029).
        #
        # Folded in only when the entry file declares no tests of its own. A binary
        # with its own tests shows its service usage in its own file (plus `common/`),
        # whereas an aggregator has nowhere else to show it. Folding unconditionally
        # over-detects: `http_server_e2e_test` and `concurrent_load_test` declare
        # `mod test_helpers;`, whose `TestServerConfig::new()` reads `DATABASE_URL`
        # as an unused default — those suites drive a bound server over
        # `FRAISEQL_TEST_URL` and touch no database from the test container.
        if own_tests == 0:
            src += "\n" + submodule_sources(f, src)
        for group, spec in SERVICES.items():
            if spec["detect"].search(src):
                b.needs.add(group)
        if b.n_tests == 0:
            continue  # compiled-only helper file, nothing to execute
        binaries.append(b)
    return binaries


MOD_DECL = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*;", re.M)


class DeclGate(NamedTuple):
    """What a `mod` declaration's `#[cfg(…)]` attributes demand of a build."""

    required: frozenset[str]
    forbidden: frozenset[str]
    groups: tuple[frozenset[str], ...]


_CFG_TOKEN = re.compile(r'\s*(?:(?P<word>[A-Za-z_][A-Za-z0-9_]*)|(?P<str>"(?:\\.|[^"\\])*")|(?P<punct>[(),=]))')


def _parse_cfg(pred: str) -> tuple:
    """`pred` as a tree: ("feature", name), ("atom", text) or (op, [children]).

    `op` is `all`, `any` or `not`. Anything that is not a well-formed predicate is
    refused, since a guessed reading is how this gate would credit a leg with a suite.
    """
    tokens: list[tuple[str, str]] = []
    pos = 0
    while pos < len(pred):
        if pred[pos:].strip() == "":
            break
        m = _CFG_TOKEN.match(pred, pos)
        if not m:
            die(f"cannot read the cfg predicate `{pred}`")
        kind = m.lastgroup or ""
        tokens.append((kind, m.group(kind)))
        pos = m.end()

    def node(i: int) -> tuple[tuple, int]:
        if i >= len(tokens) or tokens[i][0] != "word":
            die(f"cannot read the cfg predicate `{pred}`")
        word = tokens[i][1]
        i += 1
        if i < len(tokens) and tokens[i][1] == "(":
            children: list[tuple] = []
            i += 1
            while i < len(tokens) and tokens[i][1] != ")":
                child, i = node(i)
                children.append(child)
                if i < len(tokens) and tokens[i][1] == ",":
                    i += 1
            if i >= len(tokens) or word not in ("all", "any", "not"):
                die(f"cannot read the cfg predicate `{pred}`")
            return (word, children), i + 1
        if i < len(tokens) and tokens[i][1] == "=":
            if i + 1 >= len(tokens) or tokens[i + 1][0] != "str":
                die(f"cannot read the cfg predicate `{pred}`")
            value = tokens[i + 1][1][1:-1]
            return (("feature", value) if word == "feature" else ("atom", f"{word}={value}")), i + 2
        return ("atom", word), i

    tree, end = node(0)
    if end != len(tokens):
        die(f"cannot read the cfg predicate `{pred}`")
    return tree


def _lower_decl_cfg(tree: tuple, pred: str) -> DeclGate:
    """A cfg tree as features that must be on, must be off, and one-of groups.

    A non-feature atom (`test`, `unix`, `target_os = "…"`) demands nothing, as it
    always has. Inside `any(…)`, `test` makes the whole group hold in every test
    build, and any other atom is dropped, which can only make the gate ask for more.
    A shape these three sets cannot express is refused rather than approximated.
    """
    kind, body = tree
    if kind == "feature":
        return DeclGate(frozenset([body]), frozenset(), ())
    if kind == "atom":
        return DeclGate(frozenset(), frozenset(), ())
    if kind == "all":
        req: set[str] = set()
        forb: set[str] = set()
        groups: list[frozenset[str]] = []
        for child in body:
            g = _lower_decl_cfg(child, pred)
            req |= g.required
            forb |= g.forbidden
            groups.extend(g.groups)
        return DeclGate(frozenset(req), frozenset(forb), tuple(groups))
    unmodelled = (
        f"a `mod` declaration gated by cfg({pred}) is not modelled by this gate; "
        "it would be silently mis-credited"
    )
    if kind == "not":
        if len(body) != 1 or body[0][0] not in ("feature", "atom"):
            die(unmodelled)
        if body[0][0] == "feature":
            return DeclGate(frozenset(), frozenset([body[0][1]]), ())
        return DeclGate(frozenset(), frozenset(), ())
    # any(…)
    if any(child[0] not in ("feature", "atom") for child in body):
        die(unmodelled)
    if ("atom", "test") in body:
        return DeclGate(frozenset(), frozenset(), ())
    members = frozenset(child[1] for child in body if child[0] == "feature")
    if not members:
        return DeclGate(frozenset(), frozenset(), ())
    if len(members) == 1:
        return DeclGate(members, frozenset(), ())
    return DeclGate(frozenset(), frozenset(), (members,))


def _gate_of_attributes(attributes: list[str]) -> DeclGate:
    """The conjunction of the `cfg(…)` attributes among `attributes` (each without `#[ ]`).

    Any other attribute, `cfg_attr` included, gates nothing.
    """
    required: set[str] = set()
    forbidden: set[str] = set()
    groups: list[frozenset[str]] = []
    for attr in attributes:
        cfg = re.fullmatch(r"cfg\s*\((?P<pred>.*)\)", " ".join(attr.split()))
        if cfg:
            pred = cfg.group("pred")
            g = _lower_decl_cfg(_parse_cfg(pred), pred)
            required |= g.required
            forbidden |= g.forbidden
            groups.extend(g.groups)
    return DeclGate(frozenset(required), frozenset(forbidden), tuple(groups))


def _requires_test(tree: tuple) -> bool:
    """Whether a cfg tree holds only in a test build: `test`, `all(test, …)`, `any(test)`."""
    kind, body = tree
    if kind == "atom":
        return body == "test"
    if kind == "all":
        return any(_requires_test(child) for child in body)
    if kind == "any":
        return bool(body) and all(_requires_test(child) for child in body)
    return False


def _attributes_require_test(attributes: list[str]) -> bool:
    """Whether one of the `cfg(…)` attributes among `attributes` holds only under test."""
    for attr in attributes:
        cfg = re.fullmatch(r"cfg\s*\((?P<pred>.*)\)", " ".join(attr.split()))
        if cfg and _requires_test(_parse_cfg(cfg.group("pred"))):
            return True
    return False


def _file_header_attributes(src: str) -> list[str]:
    """The leading inner `#![…]` attributes of a file, each without `#![ ]`.

    `#![cfg(all(test, feature = "transforms"))]` at the top of a `tests.rs` compiles the
    module to nothing without the feature, whatever its `mod` declaration says, so it is
    as much a part of the module's gate as the declaration's own `#[cfg(…)]`.
    """
    keep = scrub_source(src)
    structural = scrub_source(src, blank_strings=True)
    attributes: list[str] = []
    i = 0
    while True:
        while i < len(structural) and structural[i].isspace():
            i += 1
        if not structural.startswith("#![", i):
            break
        depth, k = 0, i + 2
        while k < len(structural):
            if structural[k] == "[":
                depth += 1
            elif structural[k] == "]":
                depth -= 1
                if depth == 0:
                    break
            k += 1
        attributes.append(keep[i + 3 : k])
        i = k + 1
    return attributes


def _attributes_above(keep: str, structural: str, decl_start: int) -> list[str]:
    """The outer `#[…]` attributes stacked directly above the item at `decl_start`.

    Each is read whole, however many lines it spans. Inner `#![…]` attributes above it
    belong to the file, not to the item.
    """
    attributes: list[str] = []
    i = decl_start
    while True:
        j = i
        while j > 0 and structural[j - 1].isspace():
            j -= 1
        if j == 0 or structural[j - 1] != "]":
            return attributes
        depth, k = 0, j - 1
        while k >= 0:
            if structural[k] == "]":
                depth += 1
            elif structural[k] == "[":
                depth -= 1
                if depth == 0:
                    break
            k -= 1
        if k <= 0 or structural[k - 1] != "#":
            return attributes
        attributes.append(keep[k + 1 : j - 1])
        i = k - 1


# An out-of-line `mod NAME;` declaration, at the start of its line.
_OUT_OF_LINE_MOD = re.compile(
    r"^[^\S\n]*(?:pub(?:\([^)]*\))?[^\S\n]+)?mod[^\S\n]+([A-Za-z0-9_]+)[^\S\n]*;", re.M
)


class ModuleSite(NamedTuple):
    """A lib module file reached from the crate root, with the gate its chain sets."""

    path: Path
    components: tuple[str, ...]
    required: frozenset[str]
    forbidden: frozenset[str]
    groups: tuple[frozenset[str], ...]
    # Every build that compiles it is a test build: a `cfg(test)` somewhere on the chain.
    test_only: bool


def lib_module_sites(src_root: Path) -> list[ModuleSite]:
    """Every module file the crate root reaches through `mod NAME;`, `#[path]` included.

    The module's gate is the conjunction of the `#[cfg(…)]` predicates on every `mod`
    declaration along the chain and the leading `#![cfg(…)]` of every file on it. Read
    as predicates: collecting every `feature = "…"` in sight and requiring them all read
    `any(a, b)` as needing both, `not(feature = "x")` as needing x, and a `cfg_attr` as a
    gate; and a walk by lines stopped inside a split attribute, which left its module
    reading as ungated. Discovery follows the declarations rather than file names, so a
    `#[path = "big_int_tests.rs"] mod tests;` is found where a search for `tests.rs` is not.
    """
    root = next((src_root / c for c in ("lib.rs", "main.rs") if (src_root / c).is_file()), None)
    if root is None:
        return []
    out: list[ModuleSite] = []
    seen: set[Path] = set()

    def walk(
        f: Path,
        components: tuple[str, ...],
        required: frozenset[str],
        forbidden: frozenset[str],
        groups: tuple[frozenset[str], ...],
        test_only: bool,
    ) -> None:
        if f in seen:
            return
        seen.add(f)
        raw = f.read_text(encoding="utf-8", errors="replace")
        header = _file_header_attributes(raw)
        h = _gate_of_attributes(header)
        required |= h.required
        forbidden |= h.forbidden
        groups += h.groups
        test_only = test_only or _attributes_require_test(header)
        out.append(ModuleSite(f, components, required, forbidden, groups, test_only))
        keep = scrub_source(raw)
        structural = scrub_source(raw, blank_strings=True)
        for m in _OUT_OF_LINE_MOD.finditer(structural):
            start = m.start() + (len(m.group(0)) - len(m.group(0).lstrip()))
            attributes = _attributes_above(keep, structural, start)
            path_attr = None
            for attr in attributes:
                pm = re.fullmatch(r'path\s*=\s*"([^"]+)"', " ".join(attr.split()))
                if pm:
                    path_attr = pm.group(1)
            child = _child_module_file(f, m.group(1), path_attr)
            if child is None:
                continue
            g = _gate_of_attributes(attributes)
            walk(
                child,
                (*components, m.group(1)),
                required | g.required,
                forbidden | g.forbidden,
                groups + g.groups,
                test_only or _attributes_require_test(attributes),
            )

    walk(root, (), frozenset(), frozenset(), (), False)
    return out


# A `#[cfg(…)]` attribute whose predicate mentions a feature, anywhere inside a
# lib test module. These gate individual test fns and inner blocks, which the module-chain
# scan above cannot see.
INNER_CFG = re.compile(r"#\[cfg\((?P<pred>[^\]]*feature\s*=[^\]]*)\)\]")
ANY_GROUP = re.compile(r"any\s*\((?P<body>[^()]*)\)")
NOT_ONE = re.compile(r'not\s*\(\s*feature\s*=\s*"([^"]+)"\s*\)')


# A `#[cfg(…)]` gating an inner `mod NAME {` names a real, filterable module path.
# Recording it matters in BOTH directions: a leg filtering on `routes::tests::render_tests`
# genuinely covers that module, and attributing its tests to the parent `routes::tests`
# instead would report an orphan that is covered — a false positive costs a real leg line.
INNER_MOD = re.compile(r"\A\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)")


def _attr_block_start(structural: str, cfg_start: int) -> int:
    """Walk back over the attributes stacked ABOVE a `#[cfg(…)]` at `cfg_start`."""
    i = cfg_start
    while True:
        j = i - 1
        while j >= 0 and structural[j].isspace():
            j -= 1
        if j < 0 or structural[j] != "]":
            return i
        depth = 0
        while j >= 0:
            if structural[j] == "]":
                depth += 1
            elif structural[j] == "[":
                depth -= 1
                if depth == 0:
                    break
            j -= 1
        if j <= 0 or structural[j - 1] != "#":
            return i
        i = j - 1


def _gated_item_span(structural: str, cfg_start: int, after_cfg: int) -> tuple[int, int]:
    """The span of the item a `#[cfg(…)]` gates, attributes included.

    Attributes stack in either order — `#[cfg] #[tokio::test] #[ignore] fn` and
    `#[tokio::test] #[cfg] fn` are both written here — so the span runs from the
    top of the contiguous attribute block to the end of the item. Taking only the
    item would drop the very attributes the caller counts: all four `redis-pkce`
    tests carry `#[tokio::test]` and `#[ignore]` between the cfg and the `fn`, and
    a span starting after them reported 0 tests and 0 ignored over 2 753 characters
    that hold four of each.

    The item runs either to its balanced `{…}` body (`mod`, `fn`, `impl`) or to the
    `;` ending a bodyless one (`use`, `const`). `structural` must be a
    string-blanked scrub: a `{` inside a literal would otherwise close the wrong
    brace.
    """
    i, n = after_cfg, len(structural)
    while True:
        while i < n and structural[i].isspace():
            i += 1
        if i < n and structural.startswith("#[", i):
            depth = 0
            while i < n:
                if structural[i] == "[":
                    depth += 1
                elif structural[i] == "]":
                    depth -= 1
                    if depth == 0:
                        i += 1
                        break
                i += 1
            continue
        break
    head = _attr_block_start(structural, cfg_start)
    j = i
    while j < n and structural[j] not in "{;":
        j += 1
    if j >= n:
        return head, n
    if structural[j] == ";":
        return head, j + 1
    depth = 0
    while j < n:
        if structural[j] == "{":
            depth += 1
        elif structural[j] == "}":
            depth -= 1
            if depth == 0:
                return head, j + 1
        j += 1
    return head, n


class InnerGate(NamedTuple):
    """One distinct `#[cfg(…feature…)]` requirement set found inside a lib test module."""

    submodule: str
    required: frozenset[str]
    forbidden: frozenset[str]
    groups: tuple[frozenset[str], ...]
    source: str  # gated source, string literals INTACT — service detection
    code: str  # the same span, string literals blanked — attribute counting
    # Per site, the tests that run its gated code, by path below the file's module:
    # the test fn it sits in, or the tests it holds. Empty for code no test runs.
    site_tests: tuple[tuple[str, ...], ...] = ()


_INLINE_MOD_AT = re.compile(r"(?<![A-Za-z0-9_])(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
_FN_AT = re.compile(r"(?<![A-Za-z0-9_])(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")


def _brace_end(structural: str, open_at: int) -> int:
    """The offset just past the `}` closing the `{` at `open_at`."""
    depth = 0
    for j in range(open_at, len(structural)):
        if structural[j] == "{":
            depth += 1
        elif structural[j] == "}":
            depth -= 1
            if depth == 0:
                return j + 1
    return len(structural)


def _inline_mod_spans(structural: str) -> list[tuple[str, int, int]]:
    """Each inline `mod NAME { … }` in a file: its name and its span, in source order."""
    return [
        (m.group(1), m.start(), _brace_end(structural, m.end() - 1))
        for m in _INLINE_MOD_AT.finditer(structural)
    ]


def _test_fn_spans(structural: str) -> list[tuple[str, int, int]]:
    """Each test fn in a file: its path below the file's module, and its span.

    The span runs from its test attribute to the end of its body; the path includes the
    inline `mod NAME { … }` blocks around it, as cargo names the test.
    """
    mods = _inline_mod_spans(structural)
    out: list[tuple[str, int, int]] = []
    for a in _TEST_ATTR.finditer(structural):
        f = _FN_AT.search(structural, a.end())
        if not f:
            continue
        body = structural.find("{", f.end())
        if body < 0:
            continue
        prefix = [name for name, start, end in mods if start < a.start() < end]
        out.append(("::".join([*prefix, f.group(1)]), a.start(), _brace_end(structural, body)))
    return out


def inner_gate_requirements(text: str) -> list[InnerGate]:
    """Distinct (submodule, required, forbidden, any-groups) gates inside one test module.

    A test fn behind `#[cfg(feature = "parquet")]` inside an UNGATED `mod tests` is
    invisible to the module-chain scan: the module always compiles, so the gate counted
    it covered while every test inside it was compiled out. #1179 is that shape — and
    inverted, since the leg does enable the feature while nothing compiled the
    `not(feature)` arms.

    `submodule` is the path of the inner `mod` the cfg gates, below the file's module and
    through any inline mods around it, or "" when it gates a fn or a block.

    The fifth element is the SOURCE the gate covers, concatenated over every site
    carrying that same requirement set. Without it the two axes `covers_binary`
    has cannot be asked of a virtual target: `fraiseql-auth/src/tests.rs` holds 345
    tests of which 9 are `#[ignore]`d, so whole-file counts say "not ignore-only"
    while all four tests behind `#[cfg(feature = "redis-pkce")]` are ignored and
    every one of them reads `REDIS_URL` (#1297).
    """
    out: dict[tuple, tuple] = {}
    bodies: dict[tuple, list[str]] = {}
    codes: dict[tuple, list[str]] = {}
    sites: dict[tuple, list[tuple[str, ...]]] = {}
    stripped = scrub_source(text)
    # The predicate is read from the string-KEEPING scrub — `feature = "x"` is a
    # string literal, so a blanked one carries no feature name at all — and the
    # item after it from the string-blanked one. Both scrubs are length-preserving,
    # so `m.end()` indexes either.
    structural = scrub_source(text, blank_strings=True)
    test_fns = _test_fn_spans(structural)
    inline_mods = _inline_mod_spans(structural)
    for m in INNER_CFG.finditer(stripped):
        pred = " ".join(m.group("pred").split())
        # `any(a, b)` is a disjunction: at least one. Lift the groups out first so their
        # members are not mistaken for hard requirements of the whole cfg.
        groups: list[frozenset[str]] = []
        for g in ANY_GROUP.finditer(pred):
            members = frozenset(re.findall(r'feature\s*=\s*"([^"]+)"', g.group("body")))
            if members:
                groups.append(members)
        rest = ANY_GROUP.sub("", pred)
        forbidden = frozenset(NOT_ONE.findall(rest))
        required = frozenset(re.findall(r'feature\s*=\s*"([^"]+)"', NOT_ONE.sub("", rest)))
        if not (required or forbidden or groups):
            continue
        # What does this attribute gate? Skip any further attributes stacked below it
        # (`#[cfg(...)]` then `#[test]` then `fn`), then look for `mod NAME`.
        tail = structural[m.end() :]
        while True:
            probe = tail.lstrip()
            if probe.startswith("#["):
                depth, i = 0, 0
                for i, ch in enumerate(probe):
                    if ch == "[":
                        depth += 1
                    elif ch == "]":
                        depth -= 1
                        if depth == 0:
                            break
                tail = probe[i + 1 :]
                continue
            break
        mod_match = INNER_MOD.match(tail)
        # A gated `mod` is named by its path below the file's module, the inline mods
        # around it included, as cargo names its tests: a filter on that path selects it.
        enclosing = [name for name, s0, e0 in inline_mods if s0 < m.start() < e0]
        submodule = "::".join([*enclosing, mod_match.group(1)]) if mod_match else ""
        key = (submodule, required, forbidden, tuple(sorted(groups, key=sorted)))
        start, end = _gated_item_span(structural, m.start(), m.end())
        bodies.setdefault(key, []).append(stripped[start:end])
        codes.setdefault(key, []).append(structural[start:end])
        # Code inside a test fn runs when that test does; a gated item holding tests runs
        # when they all do. A leg naming the test fn runs the gated code it holds.
        around = [path for path, s0, e0 in test_fns if s0 <= start and end <= e0]
        held = tuple(path for path, s0, e0 in test_fns if start <= s0 and e0 <= end)
        sites.setdefault(key, []).append((around[-1],) if around else held)
        out[key] = key
    return sorted(
        (
            InnerGate(
                k[0], k[1], k[2], k[3], "\n".join(bodies[k]), "\n".join(codes[k]), tuple(sites[k])
            )
            for k in out
        ),
        key=lambda g: (g.submodule, sorted(g.required), sorted(g.forbidden)),
    )


def _gate_label(required: frozenset[str], forbidden: frozenset[str], groups: tuple[frozenset[str], ...]) -> str:
    parts = sorted(required)
    parts += [f"!{f}" for f in sorted(forbidden)]
    parts += ["|".join(sorted(g)) for g in groups]
    return "[" + ",".join(parts) + "]"


def discover_lib_modules(crate_dir: Path, crate: str) -> list[LibTestModule]:
    """Feature-gated unit tests under src/ (the #981 class, and #1179's).

    A test module is a module file the crate root reaches (`lib_module_sites`) that is
    named `tests.rs`, or that only a test build compiles and that holds a test. Two
    kinds of target come out of one:

    1. The module itself, when its chain is gated. Its path is the chain of `mod`
       names that reaches it, and its gate the one `lib_module_sites` reads off that
       chain. An ungated module always compiles with the lib and needs no target of its
       own.
    2. One virtual target per distinct `#[cfg(…feature…)]` requirement set found
       INSIDE the file. These gate individual test fns, and they are invisible to
       (1) — an ungated module full of `#[cfg(feature = "x")]` tests was counted as
       covered while every test in it was compiled out.
    """
    src_root = crate_dir / "src"
    if not src_root.is_dir():
        return []
    out = []
    for site in lib_module_sites(src_root):
        tf = site.path
        text = tf.read_text(encoding="utf-8", errors="replace")
        # A test module is a `tests.rs`, or any file only a test build compiles that
        # holds a test: `#[path = "big_int_tests.rs"] mod tests;`, `mod parity_tests;`.
        if tf.name != "tests.rs" and not (
            site.test_only and _TEST_ATTR.search(scrub_source(text, blank_strings=True))
        ):
            continue
        module_path = "::".join(site.components)
        feats = set(site.required)
        chain_forbidden = set(site.forbidden)
        chain_groups = list(site.groups)
        if feats or chain_forbidden or chain_groups:
            whole = LibTestModule(
                crate,
                module_path,
                feats,
                tf,
                forbidden=frozenset(chain_forbidden),
                any_groups=tuple(chain_groups),
            )
            # The module target IS the whole file, so it is scored over the whole
            # file: every service any of its tests reaches, and its own counts.
            _score(whole, text, scrub_source(text, blank_strings=True))
            out.append(whole)
        else:
            # An ungated module always compiles with the lib, so every lib run is credited
            # with it, including one in a leg that binds no service. A test there that
            # reads one returns before it asserts anything; each such test is a target
            # of its own, which only a leg binding its services covers.
            for test, needs, ignored in service_fns(text):
                one = LibTestModule(crate, f"{module_path}::{test}", set(), tf)
                one.single_test = True
                one.needs = needs
                one.n_tests = 1
                one.n_ignored = int(ignored)
                out.append(one)
        for gate in inner_gate_requirements(text):
            path = f"{module_path}::{gate.submodule}" if gate.submodule else module_path
            mod = LibTestModule(
                crate,
                path,
                feats | set(gate.required),
                tf,
                forbidden=frozenset(chain_forbidden) | gate.forbidden,
                any_groups=tuple(chain_groups) + gate.groups,
                label=_gate_label(gate.required, gate.forbidden, gate.groups),
                site_tests=tuple(
                    tuple(f"{module_path}::{t}" for t in site) for site in gate.site_tests
                ),
            )
            # A virtual target is scored over the source its cfg gates, not over the
            # file. `fraiseql-auth/src/tests.rs` holds 345 tests of which 9 are
            # `#[ignore]`d — whole-file counts call it "not ignore-only" while all
            # four tests behind `#[cfg(feature = "redis-pkce")]` are ignored and
            # every one reads `REDIS_URL`. Scoring at file granularity would also
            # over-demand: it read `commands::tests::run_tests[run-server]` as
            # needing Postgres and Redis, which its own 23 tests do not touch.
            _score(mod, gate.source, gate.code)
            out.append(mod)
    return out


# A test setting a variable itself: `temp_env::with_var("X", …)`, `set_var("X", …)`.
_SETS_VAR = re.compile(r"(?:with_var|set_var)\(\s*\"([A-Za-z_][A-Za-z0-9_]*)\"")
_VAR_NAME = re.compile(r'"([A-Za-z_][A-Za-z0-9_]*)"')


def _fn_scopes(structural: str) -> list[tuple[str, tuple[str, ...], int, int]]:
    """Each fn with a body in a file: its name, the inline mods around it, its span."""
    mods = _inline_mod_spans(structural)
    out = []
    for f in _FN_AT.finditer(structural):
        body = structural.find("{", f.end())
        semi = structural.find(";", f.end())
        if body < 0 or 0 <= semi < body:
            continue
        scope = tuple(name for name, start, end in mods if start < f.start() < end)
        out.append((f.group(1), scope, f.start(), _brace_end(structural, body)))
    return out


def _reads(source: str, start: int, end: int) -> set[str]:
    """The services the code in `source[start:end]` reads itself.

    A variable the code sets itself (`temp_env::with_var` or `set_var` on that
    variable) before reading it is no read of a service: the code supplies the value.
    """
    seg = source[start:end]
    sets = {m.group(1): m.start() for m in _SETS_VAR.finditer(seg)}
    needs = set()
    for group, spec in SERVICES.items():
        for m in spec["detect"].finditer(seg):
            # The variable a match names, and whether it is the set itself or a read
            # after one: neither needs the service.
            named = _VAR_NAME.search(m.group(0))
            if named and named.group(1) in sets and sets[named.group(1)] <= m.start():
                continue
            needs.add(group)
            break
    return needs


def service_fns(text: str) -> list[tuple[str, set[str], bool]]:
    """Each test fn of a file that reads a service: its path, the services, `#[ignore]`.

    A test reads a service when its body does, or when a fn of the same file it calls
    does, followed through the fns those call. A call resolves as Rust resolves a name
    it does not import: to the fn of that name in the innermost inline mod around the
    caller that defines one, then in each mod around that. Two helpers of one name in
    two mods are two fns.
    """
    structural = scrub_source(text, blank_strings=True)
    source = scrub_source(text)
    fns = _fn_scopes(structural)
    defined: dict[tuple[tuple[str, ...], str], int] = {}
    for i, (name, scope, _, _) in enumerate(fns):
        defined.setdefault((scope, name), i)

    def resolve(name: str, scope: tuple[str, ...]) -> int | None:
        for depth in range(len(scope), -1, -1):
            hit = defined.get((scope[:depth], name))
            if hit is not None:
                return hit
        return None

    calls: list[set[int]] = []
    for name, scope, start, end in fns:
        body = structural[start:end]
        callees = set()
        for m in re.finditer(r"(?<![A-Za-z0-9_.])([A-Za-z_][A-Za-z0-9_]*)\s*(?:\(|::<)", body):
            if m.start() == body.find(name):
                continue
            hit = resolve(m.group(1), scope)
            if hit is not None:
                callees.add(hit)
        calls.append(callees)
    needs = [_reads(source, start, end) for _, _, start, end in fns]
    changed = True
    while changed:
        changed = False
        for i, callees in enumerate(calls):
            for j in callees:
                if j != i and not needs[j] <= needs[i]:
                    needs[i] |= needs[j]
                    changed = True
    by_start = {start: i for i, (_, _, start, _) in enumerate(fns)}
    out = []
    for path, attr_at, end in _test_fn_spans(structural):
        f = _FN_AT.search(structural, attr_at)
        i = by_start.get(f.start()) if f else None
        if i is None or not needs[i]:
            continue
        ignored = bool(re.search(r"#\[ignore\b", structural[attr_at:f.start()]))
        out.append((path, needs[i], ignored))
    return out


def _score(mod: LibTestModule, source: str, code: str) -> None:
    """Fill a module's service and `#[ignore]` axes from the source it owns.

    `source` keeps string literals (`var("REDIS_URL")` is the evidence); `code`
    blanks them, because a `#[ignore]d` written inside a message string is not an
    attribute — there is one on line 1347 of `fraiseql-auth/src/tests.rs`.
    """
    for group, spec in SERVICES.items():
        if spec["detect"].search(source):
            mod.needs.add(group)
    mod.n_tests = len(re.findall(r"#\[(?:tokio::)?test[\]\(]", code))
    mod.n_ignored = len(re.findall(r"#\[ignore\b", code))


# ── Test-name enumeration: what a `--lib`/`--test` filter can still match ─────
#
# A positional filter (`--lib inbound::`) narrows a run to the tests whose full
# name CONTAINS it — a substring match, not a prefix one. A filter matching
# nothing is not an error: cargo prints `running 0 tests` / `test result: ok. 0
# passed` and exits 0, so the leg stays green and the suite the line was added to
# run has stopped running. Thirty invocations in `.dagger/main.go` carry one, some
# naming a single test function 63 characters deep, and nothing checked that any
# still names something (#1300).
#
# The coverage scan cannot answer this. `covers_module` treats a filter matching no
# discovered module as "this invocation does not cover that module" — the right
# conservative answer for coverage, and the reason a BROKEN filter is
# indistinguishable there from one that was never meant to cover anything.

_MOD_PATH_ATTR = re.compile(r'#\[path\s*=\s*"([^"]+)"\]')
_INLINE_MOD = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
_FN_DECL = re.compile(r"(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
_TEST_ATTR = re.compile(r"#\[(?:tokio::)?test[\]\(]")


def _child_module_file(parent: Path, name: str, path_attr: str | None) -> Path | None:
    """Resolve `mod <name>;` declared in `parent` to the file that holds it.

    A `#[path = "…"]` is relative to the directory the DECLARING file sits in,
    which is not the same as the directory a plain `mod` would search: twenty
    modules in this tree use it (`#[path = "watch_tests.rs"] mod tests;` beside
    `watch.rs`), and resolving them the ordinary way would find nothing and read
    as a dead filter.
    """
    if path_attr is not None:
        cand = parent.parent / path_attr
        return cand if cand.is_file() else None
    base = parent.parent if parent.name in ("lib.rs", "mod.rs", "main.rs") else parent.parent / parent.stem
    for cand in (base / f"{name}.rs", base / name / "mod.rs"):
        if cand.is_file():
            return cand
    return None


def _walk_test_paths(entry: Path, prefix: str, out: list[str], seen: set[Path]) -> None:
    if entry in seen:
        return
    seen.add(entry)
    raw = entry.read_text(encoding="utf-8", errors="replace")
    src = scrub_source(raw, blank_strings=True)
    # `#[path = "…"]` is a string literal, so it survives only the string-KEEPING
    # scrub. Both are length-preserving, so one offset indexes either.
    text = scrub_source(raw)
    stack: list[tuple[int, str]] = []
    depth = i = 0
    n = len(src)
    pending_test = False
    while i < n:
        c = src[i]
        if c == "{":
            depth += 1
            i += 1
            continue
        if c == "}":
            depth -= 1
            while stack and stack[-1][0] > depth:
                stack.pop()
            i += 1
            continue
        # The two regexes below are tried at every offset, so gate them on the one
        # character that can begin them: `mod`/`pub` and `fn`/`async`. Without it
        # this scan costs the gate about seven seconds over the workspace.
        if c in "mp" and (m := _INLINE_MOD.match(src, i)):
            stack.append((depth + 1, m.group(1)))
            depth += 1
            i = m.end()
            continue
        if c == "#" and src.startswith("#[", i) and (m := _TEST_ATTR.match(src, i)):
            pending_test = True
            i = m.end()
            continue
        if c in "fa" and (m := _FN_DECL.match(src, i)):
            if pending_test:
                parts = ([prefix] if prefix else []) + [name for _, name in stack] + [m.group(1)]
                out.append("::".join(parts))
                pending_test = False
            i = m.end()
            continue
        i += 1
    # `mod x;` declarations, with their `#[path]` if they carry one
    for m in re.finditer(r"^[^\S\n]*(?:pub(?:\([^)]*\))?[^\S\n]+)?mod[^\S\n]+([A-Za-z0-9_]+)[^\S\n]*;", src, re.M):
        # Only the contiguous attribute block directly above the declaration
        # counts; a `#[path]` further up belongs to a different module.
        block = text[_attr_block_start(src, m.start()) : m.start()]
        attr = _MOD_PATH_ATTR.search(block)
        child = _child_module_file(entry, m.group(1), attr.group(1) if attr else None)
        if child:
            _walk_test_paths(child, "::".join(p for p in (prefix, m.group(1)) if p), out, seen)


def crate_test_names(crate_dir: Path) -> tuple[list[str], dict[str, list[str]]]:
    """Every lib test path, and every integration binary's test paths, by name."""
    lib: list[str] = []
    entry = crate_dir / "src" / "lib.rs"
    if entry.is_file():
        _walk_test_paths(entry, "", lib, set())
    bins: dict[str, list[str]] = {}
    tests_dir = crate_dir / "tests"
    if tests_dir.is_dir():
        for f in sorted(tests_dir.glob("*.rs")):
            names: list[str] = []
            _walk_test_paths(f, "", names, set())
            bins[f.stem] = names
    return lib, bins


# ── Phase B: discover what runs ───────────────────────────────────────────────


class Invocation:
    def __init__(self, leg: str, cmd: str):
        self.leg = leg
        self.cmd = cmd  # fully resolved command line
        self.crate: str | None = None
        self.workspace = False
        self.excludes: set[str] = set()
        self.lib_only = False
        self.doc_only = False
        self.tests: list[str] = []  # --test names ("*" = every binary)
        self.features: set[str] | object = set()
        self.no_default_features = False
        self.filters: list[str] = []  # positive test-name filters
        self.skips: list[str] = []  # --skip tokens
        self.ignored_mode = False  # `-- --ignored`: runs ONLY #[ignore]d tests
        self.include_ignored = False  # `-- --include-ignored`: runs both classes
        self.env: set[str] = set()  # leg-bound env vars (filled later)
        # GitHub Actions only: the `paths:` filter of the workflow's push/PR
        # triggers. A path-filtered workflow covers a suite only if editing that
        # suite triggers it — otherwise the suite can be broken and the workflow
        # that "runs" it never fires. `None` = no filter, i.e. every path.
        self.trigger_paths: list[str] | None = None

    def __repr__(self):
        return f"<{self.leg}: {self.cmd[:90]}>"


GO_FUNC = re.compile(r"^func \(m \*FraiseqlCi\) (\w+)\(", re.M)
GO_CONST = re.compile(r"^\t(\w+)\s*=\s*\"([^\"]*)\"", re.M)
GO_LOCAL_STR = re.compile(r"^\t+(\w+)\s*:=\s*(\"(?:[^\"\\]|\\.)*\"(?:\s*\+\s*[^\n]+)*)", re.M)
GO_SLICE = re.compile(r"(\w+)\s*:?=\s*\[\]string\{([^}]*)\}", re.S)
GO_RANGE = re.compile(r"for\s+_,\s*(\w+)\s*:=\s*range\s+(\w+)")


class Unresolvable(Exception):
    pass


MANIFEST_PATH = re.compile(r"(?:^|\s)--manifest-path(?:=|\s+)(\S+)")


def manifest_outside_workspace(cmd: str) -> str | None:
    """The `--manifest-path` of a line that tests a crate outside this workspace.

    `None` when the line has none, or names the root manifest. A path to a member's
    manifest selects this workspace through another door, and what that covers is
    not something this gate reads: it stops rather than guess.
    """
    m = MANIFEST_PATH.search(cmd)
    if not m:
        return None
    raw = m.group(1).strip("'\"")
    manifest = (REPO / raw).resolve()
    if manifest == (REPO / "Cargo.toml").resolve():
        return None
    with (REPO / "Cargo.toml").open("rb") as f:
        ws = tomllib.load(f).get("workspace", {})
    members = {
        d.resolve() for pat in ws.get("members", []) for d in REPO.glob(pat) if d.is_dir()
    }
    members -= {
        d.resolve() for pat in ws.get("exclude", []) for d in REPO.glob(pat) if d.is_dir()
    }
    if manifest.parent in members:
        die(
            f"`--manifest-path {raw}` names a workspace member's manifest — teach "
            "tools/check-suite-coverage.py what that line covers, or use `-p`"
        )
    return raw


def strip_go_comments(expr: str) -> str:
    """Remove `//` line comments, respecting string literals (postgres:// URLs)."""
    out = []
    in_str = False
    i = 0
    while i < len(expr):
        c = expr[i]
        if in_str:
            out.append(c)
            if c == "\\" and i + 1 < len(expr):
                out.append(expr[i + 1])
                i += 1
            elif c == '"':
                in_str = False
        elif c == '"':
            in_str = True
            out.append(c)
        elif c == "/" and expr[i : i + 2] == "//":
            while i < len(expr) and expr[i] != "\n":
                i += 1
            continue
        else:
            out.append(c)
        i += 1
    return "".join(out)


def resolve_go_expr(expr: str, names: dict[str, str], loops: dict[str, list[str]]) -> list[str]:
    """Concatenate a Go `+`-joined string expression; expand loop variables.

    Raises [`Unresolvable`] on an identifier that is neither a known string
    name nor a loop variable. For cargo-test expressions the caller turns that
    into a FATAL error — a silently dropped fragment would make the gate lie
    about what a leg runs.
    """
    expr = strip_go_comments(expr)
    variants: list[list[str]] = [[]]
    for part in re.finditer(r'"((?:[^"\\]|\\.)*)"|([A-Za-z_]\w*)', expr):
        lit, ident = part.group(1), part.group(2)
        if lit is not None:
            for v in variants:
                v.append(lit.replace('\\"', '"'))
        elif ident in names:
            for v in variants:
                v.append(names[ident])
        elif ident in loops:
            variants = [v + [elem] for v in variants for elem in loops[ident]]
        else:
            raise Unresolvable(f"unresolvable identifier {ident!r} in: {expr}")
    return ["".join(v) for v in variants]


def extract_invocations(main_go: str) -> tuple[list[Invocation], list[str]]:
    consts = dict(GO_CONST.findall(main_go))
    funcs = [(m.start(), m.group(1)) for m in GO_FUNC.finditer(main_go)]

    def func_at(pos: int) -> str:
        name = "<toplevel>"
        for start, fname in funcs:
            if start <= pos:
                name = fname
            else:
                break
        return name

    # Local string vars (e.g. `skip := "-- --skip …" + const`), resolved on top
    # of the consts; then loop-expanded []string slices (the wire-leg shape).
    names = dict(consts)
    for m in GO_LOCAL_STR.finditer(main_go):
        try:
            resolved = resolve_go_expr(m.group(2), names, {})
        except Unresolvable:
            continue  # a non-string or computed local — irrelevant unless a cargo expr uses it
        if len(resolved) == 1:
            names[m.group(1)] = resolved[0]
    slices = {
        m.group(1): [e.strip().strip('"') for e in m.group(2).replace("\n", " ").split(",") if e.strip()]
        for m in GO_SLICE.finditer(main_go)
    }
    loops = {}
    for m in GO_RANGE.finditer(main_go):
        if m.group(2) in slices:
            loops[m.group(1)] = slices[m.group(2)]

    invocations = []
    ledger: list[str] = []
    # A command expression starts at a literal containing `cargo test`/`cargo
    # nextest` and spans the whole Go `+`-concatenation (which may cross lines).
    for m in re.finditer(r'"cargo (?:test|nextest)[^"]*"', main_go):
        start = m.start()
        end = m.end()
        # Extend forward across `+`-concatenation; Go comments may sit between
        # the operator and the next term.
        rest = main_go[end:]
        offset = 0
        while True:
            cont = re.match(
                r'\s*\+(?:\s|//[^\n]*)*(?:"(?:[^"\\]|\\.)*"|[A-Za-z_]\w*)', rest[offset:]
            )
            if not cont:
                break
            offset += cont.end()
        expr = main_go[start : end + offset]
        try:
            cmds = resolve_go_expr(expr, names, loops)
        except Unresolvable as e:
            die(f"{e} — teach tools/check-suite-coverage.py about this .dagger/main.go shape")
        for cmd in cmds:
            cmd = cmd.strip()
            if not cmd.startswith("cargo "):
                continue
            # As a workflow step run in another directory: a crate outside this
            # workspace, tested through its own manifest, runs no binary this gate
            # counts, and its path is no test filter.
            outside = manifest_outside_workspace(cmd)
            if outside is not None:
                ledger.append(
                    f"{func_at(start)}: not counted — `--manifest-path {outside}` "
                    f"is outside this workspace: {cmd[:70]}"
                )
                continue
            # As in a workflow: the bench target's name is no test filter, and
            # the line runs no test binary this gate counts.
            if re.search(r"(?:^|\s)--bench(?:\s|=|$)", cmd):
                ledger.append(
                    f"{func_at(start)}: not counted — `--bench` selects a benchmark "
                    f"target, not a test binary: {cmd[:70]}"
                )
                continue
            invocations.append(Invocation(func_at(start), cmd))

    # Per-function env bindings.
    env_by_func: dict[str, set[str]] = {}
    for m in re.finditer(r'WithEnvVariable\("([A-Z0-9_]+)"', main_go):
        env_by_func.setdefault(func_at(m.start()), set()).add(m.group(1))
    # A leg binds what the methods it calls bind: integrationPostgres's services are
    # bound in withPostgresServices, which CoveragePostgres binds too.
    calls: dict[str, set[str]] = {}
    for m in re.finditer(r"\bm\.(\w+)\(", main_go):
        calls.setdefault(func_at(m.start()), set()).add(m.group(1))
    changed = True
    while changed:
        changed = False
        for caller, callees in calls.items():
            inherited = set().union(*(env_by_func.get(c, set()) for c in callees))
            if not inherited <= env_by_func.get(caller, set()):
                env_by_func.setdefault(caller, set()).update(inherited)
                changed = True
    for inv in invocations:
        inv.env = env_by_func.get(inv.leg, set())

    for inv in invocations:
        parse_cmd(inv)
    return invocations, ledger


def parse_cmd(inv: Invocation) -> None:
    # Split runner args from test-harness args (after a bare `--`).
    toks = inv.cmd.split()
    harness: list[str] = []
    if "--" in toks:
        i = toks.index("--")
        harness = toks[i + 1 :]
        toks = toks[:i]
    i = 0
    while i < len(toks):
        t = toks[i]
        if t in ("cargo", "test", "nextest", "run") and i <= 2:
            pass
        elif t in ("-p", "--package"):
            i += 1
            inv.crate = toks[i].strip("'\"")
        elif t == "--workspace":
            inv.workspace = True
        elif t == "--exclude":
            i += 1
            inv.excludes.add(toks[i])
        elif t == "--manifest-path":
            # Only the root manifest reaches here (see manifest_outside_workspace).
            i += 1
        elif t == "--lib":
            inv.lib_only = True
        elif t == "--doc":
            inv.doc_only = True
        elif t == "--test":
            i += 1
            inv.tests.append(toks[i].strip("'\""))
        elif t == "--all-features":
            inv.features = ALL_FEATURES
        elif t == "--no-default-features":
            inv.no_default_features = True
        elif t == "--features":
            i += 1
            feats = toks[i].strip("'\"")
            if inv.features is not ALL_FEATURES:
                assert isinstance(inv.features, set)
                inv.features.update(f.strip() for f in feats.split(",") if f.strip())
        elif not t.startswith("-"):
            # Positional TESTNAME filter (cargo accepts it before `--`).
            inv.filters.append(t.strip("'\""))
        i += 1
    # Harness args: --skip X pairs; bare tokens are positive filters.
    j = 0
    while j < len(harness):
        if harness[j] == "--skip":
            j += 1
            inv.skips.append(harness[j])
        elif harness[j] == "--ignored":
            inv.ignored_mode = True
        elif harness[j] == "--include-ignored":
            inv.include_ignored = True
        elif harness[j] in ("--test-threads",):
            j += 1
        elif harness[j].startswith("--"):
            pass
        else:
            inv.filters.append(harness[j])
        j += 1


# ── Phase B2: what runs in GitHub Actions ─────────────────────────────────────
#
# Four codegen consumer suites shell out to language toolchains and the network,
# so they cannot live in the offline Dagger legs and execute in a GitHub-hosted
# job instead (#1120). Carrying them as exemptions meant the gate took on faith
# the very thing it exists to check: an exemption is a claim, and deleting the
# `--test` flag from the workflow would have left all four compiling, #[ignore]d,
# exempt, and running nowhere.
#
# This side of the gate is held to a stricter standard than the Dagger side,
# because a workflow can *look* like coverage while providing none. Three ways,
# all present in this tree today:
#
#   1. `feature-flags.yml` and `bench.yml` are `workflow_dispatch:`-only — their
#      push/PR triggers were stripped in the Dagger migration and kept "as
#      porting spec". Their `cargo test` lines run on no push and no PR. Reading
#      them as coverage would invent it outright.
#   2. `rust-sdk.yml` (job-level `defaults.run.working-directory`) and
#      `rust-sdk-client.yml` (per-step `working-directory`) run under
#      `sdks/official/…`, which declares its own `[workspace]`. `cargo test
#      --all-features` there covers that workspace, not this one.
#   3. `bench.yml` runs `--bench`, which selects a benchmark target, not a test
#      binary.
#
# So every invocation is resolved in full — including `${{ matrix.* }}`, which
# must expand or raise — and only then filtered, with the reason recorded. The
# order matters: resolving first means an unparseable new shape is FATAL even in
# a workflow that would not have counted anyway, which is what keeps this from
# rotting the moment someone edits feature-flags.yml.

WORKFLOWS = REPO / ".github" / "workflows"

GHA_EXPR = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")


class YamlError(Exception):
    pass


def _yaml_scalar(text: str) -> str | bool | None:
    """A plain/quoted YAML scalar. No int/float coercion — nothing here needs it."""
    text = text.strip()
    if len(text) >= 2 and text[0] == text[-1] and text[0] in "\"'":
        body = text[1:-1]
        return body.replace("''", "'") if text[0] == "'" else body
    if text in ("true", "True", "yes", "on"):
        return True
    if text in ("false", "False", "no", "off"):
        return False
    if text in ("null", "~", ""):
        return None
    return text


def _yaml_key(text: str) -> str:
    """A mapping key: unquoted, but never value-coerced.

    `on:` is the whole reason this is separate from [`_yaml_scalar`]. Under YAML
    1.1 the plain scalar `on` is the boolean true, so a value-coercing key reader
    turns every workflow's trigger block into a key named `True` and the gate
    then reports that no workflow has an `on:` block — loudly, but about the
    wrong thing.
    """
    text = text.strip()
    if len(text) >= 2 and text[0] == text[-1] and text[0] in "\"'":
        body = text[1:-1]
        return body.replace("''", "'") if text[0] == "'" else body
    return text


def _strip_comment(line: str) -> str:
    """Drop a trailing `#` comment, respecting quotes. `#` mid-token is not one."""
    out, quote = [], None
    for i, c in enumerate(line):
        if quote:
            out.append(c)
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
            out.append(c)
        elif c == "#" and (i == 0 or line[i - 1] in " \t"):
            break
        else:
            out.append(c)
    return "".join(out).rstrip()


def _flow_item(text: str, where: str):
    """One entry of a flow collection — a scalar, never another collection.

    A nested `[…]`/`{…}` used to fall through to `_yaml_scalar` and come back as
    its own source text, so `push: {branches: ['**']}` parsed to the STRING
    `"['**']"`. Every caller then read that as "a branches key whose value is not
    a list", which is a plausible wrong answer and exactly what the docstring
    below says this parser refuses to produce. Nothing in `.github/workflows`
    writes flow style today; when something does, this says so (#1301).
    """
    text = text.strip()
    if text.startswith(("[", "{")):
        raise YamlError(
            f"nested flow collection in {where}: {text!r} — this parser resolves one "
            "level of flow only, and resolving it to a string would be a plausible "
            "wrong answer. Write the value in block style, or teach the parser."
        )
    return _yaml_scalar(text)


def _parse_flow(text: str):
    """`[a, b]` / `{a: b}`, one level of nesting. Raises on anything else."""
    text = text.strip()
    if text.startswith("[") and text.endswith("]"):
        inner = text[1:-1].strip()
        return [_flow_item(p, "a flow sequence") for p in _split_flow(inner)] if inner else []
    if text.startswith("{") and text.endswith("}"):
        inner = text[1:-1].strip()
        out = {}
        for part in _split_flow(inner):
            if ":" not in part:
                raise YamlError(f"flow mapping entry without ':': {part!r}")
            k, _, v = part.partition(":")
            key = _yaml_key(k)
            out[key] = _flow_item(v, f"the flow mapping key `{key}`")
        return out
    raise YamlError(f"not a flow collection: {text!r}")


def _split_flow(inner: str) -> list[str]:
    parts, buf, quote, depth = [], [], None, 0
    for c in inner:
        if quote:
            buf.append(c)
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
            buf.append(c)
        elif c in "[{":
            depth += 1
            buf.append(c)
        elif c in "]}":
            depth -= 1
            buf.append(c)
        elif c == "," and depth == 0:
            parts.append("".join(buf).strip())
            buf = []
        else:
            buf.append(c)
    if "".join(buf).strip():
        parts.append("".join(buf).strip())
    return parts


class _Lines:
    """Indentation-aware cursor over the significant lines of a YAML document."""

    def __init__(self, text: str):
        self.raw = text.expandtabs(8).split("\n")
        self.i = 0

    def peek(self) -> tuple[int, str] | None:
        while self.i < len(self.raw):
            line = self.raw[self.i]
            stripped = _strip_comment(line)
            if not stripped.strip():
                self.i += 1
                continue
            if stripped.strip() == "---":
                self.i += 1
                continue
            if stripped.lstrip().startswith("%"):
                raise YamlError("YAML directives are not supported")
            return len(stripped) - len(stripped.lstrip(" ")), stripped.strip()
        return None

    def next(self) -> tuple[int, str]:
        got = self.peek()
        if got is None:
            raise YamlError("unexpected end of document")
        self.i += 1
        return got

    def block_scalar(self, indent: int, style: str) -> str:
        """Read a `|` / `>` block, keeping raw (un-comment-stripped) text."""
        body: list[str] = []
        block_indent = None
        while self.i < len(self.raw):
            line = self.raw[self.i].expandtabs(8)
            if not line.strip():
                body.append("")
                self.i += 1
                continue
            cur = len(line) - len(line.lstrip(" "))
            if cur <= indent:
                break
            if block_indent is None:
                block_indent = cur
            body.append(line[block_indent:] if len(line) >= block_indent else line.lstrip(" "))
            self.i += 1
        while body and not body[-1].strip():
            body.pop()
        if style.startswith(">"):
            # Folded: a run of non-empty lines at the block indent joins with
            # spaces; a blank line is a newline. A MORE-INDENTED line keeps its
            # own line break on both sides — that is real YAML, not a special
            # case, and it is how a multi-line `if:` indents its parenthesised
            # arms (docker-build.yml). Folding those into the run would reshape a
            # `run:` script, so they are emitted verbatim instead.
            folded, run = [], []

            def _flush():
                if run:
                    folded.append(" ".join(run))
                    run.clear()

            for line in body:
                if not line.strip():
                    _flush()
                    folded.append("")
                elif line.startswith(" "):
                    _flush()
                    folded.append(line.rstrip())
                else:
                    run.append(line.strip())
            _flush()
            text = "\n".join(folded)
        else:
            text = "\n".join(body)
        if style.endswith("-"):
            return text
        return text + "\n" if text else text


def _parse_block(lines: _Lines, indent: int):
    """Parse the block at `indent`: a mapping, or a sequence of `-` entries."""
    got = lines.peek()
    if got is None or got[0] < indent:
        return None
    if got[1].startswith("- "):
        return _parse_seq(lines, indent)
    if got[1] == "-":
        return _parse_seq(lines, indent)
    return _parse_map(lines, indent)


def _parse_seq(lines: _Lines, indent: int) -> list:
    out = []
    while True:
        got = lines.peek()
        if got is None or got[0] != indent or not (got[1] == "-" or got[1].startswith("- ")):
            return out
        lines.next()
        rest = got[1][1:].lstrip()
        if not rest:
            child = lines.peek()
            out.append(_parse_block(lines, child[0]) if child and child[0] > indent else None)
            continue
        # `- key: value` opens a mapping whose indent is where `key` starts.
        item_indent = indent + (len(got[1]) - len(got[1][1:].lstrip()))
        if _looks_like_mapping(rest):
            lines.raw[lines.i - 1] = " " * item_indent + rest
            lines.i -= 1
            out.append(_parse_map(lines, item_indent))
        else:
            out.append(_scalar_or_flow(rest))


def _looks_like_mapping(text: str) -> bool:
    if text.startswith(("[", "{")):
        return False
    key, sep, _ = _split_key(text)
    return bool(sep) and bool(key)


def _split_key(text: str) -> tuple[str, str, str]:
    """Split `key: value` outside quotes. Returns (key, ':' or '', value)."""
    quote = None
    for i, c in enumerate(text):
        if quote:
            if c == quote:
                quote = None
        elif c in "\"'":
            quote = c
        elif c == ":" and (i + 1 == len(text) or text[i + 1] in " \t"):
            return text[:i].strip(), ":", text[i + 1 :].strip()
    return text, "", ""


def _scalar_or_flow(text: str):
    if text.startswith(("[", "{")):
        return _parse_flow(text)
    return _yaml_scalar(text)


def _parse_map(lines: _Lines, indent: int) -> dict:
    out: dict = {}
    while True:
        got = lines.peek()
        if got is None or got[0] != indent:
            return out
        if got[1].startswith("- "):
            return out
        lines.next()
        key, sep, value = _split_key(got[1])
        if not sep:
            raise YamlError(f"expected `key: value`, got {got[1]!r}")
        key = _yaml_key(key)
        if value.startswith(("|", ">")) and (len(value) == 1 or value[1] in "-+ "):
            out[key] = lines.block_scalar(indent, value.split()[0])
        elif value:
            out[key] = _scalar_or_flow(value)
        else:
            child = lines.peek()
            out[key] = _parse_block(lines, child[0]) if child and child[0] > indent else None
    return out


def parse_yaml(text: str):
    """The GitHub-Actions subset of YAML, stdlib-only, strict.

    Deliberately NOT a general parser: anchors, multi-document streams, complex
    keys and nested flow collections raise rather than resolve to something
    plausible. It also leaves `on:` a string key — the YAML 1.1 boolean coercion
    that turns `on` into `True` is precisely the kind of quiet reshaping this
    gate cannot afford.
    """
    lines = _Lines(text)
    first = lines.peek()
    if first is None:
        return {}
    return _parse_block(lines, first[0])


def gha_path_match(pattern: str, path: str) -> bool:
    """GitHub's push/pull_request `paths:` filter glob.

    `**` crosses directory separators, `*` and `?` do not, and a pattern with no
    wildcard matches that path or anything beneath it.
    """
    rx, i = [], 0
    while i < len(pattern):
        c = pattern[i]
        if pattern.startswith("**", i):
            rx.append(".*")
            i += 2
        elif c == "*":
            rx.append("[^/]*")
            i += 1
        elif c == "?":
            rx.append("[^/]")
            i += 1
        else:
            rx.append(re.escape(c))
            i += 1
    return re.fullmatch("".join(rx), path) is not None


class WorkflowUnresolvable(Exception):
    pass


_DYNAMIC_MATRIX = re.compile(r"\$\{\{.*\}\}", re.S)


def _is_dynamic_matrix(job: dict) -> bool:
    """`strategy.matrix: ${{ fromJSON(...) }}` — computed at run time, not enumerable.

    `sdk-suites.yml` (#1467) builds its matrix from the push's diff. Such a job's
    contexts cannot be listed offline, so it can never be a required context or a
    leg here: it is read with one empty combination, and `extract_leg_gating`
    refuses it if it runs anything this gate tracks.
    """
    matrix = (job.get("strategy") or {}).get("matrix")
    return isinstance(matrix, str) and bool(_DYNAMIC_MATRIX.fullmatch(matrix.strip()))


def _expand_matrix(matrix: dict) -> list[dict]:
    """`strategy.matrix` → the list of combinations, as GitHub computes it."""
    if not isinstance(matrix, dict):
        raise WorkflowUnresolvable(f"`strategy.matrix` is not a mapping: {matrix!r}")
    if "exclude" in matrix:
        raise WorkflowUnresolvable("`matrix.exclude` — teach the gate this shape")
    axes = {k: v for k, v in matrix.items() if k not in ("include", "exclude")}
    for name, values in axes.items():
        if not isinstance(values, list):
            raise WorkflowUnresolvable(f"matrix axis {name!r} is not a list: {values!r}")
    # With no axes the base is EMPTY, not `[{}]`: an include-only matrix (the
    # `feature-flags.yml` shape) expands to exactly its include entries. Seeding
    # `[{}]` instead leaves a phantom variable-less combination in the product,
    # and every `${{ matrix.* }}` in the job is then unresolvable against it.
    combos: list[dict] = [{}] if axes else []
    for name, values in axes.items():
        combos = [{**c, name: v} for c in combos for v in values]
    include = matrix.get("include") or []
    if not isinstance(include, list):
        raise WorkflowUnresolvable(f"`matrix.include` is not a list: {include!r}")
    for entry in include:
        if not isinstance(entry, dict):
            raise WorkflowUnresolvable(f"`matrix.include` entry is not a mapping: {entry!r}")
        overlap = {k: v for k, v in entry.items() if k in axes}
        extended = False
        for c in combos:
            if overlap and all(c.get(k) == v for k, v in overlap.items()):
                c.update(entry)
                extended = True
        if not extended:
            combos.append(dict(entry))
    # No `strategy.matrix` at all: one run, no variables.
    return combos or [{}]


def _resolve_expressions(cmd: str, combo: dict, where: str) -> str:
    """Substitute `${{ matrix.x }}`; raise on anything else the gate cannot know."""

    def sub(m: re.Match) -> str:
        expr = m.group(1)
        key = expr[len("matrix.") :] if expr.startswith("matrix.") else None
        if key is not None and key in combo:
            return str(combo[key])
        raise WorkflowUnresolvable(f"{where}: cannot resolve `${{{{ {expr} }}}}`")

    return GHA_EXPR.sub(sub, cmd)


def _cargo_commands(script: str) -> list[tuple[str, str]]:
    """Cargo test/nextest commands in a `run:` script, with the cwd in force.

    Returns `(relative-cwd, command)`. A `cd` earlier in the same script moves the
    cwd for what follows it — `cd /tmp/gen-rs && cargo check` is the shape that
    makes ignoring this unsafe.
    """
    script = re.sub(r"\\\n\s*", " ", script)
    # Drop heredoc bodies: their contents are data, not commands.
    script = re.sub(r"<<'?(\w+)'?\n.*?\n\s*\1\n", "\n", script, flags=re.S)
    out, cwd = [], "."
    for line in script.split("\n"):
        line = line.strip()
        if line.startswith("#"):
            continue
        for seg in re.split(r"&&|\|\||;|(?<!\|)\|(?!\|)", line):
            seg = seg.strip()
            if not seg:
                continue
            m = re.match(r"cd\s+(\S+)$", seg)
            if m:
                target = m.group(1).strip("\"'")
                cwd = target if target.startswith("/") else (f"{cwd}/{target}" if cwd != "." else target)
                continue
            if re.match(r"cargo\s+(?:\+\S+\s+)?(?:test|nextest)\b", seg):
                out.append((cwd, seg))
    return out


def _auto_triggers(doc: dict) -> dict | None:
    """The push/pull_request trigger config, or None when the workflow is manual.

    `on: [push]` and `on: push` normalise to a filterless trigger; a
    `workflow_dispatch:`-only workflow returns None and covers nothing.
    """
    on = doc.get("on")
    if on is None:
        raise WorkflowUnresolvable("workflow has no `on:` block")
    if isinstance(on, str):
        on = {on: None}
    elif isinstance(on, list):
        on = {str(k): None for k in on}
    if not isinstance(on, dict):
        raise WorkflowUnresolvable(f"unreadable `on:` block: {on!r}")
    autos = {k: v for k, v in on.items() if k in ("push", "pull_request")}
    return autos or None


def _trigger_paths(autos: dict) -> list[str] | None:
    """The union of the automatic triggers' `paths:`; None means "every path"."""
    union: list[str] = []
    for name, cfg in autos.items():
        cfg = cfg or {}
        if not isinstance(cfg, dict):
            raise WorkflowUnresolvable(f"unreadable `{name}:` trigger: {cfg!r}")
        if "paths-ignore" in cfg:
            raise WorkflowUnresolvable(f"`{name}.paths-ignore` — teach the gate this shape")
        paths = cfg.get("paths")
        if paths is None:
            return None
        if not isinstance(paths, list):
            raise WorkflowUnresolvable(f"`{name}.paths` is not a list: {paths!r}")
        union.extend(str(p) for p in paths)
    return union


def extract_workflow_invocations() -> tuple[list[Invocation], list[str]]:
    """Cargo test invocations in `.github/workflows/`, and why each was discounted.

    Every invocation is resolved before any of it is discarded, so a shape the
    parser cannot read is FATAL even in a workflow whose result would have been
    thrown away. Returns the counting invocations and a human-readable ledger of
    the rest.
    """
    counted: list[Invocation] = []
    ledger: list[str] = []
    if not WORKFLOWS.is_dir():
        return counted, ledger

    for wf in sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml")):
        text = wf.read_text(encoding="utf-8")
        if not re.search(r"cargo\s+(?:\+\S+\s+)?(?:test|nextest)\b", text):
            continue
        try:
            doc = parse_yaml(text)
        except YamlError as e:
            die(f"{wf.name}: {e} — teach tools/check-suite-coverage.py this YAML shape")
        if not isinstance(doc, dict) or not isinstance(doc.get("jobs"), dict):
            die(f"{wf.name}: no `jobs:` mapping — teach the gate this workflow shape")

        try:
            autos = _auto_triggers(doc)
            trigger_paths = _trigger_paths(autos) if autos else None
        except WorkflowUnresolvable as e:
            die(f"{wf.name}: {e}")

        for job_id, job in doc["jobs"].items():
            if not isinstance(job, dict):
                die(f"{wf.name}:{job_id}: unreadable job")
            leg = f"{wf.name}:{job_id}"
            defaults = ((job.get("defaults") or {}).get("run") or {}).get("working-directory")
            steps = job.get("steps") or []
            if not isinstance(steps, list):
                die(f"{leg}: `steps:` is not a list")
            try:
                combos = (
                    [{}]
                    if _is_dynamic_matrix(job)
                    else _expand_matrix((job.get("strategy") or {}).get("matrix") or {})
                )
            except WorkflowUnresolvable as e:
                die(f"{leg}: {e}")

            for step in steps:
                if not isinstance(step, dict) or not step.get("run"):
                    continue
                script = step["run"]
                if not isinstance(script, str):
                    die(f"{leg}: `run:` is not a string")
                step_dir = step.get("working-directory") or defaults or "."
                for combo in combos:
                    for cwd, raw in _cargo_commands(script):
                        try:
                            cmd = _resolve_expressions(raw, combo, leg)
                            base = _resolve_expressions(str(step_dir), combo, leg)
                        except WorkflowUnresolvable as e:
                            die(str(e))
                        # The step's working-directory and any `cd` inside the
                        # script compose; either alone is enough to leave the
                        # workspace this gate reasons about.
                        effective = cwd if cwd.startswith("/") else _join(base, cwd)
                        if effective not in (".", ""):
                            ledger.append(
                                f"{leg}: not counted — runs in `{effective}`, "
                                f"outside this workspace: {cmd[:70]}"
                            )
                            continue
                        if re.search(r"(?:^|\s)--bench(?:\s|=|$)", cmd):
                            ledger.append(
                                f"{leg}: not counted — `--bench` selects a benchmark "
                                f"target, not a test binary: {cmd[:70]}"
                            )
                            continue
                        if autos is None:
                            ledger.append(
                                f"{leg}: not counted — workflow_dispatch-only, so this "
                                f"runs on no push and no PR: {cmd[:70]}"
                            )
                            continue
                        inv = Invocation(leg, cmd)
                        inv.trigger_paths = trigger_paths
                        parse_cmd(inv)
                        counted.append(inv)
    return counted, ledger


def _join(base: str, rel: str) -> str:
    if rel in (".", ""):
        return base if base else "."
    if base in (".", ""):
        return rel
    return f"{base}/{rel}"


# ── Phase B3: which legs can FAIL A MERGE ─────────────────────────────────────
#
# Coverage and *gating* are different questions, and until #1289 this gate only
# asked the first one. Every `crates/*/tests/*_e2e_pg` suite was covered — by
# `Dagger — integration`, which ran on a push to `dev` and nowhere else. So a
# suite could be red for two weeks while every required check stayed green, which
# is what happened: `dev` merged red on two of them and no one learned.
#
# "A proof that cannot fail a merge is a proof that can rot." So the gate now
# resolves, for every leg, the CHECK CONTEXT it produces and whether that context
# can block a push to `dev`. Three facts have to line up, and each is read from
# the file that decides it rather than declared:
#
#   1. Which leg a workflow job runs. `.github/workflows/*.yml` calls
#      `dagger call <function>`; `dagger call test-integration --suite=X` fans out
#      through `TestIntegration`'s switch in `.dagger/main.go`, so the suite name
#      is resolved through that switch to the Go method whose `cargo test` lines
#      Phase B1 already attributed. A workflow job running `cargo test` directly
#      is its own leg, as in Phase B2.
#   2. The context name GitHub will report — the job's `name:` with the matrix
#      expanded, which is the string a ruleset names.
#   3. Whether the workflow even runs on the branch being merged. A
#      `branches: [dev]` trigger produces no check before the merge, and a
#      `paths:`-filtered one produces none on a push its filter misses — GitHub
#      reports those as "not run", not "passed", so requiring such a context would
#      block every unrelated push instead of gating anything. Both are refused
#      here rather than trusted, because listing one in required-checks.toml would
#      make this gate report a merge gate that does not exist.
#
# `tools/required-checks.toml` supplies the fourth fact — which contexts the
# ruleset requires — because a GitHub ruleset is not in the tree and no offline
# gate can read it. That file is a mirror, and `make lint-required-checks` is what
# proves the mirror is true.

REQUIRED_CHECKS = REPO / "tools" / "required-checks.toml"


def load_required_contexts() -> set[str]:
    if not REQUIRED_CHECKS.exists():
        die(f"tools/{REQUIRED_CHECKS.name} is missing — without it the gate cannot tell a leg that gates from one that merely runs")
    with open(REQUIRED_CHECKS, "rb") as f:
        data = tomllib.load(f)
    req = data.get("required")
    if not isinstance(req, list) or not all(isinstance(c, str) for c in req):
        die(f"tools/{REQUIRED_CHECKS.name}: `required` must be a list of context strings")
    # An EMPTY list is legal and is not an escape hatch: it declares that nothing
    # gates, so every covered suite becomes an UNGATED finding at once. The failure
    # mode of a disabling flag — quiet — is unavailable here, which is what makes it
    # safe to let the self-test fixtures express "this repo has no merge gate".
    return set(req)


def dagger_suite_dispatch(main_go: str) -> dict[str, str]:
    """`dagger call test-integration --suite=<name>` → the Go method it reaches.

    Read from the switch rather than mirrored, so adding a suite to `.dagger/main.go`
    and to the workflow matrix is all it takes for the gate to see it — and adding
    one to only the switch leaves the suite with no context, which the caller
    reports.
    """
    m = re.search(r"func \(m \*FraiseqlCi\) TestIntegration\(", main_go)
    if not m:
        # A module with no suite fan-out (the self-test fixtures, and any future
        # tree that calls its legs directly) is not an error. A workflow that then
        # calls `test-integration` is — the caller dies on the empty map rather
        # than silently attributing the suite to nothing.
        return {}
    rest = main_go[m.end() :]
    nxt = re.search(r"\nfunc \(", rest)
    body = rest[: nxt.start()] if nxt else rest
    out: dict[str, str] = {}
    for case in re.finditer(r'case ((?:"[^"]*"(?:,\s*)?)+):\s*\n\s*return m\.(\w+)\(', body):
        for lit in re.findall(r'"([^"]*)"', case.group(1)):
            out[lit] = case.group(2)
    if not out:
        die(".dagger/main.go: `TestIntegration`'s suite switch did not parse — teach the gate this shape")
    return out


def _dagger_fn(kebab: str) -> str:
    """`test-integration` → `TestIntegration`, the way the Dagger CLI resolves it."""
    return "".join(p[:1].upper() + p[1:] for p in kebab.split("-"))


# The tail is taken to the end of the command, not flag-by-flag: `--suite=${{
# matrix.suite }}` contains spaces before it is resolved, so a `\S+` capture stops
# mid-expression and the suite name is lost.
DAGGER_CALL = re.compile(
    r"(?:^|\s|&&|;)dagger\s+call\s+([a-z][a-z0-9-]*)([^\n;&|]*)", re.MULTILINE
)


# ── GitHub's push ref-filter rule — the single implementation ────────────────
#
# Three gates ask a question about a workflow's `push:` trigger, and each wrote
# its own answer without reference to the others (#1301):
#
#   check-sdk-workflow-coverage.py   #1119  is this SDK gated on a branch push
#                                           at ALL?
#   check-workflow-job-reachability.py #1206 does a branch world exist, and with
#                                           which patterns?
#   check-suite-coverage.py          #1289  can this context be REQUIRED — does
#                                           EVERY working branch produce a run?
#
# Those three questions are genuinely different, and they stay different: the
# policies live in the two methods below and in reachability's own pattern
# handling. What all three share is the subtle half — which ref KINDS a `push:`
# block leaves defined — and every copy of that half was wrong at some point:
#
#   * #1119's copy regexed `^\s*branches:` and `^\s*tags:` out of raw text, so
#     `branches-ignore:`/`tags-ignore:` matched neither key. A `branches-ignore`
#     push read as "no branch key", and a `tags-ignore` push read as "no tag
#     key" — inverting the verdict in both directions.
#   * #1289's copy read a missing `branches:` as "no restriction", which made
#     sixteen tag-only publish contexts look branch-reaching (fixed in #1298).
#
# GitHub's actual rule, from the workflow-syntax docs: `branches`/`branches-ignore`
# define the BRANCH half of the ref filter and `tags`/`tags-ignore` the TAG half,
# and *defining only one half leaves the other undefined, so the workflow does not
# run for events affecting the undefined ref kind*. Defining neither leaves both
# open.
#
# The rule is stated once, here. A fourth gate that needs it imports this module
# the way check-workflow-job-reachability.py already imports `parse_yaml`;
# `tools/check-trigger-rule-copies.sh` refuses a second copy.

_BRANCH_KEYS = ("branches", "branches-ignore")
_TAG_KEYS = ("tags", "tags-ignore")


class PushRefFilter(NamedTuple):
    """What a `push:` block does to the branch half of its ref filter.

    `branch_patterns` is the `branches:` allow-list when one is present, and
    `None` when the branch half carries no allow-list — either because no ref
    key is present at all, or because only `branches-ignore` is.
    """

    branch_half_defined: bool
    tag_half_defined: bool
    branch_patterns: tuple[str, ...] | None

    def reaches_no_branch(self) -> bool:
        """True when no push to any branch can ever start this workflow.

        The tags-only case: the tag half is defined, the branch half is not, so
        GitHub leaves branches undefined and the workflow runs on tag pushes
        only. `release.yml` demonstrates it in this repository, with 30 of its
        last 30 runs on a `v*` tag and none on a branch.
        """
        return self.tag_half_defined and not self.branch_half_defined

    def reaches_no_tag(self) -> bool:
        """True when no tag push can ever start this workflow — the mirror case.

        With `branches` present and `tags` absent, GitHub leaves the tag half
        undefined and a tag push matches no ref pattern at all.
        `check-sdk-publication-claims.py` needs this side to decide whether a
        publish job actually runs on the tag `tools/release.sh` creates.
        """
        return self.branch_half_defined and not self.tag_half_defined

    def reaches_any_branch(self) -> bool:
        """Could a push to SOME branch start this workflow? (#1119's question.)

        Deliberately weaker than `reaches_every_branch`: an SDK watched by
        `branches: ['feature/**']` is gated on the branches a contributor would
        plausibly use, which is what that gate is asking. A fixed list naming
        concrete branches still fails — that is the `branches: [dev, main]`
        post-merge-only case #1119 exists to catch.
        """
        if self.reaches_no_branch():
            return False
        if self.branch_patterns is None:
            return True
        return any(
            p in ("*", "**") or p.endswith("**") for p in self.branch_patterns
        )

    def reaches_every_branch(self) -> bool:
        """Would a push to ANY working branch start this workflow? (#1289's.)

        The bar a required check has to clear: GitHub reports a check that did
        not run as "not run", never as "passed", so requiring a context whose
        workflow skips some branch blocks every push from that branch forever.
        Only a catch-all allow-list qualifies.

        `branches-ignore` is treated as qualifying, as it has been since #1289:
        an exclusion list naming `gh-pages` still leaves every working branch
        reachable. A `branches-ignore` that named a working branch would defeat
        this, and no workflow here has one.
        """
        if self.reaches_no_branch():
            return False
        if self.branch_patterns is None:
            return True
        return any(p in ("*", "**") for p in self.branch_patterns)


def push_ref_filter(cfg: dict | None) -> PushRefFilter:
    """Read a workflow's `push:` mapping into the rule above.

    `cfg` is the parsed value of `on.push` — `None` for a bare `push:` with no
    filters, which leaves both halves open.
    """
    cfg = cfg or {}
    if not isinstance(cfg, dict):
        raise WorkflowUnresolvable(f"unreadable `push:` trigger: {cfg!r}")

    pats: tuple[str, ...] | None = None
    if "branches" in cfg:
        raw = cfg["branches"]
        if not isinstance(raw, list):
            raise WorkflowUnresolvable(f"`push.branches` is not a list: {raw!r}")
        pats = tuple(str(p) for p in raw)

    return PushRefFilter(
        branch_half_defined=any(k in cfg for k in _BRANCH_KEYS),
        tag_half_defined=any(k in cfg for k in _TAG_KEYS),
        branch_patterns=pats,
    )


def _push_reaches_working_branches(autos: dict) -> bool:
    """Would a push to an ordinary feature branch start this workflow?

    This gate's own policy over the shared rule: a required check has to produce
    a run on the branch being merged, so `branches: [dev]` fails (#1289) and a
    tags-only trigger fails (#1298).
    """
    if "push" not in autos:
        return False
    return push_ref_filter(autos["push"]).reaches_every_branch()


class LegGate:
    """One leg's answer to "can a failure here stop a merge?"."""

    __slots__ = ("leg", "contexts", "gating_contexts")

    def __init__(self, leg: str):
        self.leg = leg
        self.contexts: set[str] = set()
        self.gating_contexts: set[str] = set()


def extract_leg_gating(
    main_go: str, required: set[str], known_legs: set[str]
) -> tuple[dict[str, LegGate], list[str], dict[str, str]]:
    """Map every leg to the check contexts that carry it, and score each as gating.

    `known_legs` is the set of legs Phase B1/B2 found `cargo test` lines in; a
    `dagger call` naming anything else (image boots, the feature matrix) runs no
    suite and is not a leg for this purpose. It is still resolved first, and a call
    naming a function `.dagger/main.go` does not define is FATAL — a typo there
    would otherwise read as "that leg runs no tests".

    Returns the map, a list of findings about the *declaration* itself (a required
    context no job produces, or one whose workflow can never report it), and the
    contexts that COULD carry a required check — every job name produced by a
    workflow that runs on a push to any working branch and is not `paths:`
    filtered. main() asks the complementary question of that last set: which of
    them is required by nothing (#1299).
    """
    dispatch = dagger_suite_dispatch(main_go)
    # Every `.dagger/*.go`, not just main.go: the module is one Go package, so
    # `dagger call feature-matrix` resolves to feature-combos.go. main.go is still
    # the only file carrying `cargo test` lines, which is why Phase B1 reads it
    # alone — but a call site may name a function defined in any of them.
    defined = {
        name
        for src in sorted(DAGGER_MAIN.parent.glob("*.go"))
        for name in re.findall(
            r"func \(m \*FraiseqlCi\) (\w+)\(", src.read_text(encoding="utf-8")
        )
    }
    legs: dict[str, LegGate] = {}
    findings: list[str] = []
    # Required contexts whose workflow cannot report before a merge. Kept per
    # CONTEXT rather than per leg (see below): a context produced by a workflow
    # that runs no test suite belongs to no leg, and used to escape the check.
    ungateable: list[str] = []
    produced: dict[str, str] = {}  # context -> "<workflow>:<job>"
    # The subset of `produced` a ruleset could actually require. A context from a
    # `workflow_dispatch:`-only, `branches: [dev]` or `paths:`-filtered workflow
    # has no remedy, so asking why it is not required would be asking for a reason
    # nobody can give.
    gateable: dict[str, str] = {}

    def leg_for(name: str) -> LegGate:
        return legs.setdefault(name, LegGate(name))

    if not WORKFLOWS.is_dir():
        die(".github/workflows is missing — the gate cannot resolve any check context")

    for wf in sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml")):
        # EVERY workflow, not only the ones running suites. The context names are
        # what `required-checks.toml` is diffed against, and a context declared
        # there but produced by a workflow this loop skipped would read as STALE —
        # a false failure whose only fix is deleting a real merge gate from the
        # mirror. All 45 parse today; one that does not is a shape to teach the
        # gate, on the same footing as Phase B2's.
        text = wf.read_text(encoding="utf-8")
        try:
            doc = parse_yaml(text)
        except YamlError as e:
            die(f"{wf.name}: {e} — teach tools/check-suite-coverage.py this YAML shape")
        if not isinstance(doc, dict) or not isinstance(doc.get("jobs"), dict):
            continue  # Phase B2 already dies on a cargo-running workflow with no jobs.
        try:
            autos = _auto_triggers(doc)
            branch_ok = _push_reaches_working_branches(autos) if autos else False
            path_filtered = bool(autos) and _trigger_paths(autos) is not None
        except WorkflowUnresolvable as e:
            die(f"{wf.name}: {e}")
        # Could a job in this workflow carry a required check at all? If not, its
        # job names and flags need not resolve: `feature-flags.yml` is
        # `workflow_dispatch:`-only and names a job
        # `${{ matrix.features || 'no-default-features' }}`, an expression form
        # nothing here has to model. Resolution stays FATAL for a workflow that
        # *could* gate, where an unreadable name means the gate cannot tell whether
        # a required context was produced — and that is the direction that lies.
        could_gate = bool(autos) and branch_ok and not path_filtered

        for job_id, job in doc["jobs"].items():
            if not isinstance(job, dict):
                continue
            steps = job.get("steps") or []
            if not isinstance(steps, list):
                continue
            if _is_dynamic_matrix(job):
                # No enumerable contexts, so it cannot gate; it must not run a leg
                # either, or that leg's coverage would rest on contexts nobody can name.
                where = f"{wf.name}:{job_id}"
                for step in steps:
                    script = step.get("run") if isinstance(step, dict) else None
                    if not isinstance(script, str):
                        continue
                    if (_cargo_commands(script) and where in known_legs) or DAGGER_CALL.search(
                        re.sub(r"\\\n\s*", " ", script)
                    ):
                        die(
                            f"{where}: a job with a run-time matrix cannot run a leg — its "
                            "contexts cannot be enumerated, so nothing could require them"
                        )
                continue
            try:
                combos = _expand_matrix((job.get("strategy") or {}).get("matrix") or {})
            except WorkflowUnresolvable as e:
                die(f"{wf.name}:{job_id}: {e}")

            for combo in combos:
                where = f"{wf.name}:{job_id}"
                try:
                    context = _resolve_expressions(str(job.get("name") or job_id), combo, where)
                except WorkflowUnresolvable as e:
                    if could_gate:
                        die(str(e))
                    context = f"{job_id} (unresolved name; workflow cannot gate)"
                produced[context] = where
                if could_gate:
                    gateable[context] = where

                # Which legs does this job run? A direct `cargo test` makes the job
                # its own leg (Phase B2's naming); a `dagger call` names one in
                # .dagger/main.go.
                names: set[str] = set()
                for step in steps:
                    if not isinstance(step, dict) or not step.get("run"):
                        continue
                    script = step["run"]
                    if not isinstance(script, str):
                        continue
                    if _cargo_commands(script) and where in known_legs:
                        names.add(where)
                    joined = re.sub(r"\\\n\s*", " ", script)
                    for call in DAGGER_CALL.finditer(joined):
                        fn = _dagger_fn(call.group(1))
                        if fn not in defined:
                            die(
                                f"{where}: `dagger call {call.group(1)}` names no "
                                f"`func (m *FraiseqlCi) {fn}` in .dagger/main.go"
                            )
                        if fn != "TestIntegration":
                            if fn in known_legs:
                                names.add(fn)
                            continue
                        # Only the suite fan-out needs its flags resolved; every other
                        # call's arguments are irrelevant here, and `${{ github.* }}`
                        # in an image leg must not be a fatal parse.
                        try:
                            flags = _resolve_expressions(call.group(2), combo, where)
                        except WorkflowUnresolvable as e:
                            if could_gate:
                                die(str(e))
                            continue
                        suite = re.search(r"--suite=(\S+)", flags)
                        key = suite.group(1) if suite else ""
                        if key not in dispatch:
                            die(
                                f"{where}: `--suite={key}` is not a case in "
                                f".dagger/main.go's TestIntegration switch"
                                + ("" if dispatch else " (which does not exist)")
                            )
                        if dispatch[key] in known_legs:
                            names.add(dispatch[key])

                # Whether a required context can EVER report is a property of the
                # workflow, not of the legs it happens to run. This used to live
                # inside the `for name in names:` loop below, where `names` is
                # populated only from `cargo` commands and `dagger call`s naming a
                # known *test* leg — so a required context produced by a workflow
                # that runs no tests was never checked at all. `feature matrix`
                # (#1296) is the first such context, and listing it with the old
                # `branches: [dev]` trigger passed this gate silently: exactly the
                # "requiring one would block every unrelated push forever" case
                # `tools/required-checks.toml` says is enforced here.
                if context in required:
                    if not branch_ok:
                        ungateable.append(
                            f"`{context}` is required but its workflow ({wf.name}) does not run "
                            f"on a push to a working branch, so it reports nothing before a merge"
                        )
                    elif path_filtered:
                        ungateable.append(
                            f"`{context}` is required but {wf.name} is `paths:`-filtered, so a "
                            f"push it does not match reports nothing and blocks forever"
                        )

                for name in names:
                    lg = leg_for(name)
                    lg.contexts.add(context)
                    if context in required and branch_ok and not path_filtered:
                        lg.gating_contexts.add(context)

    for context in sorted(required):
        if context not in produced:
            findings.append(
                f"STALE REQUIRED CONTEXT `{context}`: tools/required-checks.toml names it, but no "
                f"workflow job produces a check by that name — the ruleset is gating on nothing"
            )
    for blocker in ungateable:
        findings.append(f"UNGATEABLE REQUIRED CONTEXT {blocker}")
    return legs, sorted(set(findings)), gateable


# ── Phase C: coverage ─────────────────────────────────────────────────────────


def features_enabled(
    inv: Invocation, crate: str, wanted: set[str], forbidden: set[str] = frozenset()
) -> bool:
    if inv.features is ALL_FEATURES:
        # `--all-features` enables everything the crate defines, so a `not(feature = …)`
        # arm compiles to nothing. The suite builds and runs zero tests — covered by
        # nobody (#1082). A wanted feature the crate does not define stays off (#2619).
        return not forbidden and wanted <= DEFINED_FEATURES.get(crate, set())
    assert isinstance(inv.features, set)
    enabled = expand_features(crate, inv.features, with_defaults=not inv.no_default_features)
    return wanted <= enabled and not (forbidden & enabled)


def any_groups_satisfied(
    inv: Invocation, crate: str, groups: tuple[frozenset[str], ...]
) -> bool:
    """Every `any(feature = a, feature = b)` group needs at least one member on.

    Modelled rather than skipped: dropping a predicate the gate cannot read is how
    it would report coverage it never checked.
    """
    if inv.features is ALL_FEATURES:
        defined = DEFINED_FEATURES.get(crate, set())
        return all(bool(g & defined) for g in groups)
    assert isinstance(inv.features, set)
    enabled = expand_features(crate, inv.features, with_defaults=not inv.no_default_features)
    return all(bool(g & enabled) for g in groups)


def triggers_path(inv: Invocation, path: Path) -> bool:
    """Would editing `path` start the workflow this invocation runs in?

    A Dagger leg has no path filter and always answers yes. A path-filtered
    workflow that does not list the suite's own crate is not coverage: the suite
    could be broken in the same commit that fails to run it.
    """
    if inv.trigger_paths is None:
        return True
    rel = path.resolve().relative_to(REPO).as_posix()
    return any(gha_path_match(p, rel) for p in inv.trigger_paths)


def covers_binary(inv: Invocation, b: TestBinary) -> bool:
    if inv.lib_only or inv.doc_only:
        return False
    if not triggers_path(inv, b.path):
        return False
    if inv.crate is not None and inv.crate != b.crate:
        return False
    if inv.workspace and b.crate in inv.excludes:
        return False
    if inv.crate is None and not inv.workspace:
        return False
    if inv.tests and "*" not in inv.tests and b.name not in inv.tests:
        return False
    # A positional TESTNAME filter is passed to every selected binary, and cargo cannot
    # tell the gate which names it will match. `covers_module` has always applied
    # `filters`; `covers_binary` did not, so `cargo test -p fraiseql-storage --features
    # aws-s3 backend::s3` was read as running EVERY binary in the crate, when in fact
    # each one prints "running 0 tests" (#1056, #1093). The safe reading of a filtered
    # run is that it covers only what it names with `--test`, and nothing by crate.
    #
    # `inv.skips` deliberately does NOT disqualify: `--skip` removes matching tests and
    # leaves the rest running, so a binary stays covered unless every one of its tests
    # matches — which the gate cannot know, and which is false for every `--skip` in
    # the tree today (they name lib-module paths like `migrations::tests`, which cannot
    # match an integration binary's free functions).
    if not inv.tests and inv.filters:
        return False
    if not features_enabled(inv, b.crate, b.required_features, b.forbidden_features):
        return False
    # `-- --ignored` runs ONLY #[ignore]d tests; a plain run skips them;
    # `--include-ignored` runs both.
    if not inv.include_ignored:
        if inv.ignored_mode and b.n_ignored == 0:
            return False
        if not inv.ignored_mode and b.ignored_only:
            return False
    # A suite needing services counts as covered only by a leg binding them all.
    if not all(SERVICES[g]["satisfied_by"] & inv.env for g in b.needs):
        return False
    return True


def filters_select_module(filters: list[str], mod: LibTestModule) -> bool:
    """Whether a positional filter list runs every test of `mod`.

    A filter that prefixes the module's path runs all of it. A filter naming a test fn
    runs the gated code inside that fn, and nothing in its siblings: an inner gate is
    covered that way only when every one of its sites runs under some filter, and a site
    no test runs (a gated helper) never is.
    """
    if any(mod.module_path.startswith(f.rstrip(":")) for f in filters):
        return True
    if not mod.site_tests:
        return False
    return all(
        site and all(any(t.startswith(f.rstrip(":")) for f in filters) for t in site)
        for site in mod.site_tests
    )


def covers_module(inv: Invocation, mod: LibTestModule) -> bool:
    if inv.doc_only or inv.tests:
        return False
    if not triggers_path(inv, mod.path):
        return False
    if inv.crate is not None and inv.crate != mod.crate:
        return False
    if inv.workspace and mod.crate in inv.excludes:
        return False
    if inv.crate is None and not inv.workspace:
        return False
    if not features_enabled(inv, mod.crate, mod.features, mod.forbidden):
        return False
    if mod.any_groups and not any_groups_satisfied(inv, mod.crate, mod.any_groups):
        return False
    if inv.filters and not filters_select_module(inv.filters, mod):
        return False
    if any(mod.module_path.startswith(s.rstrip(":")) for s in inv.skips):
        return False
    # The two rules `covers_binary` has always applied, asked here too (#1297).
    # `-- --ignored` runs ONLY #[ignore]d tests; a plain run skips them;
    # `--include-ignored` runs both.
    if not inv.include_ignored:
        if inv.ignored_mode and mod.n_ignored == 0:
            return False
        if not inv.ignored_mode and mod.ignored_only:
            return False
    # A module needing services counts as covered only by a leg binding them all.
    if not all(SERVICES[g]["satisfied_by"] & inv.env for g in mod.needs):
        return False
    return True


def load_exemptions() -> dict[str, str]:
    return _load_exemption_table("exempt")


def load_unrequired_exemptions() -> dict[str, str]:
    """Check contexts allowed to run on every branch without being required.

    A third table, for the same reason `[[ungated]]` is not `[[exempt]]`: "this
    suite runs nowhere", "this suite runs where nothing can fail a merge" and
    "this CHECK runs and nothing requires it" are three different claims with
    three different remedies, and a shared table would let the cheapest one answer
    the others' question. The rows here name a check context, not a test target.
    """
    return _load_exemption_table("unrequired")


def load_ungated_exemptions() -> dict[str, str]:
    """Suites allowed to run only in a leg that cannot fail a merge.

    A separate table from `[[exempt]]` on purpose: those two say different things,
    and one row must never grant the other. "This suite runs nowhere" and "this
    suite runs somewhere that cannot block a merge" have different remedies, and a
    shared table would let the weaker claim silently answer the stronger question.
    """
    return _load_exemption_table("ungated")


def _load_exemption_table(table: str) -> dict[str, str]:
    if not EXEMPTIONS.exists():
        return {}
    with open(EXEMPTIONS, "rb") as f:
        data = tomllib.load(f)
    out = {}
    for row in data.get(table, []):
        if "target" not in row or "reason" not in row or not row["reason"].strip():
            die(f"[[{table}]] row without target/reason: {row}")
        # An `[[exempt]]` or `[[ungated]]` row is a gap the gate stops reporting, so it
        # names the issue that tracks it. `[[unrequired]]` rows are routing decisions.
        if table in ("exempt", "ungated") and not re.search(r"#\d+", row["reason"]):
            die(f"[[{table}]] {row['target']}: the reason names no issue (#N) tracking the gap")
        out[row["target"]] = row["reason"]
    return out


def unneeded_exemption(target: str, legs: list[str]) -> str:
    """The finding for an `[[exempt]]` row whose target a leg runs after all.

    A row says "no leg runs this"; once one does, the row is false, and keeping it
    also exempts the target from the merge-gating check it now owes.
    """
    return (
        f"UNNEEDED EXEMPTION {target}: run by {', '.join(sorted(set(legs)))} — "
        f"delete the [[exempt]] row"
    )


def main() -> int:
    main_go = DAGGER_MAIN.read_text(encoding="utf-8")
    dagger_invocations, dagger_ledger = extract_invocations(main_go)
    workflow_invocations, uncounted = extract_workflow_invocations()
    uncounted += dagger_ledger
    invocations = dagger_invocations + workflow_invocations
    exemptions = load_exemptions()
    ungated_exemptions = load_ungated_exemptions()
    unrequired_exemptions = load_unrequired_exemptions()
    required_contexts = load_required_contexts()
    leg_gating, gating_findings, gateable_contexts = extract_leg_gating(
        main_go, required_contexts, {inv.leg for inv in invocations}
    )
    gating_legs = {name for name, lg in leg_gating.items() if lg.gating_contexts}

    crates = sorted(p for p in (REPO / "crates").iterdir() if (p / "Cargo.toml").exists())
    binaries: list[TestBinary] = []
    modules: list[LibTestModule] = []
    crate_names = set()
    # Two passes: the feature graph of EVERY crate must exist before any coverage
    # question is asked, because a leg naming one feature enables the ones it implies.
    for cd in crates:
        manifest = parse_cargo_toml(cd)
        DEFINED_FEATURES[manifest["package"]["name"]] = defined_features(manifest)
        FEATURE_GRAPH[manifest["package"]["name"]] = {
            name: list(implies) if isinstance(implies, list) else []
            for name, implies in manifest.get("features", {}).items()
        }
    for cd in crates:
        manifest = parse_cargo_toml(cd)
        crate = manifest["package"]["name"]
        crate_names.add(crate)
        binaries.extend(discover_binaries(cd, crate, manifest))
        modules.extend(discover_lib_modules(cd, crate))

    failures: list[str] = list(gating_findings)
    used_exemptions: set[str] = set()
    used_unrequired: set[str] = set()

    # Direction E: does every check that CAN gate actually gate? (#1299)
    #
    # The mirror image of the STALE REQUIRED CONTEXT check above, and the question
    # nothing asked through four instances of the same family — #1257
    # (`Dagger — test`), #1289 (`Dagger — integration`), #1296 (`feature matrix`),
    # #1299 (`Changelog Completeness`, `Author → export → compile → observe`). Each
    # was a real check, running on every push, unable to stop anything, and each was
    # found by a person noticing rather than by a gate. `Changelog Completeness` is
    # the sharpest: it was revived in #1127 *because* 48 closed issues had gone
    # undocumented while it sat dispatch-only, and it was given back its trigger
    # without being given the ability to fail a merge.
    #
    # A context here is either required, or carries a row saying why it is not.
    for context in sorted(gateable_contexts):
        if context in required_contexts:
            continue
        if context in unrequired_exemptions:
            used_unrequired.add(context)
            continue
        failures.append(
            f"UNREQUIRED CONTEXT `{context}` ({gateable_contexts[context]}) runs on a push to "
            f"every working branch and no rule requires it, so a failure there cannot stop a "
            f"merge — add it to the ruleset tools/required-checks.toml names and to that file, "
            f"or add an "
            f"[[unrequired]] row saying why it must not gate"
        )
    used_ungated: set[str] = set()

    def check_gating(target_id: str, legs: list[str], what: str) -> None:
        """Direction D: is any covering leg one that can fail a merge? (#1289)"""
        gating = sorted({leg for leg in legs if leg in gating_legs})
        if gating:
            return
        if target_id in ungated_exemptions:
            used_ungated.add(target_id)
            return
        seen = ", ".join(sorted(set(legs)))
        failures.append(
            f"UNGATED {target_id}: {what} runs only in [{seen}], and no context those legs "
            f"produce is a required check — a red test there cannot stop a merge"
        )

    # Direction A+B: every binary covered by some invocation.
    for b in binaries:
        legs = [inv.leg for inv in invocations if covers_binary(inv, b)]
        if legs:
            if b.target_id in exemptions:
                failures.append(unneeded_exemption(b.target_id, legs))
            else:
                check_gating(b.target_id, legs, "binary")
            continue
        if b.target_id in exemptions:
            used_exemptions.add(b.target_id)
            continue
        if b.ignored_only and f"{b.target_id}" not in exemptions:
            failures.append(
                f"ORPHAN (all-#[ignore]) {b.target_id}: every test is #[ignore]d — "
                f"exempt it with a reason or wire an --ignored run"
            )
            continue
        why = []
        if b.required_features:
            why.append(f"required-features={sorted(b.required_features)}")
        if b.needs:
            why.append(f"needs={sorted(b.needs)}")
        near = [
            inv.leg
            for inv in invocations
            if covers_binary_ignoring_env(inv, b) and not covers_binary(inv, b)
        ]
        hint = f" (runs service-less in: {', '.join(sorted(set(near)))} — self-skip reads green)" if near else ""
        failures.append(f"ORPHAN {b.target_id}: no leg runs it [{'; '.join(why) or 'plain'}]{hint}")

    # Feature-gated lib test modules.
    for mod in modules:
        legs = [inv.leg for inv in invocations if covers_module(inv, mod)]
        if legs:
            if mod.target_id in exemptions:
                failures.append(unneeded_exemption(mod.target_id, legs))
            else:
                check_gating(mod.target_id, legs, "lib test module")
            continue
        if mod.target_id in exemptions:
            used_exemptions.add(mod.target_id)
            continue
        if mod.single_test:
            ran = "runs it with `--ignored`" if mod.ignored_only else "selects it"
            failures.append(
                f"ORPHAN {mod.target_id}: needs={sorted(mod.needs)} and no invocation in a "
                f"leg binding it {ran} — without the service it returns before it asserts "
                f"anything"
            )
            continue
        want = f"features={sorted(mod.features)}"
        if mod.forbidden:
            want += f", requires OFF={sorted(mod.forbidden)}"
        if mod.any_groups:
            want += ", any=" + str([sorted(g) for g in mod.any_groups])
        failures.append(
            f"ORPHAN {mod.target_id}: feature-gated ({want}) and "
            f"no lib invocation compiles it un-filtered — compiled out reads as passing"
        )

    # Direction F: every positional filter still names a test that exists (#1300).
    #
    # A filter narrowing a run is a substring match on the full test name, and one
    # matching nothing exits 0 over `running 0 tests`. Thirty invocations carry
    # one — several naming a single test function, the longest 63 characters of
    # path — so a rename, a module move or a typo silently retires whichever suite
    # the line was added to run. Two comments in this tree already name the hazard
    # and one records that a case was "verified — a plain run reads ok. 0 passed";
    # none of that is executable.
    #
    # `--skip` is deliberately NOT checked. A stale skip stops excluding something,
    # so the excluded test starts RUNNING: wrong, but loudly, and a leg that then
    # fails says so. A stale filter is the silent direction.
    names_by_crate: dict[str, tuple[list[str], dict[str, list[str]]]] = {}

    def test_names(crate: str) -> tuple[list[str], dict[str, list[str]]]:
        if crate not in names_by_crate:
            names_by_crate[crate] = crate_test_names(REPO / "crates" / crate)
        return names_by_crate[crate]

    filters_checked = 0
    for inv in invocations:
        if not inv.filters:
            continue
        pool: list[str] = []
        crate_list = [inv.crate] if inv.crate else sorted(crate_names - inv.excludes)
        for crate in crate_list:
            if crate not in crate_names:
                continue  # Direction C already reports a -p naming no crate
            lib, bins = test_names(crate)
            if inv.lib_only:
                pool += lib
            elif inv.tests:
                for t in inv.tests:
                    pool += [n for b, ns in bins.items() if t in ("*", b) for n in ns]
            else:
                pool += lib + [n for ns in bins.values() for n in ns]
        for f in inv.filters:
            filters_checked += 1
            if any(f in name for name in pool):
                continue
            failures.append(
                f"DEAD FILTER {inv.leg}: `{f}` matches no test in "
                f"{inv.crate or 'the workspace'} — cargo prints `running 0 tests` and "
                f"exits 0, so this line runs nothing and reads green. Correct the "
                f"filter or delete the line."
            )
    declared_filters = sum(len(inv.filters) for inv in invocations)
    if filters_checked != declared_filters:
        die(
            f"filter liveness checked {filters_checked} of {declared_filters} filters — "
            f"a scan that silently covers a subset is the failure it exists to catch"
        )

    # Direction C: every --test flag names an existing binary.
    known = {(b.crate, b.name) for b in binaries}
    for inv in invocations:
        for t in inv.tests:
            if t == "*":
                continue  # glob: every binary of the crate
            if inv.crate and (inv.crate, t) not in known:
                failures.append(
                    f"GHOST {inv.leg}: `--test {t}` in a {inv.crate} invocation, but "
                    f"crates/{inv.crate}/tests/{t}.rs does not exist"
                )
        if inv.crate and inv.crate not in crate_names and inv.crate != "fraiseql-ci":
            failures.append(f"GHOST {inv.leg}: `-p {inv.crate}` names a non-workspace crate")

    # Stale exemptions rot the ledger: fail when a target no longer exists.
    all_ids = {b.target_id for b in binaries} | {m.target_id for m in modules}
    for target in exemptions:
        if target not in all_ids:
            failures.append(f"STALE EXEMPTION {target}: no such target exists any more")
    for target in unrequired_exemptions:
        if target in required_contexts:
            failures.append(
                f"STALE [[unrequired]] EXEMPTION {target}: the ruleset requires this context "
                f"now — delete the row rather than leaving a granted exemption nothing needs"
            )
        elif target not in used_unrequired:
            failures.append(
                f"STALE [[unrequired]] EXEMPTION {target}: no workflow produces a check by that "
                f"name on a push to a working branch any more"
            )
    for target in ungated_exemptions:
        if target not in all_ids:
            failures.append(f"STALE [[ungated]] EXEMPTION {target}: no such target exists any more")
        elif target not in used_ungated and target not in exemptions:
            failures.append(
                f"STALE [[ungated]] EXEMPTION {target}: a required check now covers it — "
                f"delete the row rather than leaving a granted exemption nothing needs"
            )

    tests_needing = sum(mod.single_test for mod in modules)
    lib_targets = (
        f"{len(modules) - tests_needing} feature-gated lib modules, {tests_needing} "
        f"lib tests needing a service"
    )
    if failures:
        print(f"suite-coverage: FAIL — {len(failures)} finding(s):\n")
        for f in sorted(failures):
            print(f"  ✗ {f}")
        print(
            f"\n  {len(binaries)} binaries / {lib_targets} "
            f"checked against {len(invocations)} invocations "
            f"({len(dagger_invocations)} Dagger, {len(workflow_invocations)} workflow)."
        )
        if uncounted:
            print("\n  Invocations resolved but NOT counted as coverage:")
            for line in sorted(set(uncounted)):
                print(f"    · {line}")
        print("  Wire the suite into a leg in .dagger/main.go, or add an exemption with a")
        print("  reason to tools/suite-coverage-exemptions.toml.")
        print("  An UNGATED finding is different: the suite runs, but in a leg no required")
        print("  check carries. Put it in a gating leg (see tools/required-checks.toml) or")
        print("  add an [[ungated]] row saying why it cannot be one.")
        _print_gating_map(leg_gating, gating_legs)
        return 1

    print(
        f"suite-coverage: OK — {len(binaries)} binaries and {lib_targets} all covered ({len(dagger_invocations)} Dagger + "
        f"{len(workflow_invocations)} workflow invocations, "
        f"{len(used_exemptions)} exemptions in use); "
        f"{len(gating_legs)} of {len(leg_gating)} legs can fail a merge, "
        f"{len(used_ungated)} suites exempt from that; "
        f"{filters_checked} positional filters still match a live test."
    )
    _print_gating_map(leg_gating, gating_legs)
    # The discounted invocations are printed on success too: they are the
    # cases where a `cargo test` line exists and provides no coverage, which is
    # exactly what a reader skimming the workflows would otherwise miscount.
    for line in sorted(set(uncounted)):
        print(f"  · {line}")
    return 0


def _print_gating_map(leg_gating: dict[str, "LegGate"], gating_legs: set[str]) -> None:
    """Say which leg gates which context, rather than leaving it to be inferred.

    #1289 asks for exactly this: the relationship between "a test exists" and "a
    check can fail because of it" had to be read out of `.dagger/main.go` and a
    branch-protection page nobody could see from the tree.
    """
    print("\n  Legs, and the check context that carries each (✓ = required on dev):")
    for name in sorted(leg_gating):
        lg = leg_gating[name]
        for context in sorted(lg.contexts):
            mark = "✓" if context in lg.gating_contexts else " "
            print(f"    {mark} {name:26} → {context}")
    ungated = sorted(set(leg_gating) - gating_legs)
    if ungated:
        print(f"    · legs no required check carries: {', '.join(ungated)}")


def covers_binary_ignoring_env(inv: Invocation, b: TestBinary) -> bool:
    saved = b.needs
    try:
        b.needs = set()
        return covers_binary(inv, b)
    finally:
        b.needs = saved


if __name__ == "__main__":
    sys.exit(main())
