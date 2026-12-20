#!/usr/bin/env bash
# Hermex Linux uninstaller — removes the installed Hermex launcher/library; keeps ~/.hermex unless --purge.
set -euo pipefail
PREFIX="${PREFIX:-$HOME/.local}"
PURGE=0
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) PREFIX="$2"; shift 2 ;;
        --purge) PURGE=1; shift ;;
        -h|--help) sed -n '2,6p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
rm -f "$PREFIX/bin/hermex"
rm -rf "$PREFIX/lib/hermex"
echo "Hermex binaries removed from $PREFIX"
if [ "$PURGE" = "1" ]; then
    rm -rf "$HOME/.hermex"
    echo "Purged $HOME/.hermex"
else
    echo "Kept $HOME/.hermex (use --purge to delete it)"
fi
