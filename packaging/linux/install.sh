#!/usr/bin/env bash
# Hermex Linux installer — installs the Hermex Rust binary + bundled skills under a user prefix,
# with the `hermex` command defaulting to the isolated Hermex profile (~/.hermex via HERMEX_HOME).
# It never touches an existing Hermes install/profile (~/.hermes).
set -euo pipefail
PREFIX="${PREFIX:-$HOME/.local}"
SOURCE_DIR=""
while [ $# -gt 0 ]; do
    case "$1" in
        --prefix) PREFIX="$2"; shift 2 ;;
        --source) SOURCE_DIR="$2"; shift 2 ;;
        -h|--help) sed -n '2,8p' "$0"; exit 0 ;;
        *) echo "unknown argument: $1" >&2; exit 2 ;;
    esac
done
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if [ -z "$SOURCE_DIR" ]; then
    SOURCE_DIR="$(cd "$SCRIPT_DIR/../.." && pwd)"
fi
BIN=""
for candidate in "$SOURCE_DIR/hermex" "$SOURCE_DIR/hermex.exe" "$SOURCE_DIR/hermes-agent-rs"; do
    if [ -x "$candidate" ]; then BIN="$candidate"; break; fi
done
if [ -z "$BIN" ]; then
    echo "Hermex binary not found in $SOURCE_DIR (expected hermex)" >&2
    exit 1
fi
LIBDIR="$PREFIX/lib/hermex"
mkdir -p "$LIBDIR" "$PREFIX/bin"
install -m 0755 "$BIN" "$LIBDIR/hermex"
ln -sf hermex "$LIBDIR/hermes-agent-rs"
if [ -d "$SOURCE_DIR/skills" ]; then
    rm -rf "$LIBDIR/skills"
    cp -R "$SOURCE_DIR/skills" "$LIBDIR/skills"
fi
for doc in README.md CHANGELOG.md PORTING.md; do
    [ -f "$SOURCE_DIR/$doc" ] && cp "$SOURCE_DIR/$doc" "$LIBDIR/$doc"
done
cat > "$PREFIX/bin/hermex" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
HERMEX_LIB="${HERMEX_INSTALL_DIR:-$HOME/.local/lib/hermex}"
if [ -n "${HERMEX_LIB_PREFIX:-}" ]; then
    HERMEX_LIB="$HERMEX_LIB_PREFIX/lib/hermex"
fi
export HERMEX_HOME="${HERMEX_HOME:-$HOME/.hermex}"
exec "$HERMEX_LIB/hermex" "$@"
EOF
chmod 0755 "$PREFIX/bin/hermex"
# Record install prefix for the launcher if non-default.
if [ "$PREFIX" != "$HOME/.local" ]; then
    sed -i "s|HERMEX_LIB=\"\${HERMEX_INSTALL_DIR:-\$HOME/.local/lib/hermex}\"|HERMEX_LIB=\"\${HERMEX_INSTALL_DIR:-$LIBDIR}\"|" "$PREFIX/bin/hermex"
fi
echo "Hermex installed:"
echo "  command:  $PREFIX/bin/hermex"
echo "  lib:      $LIBDIR"
echo "  profile:  \${HERMEX_HOME:-\$HOME/.hermex} (isolated Hermex profile)"
echo "  ensure $PREFIX/bin is on PATH; existing ~/.hermes is untouched."
