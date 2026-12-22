#!/usr/bin/env python3
"""Source and docs carry no security-tracker identifiers.

WHY THIS GATE EXISTS
--------------------
A comment, a doc page or a tool explains a rule by what the code does and why. An
identifier from a security tracker says neither: it points a reader at a page they may
not be able to open, and it goes stale while the sentence around it stays true. The issue
number of the work, or the sentence alone, carries the reason.

RULE
----
No line of `crates/`, `tools/` or `docs/` outside test code carries an identifier in the
format `ID` below matches. Test code may: a test that pins a behaviour may name the report
that showed it. Test code is a file under a `tests/` directory, `tests.rs`, `*_tests.rs`,
`*_test.rs`, `test_*.py` or `*_test.sh`, a test-support crate, and the items under
`#[cfg(test)]` in a Rust file (read by position, from the same lexer as
`check-ddl-lock.py`). This file names the format once, as the pattern, and is the only
source outside test code that does.

`CHANGELOG.md` is not scanned: its released sections record what shipped, and the
references there point at published reports and upstream dependencies. Nor is
`deny.toml`, where a dependency's acceptance names the upstream report it accepts.

The failure names each file and line, not the identifier.

Run: `make lint-tracker-ids`. The red capability: `make test-tracker-ids-gate`, on the
fixture under `tools/tests/tracker_ids/`.
"""

from __future__ import annotations

import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("ddl_lock", HERE / "check-ddl-lock.py")
_ddl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_ddl)

ID = re.compile(r"(?<![0-9A-Za-z])GHSA(?:-[0-9a-z]{4}){3}(?![0-9a-z])", re.IGNORECASE)
SCOPE = ("crates", "tools", "docs")
SKIPPED_CRATES = ("fraiseql-test-support", "fraiseql-test-utils")
SELF = "tools/check-tracker-ids.py"


def is_test_path(relative: str) -> bool:
    parts = relative.split("/")
    name = parts[-1]
    return (
        "tests" in parts[:-1]
        or name == "tests.rs"
        or name.endswith(("_tests.rs", "_test.rs", "_test.sh"))
        or (name.startswith("test_") and name.endswith(".py"))
        or any(c in parts for c in SKIPPED_CRATES)
    )


def found_in(path: Path, relative: str) -> list[int]:
    """The lines of `path` that carry an identifier, outside its `#[cfg(test)]` items."""
    text = path.read_bytes().decode("utf-8", errors="replace")
    hits = [m.start() for m in ID.finditer(text)]
    if hits and relative.endswith(".rs"):
        masked, _ = _ddl.lex(text)
        regions = _ddl.test_regions(masked)
        hits = [at for at in hits if not any(s <= at < e for s, e in regions)]
    return sorted({text.count("\n", 0, at) + 1 for at in hits})


def tracked(root: Path) -> list[str]:
    listed = subprocess.run(
        # Untracked files too: a new file is not in the index until it is staged.
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard", "--", *SCOPE],
        cwd=root,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return sorted(p for p in listed.split("\0") if p)


def main() -> int:
    fixture = os.environ.get("TRACKER_IDS_ROOT")
    if fixture:
        root = Path(fixture)
        files = sorted(
            p.relative_to(root).as_posix()
            for p in root.rglob("*")
            if p.is_file() and p.name != "expected.txt"
        )
    else:
        root = HERE.parent
        files = tracked(root)
    scanned, problems = 0, []
    for relative in files:
        path = root / relative
        if relative == SELF or is_test_path(relative) or not path.is_file():
            continue
        scanned += 1
        problems += [f"{relative}:{line}" for line in found_in(path, relative)]
    if not fixture and scanned == 0:
        problems.append("no file found under crates/, tools/ or docs/: the scope has moved")
    if problems:
        print("tracker identifiers: FAILED", file=sys.stderr)
        for p in problems:
            print(f"  {p}: carries a security-tracker identifier", file=sys.stderr)
        print(
            "  Say what the code does and why; name the issue of the work if one helps.",
            file=sys.stderr,
        )
        return 1
    print(f"tracker identifiers: ok ({scanned} files)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
