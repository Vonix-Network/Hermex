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

# Branded console TUI; redirected/CI/NO_COLOR runs fall back to the existing plain output.
TUI=0
if [ -z "${HERMEX_NO_TUI:-}" ] && [ "${HERMEX_FORCE_TUI:-}" = "1" ]; then
    TUI=1
elif [ -t 1 ] && [ -z "${CI:-}" ] && [ -z "${HERMEX_NO_TUI:-}" ] && [ -z "${NO_COLOR:-}" ]; then
    TUI=1
fi
TUI_STEPS=("Validate package" "Install hermex binary and launcher" "Install bundled skills" "Self-verify installation")
TUI_STATES=(pending pending pending pending)
TUI_DETAILS=("" "" "" "")
TUI_TITLE="Hermex for Linux | per-user install"

tui_render() {
    [ "$TUI" = 1 ] || return 0
    if [ -t 1 ]; then printf '\033[2J\033[H'; fi
    printf '\n=== HERMEX  Installer ===\n'
    printf '  %s\n' "$TUI_TITLE"
    local i=0 marker
    while [ "$i" -lt "${#TUI_STEPS[@]}" ]; do
        case "${TUI_STATES[$i]}" in
            active) marker="[>]" ;;
            done) marker="[ok]" ;;
            failed) marker="[!!]" ;;
            *) marker="[ ]" ;;
        esac
        printf '  %s %02d. %s\n' "$marker" "$((i + 1))" "${TUI_STEPS[$i]}"
        if [ -n "${TUI_DETAILS[$i]}" ]; then printf '         %s\n' "${TUI_DETAILS[$i]}"; fi
        i=$((i + 1))
    done
    printf '  Keyboard: Ctrl+C cancels before installation starts.\n'
}
tui_step() {
    local idx="$1" state="$2" detail="${3:-}"
    [ "$TUI" = 1 ] || return 0
    TUI_STATES[$idx]="$state"
    TUI_DETAILS[$idx]="$detail"
    tui_render
}
tui_progress() {
    local idx="$1" pct="$2" detail="${3:-}" filled i bar=""
    [ "$TUI" = 1 ] || return 0
    [ "$pct" -gt 100 ] && pct=100
    [ "$pct" -lt 0 ] && pct=0
    filled=$((pct * 24 / 100))
    i=0
    while [ "$i" -lt 24 ]; do
        if [ "$i" -lt "$filled" ]; then bar="${bar}#"; else bar="${bar}-"; fi
        i=$((i + 1))
    done
    tui_step "$idx" active "[$bar] $(printf '%3d' "$pct")%  $detail"
}
tui_finish() {
    local ok="$1" message="$2" next="${3:-}"
    [ "$TUI" = 1 ] || return 0
    tui_render
    printf '\n'
    if [ "$ok" = "1" ]; then printf '  [ok] %s\n' "$message"; else printf '  [!!] %s\n' "$message"; fi
    if [ -n "$next" ]; then printf '%s\n' "$next"; fi
}
if [ "$TUI" = 1 ]; then
    trap 'tui_finish 0 "Installation failed" "Nothing was installed; review the error and re-run."' ERR
fi

BIN=""
for candidate in "$SOURCE_DIR/hermex" "$SOURCE_DIR/hermex.exe" "$SOURCE_DIR/hermes-agent-rs"; do
    if [ -x "$candidate" ]; then BIN="$candidate"; break; fi
done
if [ -z "$BIN" ]; then
    echo "Hermex binary not found in $SOURCE_DIR (expected hermex)" >&2
    exit 1
fi
tui_step 0 done "Source: $BIN"
LIBDIR="$PREFIX/lib/hermex"
tui_step 1 active "Preparing $LIBDIR"
tui_progress 1 30 "creating directories"
mkdir -p "$LIBDIR" "$PREFIX/bin"
tui_progress 1 60 "installing hermex"
install -m 0755 "$BIN" "$LIBDIR/hermex"
ln -sf hermex "$LIBDIR/hermes-agent-rs"
tui_progress 1 100 "binary installed"
tui_step 1 done "Installed $LIBDIR/hermex"
tui_step 2 active "Copying bundled skills"
if [ -d "$SOURCE_DIR/skills" ]; then
    rm -rf "$LIBDIR/skills"
    cp -R "$SOURCE_DIR/skills" "$LIBDIR/skills"
fi
tui_step 2 done "Bundled skills and docs installed"
for doc in README.md CHANGELOG.md PORTING.md LICENSE THIRD-PARTY-NOTICES.md; do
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
tui_step 3 active "Checking installed --version"
installed_version="$("$LIBDIR/hermex" --version 2>&1 | head -n 1 || true)"
case "$installed_version" in
    Hermex\ v*) tui_step 3 done "Verified: $installed_version" ;;
    *) echo "Self-verification failed: installed hermex --version did not report a Hermex version: $installed_version" >&2; tui_step 3 failed "Self-verification failed"; exit 1 ;;
esac
if [ "$TUI" = 1 ]; then trap - ERR; fi
echo "Self-verified: $installed_version"
echo "Hermex installed:"
echo "  command:  $PREFIX/bin/hermex"
echo "  lib:      $LIBDIR"
echo "  profile:  \${HERMEX_HOME:-\$HOME/.hermex} (isolated Hermex profile)"
echo "  ensure $PREFIX/bin is on PATH; existing ~/.hermes is untouched."
tui_finish 1 "Hermex is installed" "Next steps:
  - Run: $PREFIX/bin/hermex --version
  - Profile: \${HERMEX_HOME:-\$HOME/.hermex} (your existing .hermes is untouched)"
