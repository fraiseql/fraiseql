#!/usr/bin/env python3
"""The variable sets each test binary's own tests apply, for tools/run-env-flip.py.

A test that reads a variable a sibling in the same binary sets through `temp_env` (or
`set_var`) passes or fails by scheduling unless it holds the lock with that variable
pinned. The sweep runs each binary under the sets its own tests apply, so it needs them
per binary. They are read here from the source:

- `temp_env::with_var(NAME, VALUE, …)` and its async form: one set of one variable;
- a `[(NAME, VALUE), …]` array (the `with_vars` shape): one set;
- `.push((NAME, VALUE))`, a pair added to a vector built for `with_vars`: one set of one
  variable;
- `set_var(NAME, VALUE)`: one set of one variable.

NAME is a string literal or a `const` whose value is a string literal anywhere under
crates/. VALUE is a literal, `None` (the variable unset), `Some(literal)`, or a const;
anything else (a variable, a call) is unknown and printed as `?`, which the runner fills
with each of its stand-in values. A set whose every value is `None` sets nothing and is
not kept.

A file belongs to one binary: `crates/<crate>/src/**` to `<crate>::lib`, and
`crates/<crate>/tests/<stem>.rs` or `crates/<crate>/tests/<stem>/**` to
`<crate>::test::<stem>`. That is the scope the sweep that found the six races in #2923
read. A shared module (`tests/common/`) names no test binary, and the runner lists its
sets as read by none; they are not followed into the binaries that declare the module.

    python3 tools/env-flip-sets.py            # JSON: {binary: [[[NAME, VALUE], …], …]}
    python3 tools/env-flip-sets.py --summary  # one line per binary, its set count

`ENV_FLIP_ROOT` points it at another tree (tools/tests/env_flip_test.sh's fixtures).
"""

from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path

ROOT = Path(os.environ.get("ENV_FLIP_ROOT") or Path(__file__).resolve().parent.parent)

UNKNOWN = "?"

FILE_HAS_SETTER = re.compile(r"temp_env::|set_var\(")
# One line, as `git grep` read it: a const spanning lines is not a literal name or value.
CONST = re.compile(r'const ([A-Z_0-9]+): &(?:\'static )?str = "([^"\n]*)";')
NAME = r'(?:"([A-Z][A-Z_0-9]+)"|([A-Z][A-Z_0-9]{3,}))'
VALUE = (
    r'(?:Some\(\s*"([^"]*)"\s*\)|Some\(\s*([A-Za-z_][A-Za-z_0-9:.()]*)\s*\)'
    r'|(None)(?:::<[^>]*>)?|"([^"]*)"|([a-z_][a-z_0-9]*))'
)
PAIR = re.compile(r"\(\s*" + NAME + r"\s*,\s*" + VALUE + r"\s*,?\s*\)")
ARRAY = re.compile(r"\[((?:\s*\(\s*" + NAME + r"\s*,[^\]]*?\)\s*,?)+)\s*\]", re.S)
PUSH = re.compile(r"\.push\(\s*" + PAIR.pattern)
SINGLE = re.compile(r"temp_env::(?:async_)?with_var\(\s*" + NAME + r"\s*,\s*" + VALUE)
SET_VAR = re.compile(
    r"set_var\(\s*" + NAME + r"\s*,\s*" + r'(?:"([^"]*)"|([A-Za-z_][A-Za-z_0-9:]*))'
)
OWNER = re.compile(r"crates/([^/]+)/(src|tests)/(.*)")


def rust_files() -> list[Path]:
    crates = ROOT / "crates"
    if not crates.is_dir():
        return []
    return sorted(p for p in crates.rglob("*.rs") if "target" not in p.relative_to(ROOT).parts)


def owner(rel: str) -> str | None:
    m = OWNER.match(rel)
    if not m:
        return None
    crate, kind, rest = m.groups()
    if kind == "src":
        return f"{crate}::lib"
    return f"{crate}::test::{rest.split('/')[0].removesuffix('.rs')}"


def read_sets() -> tuple[dict[str, list[list[list]]], list[str]]:
    """The sets per binary, sorted, and the files under no `src/` or `tests/`."""
    files = rust_files()
    sources = {p: p.read_text(encoding="utf-8", errors="replace") for p in files}
    consts: dict[str, str] = {}
    for src in sources.values():
        for m in CONST.finditer(src):
            consts[m.group(1)] = m.group(2)

    def name_of(m: re.Match) -> str | None:
        return m.group(1) or consts.get(m.group(2))

    def value_of(m: re.Match) -> str | None:
        lit, ident, none, bare = m.group(3), m.group(4), m.group(5), m.group(6)
        if lit is not None:
            return lit
        if none:
            return None
        if bare is not None:
            return bare
        if ident:
            return consts.get(ident, UNKNOWN)
        return UNKNOWN  # a variable

    out: dict[str, set[tuple]] = {}
    unattributed: list[str] = []
    for path, src in sources.items():
        if not FILE_HAS_SETTER.search(src):
            continue
        rel = path.relative_to(ROOT).as_posix()
        found: set[tuple] = set()
        for m in ARRAY.finditer(src):
            pairs = [(name_of(p), value_of(p)) for p in PAIR.finditer(m.group(1)) if name_of(p)]
            if pairs and any(v is not None for _, v in pairs):
                found.add(tuple(sorted(set(pairs), key=lambda t: (t[0], str(t[1])))))
        for m in PUSH.finditer(src):
            name = name_of(m)
            if name:
                value = value_of(m)
                if value is not None:
                    found.add(((name, value),))
        for m in SINGLE.finditer(src):
            name = name_of(m)
            if name:
                value = value_of(m)
                if value is not None:
                    found.add(((name, value),))
        for m in SET_VAR.finditer(src):
            name = m.group(1) or consts.get(m.group(2))
            if name:
                value = m.group(3) if m.group(3) is not None else consts.get(m.group(4), UNKNOWN)
                found.add(((name, value),))
        if not found:
            continue
        binary = owner(rel)
        if binary is None:
            unattributed.append(rel)
            continue
        out.setdefault(binary, set()).update(found)
    sets = {
        binary: sorted(([list(pair) for pair in s] for s in found), key=str)
        for binary, found in sorted(out.items())
    }
    return sets, sorted(unattributed)


def main(argv: list[str]) -> int:
    sets, unattributed = read_sets()
    if "--summary" in argv:
        for binary, found in sets.items():
            print(f"{binary} {len(found)}")
        for rel in unattributed:
            print(f"{rel}: its sets are read by no binary")
        return 0
    json.dump(sets, sys.stdout, indent=1)
    print()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
