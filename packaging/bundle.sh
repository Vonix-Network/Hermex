#!/usr/bin/env bash
# Build a deterministic release tarball:
#   hermes-agent-<version>-<target>.tar.gz
# containing bin/hermes, LICENSE, README.md, hermes-agent.service and
# SHA256SUMS. Prints the archive's sha256.
set -euo pipefail

ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
VERSION_FILE="$ROOT/packaging/VERSION"
OUT="$ROOT/dist"
BINARY=""
TARGET=""

die() { printf 'hermes-bundle: error: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Usage: packaging/bundle.sh [--binary PATH] [--out DIR] [--target TRIPLE]

  --binary PATH   hermes binary to package (default: target/release/hermes-agent-rs)
  --out DIR       output directory (default: dist/)
  --target TRIPLE target triple used in the archive name (default: host triple)
  -h, --help      show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --binary) [ $# -ge 2 ] || die "--binary requires a value"; BINARY=$2; shift ;;
    --binary=*) BINARY=${1#--binary=} ;;
    --out) [ $# -ge 2 ] || die "--out requires a value"; OUT=$2; shift ;;
    --out=*) OUT=${1#--out=} ;;
    --target) [ $# -ge 2 ] || die "--target requires a value"; TARGET=$2; shift ;;
    --target=*) TARGET=${1#--target=} ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
  shift
done

[ -f "$VERSION_FILE" ] || die "missing version stamp: $VERSION_FILE"
VERSION=$(head -n 1 "$VERSION_FILE" | tr -d '[:space:]')
[ -n "$VERSION" ] || die "empty version stamp: $VERSION_FILE"

if [ -z "$BINARY" ]; then
  BINARY="$ROOT/target/release/hermes-agent-rs"
fi
[ -x "$BINARY" ] || die "binary is not executable: $BINARY"

if [ -z "$TARGET" ]; then
  case "$(uname -m)" in
    x86_64) TARGET="x86_64-unknown-linux-gnu" ;;
    aarch64|arm64) TARGET="aarch64-unknown-linux-gnu" ;;
    *) TARGET="$(uname -m)-unknown-linux-gnu" ;;
  esac
fi

for member in LICENSE packaging/README.md packaging/hermes-agent.service; do
  [ -f "$ROOT/$member" ] || die "missing bundle member: $ROOT/$member"
done

NAME="hermes-agent-${VERSION}-${TARGET}"
STAGE=$(mktemp -d)
trap 'rm -rf -- "$STAGE"' EXIT HUP INT TERM
PKG="$STAGE/$NAME"
mkdir -p -- "$PKG/bin"

install -m 755 -- "$BINARY" "$PKG/bin/hermes"
install -m 644 -- "$ROOT/LICENSE" "$PKG/LICENSE"
install -m 644 -- "$ROOT/packaging/README.md" "$PKG/README.md"
install -m 644 -- "$ROOT/packaging/hermes-agent.service" "$PKG/hermes-agent.service"

# Fixed member order, content hashes only, no paths outside the package.
(
  cd -- "$PKG"
  sha256sum LICENSE README.md bin/hermes hermes-agent.service > SHA256SUMS
)
chmod 644 -- "$PKG/SHA256SUMS"

mkdir -p -- "$OUT"
ARCHIVE="$OUT/${NAME}.tar.gz"
TMP_ARCHIVE="${ARCHIVE}.tmp"

# --sort/--mtime/--owner make member order and metadata reproducible; gzip -n
# keeps the compressed stream free of host names and timestamps.
tar --sort=name --format=gnu --mtime='@0' --owner=0 --group=0 --numeric-owner \
  -C "$STAGE" -cf - "$NAME" | gzip -n -9 > "$TMP_ARCHIVE"
mv -f -- "$TMP_ARCHIVE" "$ARCHIVE"
chmod 644 -- "$ARCHIVE"

DIGEST=$(sha256sum "$ARCHIVE" | awk '{print $1}')
printf 'archive: %s\n' "$ARCHIVE"
printf 'sha256: %s\n' "$DIGEST"
printf '%s  %s\n' "$DIGEST" "${NAME}.tar.gz" > "${ARCHIVE}.sha256"
