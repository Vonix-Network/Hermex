#!/usr/bin/env bash
# Single-flight acceptance gate.
#
# Runs fmt + check + all-target tests for the Hermes port candidate, serialized with a
# machine-wide lock. Two concurrent `cargo test --all-targets` runs deadlock the gateway
# suites (observed: gateway_provider_turn parked on a futex for >9 minutes with two
# listening sockets) and starve filesystem/execute-code deadline tests, so every lane and
# every integrator run must come through here.
#
# Usage:
#   scripts/parity/gate.sh [--repo DIR] [--target DIR] [--label NAME]
#
# Exit codes: 0 gate green, non-zero gate failed; 75 = another gate holds the lock.
set -uo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
TARGET=${HERMES_PORT_TARGET_DIR:-$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target}
LABEL=gate
WAIT=0

while [ $# -gt 0 ]; do
  case "$1" in
    --repo) REPO=$2; shift 2 ;;
    --target) TARGET=$2; shift 2 ;;
    --label) LABEL=$2; shift 2 ;;
    --wait) WAIT=$2; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

LOCK=${TARGET%/target}/gate.lock
mkdir -p "$(dirname "$LOCK")" "$TARGET"

exec 9>"$LOCK"
if [ "$WAIT" -gt 0 ]; then
  flock -w "$WAIT" 9 || { echo "GATE_BUSY: waited ${WAIT}s for $LOCK" >&2; exit 75; }
else
  flock -n 9 || { echo "GATE_BUSY: another gate holds $LOCK" >&2; exit 75; }
fi

LOG="$(dirname "$LOCK")/$LABEL.log"
export CARGO_TARGET_DIR="$TARGET"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1}

echo "GATE_START repo=$REPO label=$LABEL target=$TARGET" | tee "$LOG"
cd "$REPO" || exit 2

cargo fmt --all -- --check >>"$LOG" 2>&1 || { echo "GATE_FAIL fmt" | tee -a "$LOG"; exit 1; }
cargo check --all-targets --offline --locked >>"$LOG" 2>&1 || { echo "GATE_FAIL check" | tee -a "$LOG"; exit 1; }
cargo test --all-targets --offline --locked --no-fail-fast >>"$LOG" 2>&1
rc=$?

suites=$(grep -cE '^test result: ok' "$LOG" || true)
passed=$(grep -oE 'test result: ok\. [0-9]+ passed' "$LOG" | awk '{s+=$4} END {print s+0}')
failed=$(grep -E '^test result: FAILED' "$LOG" | wc -l)

if [ "$rc" -eq 0 ]; then
  echo "GATE_OK suites=$suites passed=$passed failed=$failed log=$LOG" | tee -a "$LOG"
else
  echo "GATE_FAIL rc=$rc suites=$suites passed=$passed failed_suites=$failed log=$LOG" | tee -a "$LOG"
  grep -E '^error: [0-9]+ target|test result: FAILED' "$LOG" | tail -5 >>"$LOG"
fi
exit "$rc"
