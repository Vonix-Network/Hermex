#!/usr/bin/env bash
# Token-efficient upstream trigger for the Hermes Rust port.
#
# Run by `hermes cron --no-agent --script` (hourly). It is deterministic and uses no LLM
# tokens on ticks where the pinned upstream tag is current. When GitHub publishes a newer
# stable Hermes release, it launches ONE single-lane OMP agent (deploy/DeepSeek) in the shared
# checkout to run the upstream catch-up: re-pin, measure, Ln checklist/ADR, parity docs,
# targeted port + tests, gate/verify, version/changelog, `v<tag>-rs` tag/push/CI/release.
set -u
REPO="${HERMEX_REPO:-/home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion}"
STATE_DIR="${HERMEX_WATCH_STATE_DIR:-$HOME/.hermes/profiles/murphy/work/coordination/hermes-upstream-watch}"
PIN_FILE="$REPO/parity/UPSTREAM-PIN.json"
BRIEF_TEMPLATE_DIR="$STATE_DIR"
OMP_BIN="${OMP_BIN:-omp}"
OMP_MODEL="${OMP_MODEL:-deploy/deepseek-ai/deepseek-v4.1-flash-1214}"
OMP_THINKING="${OMP_THINKING:-high}"
REPO_UPSTREAM="${HERMES_UPSTREAM_REPO:-NousResearch/hermes-agent}"
mkdir -p "$STATE_DIR"
LOCK_DIR="$STATE_DIR/.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    # Another tick is running; remain silent.
    exit 0
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT

# Pinned upstream tag from the repo.
pinned=""
if [ -f "$PIN_FILE" ]; then
    pinned=$(sed -n 's/.*"tag"[[:space:]]*:[[:space:]]*"\(v[0-9][^"]*\)".*/\1/p' "$PIN_FILE" | head -1)
fi
if [ -z "$pinned" ]; then
    pinned=$(sed -n 's/.*Upstream oracle.*tag `\(v[0-9][^`]*\)`.*/\1/p' "$REPO/PORT-CHECKLIST.md" 2>/dev/null | head -1)
fi
[ -n "$pinned" ] || exit 0

# Latest stable upstream GitHub release tag (stable output when cached).
latest="${HERMES_UPSTREAM_LATEST_OVERRIDE:-}"
if [ -z "$latest" ]; then
    if command -v curl >/dev/null 2>&1; then
        latest=$(curl -fsSL --max-time 20 \
            -H "Accept: application/vnd.github+json" \
            -H "User-Agent: hermex-upstream-omp-watch" \
            "https://api.github.com/repos/${REPO_UPSTREAM}/releases/latest" 2>/dev/null \
            | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)
    fi
    if [ -z "$latest" ]; then
        latest=$(timeout 30 git ls-remote --tags "https://github.com/${REPO_UPSTREAM}.git" 'v*' 2>/dev/null \
            | sed 's#.*refs/tags/##' \
            | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' \
            | sort -V | tail -1)
    fi
    [ -n "$latest" ] && printf '%s\n' "$latest" > "$STATE_DIR/latest.txt.tmp" 2>/dev/null \
        && mv "$STATE_DIR/latest.txt.tmp" "$STATE_DIR/latest.txt" 2>/dev/null
fi
if [ -z "${latest:-}" ]; then
    [ -f "$STATE_DIR/latest.txt" ] && latest=$(head -1 "$STATE_DIR/latest.txt")
fi
[ -n "${latest:-}" ] || exit 0
case "$latest" in
    v[0-9]*.[0-9]*.[0-9]*) ;;
    *) exit 0 ;;
esac

STATE_FILE="$STATE_DIR/omp-update.state"
state_tag=""; state_pid=""; state_reported=""
if [ -f "$STATE_FILE" ]; then
    state_tag=$(sed -n 's/^tag=//p' "$STATE_FILE" | head -1)
    state_pid=$(sed -n 's/^pid=//p' "$STATE_FILE" | head -1)
    state_reported=$(sed -n 's/^reported=//p' "$STATE_FILE" | head -1)
fi

if [ "$latest" = "$pinned" ]; then
    # Caught up: clear old launch state silently (no output => no delivery, no agent).
    rm -f "$STATE_FILE" 2>/dev/null || true
    exit 0
fi
# Only newer upstream tags trigger (ignore a rollback/older cached value).
if [ "$(printf '%s\n%s\n' "$pinned" "$latest" | sort -V | tail -1)" != "$latest" ]; then
    exit 0
fi

if [ "$state_tag" = "$latest" ]; then
    # Already launched for this release. Stay silent while OMP is running; report a dead
    # run once so the owner knows it stopped without finishing the pin.
    if [ -n "$state_pid" ] && kill -0 "$state_pid" 2>/dev/null; then
        exit 0
    fi
    if [ "$state_reported" != "1" ]; then
        printf 'tag=%s\npid=%s\nreported=1\n' "$latest" "$state_pid" > "$STATE_FILE"
        printf 'Hermes upstream watch: OMP update stream for %s ended before re-pinning (pinned=%s). Log: %s/omp-update-%s.log\n' \
            "$latest" "$pinned" "$STATE_DIR" "$latest"
    fi
    exit 0
fi

BRIEF="$STATE_DIR/BRIEF-$latest.md"
SESSION_DIR="$STATE_DIR/session-$latest"
LOG="$STATE_DIR/omp-update-$latest.log"
cat > "$BRIEF" <<EOF
Upstream Hermes release update stream (triggered by GitHub release \`$latest\`).

You are a single coding lane. Do NOT delegate to subagents, do not spawn parallel workers, and do not create git worktrees. Work only in the shared checkout:
  $REPO
Current pinned upstream tag in parity/UPSTREAM-PIN.json: $pinned
Triggering upstream GitHub release tag: $latest

Follow the existing repo conventions (read PORT-CHECKLIST.md header, PORT-DECISIONS.md D1/D16/D17/D18, PORT_STATUS.md, and scripts/parity/*). Steps:
1. Create/refresh the read-only oracle at /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-$latest at tag \`$latest^{}\` (record tag object, commit, tree). Measure the delta vs $pinned (shortstat, top changed dirs, Python LOC). If $latest is not actually newer than $pinned, stop with a one-line no-op.
2. Re-pin PORT-CHECKLIST.md / PORTING.md / PORT_DECISIONS.md (new ADR pin) / parity/UPSTREAM-PIN.json / scripts/parity defaults; add the next L-number checklist section grounded in the real diff; update CHANGELOG.md with the v$latest-rs section.
3. Refresh parity evidence against the new oracle: record-cases corpus + src/cli/help/version.txt/INSTALL_DIR/frontdoor constants, obligations inventory/summary, cli-coverage, reconcile-obligations, port-map, RULES.md, then scripts/parity/docs-check.sh.
4. Bump version/package identity to upstream base version "\${latest#v}-rs" (Cargo.toml/lock, packaging/VERSION, AppxManifest numeric, clap/ACP/operations/provider catalog + tests). Keep Hermex/Hermes by Zeryn Agents identity (D16).
5. Port the upstream delta for the changed surfaces with targeted edits and tests (sequential single lane; use scripts/grep/targeted tests; don't re-read whole upstream files; no long logs). Respect D18/D20 Hermex isolation. Never fabricate verification.
6. Keep local cycles fast: run cargo fmt --all -- --check + targeted tests for changed modules only; commit in focused increments and push branch/tag so GitHub CI runs the full all-targets gate + release build (workflow jobs gate/build/release). Do not burn a 25-minute local full gate unless CI is unavailable or a failure needs local reproduction; if the tag CI gate fails, fix, push branch, move/retag or cut the next tag after green.
7. Tag v<upstream>-rs (e.g. v\${latest#v}-rs; for patch fixes between upstream releases use -pN-rs), push branch and tag to Vonix-Network/hermes-rust-port, verify GitHub CI/release assets, and report short status: commit/tag, gate result, changed areas, remaining items.
EOF
mkdir -p "$SESSION_DIR"
(
    cd "$REPO" || exit 1
    nohup "$OMP_BIN" -p --no-pty --no-title --approval-mode=yolo \
        --model "$OMP_MODEL" --thinking "$OMP_THINKING" \
        --cwd "$REPO" --session-dir "$SESSION_DIR" @"$BRIEF" \
        > "$LOG" 2>&1
) &
pid=$!
printf 'tag=%s\npid=%s\nstarted=%s\nreported=0\n' "$latest" "$pid" "$(date -u +%FT%TZ)" > "$STATE_FILE"
printf 'Hermes upstream watch: launched single-lane OMP update stream for %s (pinned=%s). pid=%s log=%s\n' \
    "$latest" "$pinned" "$pid" "$LOG"
exit 0
