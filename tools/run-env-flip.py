#!/usr/bin/env python3
"""Run each test binary under the variable sets its own tests apply; report every flip.

A test that reads a variable a sibling in the same binary sets through `temp_env` must
hold the lock with that variable pinned, or its outcome depends on scheduling (#2923:
six such tests, none caught by tools/check-guard-test-lock.py, which can see only a
direct call of a guard entry point). This sweep finds them by running, not by reading:
for each binary that tools/env-flip-sets.py gives sets,

1. the binary is run twice with no set, and a test whose outcome differs between those
   two runs is FLAKY;
2. it is then run once per set, the set's variables applied process-wide (a `None` value
   unsets the variable; an unknown `?` value is tried as each of FILL_VALUES), and a
   test whose outcome differs from the first run is a FLIP.

The sweep runs inside the container of one Dagger leg at a time (`--leg`): `dagger call
env-flip` gives it that leg's own `<leg>Container` (tools/check-leg-containers.py holds
every leg to building its whole container there), so a binary meets the base, services,
files and variables its leg gives it. Only the runs that leg makes are swept in it.

Both steps are done from two baselines. `clean` is this process's environment with every
`FRAISEQL_*` variable, every variable a set names, POSTURE, and every service variable
removed; it also tries each set once more with `FRAISEQL_ENV=development` added when the
set does not name it. `legs` is the leg's environment as it is, with the `FRAISEQL_*`
literal opt-ins of `integrationObserversContainer` added: the widest set the integration
legs give, read from .dagger/main.go and not copied here.

A binary runs as its leg runs it. Each Dagger line of .dagger/main.go that runs the
binary (as tools/check-suite-coverage.py reads the lines) gives one run in that line's
leg: its test-name filters and the arguments after its `--` (`--test-threads=1`,
`--ignored`, `--skip …`) are passed. The build is `--all-features`, as the sweep that
found the six built it.

Every flip is run twice more under the same set and its line says `repro=k/3`. That is
information: the line says FAIL whatever k is. After the sets, the baseline is run once
more: a test whose outcome under it has changed since its first run changed with what the
runs left behind (a database's rows, a file), not with any set, and its flips in that run
and baseline are one `FAIL (state)` line that counts them. Nothing else is deduplicated or
filtered; each (binary, run, baseline, set) prints its own lines:

    <binary>::<test>=FAIL from=<ok|FAILED|absent> to=<…> baseline=<clean|legs> run=<args> env=<set> repro=<k>/3
    <binary>::<test>=FLAKY baseline=<…> run=<…> first=<…> second=<…>
    <binary>::<test>=FAIL (state) baseline=<…> run=<…> before=<…> after=<…> flips=<n>
    <binary>=FAIL (no result) baseline=<…> run=<…> env=<…> rc=<n>
    <binary>=FAIL (not built)
    <binary>=FAIL (timeout) budget=<n>s leg=<leg>

Each binary's runs in a leg share the budget tools/env-flip-budgets.txt gives it (and no
one run outlasts RUN_TIMEOUT_SECS). A binary that spends it fails with the `timeout` line
above, and its remaining runs are skipped.

Exit 0: no FAIL and no FLAKY line. Exit 1: at least one. Exit 2 (FATAL), the
non-vacuity checks:
- no set read, or no opt-in read from `integrationObserversContainer`;
- a binary with sets that no Dagger line runs;
- a run's leg that .dagger/env_flip.go has no container for (`case "<leg>":` in
  `envFlipContainer`), so the sweep could not run it as that leg does;
- `--leg L` where a service variable L binds is not set here, so this is not L's
  container;
- `--leg L` for a lane that makes no run of L;
- a selected binary with no budget, a budget for a binary not selected, or no budget file.

    python3 tools/run-env-flip.py --list-legs              # the legs the sweep needs
    python3 tools/run-env-flip.py --leg Test               # its runs in Test's container
    python3 tools/run-env-flip.py --list                   # every binary and run
    python3 tools/run-env-flip.py --leg L --exes FILE      # prebuilt: `<binary> <path>` per line

`ENV_FLIP_ROOT` points it at another tree (tools/tests/env_flip_test.sh's fixtures).
"""

from __future__ import annotations

import argparse
import importlib.util
import json
import os
import re
import shlex
import subprocess
import sys
import time
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
ROOT = Path(os.environ.get("ENV_FLIP_ROOT") or TOOLS.parent)

# The values an unknown `?` is tried as: two environment names, two truthy flags.
FILL_VALUES = ("development", "production", "1", "true")
# Read by the posture checks without a `FRAISEQL_` prefix.
POSTURE = ("KUBERNETES_SERVICE_HOST",)
# The container whose literal `FRAISEQL_*` opt-ins are added to the `legs` baseline.
LEGS_BASELINE_FUNC = "integrationObserversContainer"
# Where `dagger call env-flip` gets a leg's container, and the shape of each entry.
ENV_FLIP_GO = Path(".dagger") / "env_flip.go"
CONTAINER_CASE = re.compile(r'^\s*case "(\w+)":', re.M)
RUN_TIMEOUT_SECS = 900
# Each binary's budget in one leg, for all its runs together: `<binary> <seconds> <note>`.
BUDGETS_FILE = Path("tools") / "env-flip-budgets.txt"
# Why only lane 1/1 runs: the legs' service helpers in .dagger/main.go are not tagged by
# lane, so two lanes sweeping one leg at once could be given one database or broker.
ONE_LANE = "one lane only: the legs' services are not isolated by lane, so two lanes could share one database or broker"

RESULT_LINE = re.compile(r"^test (\S+) \.\.\. (ok|FAILED|ignored)\b", re.M)
SUMMARY_LINE = re.compile(r"^test result: ", re.M)
LITERAL_ENV = re.compile(r'WithEnvVariable\("([A-Z][A-Z0-9_]*)",\s*"([^"]*)"\)')


class Fatal(Exception):
    pass


class BudgetSpent(Exception):
    """A binary's runs used up its budget in tools/env-flip-budgets.txt."""


def read_budgets() -> dict[str, int]:
    path = ROOT / BUDGETS_FILE
    if not path.exists():
        raise Fatal(f"no {BUDGETS_FILE}: every swept binary needs a budget")
    budgets: dict[str, int] = {}
    lines = path.read_text(encoding="utf-8").splitlines()
    for n, line in zip(range(1, len(lines) + 1), lines, strict=True):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line.split()
        if len(fields) < 2 or not fields[1].isdigit() or int(fields[1]) < 1:
            raise Fatal(f"{BUDGETS_FILE}:{n}: not `<binary> <seconds> <note>`: {line}")
        budgets[fields[0]] = int(fields[1])
    return budgets


def budget_problems(selected: list[str], budgets: dict[str, int]) -> list[str]:
    """Each swept binary with no budget, and each budget no binary is swept for."""
    return [f"{b} is swept and has no budget in {BUDGETS_FILE}" for b in selected if b not in budgets] + [
        f"{BUDGETS_FILE} has a budget for {b}, which the sweep does not select"
        for b in sorted(budgets)
        if b not in selected
    ]


def load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SETS = load("env_flip_sets", TOOLS / "env-flip-sets.py")
COV = load("suite_coverage", TOOLS / "check-suite-coverage.py")

SERVICE_VARS = sorted(
    set().union(*(spec["satisfied_by"] for spec in COV.SERVICES.values())) | {"TEST_DATABASE_URL"}
)


def legs_opt_ins(main_go: str) -> dict[str, str]:
    body = function_body(main_go, LEGS_BASELINE_FUNC)
    pairs = {k: v for k, v in LITERAL_ENV.findall(body) if k.startswith("FRAISEQL_")}
    if not pairs:
        raise Fatal(f"read no literal FRAISEQL_* WithEnvVariable pair out of `{LEGS_BASELINE_FUNC}`")
    return pairs


def registered_legs() -> set[str]:
    """The legs `envFlipContainer` in .dagger/env_flip.go has a container for."""
    path = ROOT / ENV_FLIP_GO
    if not path.is_file():
        raise Fatal(f"{ENV_FLIP_GO} not found")
    src = path.read_text(encoding="utf-8")
    head = re.search(r"^func \(m \*FraiseqlCi\) envFlipContainer\(", src, re.M)
    if not head:
        raise Fatal(f"no `envFlipContainer` function in {ENV_FLIP_GO}")
    nxt = re.search(r"^func ", src[head.end():], re.M)
    body = src[head.start() : head.end() + nxt.start() if nxt else len(src)]
    return set(CONTAINER_CASE.findall(body))


def function_body(main_go: str, func: str) -> str:
    head = re.search(rf"^func \(m \*FraiseqlCi\) {re.escape(func)}\(", main_go, re.M)
    if not head:
        raise Fatal(f"no `{func}` function in .dagger/main.go")
    body = main_go[head.start() :]
    nxt = re.search(r"^func ", body[1:], re.M)
    return body[: nxt.start() + 1] if nxt else body


class Run:
    """One way a leg runs a binary: its libtest arguments, the leg, the services it binds."""

    def __init__(self, args: tuple[str, ...], leg: str, services: frozenset[str]):
        self.args = args
        self.leg = leg
        self.services = services

    @property
    def label(self) -> str:
        return shlex.join(self.args) if self.args else "(no arguments)"


# The cargo options that take a value: the token after one is not a test-name filter.
VALUED = {"-p", "--package", "--exclude", "--test", "--features", "--bench", "--bin", "-j", "--jobs"}


def harness_args(inv) -> tuple[str, ...]:
    """The test-name filters before the line's `--` and every argument after it."""
    toks = shlex.split(inv.cmd)
    while toks and re.match(r"^[A-Za-z_]\w*=", toks[0]):
        toks.pop(0)
    split = toks.index("--") if "--" in toks else len(toks)
    head = 3 if toks[1:3] == ["nextest", "run"] else 2  # `cargo test` / `cargo nextest run`
    filters, skip = [], False
    for tok in toks[head:split]:
        if skip:
            skip = False
        elif tok in VALUED:
            skip = True
        elif not tok.startswith("-"):
            filters.append(tok)
    return tuple(filters) + tuple(toks[split + 1 :])


def leg_runs(binary: str, cov_binaries: dict[str, object], invocations: list) -> list[Run] | None:
    """The runs of `binary`, one per leg and distinct way a line of that leg runs it;
    None when the tree has no such test target."""
    crate, _, kind = binary.partition("::")
    if kind == "lib":
        covering = [
            inv
            for inv in invocations
            if not inv.doc_only
            and (inv.crate == crate or (inv.workspace and crate not in inv.excludes))
            and (inv.lib_only or not inv.tests)
        ]
    else:
        target = cov_binaries.get(binary)
        if target is None:
            return None
        covering = [inv for inv in invocations if COV.covers_binary(inv, target)]
    runs: dict[tuple, Run] = {}
    for inv in covering:
        key = (inv.leg, harness_args(inv))
        runs.setdefault(key, Run(key[1], inv.leg, frozenset(v for v in SERVICE_VARS if v in inv.env)))
    return [runs[k] for k in sorted(runs, key=str)]


def discover(main_go: str) -> tuple[dict[str, object], list]:
    crates = sorted(p for p in (ROOT / "crates").iterdir() if (p / "Cargo.toml").exists())
    for cd in crates:
        manifest = COV.parse_cargo_toml(cd)
        name = manifest["package"]["name"]
        COV.DEFINED_FEATURES[name] = COV.defined_features(manifest)
        COV.FEATURE_GRAPH[name] = {
            feat: list(implies) if isinstance(implies, list) else []
            for feat, implies in manifest.get("features", {}).items()
        }
    targets: dict[str, object] = {}
    for cd in crates:
        manifest = COV.parse_cargo_toml(cd)
        for b in COV.discover_binaries(cd, manifest["package"]["name"], manifest):
            targets[f"{b.crate}::test::{b.name}"] = b
    invocations, _ = COV.extract_invocations(main_go)
    return targets, invocations


def lane_share(binaries: list[str], lane: int, lanes: int) -> list[str]:
    """Lane `lane`'s binaries: whole crates, so a crate's build runs in one lane,
    balanced by binary count."""
    by_crate: dict[str, list[str]] = {}
    for b in binaries:
        by_crate.setdefault(b.split("::")[0], []).append(b)
    loads = [0] * lanes
    mine: list[str] = []
    for crate in sorted(by_crate, key=lambda c: (-len(by_crate[c]), c)):
        idx = loads.index(min(loads))
        loads[idx] += len(by_crate[crate])
        if idx == lane - 1:
            mine.extend(by_crate[crate])
    return sorted(mine)


def build(binaries: list[str]) -> tuple[dict[str, str], list[str]]:
    """Build each binary with `--all-features`; its executable, and the lines to print
    for a crate whose build failed."""
    exes: dict[str, str] = {}
    failed: list[str] = []
    by_crate: dict[str, list[str]] = {}
    for b in binaries:
        by_crate.setdefault(b.split("::")[0], []).append(b)
    for crate, own in sorted(by_crate.items()):
        args = ["cargo", "test", "-p", crate, "--all-features", "--no-run", "--message-format=json"]
        for b in own:
            kind = b.split("::", 1)[1]
            args += ["--lib"] if kind == "lib" else ["--test", kind.split("::", 1)[1]]
        started = time.monotonic()
        proc = subprocess.run(args, cwd=ROOT, capture_output=True, text=True)
        print(f"build {crate}: rc={proc.returncode} in {time.monotonic() - started:.0f}s", flush=True)
        if proc.returncode != 0:
            failed.append(f"{crate}=FAIL (build) rc={proc.returncode}")
            sys.stdout.write(proc.stderr[-4000:])
        for line in proc.stdout.splitlines():
            try:
                msg = json.loads(line)
            except ValueError:
                continue
            if msg.get("reason") != "compiler-artifact" or not msg.get("executable"):
                continue
            if not msg["profile"]["test"]:
                continue
            kind, name = msg["target"]["kind"][0], msg["target"]["name"]
            key = f"{crate}::lib" if kind == "lib" else f"{crate}::test::{name}"
            exes[key] = msg["executable"]
    return exes, failed


def variants(found: list[list], clean: bool) -> list[dict[str, str | None]]:
    unknown = [name for name, value in found if value == SETS.UNKNOWN]
    fills = [{}] if not unknown else [{n: v for n in unknown} for v in FILL_VALUES]
    out = []
    for fill in fills:
        env = {name: fill.get(name, value) for name, value in found}
        out.append(env)
        if clean and env.get("FRAISEQL_ENV") is None:
            out.append({**env, "FRAISEQL_ENV": "development"})
    return out


def show_env(env: dict[str, str | None]) -> str:
    return json.dumps(env, sort_keys=True, separators=(",", ":"))


class Sweep:
    def __init__(self, sets: dict, opt_ins: dict[str, str]):
        names = {name for found in sets.values() for s in found for name, _ in s}
        names |= set(POSTURE) | set(opt_ins)
        base = {k: v for k, v in os.environ.items() if k not in names}
        base["RUST_BACKTRACE"] = "0"
        self.clean = {
            k: v for k, v in base.items() if not k.startswith("FRAISEQL_") and k not in SERVICE_VARS
        }
        # The leg's own environment, the variables the sets name included: a set is
        # applied over it, and a `None` value unsets one.
        self.legs = {**os.environ, "RUST_BACKTRACE": "0", **opt_ins}
        self.lines: list[str] = []
        # When the binary being swept has used up its budget.
        self.deadline = float("inf")

    def emit(self, line: str) -> None:
        self.lines.append(line)
        print(line, flush=True)

    def baseline(self, which: str) -> dict[str, str]:
        return dict(self.clean if which == "clean" else self.legs)

    def execute(self, exe: str, cwd: Path, run: Run, env: dict[str, str]):
        limit = min(RUN_TIMEOUT_SECS, self.deadline - time.monotonic())
        try:
            proc = subprocess.run(
                [exe, *run.args],
                env=env,
                cwd=cwd,
                capture_output=True,
                text=True,
                timeout=limit,
            )
        except subprocess.TimeoutExpired:
            if limit < RUN_TIMEOUT_SECS:
                raise BudgetSpent from None
            return None, "timeout"
        if not SUMMARY_LINE.search(proc.stdout):
            return None, str(proc.returncode)
        return dict(RESULT_LINE.findall(proc.stdout)), str(proc.returncode)

    def binary(self, binary: str, exe: str, runs: list[Run], found: list[list]) -> None:
        cwd = ROOT / "crates" / binary.split("::")[0]
        for run in runs:
            for which in ("clean", "legs"):
                base = self.baseline(which)
                where = f"baseline={which} run={run.label}"
                first, rc1 = self.execute(exe, cwd, run, base)
                second, rc2 = self.execute(exe, cwd, run, base)
                if first is None or second is None:
                    rc = rc1 if first is None else rc2
                    self.emit(f"{binary}=FAIL (no result) {where} env={{}} rc={rc}")
                    continue
                flaky = {t for t in set(first) | set(second) if first.get(t) != second.get(t)}
                for t in sorted(flaky):
                    self.emit(
                        f"{binary}::{t}=FLAKY {where} first={first.get(t, 'absent')} "
                        f"second={second.get(t, 'absent')}"
                    )
                flips: list[tuple[str, str]] = []
                for overlay in (v for s in found for v in variants(s, which == "clean")):
                    env = dict(base)
                    for name, value in overlay.items():
                        if value is None:
                            env.pop(name, None)
                        else:
                            env[name] = value
                    got, rc = self.execute(exe, cwd, run, env)
                    if got is None:
                        self.emit(f"{binary}=FAIL (no result) {where} env={show_env(overlay)} rc={rc}")
                        continue
                    for t in sorted(set(first) | set(got)):
                        if t in flaky or first.get(t) == got.get(t):
                            continue
                        to = got.get(t, "absent")
                        k = 1 + sum(
                            (again or {}).get(t, "absent") == to
                            for again, _ in (self.execute(exe, cwd, run, env) for _ in range(2))
                        )
                        flips.append(
                            (
                                t,
                                f"{binary}::{t}=FAIL from={first.get(t, 'absent')} to={to} "
                                f"{where} env={show_env(overlay)} repro={k}/3",
                            )
                        )
                self.settle(binary, exe, cwd, run, base, where, first, flaky, flips)

    def settle(
        self,
        binary: str,
        exe: str,
        cwd: Path,
        run: Run,
        base: dict[str, str],
        where: str,
        first: dict[str, str],
        flaky: set[str],
        flips: list[tuple[str, str]],
    ) -> None:
        """Emit the flips of one run and baseline, after the baseline is run once more.

        A test whose outcome under the baseline itself has changed since the first run
        changed with what the runs left behind (a database's rows, a file), not with a
        set: it is one `FAIL (state)` line, which names how many flips it stands for,
        instead of a flip blamed on each set.
        """
        after, rc = self.execute(exe, cwd, run, base)
        if after is None:
            self.emit(f"{binary}=FAIL (no result) {where} env={{}} after=sets rc={rc}")
            after = first
        state = {
            t for t in set(first) | set(after) if t not in flaky and first.get(t) != after.get(t)
        }
        for t in sorted(state):
            self.emit(
                f"{binary}::{t}=FAIL (state) {where} before={first.get(t, 'absent')} "
                f"after={after.get(t, 'absent')} flips={sum(f == t for f, _ in flips)}"
            )
        for t, line in flips:
            if t not in state:
                self.emit(line)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--lane", default="1/1", help="I/N: lane I of N")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--leg", help="sweep the lane's runs of this leg, in its container")
    mode.add_argument("--list-legs", action="store_true", help="print the legs the lane needs")
    mode.add_argument("--list", action="store_true", help="print every selected run")
    parser.add_argument("--exes", type=Path, help="prebuilt executables, `<binary> <path>` per line")
    opts = parser.parse_args(argv)
    try:
        lane, lanes = (int(x) for x in opts.lane.split("/"))
        if not 1 <= lane <= lanes:
            raise ValueError
    except ValueError:
        print(f"FATAL: --lane {opts.lane} is not I/N with 1 <= I <= N", flush=True)
        return 2
    if lanes != 1:
        print(f"FATAL: --lane {opts.lane}: {ONE_LANE}", flush=True)
        return 2
    try:
        return sweep(opts, lane, lanes)
    except Fatal as exc:
        print(f"FATAL: {exc}", flush=True)
        return 2


def select(lane: int, lanes: int, main_go: str, sets: dict) -> dict[str, list[Run]]:
    """The lane's binaries and their runs, every run's leg one env_flip.go can build."""
    targets, invocations = discover(main_go)
    registered = registered_legs()
    selected: dict[str, list[Run]] = {}
    for binary in lane_share(sorted(sets), lane, lanes):
        runs = leg_runs(binary, targets, invocations)
        if runs is None:
            print(f"note {binary}: the tree has no such test target; its sets are read by none")
            continue
        if not runs:
            raise Fatal(f"{binary} has variable sets and no Dagger line runs it")
        for run in runs:
            if run.leg not in registered:
                raise Fatal(
                    f"{binary} is run by `{run.leg}`, and {ENV_FLIP_GO} has no container for it "
                    f'(no `case "{run.leg}":` in `envFlipContainer`)'
                )
        selected[binary] = runs
    if not selected:
        raise Fatal(f"lane {lane}/{lanes} selected no binary")
    return selected


def sweep(opts, lane: int, lanes: int) -> int:
    sets, outside, silent, ambiguous = SETS.read_sets()
    for rel in outside:
        print(f"note {rel}: under no src/ or tests/; its sets are read by none")
    if not sets:
        raise Fatal("tools/env-flip-sets.py read no set; the reader went blind")
    problems = ambiguous + SETS.listing_problems(sets, silent)
    if problems:
        raise Fatal("; ".join(problems))
    main_go = (ROOT / ".dagger" / "main.go").read_text(encoding="utf-8")
    opt_ins = legs_opt_ins(main_go)
    selected = select(lane, lanes, main_go, sets)
    budgets = read_budgets()
    problems = budget_problems(sorted(selected), budgets)
    if problems:
        raise Fatal("; ".join(problems))

    if opts.list_legs:
        for leg in sorted({r.leg for runs in selected.values() for r in runs}):
            print(f"leg {leg}")
        return 0
    if opts.list:
        for binary, runs in selected.items():
            for r in runs:
                print(f"select {binary} run={r.label} leg={r.leg} sets={len(sets[binary])}")
        return 0

    mine = {b: [r for r in runs if r.leg == opts.leg] for b, runs in selected.items()}
    mine = {b: runs for b, runs in mine.items() if runs}
    if not mine:
        raise Fatal(f"lane {lane}/{lanes} makes no run of `{opts.leg}`")
    bound = sorted({v for runs in mine.values() for r in runs for v in r.services})
    missing = [v for v in bound if not os.environ.get(v)]
    if missing:
        raise Fatal(
            f"`{opts.leg}` binds " + ", ".join(missing)
            + ", which is not set here: this is not that leg's container"
        )
    for binary, runs in mine.items():
        for r in runs:
            print(f"select {binary} run={r.label} leg={r.leg} sets={len(sets[binary])}")

    sweep_ = Sweep(sets, opt_ins)
    if opts.exes:
        exes = dict(
            line.split(None, 1) for line in opts.exes.read_text().splitlines() if line.strip()
        )
        build_failures: list[str] = []
    else:
        exes, build_failures = build(sorted(mine))
    for line in build_failures:
        sweep_.emit(line)
    started_all = time.monotonic()
    for binary, runs in mine.items():
        exe = exes.get(binary)
        if exe is None:
            sweep_.emit(f"{binary}=FAIL (not built)")
            continue
        started = time.monotonic()
        sweep_.deadline = started + budgets[binary]
        try:
            sweep_.binary(binary, exe.strip(), runs, sets[binary])
        except BudgetSpent:
            sweep_.emit(f"{binary}=FAIL (timeout) budget={budgets[binary]}s leg={opts.leg}")
        print(f"time {binary}: {time.monotonic() - started:.0f}s", flush=True)
    failures = len(sweep_.lines)
    print(
        f"env-flip lane {lane}/{lanes} leg {opts.leg}: {len(mine)} binaries, "
        f"{failures} failure line(s), {time.monotonic() - started_all:.0f}s",
        flush=True,
    )
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
