#!/usr/bin/env bash
# Run cargo against one of a small number of shared build slots.
#
# Why: each lane used to own a ~7 GB target directory. At 30 lanes that is 210 GB on a disk with
# 35 GB free, and 30 concurrent compiles on 4 cores is thrash, not parallelism. Instead every lane
# shares SLOTS target directories; cargo's own lock plus an flock per slot means at most SLOTS
# compilations run at once, and disk stays bounded.
#
# Usage:
#   scripts/parity/cargo-slot.sh [--slots N] -- <cargo args...>
#   scripts/parity/cargo-slot.sh --list
#
# Example:
#   scripts/parity/cargo-slot.sh -- cargo check --offline --locked
#   scripts/parity/cargo-slot.sh -- cargo test --offline --locked --test media
#
# Exit codes: cargo's own, or 75 when --wait expired without a free slot.
set -uo pipefail

SLOTS=${HERMES_BUILD_SLOTS:-4}
BASE=${HERMES_SLOT_ROOT:-$HOME/.hermes/profiles/murphy/cache/scratch/port-lanes/build-slots}
WAIT=${HERMES_SLOT_WAIT:-3600}

while [ $# -gt 0 ]; do
  case "$1" in
    --slots) SLOTS=$2; shift 2 ;;
    --base) BASE=$2; shift 2 ;;
    --wait) WAIT=$2; shift 2 ;;
    --list) ls -1d "$BASE"/slot* 2>/dev/null; exit 0 ;;
    --) shift; break ;;
    *) break ;;
  esac
done

[ $# -gt 0 ] || { echo "cargo-slot: no cargo command given" >&2; exit 2; }
mkdir -p "$BASE"

# Pick the slot that currently has no lock holder; if all are busy, block on the first one.
chosen=""
for i in $(seq 1 "$SLOTS"); do
  slot="$BASE/slot$i"
  mkdir -p "$slot/target"
  exec 9>"$slot/lock"
  if flock -n 9; then chosen="$slot"; break; fi
  exec 9>&-
done

if [ -z "$chosen" ]; then
  chosen="$BASE/slot1"
  exec 9>"$chosen/lock"
  flock -w "$WAIT" 9 || { echo "SLOT_BUSY: waited ${WAIT}s for a build slot" >&2; exit 75; }
fi

export CARGO_TARGET_DIR="$chosen/target"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1}
echo "SLOT=$(basename "$chosen")" >&2
"$@"
