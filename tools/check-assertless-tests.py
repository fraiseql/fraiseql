#!/usr/bin/env python3
"""No new test asserts nothing: a ratchet over the tests that do, listed by position.

A test whose body checks nothing reads as green coverage and provides none. This gate
reads every `#[test]` / `#[<runtime>::test]` function under `crates/` and fails on one
that asserts nothing and is not listed in the baseline, `tools/assertless-tests-baseline.txt`.

A test asserts when, outside comments and string literals, its body holds any of:

* a macro whose name contains `assert` (`assert!`, `assert_eq!`, `prop_assert!`, ...),
  or `panic!` / `unreachable!`;
* `.unwrap(`, `.expect(`, `.unwrap_err(`, `.expect_err(`, or the `?` operator;
* a call to a helper that asserts: a function or macro defined in the same file or in
  shared test code (fraiseql-test-support, fraiseql-test-utils, a `tests/common` or
  `tests/helpers` directory) whose body asserts by these rules, directly or through
  another such helper.

A test carrying `#[should_panic]` asserts by its attribute, and so does one whose name
states that not panicking is the property: `*_constructs` (axum checks a router's path
syntax when it is built, so building it is the test), `*never_panics`,
`*does_not_panic`, `*no_panic`. `todo!()` and `unimplemented!()` are not assertions.

The baseline
------------
One line per assertion-free test: `<path>::<fn name>`, the path relative to the
repository root. The listing is positional: a test moved to another file, or renamed,
is a new entry. A test that is not listed fails; so does a listed line that no longer
names an assertion-free test (it now asserts, or is gone): delete that line, so the
ratchet only goes down. Lines starting with `#` are comments.

Exit codes: 0 = clean, 1 = findings, 2 = nothing to read.

Overrides, for testing: ASSERTLESS_ROOT=<dir> (the tree), ASSERTLESS_BASELINE=<file>.
"""

from __future__ import annotations

import os
import re
import sys
from collections import Counter
from pathlib import Path

ROOT = Path(os.environ.get("ASSERTLESS_ROOT") or Path(__file__).resolve().parent.parent)
BASELINE = Path(
    os.environ.get("ASSERTLESS_BASELINE")
    or ROOT / "tools/assertless-tests-baseline.txt"
)

TEST_ATTR = re.compile(r"#\[\s*(?:[A-Za-z_][A-Za-z0-9_]*::)*test\b[^\]]*\]")
FN_HEAD = re.compile(
    r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_]\w*)"
)
ANY_FN = re.compile(r"\bfn\s+([A-Za-z_]\w*)\s*(?:<[^{;]*?>)?\s*\(")
MACRO_DEF = re.compile(r"\bmacro_rules!\s*([A-Za-z_]\w*)\s*\{")
ASSERTS = re.compile(
    r"\b\w*assert\w*\s*!|\bpanic\s*!|\bunreachable\s*!"
    r"|\.\s*(?:unwrap|expect|unwrap_err|expect_err)\s*\("
    r"|\?\s*(?:[;.)\],}]|$)",
    re.MULTILINE,
)


def strip(source: str) -> str:
    """`source` with comments and string/char literals blanked, newlines kept."""
    out, i, n = [], 0, len(source)
    while i < n:
        c = source[i]
        if source.startswith("//", i):
            j = source.find("\n", i)
            j = n if j == -1 else j
            out.append(" " * (j - i))
            i = j
        elif source.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if source.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif source.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            out.append(re.sub(r"[^\n]", " ", source[i:j]))
            i = j
        elif (
            c == "r"
            and re.match(r'r#*"', source[i:])
            and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_"))
        ):
            hashes = len(re.match(r"r(#*)\"", source[i:]).group(1))
            end = source.find('"' + "#" * hashes, i + 2 + hashes)
            j = n if end == -1 else end + 1 + hashes
            out.append('""' + re.sub(r"[^\n]", " ", source[i + 2 : j]))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and source[j] != '"':
                j += 2 if source[j] == "\\" else 1
            j = min(j + 1, n)
            out.append('""' + re.sub(r"[^\n]", " ", source[i + 2 : j]))
            i = j
        elif c == "'" and re.match(r"'(?:\\.|[^\\'])'", source[i:]):
            m = re.match(r"'(?:\\.|[^\\'])'", source[i:])
            out.append("' '" + " " * (m.end() - 3))
            i += m.end()
        else:
            out.append(c)
            i += 1
    return "".join(out)


def block_after(text: str, start: int) -> tuple[int, int] | None:
    """The `{...}` block whose `{` is the first one at or after `start`."""
    open_at = text.find("{", start)
    if open_at == -1:
        return None
    semi = text.find(";", start, open_at)
    if semi != -1:
        return None
    depth, j = 0, open_at
    while j < len(text):
        if text[j] == "{":
            depth += 1
        elif text[j] == "}":
            depth -= 1
            if depth == 0:
                return open_at, j + 1
        j += 1
    return None


NOT_PANICKING = re.compile(r"(?:_constructs|never_panics|does_not_panic|no_panic)$")
SHARED = re.compile(
    r"^crates/(?:fraiseql-test-support|fraiseql-test-utils)/src/|/tests/(?:common|helpers)/"
)


def helper_bodies(text: str) -> dict[str, list[str]]:
    """Each function and macro defined in `text` (already stripped), with its bodies."""
    helpers: dict[str, list[str]] = {}
    for m in ANY_FN.finditer(text):
        span = block_after(text, m.end())
        if span:
            helpers.setdefault(m.group(1), []).append(text[span[0] : span[1]])
    for m in MACRO_DEF.finditer(text):
        span = block_after(text, m.end() - 1)
        if span:
            helpers.setdefault(m.group(1) + "!", []).append(text[span[0] : span[1]])
    return helpers


def calls_in(body: str) -> set[str]:
    calls = set(re.findall(r"\b([A-Za-z_]\w*)\s*(?:::<[^>]*>)?\s*\(", body))
    return calls | {name + "!" for name in re.findall(r"\b([A-Za-z_]\w*)\s*!", body)}


def asserting(helpers: dict[str, list[str]], known: set[str]) -> set[str]:
    """The helpers that assert, directly or through another, given `known` asserting names."""
    found = set(known)
    changed = True
    while changed:
        changed = False
        for name, bodies in helpers.items():
            if name not in found and any(
                ASSERTS.search(b) or calls_in(b) & found for b in bodies
            ):
                found.add(name)
                changed = True
    return found


def assertless_tests(source: str, shared: set[str] = frozenset()) -> list[str]:
    """Names of the test functions in `source` that assert nothing.

    `shared` names the asserting helpers of the shared test code.
    """
    text = strip(source)
    asserting_helpers = asserting(helper_bodies(text), set(shared))

    found = []
    for m in TEST_ATTR.finditer(text):
        rest = text[m.end() :]
        head = FN_HEAD.search(rest)
        if not head or not re.fullmatch(
            r"(?:\s*#\[[^\]]*\]\s*)*\s*", rest[: head.start()]
        ):
            continue
        attributes = text[m.start() : m.end() + head.start()]
        span = block_after(text, m.end() + head.end())
        if not span:
            continue
        body = text[span[0] : span[1]]
        name = head.group(1)
        if (
            "should_panic" in attributes
            or NOT_PANICKING.search(name)
            or ASSERTS.search(body)
        ):
            continue
        if calls_in(body) & asserting_helpers:
            continue
        found.append(name)
    return found


def shared_helpers(sources: list[Path]) -> set[str]:
    """The asserting helpers defined in shared test code."""
    pool: dict[str, list[str]] = {}
    for path in sources:
        if SHARED.search(path.relative_to(ROOT).as_posix()):
            for name, bodies in helper_bodies(
                strip(path.read_text(encoding="utf-8"))
            ).items():
                pool.setdefault(name, []).extend(bodies)
    return asserting(pool, set())


def current_entries() -> list[str] | None:
    sources = sorted(
        p for p in ROOT.glob("crates/**/*.rs") if "/target/" not in p.as_posix()
    )
    if not sources:
        return None
    shared = shared_helpers(sources)
    entries = []
    for path in sources:
        rel = path.relative_to(ROOT).as_posix()
        source = path.read_text(encoding="utf-8")
        if "test" not in source:
            continue
        entries.extend(f"{rel}::{name}" for name in assertless_tests(source, shared))
    return entries


def read_baseline() -> list[str] | None:
    if not BASELINE.is_file():
        return None
    lines = BASELINE.read_text(encoding="utf-8").splitlines()
    return [line.strip() for line in lines if line.strip() and not line.startswith("#")]


def main() -> int:
    current = current_entries()
    if current is None:
        print(f"✗ no source files under {ROOT}/crates: nothing was checked")
        return 2
    baseline = read_baseline()
    if baseline is None:
        print(f"✗ no baseline at {BASELINE}")
        return 2
    have, listed = Counter(current), Counter(baseline)
    added = sorted((have - listed).elements())
    stale = sorted((listed - have).elements())
    if added:
        print("✗ tests that assert nothing — write the assertion or delete the test:")
        print("\n".join(f"    {e}" for e in added))
    if stale:
        print(
            f"✗ baseline lines that no longer name an assertion-free test — delete them from {BASELINE.name}:"
        )
        print("\n".join(f"    {e}" for e in stale))
    if added or stale:
        return 1
    print(f"assertless tests: ok ({len(current)} listed, none added)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
