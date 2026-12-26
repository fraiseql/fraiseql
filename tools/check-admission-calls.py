#!/usr/bin/env python3
"""A request's credential and identity are read through admission, and nowhere else.

WHY THIS GATE EXISTS
--------------------
A request's credential has one reader per kind: the `Authorization` header and the access
cookie, the bearer token's validation, the revocation and identity checks, the client address and the cost meter. The
tenant a request runs as is resolved, and dispatched to, in one place too, and the
principal the executor runs as is produced in one place. They live in
the server's `admission/` and in `fraiseql_core::security::authorization`, so every door
reads a credential, and reaches a tenant, by one rule. This gate keeps a second reader
from being written elsewhere.

RULES
-----
A *site* is one of these, in code position (never a comment, a string's text or a
`use` line):

1. A reference to `check_token`, `check_revocation`, `check_claims`,
   `resolve_request_identity`, `resolve_tenant_key`, `dispatch_to_tenant`,
   `bearer_credential`, `extract_real_ip`, `registry_cost_meter`, `tenant_cost_meter`,
   `validate_token`, `from_admission`, `from_run_as` or `not_identified`, called or
   passed as a value. The site is the name.
2. A `.get(..)`, `.get_all(..)` or `.contains_key(..)` whose first argument names the
   `Authorization` or `Cookie` header (a path ending in `AUTHORIZATION` or `COOKIE`, or
   the string literal `"authorization"` or `"cookie"` in any case), the service-account
   header (a path ending in `SERVICE_ACCOUNT_HEADER`, or the literal `"x-api-key"` in any
   case), or a configured secret header (a `header_name` field or a `.header_name()`
   call). The site is `method:authorization`, `method:cookie`, `method:x-api-key` or
   `method:header_name`.
3. Any other reference to a path ending in `AUTHORIZATION` or `COOKIE`, unless it is the
   whole first argument of a write (`.insert(..)`, `.append(..)`, `.header(..)`): a header
   name held in a value can be read under another name. The site is `name:authorization`
   or `name:cookie`.

An owner is a directory (a row ending in `/`) or one file, and the sites every function in
it may hold. Every site outside its owner is listed in `tools/admission-calls.allow`,
keyed by file, enclosing function and site, with why it may read there. A site not
listed fails, and so does a listed site that no longer exists.
`admission_calls_guard_tests` in the server's `admission/` reads the same file and
applies the same rules with `syn`.

Only non-test code is scanned: `crates/*/src/**.rs`, skipping `tests.rs`, `*_tests.rs`,
`tests/` and items under `#[cfg(test)]`, and the two test-support crates.

LIMITS
------
The rules read a header's name where it is used. A read of these shapes is not a site,
and a review reads it instead:

- a header taken out by a literal name, `.remove("authorization")`, and read from there;
- a `HeaderName::from_static(..)` held in a value and read later through the value;
- `SERVICE_ACCOUNT_HEADER` held in a value (`let name = SERVICE_ACCOUNT_HEADER;`) and read
  later through the value;
- `headers.iter()` filtered by name;
- a read keyed by a name from configuration, other than a `header_name` field or call.

`ADMISSION_CALLS_ROOT` points the gate at another directory, which holds its own
`admission-calls.allow` and its sources under `crates/`, for its tests.
"""

from __future__ import annotations

import importlib.util
import os
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location("ddl_lock", HERE / "check-ddl-lock.py")
_ddl = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_ddl)
Source = _ddl.Source
closing = _ddl.closing

NAMES = (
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
)
NAME = re.compile(r"(?<![\w])(" + "|".join(NAMES) + r")(?!\w)")
READ = re.compile(r"\.\s*(get|get_all|contains_key)\s*(?:::\s*<[^>]*>\s*)?\(")
WRITE = re.compile(r"\.\s*(insert|append|header)\s*\(")
MENTION = re.compile(r"(?<![\w:])(?:\w+\s*::\s*)*(AUTHORIZATION|COOKIE)(?!\w)")
HEADER_PATH = re.compile(r"^&?\s*(?:\w+\s*::\s*)*(AUTHORIZATION|COOKIE)$")
SECRET_PATH = re.compile(r"^&?\s*(?:\w+\s*::\s*)*SERVICE_ACCOUNT_HEADER$")
# `header_name`, a `header_name` field or a `.header_name()` call, on any receiver.
FIELD = re.compile(r"^&?\s*(?:.+\.\s*)?header_name(?:\s*\(\s*\))?$", re.DOTALL)
HEADERS = {"authorization", "cookie", "x-api-key"}
SKIPPED_CRATES = ("fraiseql-test-support", "fraiseql-test-utils")


def use_spans(masked: str) -> list[tuple[int, int]]:
    return [(m.start(), m.end()) for m in re.finditer(r"\buse\s[^;]*;", masked)]


def first_argument(masked: str, open_at: int) -> tuple[int, int]:
    depth, i = 0, open_at + 1
    while i < len(masked):
        c = masked[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                return open_at + 1, i
            depth -= 1
        elif c == "," and depth == 0:
            return open_at + 1, i
        i += 1
    return open_at + 1, i


def read_site(src, method: str, start: int, end: int) -> str | None:
    argument = src.masked[start:end].strip()
    m = HEADER_PATH.match(argument)
    if m:
        return f"{method}:{m.group(1).lower()}"
    if SECRET_PATH.match(argument):
        return f"{method}:x-api-key"
    if FIELD.match(argument):
        return f"{method}:header_name"
    if argument.lstrip("&").strip() == "":
        for at, stop, body in src.literals:
            if start <= at and stop <= end and body.lower() in HEADERS:
                return f"{method}:{body.lower()}"
    return None


def sites(src) -> list[tuple[int, str, str]]:
    """Every site of `src` outside its test items: (line, function, site)."""
    found = []
    uses = use_spans(src.masked)

    def place(at: int) -> str:
        fn = src.enclosing_fn(at)
        return fn[0] if fn else "-"

    for m in NAME.finditer(src.masked):
        at = m.start()
        if src.in_test(at) or any(s <= at < e for s, e in uses):
            continue
        if re.search(r"\bfn\s+$", src.masked[max(0, at - 8) : at]):
            continue
        found.append((src.line_of(at) + 1, place(at), m.group(1)))
    taken = []
    for m in READ.finditer(src.masked):
        at = m.start()
        start, end = first_argument(src.masked, m.end() - 1)
        site = read_site(src, m.group(1), start, end)
        if site:
            taken.append((start, end))
            if not src.in_test(at):
                found.append((src.line_of(at) + 1, place(at), site))
    for m in WRITE.finditer(src.masked):
        start, end = first_argument(src.masked, m.end() - 1)
        if HEADER_PATH.match(src.masked[start:end].strip()):
            taken.append((start, end))
    for m in MENTION.finditer(src.masked):
        at = m.start()
        if src.in_test(at) or any(s <= at < e for s, e in uses + taken):
            continue
        found.append((src.line_of(at) + 1, place(at), f"name:{m.group(1).lower()}"))
    return sorted(found)


def is_test_path(relative: str) -> bool:
    parts = relative.split("/")
    return (
        "tests" in parts
        or parts[-1] == "tests.rs"
        or parts[-1].endswith("_tests.rs")
        or any(c in parts for c in SKIPPED_CRATES)
    )


def parse_allow(path: Path) -> tuple[list[tuple], list[str]]:
    """The allowlist: `owner | dir/ | site,site | why` and `site | file | fn | site | why`."""
    rows, problems = [], []
    for number, line in enumerate(path.read_text().split("\n"), 1):
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        fields = [f.strip() for f in line.split("|")]
        if fields[0] == "owner" and len(fields) == 4:
            _, where, what, why = fields
            rows.append(("owner", where, "-", tuple(what.split(",")), why, number))
        elif fields[0] == "site" and len(fields) == 5:
            _, where, function, what, why = fields
            rows.append(("site", where, function, (what,), why, number))
        else:
            problems.append(f"{path.name}:{number}: not an `owner` or `site` row")
            continue
        if len(rows[-1][4]) < 20:
            problems.append(f"{path.name}:{number}: a row says why it may read there")
    return rows, problems


def owns(where: str, display: str) -> bool:
    """Whether the owner row `where`, a directory ending in `/` or one file, holds `display`."""
    return display.startswith(where) if where.endswith("/") else display == where


def check(root: Path, allow: Path, files: list[Path]) -> tuple[list[str], int]:
    rows, problems = parse_allow(allow)
    owners = [r for r in rows if r[0] == "owner"]
    listed = {(r[1], r[2], r[3][0]): r for r in rows if r[0] == "site"}
    seen, total = set(), 0
    for path in files:
        display = path.relative_to(root).as_posix()
        if is_test_path(display):
            continue
        src = Source(path, display)
        for line, function, site in sites(src):
            total += 1
            if any(owns(o[1], display) and site in o[3] for o in owners):
                continue
            key = (display, function, site)
            if key in listed:
                seen.add(key)
                continue
            problems.append(
                f"{display}:{line}: `{function}` reads `{site}`, neither owned nor listed"
            )
    for key, row in listed.items():
        if key not in seen:
            problems.append(
                f"{allow.name}:{row[5]}: `{key[1]}` in {key[0]} no longer reads `{key[2]}`"
            )
    return problems, total


def main() -> int:
    fixture = os.environ.get("ADMISSION_CALLS_ROOT")
    if fixture:
        root = Path(fixture)
        allow = root / "admission-calls.allow"
        files = sorted(
            p for p in (root / "crates").rglob("*.rs") if "/src/" in p.as_posix()
        )
    else:
        root = HERE.parent
        allow = HERE / "admission-calls.allow"
        files = [
            p
            for p in _ddl.tracked_sources(root)
            if re.match(r"crates/[^/]+/src/", p.relative_to(root).as_posix())
        ]
    problems, total = check(root, allow, files)
    if not fixture and total == 0:
        problems.append(
            "no site found under crates/: the shape this gate reads has moved"
        )
    if problems:
        print("admission calls: FAILED", file=sys.stderr)
        for p in problems:
            print(f"  {p}", file=sys.stderr)
        print(
            "  Read through `admission::credential` (or `fraiseql_core::security`), or list "
            "the site in tools/admission-calls.allow with why it may read there.",
            file=sys.stderr,
        )
        return 1
    print(f"admission calls: ok ({total} sites, each in its owner or listed)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
