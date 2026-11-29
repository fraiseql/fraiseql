#!/usr/bin/env python3
"""A configuration default never reads the process environment.

A key a configuration file leaves out takes its type's built-in default. Where that
default reads an environment variable, parsing depends on the shell that runs it, and so
does every schema generated from the type: the schema states the environment's value as
the default. The environment applies in one explicit step instead (`with_env_overrides`).

Refused, in the non-test sources of `crates/*/src`:

- a function named in `#[serde(default = "…")]` whose body reads the environment;
- an `impl Default for T` whose body does, where `T` derives `Deserialize`.

"Reads the environment" is a call to `env::var`, `env::var_os`, `env::vars` or
`env::vars_os` (with or without `std::`), or a call to a function that reads it, followed
through the functions of every scanned file by name. Comments and string literals are not
code.

Exit 0 when no default reads the environment, 1 when one does (each finding names the
default, its line and the call chain), 2 when no default is read at all (a reader that
reads nothing passes nothing). `ENV_FREE_DEFAULTS_ROOT` points it at another tree
(tools/tests/env_free_defaults_test.sh).
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

REPO = Path(__file__).absolute().parent.parent
ROOT = Path(os.environ.get("ENV_FREE_DEFAULTS_ROOT") or REPO)

ENV_READ = re.compile(r"\b(?:std::)?env::(?:var|var_os|vars|vars_os)\s*\(")
FN_DEF = re.compile(r"\bfn\s+(\w+)\s*(?:<[^>{]*>)?\s*\(")
SERDE_DEFAULT = re.compile(r'#\[serde\([^\]]*?\bdefault\s*=\s*"([\w:]+)"')
DEFAULT_IMPL = re.compile(r"\bimpl\s+(?:<[^>]*>\s*)?Default\s+for\s+(\w+)")
DERIVE_DESERIALIZE = re.compile(r"#\[derive\([^\]]*\bDeserialize\b[^\]]*\)\]")
# The type an attribute applies to: the next `struct` or `enum` item after it.
NEXT_TYPE = re.compile(r"\b(?:struct|enum)\s+(\w+)")
# A call to a function: `name(`, `Self::name(` or `path::name(`. A method call
# (`.name(`) is not followed: its receiver's type is not known here.
CALL = re.compile(r"(?<![\w.])(?:\w+::)*(\w+)\s*\(")
# Names too common to follow: a type's `new` or `default` reading the environment is its
# own default's finding, not every caller's.
NOT_FOLLOWED = {
    "new",
    "default",
    "clone",
    "from",
    "into",
    "build",
    "parse",
    "get",
    "map",
    "ok",
}


def is_test_file(path: Path) -> bool:
    parts = path.parts
    return (
        "tests" in parts
        or path.name in {"tests.rs", "test.rs"}
        or path.name.endswith(("_tests.rs", "_test.rs"))
        or "test_support" in path.name
    )


TOKEN = re.compile(
    r"//[^\n]*"
    r"|/\*.*?\*/"
    r'|r(#*)".*?"\1'
    r'|b?"(?:\\.|[^"\\])*"'
    r"|'(?:\\u\{[0-9a-fA-F]+\}|\\.|[^\\'\n])'",
    re.DOTALL,
)


def blank_code(text: str) -> str:
    """The text with comments and string literals replaced by spaces, newlines kept."""
    return TOKEN.sub(lambda m: re.sub(r"[^\n]", " ", m.group(0)), text)


def body_at(code: str, start: int) -> tuple[int, int] | None:
    """The span of the brace block that opens at or after `start`, or None for `;`."""
    i = start
    while i < len(code) and code[i] not in "{;":
        i += 1
    if i >= len(code) or code[i] == ";":
        return None
    depth, j = 0, i
    while j < len(code):
        if code[j] == "{":
            depth += 1
        elif code[j] == "}":
            depth -= 1
            if depth == 0:
                return i, j + 1
        j += 1
    return i, len(code)


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def main() -> int:
    files = sorted(
        p
        for p in ROOT.glob("crates/*/src/**/*.rs")
        if not is_test_file(p.relative_to(ROOT))
    )
    fns: dict[str, list[tuple[Path, int, str]]] = {}
    sources: dict[Path, tuple[str, str]] = {}
    for path in files:
        text = path.read_text(encoding="utf-8")
        code = blank_code(text)
        sources[path] = (text, code)
        for m in FN_DEF.finditer(code):
            span = body_at(code, m.end())
            if span:
                fns.setdefault(m.group(1), []).append(
                    (path, line_of(text, m.start()), code[span[0] : span[1]])
                )

    # Which functions read the environment, and through which call: each function's
    # callees are read once, then followed to a fixed point.
    def callees(body: str) -> set[str]:
        return {c.group(1) for c in CALL.finditer(body)} - NOT_FOLLOWED

    calls = {
        name: set().union(*(callees(b) for _, _, b in defs))
        for name, defs in fns.items()
    }
    reads: dict[str, str] = {
        name: "env::var"
        for name, defs in fns.items()
        if any(ENV_READ.search(body) for _, _, body in defs)
    }
    changed = True
    while changed:
        changed = False
        for name, called in calls.items():
            if name in reads:
                continue
            hit = next((c for c in sorted(called) if c in reads and c != name), None)
            if hit:
                reads[name] = hit
                changed = True

    def chain(name: str) -> str:
        seen, out = set(), [name]
        while reads.get(out[-1]) not in (None, "env::var") and out[-1] not in seen:
            seen.add(out[-1])
            out.append(reads[out[-1]])
        return " → ".join([*out, "env::var"])

    deserialized = set()
    for _, code in sources.values():
        for m in DERIVE_DESERIALIZE.finditer(code):
            item = NEXT_TYPE.search(code, m.end())
            if item:
                deserialized.add(item.group(1))

    findings, defaults = [], 0
    for path, (text, code) in sources.items():
        rel = path.relative_to(ROOT)
        for m in SERDE_DEFAULT.finditer(text):
            defaults += 1
            name = m.group(1).split("::")[-1]
            if name in reads:
                findings.append(
                    f'{rel}:{line_of(text, m.start())}: `serde(default = "{m.group(1)}")` '
                    f"reads the environment ({chain(name)})"
                )
        for m in DEFAULT_IMPL.finditer(code):
            if m.group(1) not in deserialized:
                continue
            defaults += 1
            span = body_at(code, m.end())
            body = code[span[0] : span[1]] if span else ""
            via = None
            if ENV_READ.search(body):
                via = "env::var"
            else:
                for call in CALL.finditer(body):
                    callee = call.group(1)
                    if callee in reads and callee not in NOT_FOLLOWED:
                        via = chain(callee)
                        break
            if via:
                findings.append(
                    f"{rel}:{line_of(text, m.start())}: `impl Default for {m.group(1)}` "
                    f"reads the environment ({via})"
                )

    if defaults == 0:
        print(
            "FATAL: no `serde(default = …)` and no `Default` of a deserialized type read"
        )
        return 2
    if findings:
        for f in sorted(set(findings)):
            print(f)
        print(
            f"FAIL — {len(set(findings))} configuration default(s) read the environment; "
            "make the default a fixed value and apply the variable in `with_env_overrides`"
        )
        return 1
    print(f"OK — {defaults} configuration defaults, none reads the environment")
    return 0


if __name__ == "__main__":
    sys.exit(main())
