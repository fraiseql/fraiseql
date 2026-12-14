#!/usr/bin/env python3
"""Every official SDK's own suite runs under ONE unfiltered workflow, and the SDKs that
gate a merge run under its required check.

`sdk-conformance.yml` drives what each SDK *emits*. Each SDK's own unit suite and
linters are a different check, and for a long time they gated nothing:

  * #1119: four of eleven per-SDK workflows could not run on a branch push at all
    (`tags` without `branches`, `branches: [dev, main]`, and the official Ruby SDK
    watched by no workflow).
  * #1467: the per-SDK workflows that did run were `paths:`-filtered, and GitHub
    reports a filtered-out required check as "not run", never "passed". None of them
    could be required, so a merge could land with every SDK suite red.

`.github/workflows/sdk-suites.yml` replaced them. This gate holds its shape:

  A. its `push:` carries no `paths`/`paths-ignore` and reaches every working branch;
  B. every directory under sdks/official/ (minus NOT_AN_SDK) has a row in
     `tools/sdk-suites-matrix.py`, every row names an existing directory, and every
     row is in exactly one of its sets, GATING or FROZEN — a twelfth SDK cannot
     arrive without a decision on whether it gates;
  C. each set has its suite job, `suite` for GATING and `frozen-suite` for FROZEN,
     with a setup step for each of its SDKs (`if: matrix.sdk == '<key>'`), running
     `tools/sdk-suite.sh`;
  D. a job named `SDK suites` needs `suite`, runs under `always()`, and is listed in
     `tools/required-checks.toml` — the aggregate is the context that gates; a job
     named `SDK suites (frozen)` needs `frozen-suite` under `always()`, and reports
     the frozen SDKs without gating (tools/suite-coverage-exemptions.toml lists it);
  E. no OTHER workflow runs `tools/sdk-suite.sh` on a branch push: a filtered copy
     is the shape #1467 removed, and it would run beside the gate without gating.

Which halves a `push:` defines is GitHub's rule, implemented once as
`push_ref_filter` in tools/check-suite-coverage.py; `tools/check-trigger-rule-copies.py`
refuses a second copy.

Exit codes: 0 = clean, 1 = findings, 2 = FATAL (an input the gate cannot read).

Overrides, for testing:
  SDK_WORKFLOW_ROOT=<dir>   tree to check instead of the repo root
"""

from __future__ import annotations

import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

# Directories under sdks/official/ that are not SDKs.
NOT_AN_SDK = {"conformance", "tests"}

WORKFLOW = "sdk-suites.yml"
AGGREGATE = "SDK suites"
SUITE_JOB = "suite"
FROZEN_AGGREGATE = "SDK suites (frozen)"
FROZEN_SUITE_JOB = "frozen-suite"
SUITE_SCRIPT = "tools/sdk-suite.sh"


def repo_root() -> Path:
    env = os.environ.get("SDK_WORKFLOW_ROOT")
    if env:
        return Path(env)
    return Path(
        subprocess.run(
            ["git", "rev-parse", "--show-toplevel"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
    )


def fatal(message: str) -> None:
    print(f"FATAL: {message}", file=sys.stderr)
    raise SystemExit(2)


def _load(path: Path, name: str):
    """Import a sibling module by path. Missing or broken is FATAL, never a skip."""
    if not path.is_file():
        fatal(f"cannot load {path}")
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        fatal(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    # Registered before execution: `@dataclass`/`NamedTuple` resolve their own
    # `sys.modules[__module__]`.
    sys.modules[name] = module
    spec.loader.exec_module(module)  # type: ignore[union-attr]
    return module


def yaml_module():
    # Relative to THIS FILE: the parser is this gate's own code, while
    # SDK_WORKFLOW_ROOT names the tree being checked.
    return _load(
        Path(__file__).resolve().parent / "check-suite-coverage.py",
        "_fraiseql_suite_coverage",
    )


def parse(path: Path, yaml) -> dict:
    try:
        doc = yaml.parse_yaml(path.read_text(encoding="utf-8"))
    except yaml.YamlError as exc:
        fatal(f"{path.name}: {exc} — teach tools/check-suite-coverage.py this YAML shape")
    if not isinstance(doc, dict):
        fatal(f"{path.name}: not a mapping")
    return doc


def push_cfg(doc: dict, name: str) -> dict | None:
    """The parsed `on.push` mapping, `{}` for a bare `push:`, None for no push."""
    autos = doc.get("on")
    if isinstance(autos, str):
        autos = {autos: None}
    elif isinstance(autos, list):
        autos = dict.fromkeys(str(k) for k in autos)
    if not isinstance(autos, dict) or "push" not in autos:
        return None
    cfg = autos["push"]
    if cfg is None:
        return {}
    if not isinstance(cfg, dict):
        fatal(f"{name}: unreadable `push:` trigger {cfg!r}")
    return cfg


def ref_filter(yaml, cfg: dict, name: str):
    """GitHub's push ref-filter rule over `cfg`; a shape it cannot read is FATAL."""
    try:
        return yaml.push_ref_filter(cfg)
    except yaml.WorkflowUnresolvable as exc:
        fatal(f"{name}: {exc}")


def as_list(value) -> list[str]:
    if value is None:
        return []
    return [str(v) for v in value] if isinstance(value, list) else [str(value)]


def run_steps(job: dict) -> list[str]:
    steps = job.get("steps") or []
    return [str(s.get("run")) for s in steps if isinstance(s, dict) and s.get("run")]


def main() -> int:
    root = repo_root()
    yaml = yaml_module()
    findings: list[str] = []

    sdk_dir = root / "sdks" / "official"
    if not sdk_dir.is_dir():
        fatal(f"no {sdk_dir}")
    dirs = sorted(
        d.name for d in sdk_dir.iterdir() if d.is_dir() and d.name not in NOT_AN_SDK
    )
    if not dirs:
        fatal("found zero SDKs under sdks/official; the layout changed and this gate went blind")

    # B. the matrix table and the directories agree, both ways, and each row is placed.
    matrix_script = _load(root / "tools" / "sdk-suites-matrix.py", "_fraiseql_sdk_matrix")
    table = matrix_script.VERSIONS
    keys = set(table)
    sets = {}
    for name in ("GATING", "FROZEN"):
        members = getattr(matrix_script, name, None)
        if members is None:
            fatal(f"tools/sdk-suites-matrix.py defines no `{name}`; each SDK is placed in a set")
        sets[name] = set(members)
    for key in sorted(keys):
        placed = [name for name in ("GATING", "FROZEN") if key in sets[name]]
        if not placed:
            findings.append(f"tools/sdk-suites-matrix.py: `{key}` is in neither GATING nor FROZEN")
        elif len(placed) == 2:
            findings.append(f"tools/sdk-suites-matrix.py: `{key}` is in both GATING and FROZEN")
    for name, members in sets.items():
        for key in sorted(members - keys):
            findings.append(f"tools/sdk-suites-matrix.py: {name} names `{key}`, which has no row")
    for d in dirs:
        if d.removeprefix("fraiseql-") not in keys:
            findings.append(
                f"sdks/official/{d} has no row in tools/sdk-suites-matrix.py, "
                "so no push runs its suite"
            )
    for key in sorted(keys):
        if f"fraiseql-{key}" not in dirs:
            findings.append(
                f"tools/sdk-suites-matrix.py row `{key}` names no sdks/official/fraiseql-{key}"
            )

    wf_dir = root / ".github" / "workflows"
    path = wf_dir / WORKFLOW
    if not path.is_file():
        findings.append(
            f".github/workflows/{WORKFLOW} is missing: no required check runs the SDK suites"
        )
        return report(findings, len(dirs), sets)
    doc = parse(path, yaml)

    # A. unfiltered, every branch.
    cfg = push_cfg(doc, WORKFLOW)
    if cfg is None:
        findings.append(f"{WORKFLOW} has no `push:` trigger, so it reports on no push")
    else:
        for key in ("paths", "paths-ignore"):
            if key in cfg:
                findings.append(
                    f"{WORKFLOW}: `push.{key}` filters the workflow, and GitHub reports a "
                    'filtered-out required check as "not run", never "passed"'
                )
        if not ref_filter(yaml, cfg, WORKFLOW).reaches_every_branch():
            findings.append(f"{WORKFLOW}: `push:` does not reach every working branch")

    jobs = doc.get("jobs") or {}
    if not isinstance(jobs, dict):
        fatal(f"{WORKFLOW}: `jobs` is not a mapping")

    # C. each set's suite job: a setup step per SDK of the set, and the shared script.
    for job_id, members in ((SUITE_JOB, sets["GATING"]), (FROZEN_SUITE_JOB, sets["FROZEN"])):
        findings += suite_job_findings(jobs, job_id, members & keys)

    # D. each set's aggregate; the gating one is what the ruleset requires.
    for name, job_id in ((AGGREGATE, SUITE_JOB), (FROZEN_AGGREGATE, FROZEN_SUITE_JOB)):
        findings += aggregate_findings(jobs, name, job_id)
    required = (root / "tools" / "required-checks.toml").read_text(encoding="utf-8")
    if not re.search(rf'^\s*"{re.escape(AGGREGATE)}",', required, re.M):
        findings.append(
            f"tools/required-checks.toml does not list `{AGGREGATE}`, so it gates nothing"
        )

    # E. no second, filtered copy.
    for other in sorted(wf_dir.glob("*.yml")) + sorted(wf_dir.glob("*.yaml")):
        if other.name == WORKFLOW:
            continue
        odoc = parse(other, yaml)
        ocfg = push_cfg(odoc, other.name)
        if ocfg is None or not ref_filter(yaml, ocfg, other.name).reaches_any_branch():
            continue
        for jid, job in (odoc.get("jobs") or {}).items():
            if isinstance(job, dict) and any(SUITE_SCRIPT in r for r in run_steps(job)):
                findings.append(
                    f"{other.name}: job `{jid}` runs {SUITE_SCRIPT} on a branch push beside "
                    f"{WORKFLOW}; a second copy runs without gating — delete it"
                )

    return report(findings, len(dirs), sets)


def suite_job_findings(jobs: dict, job_id: str, members: set[str]) -> list[str]:
    """`job_id` sets up each SDK in `members` and runs the suite script."""
    suite = jobs.get(job_id)
    if not isinstance(suite, dict):
        return [f"{WORKFLOW} has no `{job_id}` job"]
    found = []
    conds = " ".join(
        str(s.get("if", "")) for s in suite.get("steps") or [] if isinstance(s, dict)
    )
    for key in sorted(members):
        if not re.search(rf"matrix\.sdk\s*==\s*'{re.escape(key)}'", conds):
            found.append(f"{WORKFLOW}: job `{job_id}` has no setup step for `{key}`")
    if not any(SUITE_SCRIPT in r for r in run_steps(suite)):
        found.append(f"{WORKFLOW}: job `{job_id}` never runs {SUITE_SCRIPT}")
    return found


def aggregate_findings(jobs: dict, name: str, job_id: str) -> list[str]:
    """Exactly one job named `name`, needing `job_id` and running under `always()`."""
    aggregates = [
        (jid, j) for jid, j in jobs.items() if isinstance(j, dict) and j.get("name") == name
    ]
    if len(aggregates) != 1:
        return [f"{WORKFLOW}: wanted exactly one job named `{name}`, found {len(aggregates)}"]
    found = []
    jid, job = aggregates[0]
    if job_id not in as_list(job.get("needs")):
        found.append(f"{WORKFLOW}: `{name}` ({jid}) does not need `{job_id}`")
    if "always()" not in str(job.get("if", "")):
        found.append(
            f"{WORKFLOW}: `{name}` ({jid}) must run under `always()`, or a failed "
            "suite skips it and GitHub reads the skipped context as passing"
        )
    return found


def report(findings: list[str], count: int, sets: dict[str, set[str]]) -> int:
    if findings:
        print("sdk-workflow-coverage: FAIL", file=sys.stderr)
        for line in findings:
            print(f"  {line}", file=sys.stderr)
        return 1
    print(
        f"sdk-workflow-coverage: OK — {count} official SDKs: {len(sets['GATING'])} gating "
        f"under the required `{AGGREGATE}` check, {len(sets['FROZEN'])} under "
        f"`{FROZEN_AGGREGATE}` ({WORKFLOW}, unfiltered)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
