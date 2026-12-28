#!/usr/bin/env bash
# One-command Hermex full-agent end-to-end harness.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if [ -z "${HERMEX_BINARY:-}" ]; then
  if [ -f "${LOCALAPPDATA:-}/Programs/Hermex/hermex.exe" ]; then
    export HERMEX_BINARY="${LOCALAPPDATA}/Programs/Hermex/hermex.exe"
  elif [ -f "$REPO_ROOT/target/debug/hermes-agent-rs" ]; then
    export HERMEX_BINARY="$REPO_ROOT/target/debug/hermes-agent-rs"
  elif [ -f "$REPO_ROOT/target/debug/hermes-agent-rs.exe" ]; then
    export HERMEX_BINARY="$REPO_ROOT/target/debug/hermes-agent-rs.exe"
  fi
fi
has_json=0
for arg in "$@"; do [ "$arg" = "--json-out" ] && has_json=1; done
if [ "$has_json" -eq 0 ]; then
  exec python3 -u "$SCRIPT_DIR/agent_e2e.py" --json-out "${HERMEX_HARNESS_REPORT:-$REPO_ROOT/target/agent-e2e-report.json}" "$@"
fi
exec python3 -u "$SCRIPT_DIR/agent_e2e.py" "$@"
