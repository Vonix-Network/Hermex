#!/usr/bin/env bash
# Hermex full runtime harness wrapper (Zeryn-style).
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
if [ "$#" -eq 0 ]; then
    if command -v hermex >/dev/null 2>&1; then BINARY="$(command -v hermex)"
    else BINARY="$HOME/.local/bin/hermex"; fi
    set -- --binary "$BINARY"
fi
exec python3 "$SCRIPT_DIR/hermex_harness.py" "$@"
