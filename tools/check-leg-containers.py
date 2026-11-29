#!/usr/bin/env python3
"""Every Dagger leg builds its container in one function, `<leg>Container`.

A leg is a function of .dagger/main.go that runs a `cargo test` or `cargo nextest` line
(the functions tools/check-suite-coverage.py reads lines out of). Its container (base,
volume, services, files, environment) is built by `<leg>Container`, with the first
letter of the leg lowered (`Test` → `testContainer`), and the leg holds only its script
and the `WithExec` that runs it. tools/run-env-flip.py runs each binary inside the
container of the leg that runs it, so a binding written in the leg itself would be one
the sweep runs without. The rule holds for every leg, swept or not.

In a leg's own body, outside comments and string literals:

- the only `m.<method>(` call is its container function, called once;
- there is no `WithServiceBinding(`, `WithEnvVariable(`, `WithFile(`, `WithMounted…(`,
  `WithSecretVariable(`, `AsService(`, `rustSource(` or `dag.`.

Exit 0 when every leg complies, 1 when one does not (each finding names the leg and the
line), 2 when no leg is read at all (a reader that reads nothing passes nothing).
`LEG_CONTAINERS_MAIN` points it at another file (tools/tests/leg_containers_test.sh).
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

REPO = Path(__file__).absolute().parent.parent
MAIN_GO = Path(os.environ.get("LEG_CONTAINERS_MAIN") or REPO / ".dagger" / "main.go")

GO_FUNC = re.compile(r"^func \(m \*FraiseqlCi\) (\w+)\(", re.M)
CARGO_TEST = re.compile(r'"cargo (?:test|nextest)')
FORBIDDEN = re.compile(
    r"\b(?:WithServiceBinding|WithEnvVariable|WithFile|WithMounted\w*|WithSecretVariable|AsService)\("
    r"|\brustSource\(|\bdag\."
)
METHOD_CALL = re.compile(r"\bm\.(\w+)\(")


def blank(src: str) -> str:
    """`src` with comments and string literals blanked, newlines kept."""
    out = []
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(" " * (j - i))
            i = j
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(re.sub(r"[^\n]", " ", src[i:j]))
            i = j
        elif c in "\"'`":
            j = i + 1
            while j < n and src[j] != c:
                if src[j] == "\\" and c != "`":
                    j += 1
                elif src[j] == "\n" and c != "`":
                    break
                j += 1
            j = min(j + 1, n)
            out.append(c + re.sub(r"[^\n]", " ", src[i + 1 : j - 1]) + (c if j <= n else ""))
            i = j
        else:
            out.append(c)
            i += 1
    return "".join(out)


def container_name(leg: str) -> str:
    return leg[0].lower() + leg[1:] + "Container"


def check(src: str) -> tuple[list[str], int]:
    heads = [(m.start(), m.group(1)) for m in GO_FUNC.finditer(src)]
    names = {name for _, name in heads}
    findings: list[str] = []
    legs = 0
    for idx in range(len(heads)):
        start, name = heads[idx]
        end = heads[idx + 1][0] if idx + 1 < len(heads) else len(src)
        body = src[start:end]
        if not CARGO_TEST.search(body):
            continue
        legs += 1
        line0 = src.count("\n", 0, start) + 1
        want = container_name(name)
        if want not in names:
            findings.append(f"{MAIN_GO.name}:{line0}: leg `{name}` has no `{want}` function")
        code = blank(body)
        for m in FORBIDDEN.finditer(code):
            line = line0 + code.count("\n", 0, m.start())
            findings.append(
                f"{MAIN_GO.name}:{line}: leg `{name}` builds its container itself "
                f"(`{m.group(0)}`); move it into `{want}`"
            )
        calls = METHOD_CALL.findall(code)
        for other in sorted(set(calls) - {want}):
            line = line0 + code.count("\n", 0, code.find(f"m.{other}("))
            findings.append(
                f"{MAIN_GO.name}:{line}: leg `{name}` calls `m.{other}(`; a leg calls only `{want}`"
            )
        if calls.count(want) != 1 and want in names:
            findings.append(
                f"{MAIN_GO.name}:{line0}: leg `{name}` calls `{want}` {calls.count(want)} times, not once"
            )
    return findings, legs


def main() -> int:
    findings, legs = check(MAIN_GO.read_text(encoding="utf-8"))
    if legs == 0:
        print(f"FATAL: no leg (a function with a `cargo test` line) read out of {MAIN_GO}")
        return 2
    for finding in findings:
        print(finding)
    if findings:
        print(f"leg-containers: {len(findings)} finding(s) over {legs} legs")
        return 1
    print(f"leg-containers: OK — each of {legs} legs builds its container in `<leg>Container`")
    return 0


if __name__ == "__main__":
    sys.exit(main())
