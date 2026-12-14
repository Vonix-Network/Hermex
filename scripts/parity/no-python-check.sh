#!/usr/bin/env bash
# Prove the candidate binary is standalone: no Python linkage, no Python subprocess fallback.
#
# Usage: scripts/parity/no-python-check.sh [path-to-binary]
set -uo pipefail

REPO=$(cd "$(dirname "$0")/../.." && pwd)
BIN=${1:-${CARGO_TARGET_DIR:-$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target}/debug/hermes-agent-rs}

[ -x "$BIN" ] || { echo "NO_PYTHON_FAIL missing binary: $BIN" >&2; exit 2; }

fail=0

if ldd "$BIN" 2>/dev/null | grep -qi 'python'; then
  echo "NO_PYTHON_FAIL binary links against python:"
  ldd "$BIN" | grep -i python
  fail=1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for stub in python python3 python3.14; do
  cat > "$work/$stub" <<'EOF'
#!/bin/sh
echo "python stub invoked: $0 $*" >&2
exit 127
EOF
  chmod +x "$work/$stub"
done

HOME_DIR="$work/home"
mkdir -p "$HOME_DIR/.hermes"
chmod 700 "$HOME_DIR" "$HOME_DIR/.hermes"

# Expected exit codes are part of the contract: `tools list` reproduces the pinned oracle's
# recorded abort byte for byte (see PORT-DECISIONS D5), so it exits 1 by design. What this check
# forbids is the *binary invoking Python*, not the oracle's failure being reproduced as text.
check_case() {
  local args=$1 expected=$2
  # shellcheck disable=SC2086
  local out rc
  out=$(env -i PATH="$work:/usr/bin:/bin" HOME="$HOME_DIR" HERMES_HOME="$HOME_DIR/.hermes" \
        "$BIN" $args 2>&1)
  rc=$?
  if [ "$rc" -ne "$expected" ]; then
    echo "NO_PYTHON_FAIL '$args' exited $rc (expected $expected)"
    printf '%s\n' "$out" | head -5
    fail=1
  fi
  if printf '%s' "$out" | grep -q 'python stub invoked'; then
    echo "NO_PYTHON_FAIL '$args' shelled out to python"
    fail=1
  fi
}

check_case "--version" 0
check_case "doctor --help" 0
check_case "tools list" 1
check_case "tools list --json" 0

if [ "$fail" -ne 0 ]; then
  echo "NO_PYTHON_FAIL"
  exit 1
fi
echo "NO_PYTHON_OK standalone binary"
