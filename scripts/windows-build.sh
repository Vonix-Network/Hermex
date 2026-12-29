#!/usr/bin/env bash
# Cross-check or cross-build Hermex (Hermes Agent Rust candidate) for Windows.
#
# Default action is a release build for x86_64-pc-windows-gnu:
#   cargo build --release --offline --locked --target x86_64-pc-windows-gnu
# Use --check to compile-check without linking / codegen:
#   cargo check --all-targets --offline --locked --target x86_64-pc-windows-gnu
#
# Prerequisites (on the Linux build host):
#   1. Rust target installed:
#        rustup target add x86_64-pc-windows-gnu
#   2. MinGW-w64 cross toolchain providing x86_64-w64-mingw32-gcc (and the
#      corresponding linker). rusqlite has features = ["bundled"], so the
#      SQLite C amalgamation is compiled by the cross C compiler during the
#      build; the final binary does not need a system sqlite3.dll.
#   3. All crates present locally (cargo fetch or a vendor/cache config), because
#      the build keeps --offline --locked. Run `cargo fetch` once with network
#      access if the cache is empty.
#
# Notes:
#   - A dedicated target directory is used by default so parallel Linux lanes
#     are not disturbed; override with --target-dir or HERMES_WIN_TARGET_DIR.
#   - The library and binary compile for x86_64-pc-windows-gnu (see
#     docs/WINDOWS-PORT-AUDIT.md); the script exits with cargo's status so any
#     regression log can be captured. Install/uninstall scripts live in
#     packaging/windows/.
set -euo pipefail

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
TARGET=x86_64-pc-windows-gnu
MODE=build
JOBS=${CARGO_BUILD_JOBS:-}
TARGET_DIR=${HERMES_WIN_TARGET_DIR:-${CARGO_TARGET_DIR:-$HOME/.cache/hermes-agent-rs/target-win}}

die() { printf 'hermes-windows-build: error: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Usage: scripts/windows-build.sh [--check] [--target-dir DIR] [--jobs N] [--help]

  --check             run `cargo check --all-targets` for x86_64-pc-windows-gnu
                      (default: `cargo build --release` for x86_64-pc-windows-gnu)
  --target-dir DIR    cargo target directory (default: $HERMES_WIN_TARGET_DIR or
                      $CARGO_TARGET_DIR or $HOME/.cache/hermes-agent-rs/target-win)
  --jobs N            cargo build parallelism (default: inherited CARGO_BUILD_JOBS)
  -h, --help          show this help and prerequisites

Prerequisites:
  - rustup target add x86_64-pc-windows-gnu
  - x86_64-w64-mingw32-gcc on PATH (MinGW-w64 cross toolchain / linker; needed to
    compile the bundled SQLite C amalgamation used by rusqlite)
  - crates already fetched into the local cargo cache or vendor directory; the
    script always passes --offline --locked (run `cargo fetch` once with network
    access if needed)

Cross-builds use a dedicated target directory so parallel Linux lanes are not
disturbed. The expected artifact is:
  <target-dir>/x86_64-pc-windows-gnu/release/hermes-agent-rs.exe
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --check) MODE=check ;;
    --target-dir)
      [ $# -ge 2 ] || die "--target-dir requires a value"
      TARGET_DIR=$2
      shift
      ;;
    --target-dir=*) TARGET_DIR=${1#--target-dir=} ;;
    --jobs)
      [ $# -ge 2 ] || die "--jobs requires a value"
      JOBS=$2
      shift
      ;;
    --jobs=*) JOBS=${1#--jobs=} ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
  shift
done

command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"
command -v rustc >/dev/null 2>&1 || die "rustc is not on PATH"

if command -v rustup >/dev/null 2>&1; then
  if ! rustup target list --installed | grep -qx "$TARGET"; then
    die "Rust target $TARGET is not installed; run: rustup target add $TARGET"
  fi
fi
# Verify std is present for the target even when rustup is unavailable.
TARGET_LIBDIR=$(rustc --print target-libdir --target "$TARGET" 2>/dev/null || true)
if [ -z "$TARGET_LIBDIR" ] || [ ! -d "$TARGET_LIBDIR" ]; then
  die "Rust std for $TARGET is missing; run: rustup target add $TARGET"
fi

command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1 \
  || die "x86_64-w64-mingw32-gcc is not on PATH; install the MinGW-w64 cross toolchain (e.g. gcc-mingw-w64-x86-64 on Debian/Ubuntu)"

if [ -n "$JOBS" ]; then
  case "$JOBS" in
    ''|*[!0-9]*) die "--jobs expects a positive integer, got: $JOBS" ;;
  esac
  export CARGO_BUILD_JOBS="$JOBS"
fi

export CARGO_TARGET_DIR="$TARGET_DIR"
mkdir -p -- "$TARGET_DIR"

printf 'hermes-windows-build: target=%s mode=%s target_dir=%s\n' "$TARGET" "$MODE" "$TARGET_DIR"

if [ "$MODE" = check ]; then
  cargo check --all-targets --offline --locked --target "$TARGET"
  printf 'hermes-windows-build: check passed (no linked binary produced)\n'
else
  cargo build --release --offline --locked --target "$TARGET"
  ARTIFACT="$TARGET_DIR/$TARGET/release/hermes-agent-rs.exe"
  printf 'hermes-windows-build: built %s\n' "$ARTIFACT"
  if command -v x86_64-w64-mingw32-objdump >/dev/null 2>&1; then
    printf 'hermes-windows-build: DLL imports (verify no unexpected runtime DLLs):\n'
    x86_64-w64-mingw32-objdump -p "$ARTIFACT" | awk '/DLL Name:/ {print "  " $3}' || true
  fi

  # Stage the per-user Hermex Windows distribution: exe + packaging scripts + bundled skills.
  DIST_DIR="$ROOT/dist/windows"
  STAGE_DIR="$DIST_DIR/hermex-windows-x64"
  ZIP_PATH="$DIST_DIR/hermex-windows-x64.zip"
  mkdir -p -- "$STAGE_DIR"
  cp -f -- "$ARTIFACT" "$STAGE_DIR/hermex.exe"
  rm -rf -- "$STAGE_DIR/skills"
  cp -R -- "$ROOT/skills" "$STAGE_DIR/skills"
  cp -f -- "$ROOT/packaging/windows/install.ps1" \
           "$ROOT/packaging/windows/uninstall.ps1" \
           "$ROOT/packaging/windows/hermex-tray.ps1" \
           "$ROOT/packaging/windows/start-hermex.cmd" \
           "$ROOT/packaging/windows/README.md" \
           "$ROOT/LICENSE" \
           "$ROOT/THIRD-PARTY-NOTICES.md" \
           "$STAGE_DIR/"
  if command -v zip >/dev/null 2>&1; then
    rm -f -- "$ZIP_PATH"
    (cd -- "$STAGE_DIR" && zip -r -q "$ZIP_PATH" .)
    printf 'hermes-windows-build: staged %s\n' "$ZIP_PATH"
  else
    printf 'hermes-windows-build: zip not found; stage manually with PowerShell: Compress-Archive -Path "%s\\*" -DestinationPath "%s"\n' "$STAGE_DIR" "$ZIP_PATH" >&2
  fi
fi
