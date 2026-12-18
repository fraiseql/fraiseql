#!/usr/bin/env bash
# ci-target-cap.sh — clear a Rust leg's target volume when it holds more than its cap.
#
# Usage: ci-target-cap.sh <target-dir> <cap-bytes>
#
# The Dagger engine keeps its cache under one size budget and, past it, throws away the
# least recently used volumes whole. An integration target volume grows with every suite
# and feature set built into it, so an unbounded one pushes the others out (the preflight
# volume first) and is itself thrown away. Run once per leg by tools/ci-stamp-sources.sh
# before the leg builds, this keeps an integration volume under its cap: over the cap, the
# volume is emptied and the leg builds from cold; under it, nothing is touched.
#
# The size counts what the target holds on disk, symlinks not followed and other file
# systems not entered. Clearing removes each entry of the target with `rm -rf`, which
# removes a symlink and never what it names, and keeps the directory itself (a mount point
# in a leg). A target that is itself a symlink is left alone. The measure and the clearing
# each say how long they took.
#
# A failure here never fails the leg: it is reported as a warning and the leg goes on.
set -uo pipefail

if [[ $# -ne 2 || ! "$2" =~ ^[0-9]+$ ]]; then
    echo "usage: ci-target-cap.sh <target-dir> <cap-bytes>" >&2
    exit 2
fi
dir="$1"
cap="$2"

warn() { echo "::warning::ci-target-cap: $1" >&2; }
now() { date +%s.%N; }
took() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.1fs", b - a }'; }

if [[ -L "${dir}" ]]; then
    warn "${dir} is a symlink; not measured, not cleared"
    exit 0
fi
if [[ ! -d "${dir}" ]]; then
    echo "ci-target-cap: ${dir} does not exist yet; nothing to measure"
    exit 0
fi

start="$(now)"
if ! size="$(du -s -x -P --block-size=1 -- "${dir}" | cut -f1)" || [[ ! "${size}" =~ ^[0-9]+$ ]]; then
    warn "could not measure ${dir}; left alone"
    exit 0
fi
measured="$(took "${start}" "$(now)")"

if [[ "${size}" -le "${cap}" ]]; then
    echo "ci-target-cap: ${dir} holds ${size} bytes, cap ${cap}: left alone (measured in ${measured})"
    exit 0
fi

start="$(now)"
if ! find "${dir}" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +; then
    warn "could not clear all of ${dir}"
fi
echo "ci-target-cap: ${dir} holds ${size} bytes, cap ${cap}: cleared in $(took "${start}" "$(now)") (measured in ${measured})"
