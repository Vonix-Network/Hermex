#!/usr/bin/env bash
# Preflight a git worktree before handing it to a coding worker.
#
# WHY THIS EXISTS: `rust-toolchain.toml` is host-neutral (`channel = "1.99.1"`),
# so a fresh `git worktree add` resolves to the MSVC toolchain on this host,
# which has no MSVC linker. The build then dies inside `link.exe` with
# `icu_normalizer_data` / `zmij` build-script errors that look like broken code
# but are purely toolchain resolution. Workers burn their whole budget on it and
# exit 1 having changed nothing. Run this before every dispatch.
#
# Usage: preflight-worktree.sh <worktree-path>
set -uo pipefail

WT="${1:?usage: preflight-worktree.sh <worktree-path>}"
MINGW="/c/Users/Pargon/AppData/Local/Microsoft/WinGet/Packages/BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe/mingw64/bin"
export PATH="$MINGW:$HOME/.cargo/bin:$PATH"

fail=0
say() { printf '%-42s %s\n' "$1" "$2"; }

[ -d "$WT" ] || { say "worktree exists" "FAIL ($WT)"; exit 1; }
say "worktree exists" "PASS"

# 1. toolchain override — the failure this script exists to catch.
# `rustup override list` prints native Windows paths (`C:\Users\...`) while the
# caller passes an MSYS path (`/c/Users/...`), so normalise both to the same
# lowercase forward-slash form with a drive prefix before comparing.
norm() {
  sed -e 's|\\|/|g' \
      -e 's|^/\([a-zA-Z]\)/|\1:/|' \
      -e 's|//*|/|g' \
      -e 's/[[:space:]]*$//' \
      | tr '[:upper:]' '[:lower:]'
}
WT_NORM=$(printf '%s' "$WT" | norm)
if ( cd "$WT" && rustup override list 2>/dev/null | norm | grep -qF "$WT_NORM" ); then
  say "rustup override set" "PASS"
else
  say "rustup override set" "FAIL -> rustup override set 1.99.1-x86_64-pc-windows-gnu"
  fail=1
fi

# 2. the toolchain actually resolves to GNU, not MSVC
host=$( cd "$WT" && rustc -vV 2>/dev/null | awk '/^host:/{print $2}' )
case "$host" in
  *windows-gnu) say "rustc host" "PASS ($host)" ;;
  *)            say "rustc host" "FAIL ($host — need *windows-gnu)"; fail=1 ;;
esac

# 3. a real link works — build one tiny crate, not the whole workspace
if ( cd "$WT" && cargo build -p hermes-core >/dev/null 2>&1 ); then
  say "link smoke test (hermes-core)" "PASS"
else
  say "link smoke test (hermes-core)" "FAIL — MSVC linker or missing MinGW"
  fail=1
fi

# 4. no leftover scratch probes from a dead worker
leftovers=$( cd "$WT" && git status --porcelain 2>/dev/null | grep -c . )
if [ "$leftovers" -eq 0 ]; then
  say "clean tree" "PASS"
else
  say "clean tree" "WARN ($leftovers changed paths — inspect before dispatch)"
fi

echo
if [ "$fail" -eq 0 ]; then echo "PREFLIGHT: PASS — safe to dispatch"; else echo "PREFLIGHT: FAIL — do NOT dispatch"; fi
exit "$fail"
