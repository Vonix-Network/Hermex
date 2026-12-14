#!/usr/bin/env bash
# Verify every generated parity record matches its generator. Read-only; safe in CI.
#
# Usage: scripts/parity/docs-check.sh [--upstream DIR]
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1

REPO=$(cd "$(dirname "$0")/../.." && pwd)
UPSTREAM=${HERMES_UPSTREAM:-/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.3}

while [ $# -gt 0 ]; do
  case "$1" in
    --upstream) UPSTREAM=$2; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

cd "$REPO"
python3 scripts/parity/drift-check.py --check --upstream "$UPSTREAM"
python3 scripts/parity/port-map.py --check --upstream "$UPSTREAM"
python3 scripts/parity/rules.py --check
python3 scripts/parity/cli-coverage.py --check --upstream "$UPSTREAM"
python3 scripts/parity/reconcile-obligations.py --check --upstream "$UPSTREAM"
echo "DOCS_OK generated parity records are current"
