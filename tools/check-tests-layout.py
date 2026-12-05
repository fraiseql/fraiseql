#!/usr/bin/env python3
"""No test module is written inline in a source file: each lives in its own file.

A unit-test module is declared `#[cfg(test)] mod <name>;` and written in a sibling file
(`tests.rs`, or `<name>.rs` beside it), so a source file holds production code only. This
gate fails on every module written inline (`mod <name> {`) that only a test build
compiles, whatever its name and at any depth.

What counts as test-only
------------------------
The attributes stacked above the `mod` line, or on the same line before it, are read as
one block; doc comments and other attributes may sit between them and the module. The
module is test-only when one of its `cfg(...)` predicates requires `test`:

* `test` requires it;
* `all(...)` requires it when any of its parts does;
* `any(...)` requires it only when every part does, since a module under
  `any(test, feature = "testing")` is also built outside tests;
* `not(...)` never does, and nor does anything else.

Files that are themselves test modules (`tests.rs`, `*_tests.rs`) are not read: an
inline module inside one is part of the tests.

Overrides, for testing: TESTS_LAYOUT_ROOT=<dir> (the repository root).
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

ROOT = Path(
    os.environ.get("TESTS_LAYOUT_ROOT") or Path(__file__).resolve().parent.parent
)

MOD_INLINE = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{"
)
ATTRIBUTE = re.compile(r"#\[(.*?)\]\s*")


def _split_args(text: str) -> list[str]:
    """Top-level comma-separated parts of a predicate list."""
    parts, depth, start, quoted = [], 0, 0, False
    for i, ch in enumerate(text):
        if ch == '"':
            quoted = not quoted
        elif quoted:
            continue
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        elif ch == "," and depth == 0:
            parts.append(text[start:i])
            start = i + 1
    parts.append(text[start:])
    return [p.strip() for p in parts if p.strip()]


def requires_test(predicate: str) -> bool:
    """Whether a `cfg` predicate holds only in a test build."""
    predicate = predicate.strip()
    if predicate == "test":
        return True
    m = re.fullmatch(r"(all|any|not)\s*\((.*)\)", predicate, re.DOTALL)
    if not m:
        return False
    kind, parts = m.group(1), _split_args(m.group(2))
    if kind == "all":
        return any(requires_test(p) for p in parts)
    if kind == "any":
        return bool(parts) and all(requires_test(p) for p in parts)
    return False


def attribute_is_test_only(attribute: str) -> bool:
    m = re.fullmatch(r"cfg\s*\((.*)\)", attribute.strip(), re.DOTALL)
    return bool(m) and requires_test(m.group(1))


def inline_test_modules(source: str) -> list[tuple[int, str]]:
    """(line, name) of each inline module only a test build compiles."""
    lines = source.splitlines()
    found = []
    for i, line in enumerate(lines):
        m = MOD_INLINE.match(_strip_leading_attributes(line))
        if not m:
            continue
        attributes = ATTRIBUTE.findall(line[: line.find("mod")])
        attributes += _attributes_above(lines, i)
        if any(attribute_is_test_only(a) for a in attributes):
            found.append((i + 1, m.group(1)))
    return found


def _attributes_above(lines: list[str], at: int) -> list[str]:
    """The attributes stacked above line `at`, past comments, each joined onto one line.

    The block ends at a blank line or at any line that is neither an attribute nor a
    comment. An attribute may span lines: from its `#[` line to the line closing it.
    """
    found = []
    lines = [_without_trailing_comment(line) for line in lines[:at]]
    j = at - 1
    while j >= 0:
        above = lines[j].strip()
        if above.startswith("//"):
            j -= 1
            continue
        if not above.endswith("]"):
            break
        # An attribute's continuation lines end in none of `;`, `{` or `}`, and it spans a
        # few lines at most: anything else is code, and the block has ended.
        start = j
        while (
            start >= 0
            and j - start < 12
            and not lines[start].strip().startswith("#[")
            and not lines[start].rstrip().endswith((";", "{", "}"))
        ):
            start -= 1
        if start < 0 or not lines[start].strip().startswith("#["):
            break
        text = " ".join(line.strip() for line in lines[start : j + 1])
        m = re.fullmatch(r"#\[(.*)\]", text, re.DOTALL)
        if not m:
            break
        found.append(m.group(1))
        j = start - 1
    return found


def _without_trailing_comment(line: str) -> str:
    """`line` without a `// ...` comment after an attribute (`#[allow(..)] // Reason: ..`)."""
    stripped = line.rstrip()
    cut = stripped.rfind("//")
    if cut > 0 and stripped[:cut].rstrip().endswith("]"):
        return stripped[:cut].rstrip()
    return line


def _strip_leading_attributes(line: str) -> str:
    """The line with any `#[...]` attributes in front of its item removed."""
    stripped = line.lstrip()
    while stripped.startswith("#["):
        m = ATTRIBUTE.match(stripped)
        if not m:
            break
        stripped = stripped[m.end() :]
    return stripped


def main() -> int:
    sources = sorted(ROOT.glob("crates/*/src/**/*.rs"))
    if not sources:
        print(f"✗ no source files under {ROOT}/crates/*/src: nothing was checked")
        return 2
    violations = []
    for path in sources:
        if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
            continue
        for line, name in inline_test_modules(path.read_text(encoding="utf-8")):
            violations.append(f"{path.relative_to(ROOT)}:{line}: mod {name} {{")
    if violations:
        print(
            "ERROR: inline test modules found — move each to its own file, keeping its name:"
        )
        print("\n".join(f"  {v}" for v in violations))
        return 1
    print(f"OK: no inline test modules in {len(sources)} workspace source files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
