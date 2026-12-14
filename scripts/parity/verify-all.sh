#!/usr/bin/env bash
# Full acceptance for the Hermes port candidate: single-flight gate, then the recorded CLI corpus.
#
# Usage: scripts/parity/verify-all.sh [--label NAME]
# Exit: 0 only when both the gate and CLI parity pass.
set -uo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
LABEL=verify-all
TARGET=${HERMES_PORT_TARGET_DIR:-$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target}

while [ $# -gt 0 ]; do
  case "$1" in
    --label) LABEL=$2; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

echo "== gate =="
"$REPO/scripts/parity/gate.sh" --repo "$REPO" --target "$TARGET" --label "$LABEL" --wait 3600
gate_rc=$?
if [ "$gate_rc" -ne 0 ]; then
  echo "VERIFY_FAIL gate rc=$gate_rc"
  exit "$gate_rc"
fi

echo "== cli parity =="
CARGO_TARGET_DIR="$TARGET" CARGO_BUILD_JOBS=1 cargo build --offline --locked --manifest-path "$REPO/Cargo.toml" || {
  echo "VERIFY_FAIL build"; exit 1;
}
python3 "$REPO/scripts/parity/diff-cli.py" \
  --cases "$REPO/parity/app-cases" \
  --rust "$TARGET/debug/hermes-agent-rs"
cli_rc=$?

if [ "$cli_rc" -ne 0 ]; then
  echo "VERIFY_FAIL cli_parity rc=$cli_rc"
  exit "$cli_rc"
fi

echo "== standalone (no python) =="
"$REPO/scripts/parity/no-python-check.sh" "$TARGET/debug/hermes-agent-rs" || {
  echo "VERIFY_FAIL no_python"; exit 1;
}

echo "VERIFY_OK gate, cli parity and standalone binary"
