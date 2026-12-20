#!/usr/bin/env bash
# Convenience entry point matching the Zeryn repo layout (`dev/test-harness.sh`).
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec "$ROOT/scripts/harness/run.sh" "$@"
