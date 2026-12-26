#!/usr/bin/env python3
"""Every `SYNC:` pair between a Dagger leg and its Makefile mirror builds the same thing.

A Dagger leg and the `make` target that mirrors it each say how the binaries under test
are built. When the two drift, the local run measures one build and CI another, and the
first sign is a disagreement nobody can reproduce. A `SYNC:` comment on each side names
the other, but a comment checks nothing. This gate reads both sides of each pair and
compares the `cargo build` commands they run, in order: profile, packages, binaries and
features, after the Go constants and the Makefile's `:=` variables are substituted.

What it compares
----------------
For each pair in PAIRS:

* the Go side is a function in `.dagger/` whose build script is a `strings.Join([]string{
  ...})` literal. Its `cargo build ...` lines are read, and so is the target-cache canary,
  `bash tools/ci-target-canary.sh -- build ...`, which is `cargo build ...` wrapped;
* the Makefile side is a target whose recipe lines are read the same way, with `@`
  stripped and `$(VAR)` replaced by the variable's `:=` value.

Each side must have at least one build command, and the two lists must be equal. What a
side does after the build (copying the binaries out, starting the oracle) is not
compared.

A step that runs a command rather than a build is a COMMAND_PAIRS entry: a Go string
constant and a Makefile `:=` variable hold the command. Their values must be equal, the
Dagger function's script must use the constant, and the Makefile target's recipe must use
`$(VAR)`, so neither side can go back to a copy of its own.

Every `SYNC: ` line (a colon then a space; the `SYNC:*` feature-list tags are another
mechanism) in `.dagger/*.go` and the Makefile must name something a pair in PAIRS
covers. So a new `SYNC:` comment fails here until its pair is added.

Overrides, for testing: SYNC_PAIRS_ROOT=<dir> (the repository root).
"""

from __future__ import annotations

import os
import re
import shlex
import sys
from pathlib import Path

ROOT = Path(os.environ.get("SYNC_PAIRS_ROOT") or Path(__file__).resolve().parent.parent)

# (name, go file, go function, Makefile target, the other names its SYNC lines use)
PAIRS = [
    (
        "graphql-js oracle",
        ".dagger/main.go",
        "smokeBinaries",
        "oracle-graphql-js-bins",
        [],
    ),
    (
        "transports oracle",
        ".dagger/oracle.go",
        "transportsOracleBinaries",
        "oracle-transports-server",
        ["transportsOracleFeatures", "ORACLE_TRANSPORTS_FEATURES"],
    ),
    (
        "concurrency oracle",
        ".dagger/oracle_concurrency.go",
        "concurrencyOracleBinaries",
        "oracle-concurrency-server",
        ["concurrencyOracleFeatures", "ORACLE_CONCURRENCY_FEATURES"],
    ),
]

# (name, go file, go constant, go function that runs it, Makefile variable, Makefile target)
COMMAND_PAIRS = [
    (
        "selection-tree oracle",
        ".dagger/oracle.go",
        "collectFieldsCheck",
        "GraphqlJsOracle",
        "COLLECT_FIELDS_CHECK",
        "oracle-collect-fields-check",
    ),
]

CANARY = "bash tools/ci-target-canary.sh -- build"


def build_argv(line: str) -> list[str] | None:
    """The `cargo build` argument list a shell line runs, or None if it runs none."""
    line = line.strip()
    if line.startswith(CANARY):
        line = "cargo build" + line[len(CANARY) :]
    if not line.startswith("cargo build"):
        return None
    return shlex.split(line)[2:]


def go_consts(src: str) -> dict[str, str]:
    return dict(re.findall(r'^const (\w+) = "([^"]*)"', src, re.M))


def go_script(path: Path, func: str) -> str:
    """The body of `func`'s `strings.Join([]string{...})` script literal."""
    src = path.read_text()
    m = re.search(r"^func \(m \*FraiseqlCi\) " + re.escape(func) + r"\(.*?^}", src, re.M | re.S)
    if not m:
        raise SystemExit(f"✗ {path}: no function {func}")
    j = re.search(r"strings\.Join\(\[\]string\{(.*?)\n\t\}", m.group(0), re.S)
    if not j:
        raise SystemExit(f"✗ {path}: {func} has no strings.Join script")
    return j.group(1)


def go_builds(path: Path, func: str, consts: dict[str, str]) -> list[list[str]]:
    out = []
    for raw in go_script(path, func).splitlines():
        raw = re.sub(r"\s*//.*$", "", raw).strip().rstrip(",")
        if not raw:
            continue
        # A script line is a concatenation of Go string literals and constant names.
        parts = re.findall(r'"((?:[^"\\]|\\.)*)"|(\w+)', raw)
        text = ""
        for lit, name in parts:
            if name:
                if name not in consts:
                    raise SystemExit(f"✗ {path}: {func} uses {name}, which is not a string constant")
                text += consts[name]
            else:
                text += bytes(lit, "utf-8").decode("unicode_escape")
        argv = build_argv(text)
        if argv is not None:
            out.append(argv)
    return out


def make_variables(src: str) -> dict[str, str]:
    return dict(re.findall(r"^([A-Z_][A-Z0-9_]*) :?= *(.*)$", src, re.M))


def make_recipe(src: str, target: str) -> str:
    m = re.search(r"^" + re.escape(target) + r":[^\n=]*\n((?:\t[^\n]*\n)*)", src, re.M)
    if not m:
        raise SystemExit(f"✗ Makefile: no target {target}")
    return m.group(1)


def make_builds(src: str, target: str) -> list[list[str]]:
    variables = make_variables(src)
    out = []
    for raw in make_recipe(src, target).splitlines():
        line = raw.strip().lstrip("@")
        line = re.sub(r"\$\(([A-Z_][A-Z0-9_]*)\)", lambda v: variables.get(v.group(1), v.group(0)), line)
        argv = build_argv(line)
        if argv is not None:
            out.append(argv)
    return out


def main() -> int:
    makefile = (ROOT / "Makefile").read_text()
    failed = 0
    for name, go_file, func, target, _ in PAIRS:
        path = ROOT / go_file
        go = go_builds(path, func, go_consts(path.read_text()))
        mk = make_builds(makefile, target)
        if not go or not mk:
            print(f"✗ {name}: no cargo build in {'the Dagger leg' if not go else 'the Makefile target'}")
            failed += 1
        elif go != mk:
            print(f"✗ {name}: {go_file} {func} and Makefile {target} build different things")
            print("    Dagger:   " + " | ".join(shlex.join(a) for a in go))
            print("    Makefile: " + " | ".join(shlex.join(a) for a in mk))
            failed += 1
        else:
            print(f"✓ {name}: {len(go)} build command(s) match")

    variables = make_variables(makefile)
    for name, go_file, const, func, var, target in COMMAND_PAIRS:
        path = ROOT / go_file
        consts = go_consts(path.read_text())
        problems = []
        if const not in consts:
            problems.append(f"{go_file} has no string constant {const}")
        if var not in variables:
            problems.append(f"the Makefile has no variable {var}")
        if not problems and consts[const] != variables[var].strip():
            problems.append(f"{go_file} {const} and Makefile {var} hold different commands")
        if not re.search(r"\b" + re.escape(const) + r"\b", go_script(path, func)):
            problems.append(f"{go_file} {func} does not run {const}")
        if "$(" + var + ")" not in make_recipe(makefile, target):
            problems.append(f"Makefile {target} does not run $({var})")
        if problems:
            for p in problems:
                print(f"✗ {name}: {p}")
            if const in consts and var in variables:
                print("    Dagger:   " + consts[const])
                print("    Makefile: " + variables[var].strip())
            failed += len(problems)
        else:
            print(f"✓ {name}: {func} and {target} run the same command")

    names = {n for p in PAIRS for n in (p[2], p[3], *p[4])}
    names |= {n for p in COMMAND_PAIRS for n in (p[2], p[4])}
    for f in [*sorted((ROOT / ".dagger").glob("*.go")), ROOT / "Makefile"]:
        for i, line in enumerate(f.read_text().splitlines(), 1):
            if "SYNC: " in line and not any(n in line for n in names):
                print(f"✗ {f.relative_to(ROOT)}:{i}: a SYNC: line no pair in {Path(__file__).name} covers")
                failed += 1

    if failed:
        print(f"\nFAIL: {failed} SYNC pair finding(s). Make both sides build the same, or add the pair to PAIRS.")
        return 1
    print("OK: every SYNC pair builds the same on both sides.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
