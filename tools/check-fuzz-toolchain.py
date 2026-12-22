#!/usr/bin/env python3
"""The nightly fuzz.yml builds with is new enough for the workspace's rust-version.

`FUZZ_NIGHTLY` in .github/workflows/fuzz.yml pins a dated nightly, and every fuzz crate
builds the workspace crates it fuzzes. When the workspace's `rust-version` (Cargo.toml)
moves past that nightly's rustc, cargo refuses every target before it compiles, and the
weekly campaign is red with nothing fuzzed.

The gate reads the nightly's version from its date, with no toolchain and no download.
Stable releases follow the six-week train: 1.85.0 on 2025-02-20, and 1.N on that date plus
42 * (N - 85) days. Two weeks after 1.N ships, the nightly is at least 1.(N + 2): beta is
1.(N + 1) and the nightly was bumped past it. The two-week margin makes the bound a floor,
never an overstatement, whatever day of release week the bump lands.

Exit 0 when the floor is at least the workspace's rust-version, and 1 otherwise, or when
the pin is not a dated nightly, or when either value cannot be read.

`FUZZ_TOOLCHAIN_ROOT` points it at another tree (tools/tests/fuzz_toolchain_test.sh).
"""

from __future__ import annotations

import datetime
import os
import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(os.environ.get("FUZZ_TOOLCHAIN_ROOT") or Path(__file__).resolve().parent.parent)
WORKFLOW = Path(".github") / "workflows" / "fuzz.yml"

# The release train's anchor and period.
ANCHOR_MINOR = 85
ANCHOR_DATE = datetime.date(2025, 2, 20)
TRAIN = datetime.timedelta(days=42)
# How long after a stable release the nightly is taken to be two minors ahead of it.
MARGIN = datetime.timedelta(days=14)


def release_date(minor: int) -> datetime.date:
    return ANCHOR_DATE + TRAIN * (minor - ANCHOR_MINOR)


def nightly_floor(day: datetime.date) -> int | None:
    """The least minor a nightly of `day` can be, or None before the anchor's margin."""
    if day < ANCHOR_DATE + MARGIN:
        return None
    shipped = ANCHOR_MINOR + (day - MARGIN - ANCHOR_DATE).days // TRAIN.days
    return shipped + 2


def main() -> int:
    workflow = (ROOT / WORKFLOW).read_text(encoding="utf-8")
    pins = re.findall(r"^\s*FUZZ_NIGHTLY:\s*(\S+)\s*$", workflow, flags=re.MULTILINE)
    if len(pins) != 1:
        print(f"ERROR: {WORKFLOW} sets FUZZ_NIGHTLY {len(pins)} times, not once")
        return 1
    pin = pins[0]
    dated = re.fullmatch(r"nightly-(\d{4})-(\d{2})-(\d{2})", pin)
    if not dated:
        print(f"ERROR: {WORKFLOW} pins FUZZ_NIGHTLY to '{pin}', not a dated nightly-YYYY-MM-DD")
        return 1
    day = datetime.date(*(int(part) for part in dated.groups()))

    manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    declared = manifest.get("workspace", {}).get("package", {}).get("rust-version")
    version = re.fullmatch(r"1\.(\d+)(?:\.\d+)?", declared or "")
    if not version:
        print(f"ERROR: Cargo.toml's [workspace.package] rust-version is '{declared}', not 1.N[.P]")
        return 1
    needed = int(version.group(1))

    floor = nightly_floor(day)
    if floor is None or floor < needed:
        shown = "unknown" if floor is None else f"1.{floor}"
        print(
            f"ERROR: FUZZ_NIGHTLY {pin} is rustc {shown} at least, and the workspace needs "
            f"rust-version {declared}: cargo refuses every fuzz target on it."
        )
        print(
            f"       Pin a nightly dated {release_date(needed - 2) + MARGIN} or later "
            "(and at least two weeks old)."
        )
        return 1
    print(f"OK: FUZZ_NIGHTLY {pin} is rustc 1.{floor} at least; the workspace needs {declared}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
