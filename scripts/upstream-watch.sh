#!/usr/bin/env bash
# Deterministic upstream-release watcher for the Hermes Rust port.
#
# Prints ONLY the latest stable upstream Hermes release tag (plus the repo), with no
# timestamps or volatile fields. Hermes cron monitor mode hashes this output: unchanged output
# suppresses the agent run entirely (zero LLM tokens while idle); a new upstream release changes
# the output once and wakes a single update-stream agent run.
set -u
STATE_DIR="${HERMEX_WATCH_STATE_DIR:-$HOME/.hermes/profiles/murphy/work/coordination/hermes-upstream-watch}"
mkdir -p "$STATE_DIR"
CACHE="$STATE_DIR/latest.txt"
REPO="${HERMES_UPSTREAM_REPO:-NousResearch/hermes-agent}"
latest=""

if command -v curl >/dev/null 2>&1; then
    latest=$(curl -fsSL --max-time 20 \
        -H "Accept: application/vnd.github+json" \
        -H "User-Agent: hermex-upstream-watch" \
        "https://api.github.com/repos/${REPO}/releases/latest" 2>/dev/null \
        | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)
fi

if [ -z "$latest" ]; then
    latest=$(timeout 30 git ls-remote --tags "https://github.com/${REPO}.git" 'v*' 2>/dev/null \
        | sed 's#.*refs/tags/##' \
        | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' \
        | sort -V | tail -1)
fi

if [ -n "$latest" ]; then
    printf '%s\n' "$latest" > "$CACHE.tmp" 2>/dev/null && mv "$CACHE.tmp" "$CACHE" 2>/dev/null || true
else
    [ -f "$CACHE" ] && latest=$(head -1 "$CACHE")
fi
[ -z "$latest" ] && latest="unknown"
printf 'latest_upstream_release=%s\nrepo=%s\n' "$latest" "$REPO"
