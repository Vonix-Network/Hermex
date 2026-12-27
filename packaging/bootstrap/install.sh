#!/bin/sh
# Hermex one-command installer for Linux x86_64 (glibc) — official bootstrap.
#
# Downloads the latest Hermex release from GitHub, verifies the published SHA-256
# of the archive, and runs the packaging/linux/install.sh bundled with that
# release. Installs ~/.local/bin/hermex with the profile in ~/.hermex (HERMEX_HOME).
# An existing ~/.hermes is never touched.
#
# Canonical entry point: https://hermex.vonix.network/installer (which pulls this
# script from Vonix-Network/Hermex main), or run this file directly:
#
#   curl -fsSL https://raw.githubusercontent.com/Vonix-Network/Hermex/main/packaging/bootstrap/install.sh | sh
#
# Environment:
#   HERMEX_VERSION   release tag to install (default: latest published release)
#   HERMEX_PREFIX    install prefix (default: ~/.local)
#
# Platforms without a prebuilt binary (macOS, Linux aarch64, musl/Alpine) stop with a
# clear message instead of guessing; see https://github.com/Vonix-Network/Hermex/releases
set -eu

REPO="Vonix-Network/Hermex"
VERSION="${HERMEX_VERSION:-latest}"
UA="hermex-installer/1.0"

say() { printf '%s\n' "$*"; }
die() { printf 'hermex-install: %s\n' "$*" >&2; exit 1; }

os="$(uname -s 2>/dev/null || echo unknown)"
arch="$(uname -m 2>/dev/null || echo unknown)"

case "$os" in
    Linux)
        case "$arch" in
            x86_64|amd64) ;;
            aarch64|arm64) die "no prebuilt Hermex for Linux arm64 yet (x86_64 only today). Track progress: https://github.com/$REPO/releases" ;;
            *) die "unsupported Linux architecture '$arch' (x86_64 only today)." ;;
        esac
        # The prebuilt binary links against glibc: confirm that positively instead of
        # assuming any Linux that is not obviously Alpine/musl is glibc.
        glibc_sig=""
        if command -v getconf >/dev/null 2>&1; then
            glibc_sig="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
        fi
        if [ -z "$glibc_sig" ] && command -v ldd >/dev/null 2>&1; then
            case "$(ldd --version 2>&1 || true)" in
                *"GNU libc"*|*"GLIBC"*) glibc_sig="GNU libc" ;;
            esac
        fi
        if [ -z "$glibc_sig" ]; then
            if [ -f /etc/alpine-release ] || (ldd --version 2>&1 || true) | grep -qi musl; then
                die "this Linux uses musl libc (Alpine and friends); Hermex prebuilt binaries are glibc x86_64 only today."
            fi
            die "could not confirm a glibc runtime on this Linux (no 'getconf GNU_LIBC_VERSION' and no GNU libc 'ldd'); Hermex prebuilt binaries are glibc x86_64 only today."
        fi
        ;;
    Darwin)
        die "macOS has no prebuilt Hermex yet (Windows x64 and Linux x64 today). Track progress: https://github.com/$REPO/releases"
        ;;
    *)
        die "unsupported platform '$os'. Hermex prebuilt binaries cover Windows x64 and Linux x64."
        ;;
esac

command -v curl >/dev/null 2>&1 || die "curl is required to download Hermex."
command -v tar >/dev/null 2>&1 || die "tar is required to unpack Hermex."
command -v bash >/dev/null 2>&1 || die "bash is required by the Hermex Linux installer."
if command -v sha256sum >/dev/null 2>&1; then
    sha_cmd="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
    sha_cmd="shasum -a 256"
else
    die "sha256sum or shasum is required to verify the download."
fi

if [ "$VERSION" = "latest" ]; then
    base="https://github.com/$REPO/releases/latest/download"
else
    base="https://github.com/$REPO/releases/download/$VERSION"
fi

tmp="$(mktemp -d "${TMPDIR:-/tmp}/hermex-install.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Downloading Hermex ($VERSION) from $REPO ..."
# Current releases name the Linux archive hermex-linux-x64.tar.gz; older tags used
# hermes-agent-rs-linux-x64.tar.gz. Try the current name first.
asset=""
for name in hermex-linux-x64.tar.gz hermes-agent-rs-linux-x64.tar.gz; do
    if curl -fsSL --proto '=https' --tlsv1.2 -A "$UA" "$base/$name.sha256" -o "$tmp/$name.sha256" 2>/dev/null; then
        curl -fsSL --proto '=https' --tlsv1.2 -A "$UA" "$base/$name" -o "$tmp/$name" || die "could not download $name from $base."
        asset="$name"
        break
    fi
done
[ -n "$asset" ] || die "no Hermex Linux archive was found in release '$VERSION' at $base."

expect="$(tr -d '\r' < "$tmp/$asset.sha256" | awk '{print tolower($1)}' | head -n 1)"
case "$expect" in
    *[!0-9a-f]*|'') die "published SHA-256 file for $asset is malformed. Nothing was installed." ;;
esac
[ "${#expect}" -eq 64 ] || die "published SHA-256 file for $asset is malformed. Nothing was installed."
actual="$($sha_cmd "$tmp/$asset" | awk '{print tolower($1)}')"
if [ "$actual" != "$expect" ]; then
    die "SHA-256 mismatch for $asset. Expected $expect, got $actual. Nothing was installed."
fi
say "  sha256 ok   $asset"

mkdir -p "$tmp/kit"
tar -xzf "$tmp/$asset" -C "$tmp/kit"
installer="$(find "$tmp/kit" -maxdepth 4 -type f -path '*/packaging/linux/install.sh' | head -n 1)"
[ -n "$installer" ] || die "archive layout not recognised (packaging/linux/install.sh was not found)."
src="$(cd "$(dirname "$installer")/../.." && pwd)"

say "Installing Hermex ..."
if [ -n "${HERMEX_PREFIX:-}" ]; then
    bash "$installer" --source "$src" --prefix "$HERMEX_PREFIX"
else
    bash "$installer" --source "$src"
fi

prefix="${HERMEX_PREFIX:-$HOME/.local}"
case ":$PATH:" in
    *":$prefix/bin:"*) ;;
    *) say "Note: add $prefix/bin to PATH, then run: hermex --version" ;;
esac
say "Profile: ${HERMEX_HOME:-$HOME/.hermex} (your existing ~/.hermes is untouched)"
