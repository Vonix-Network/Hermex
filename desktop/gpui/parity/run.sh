#!/usr/bin/env bash
# Screenshot parity harness for Hermex GPUI Desktop.
#
# Renders deterministic fixture screens under Xvfb (lavapipe Vulkan), then:
#   1. Compares each shot against the committed baseline in parity/baseline/
#      using normalized RMSE similarity, `1 - RMSE` (regression gate, default
#      threshold 0.985). ImageMagick 6 compatible: no SSIM metric required.
#   2. If ORACLE_DIR points at screenshots captured from the upstream Hermes
#      Desktop (same file names), compares against those too (upstream parity).
#
# Usage:
#   desktop/gpui/parity/run.sh                 # render + compare
#   UPDATE_BASELINE=1 desktop/gpui/parity/run.sh   # refresh baseline shots
#   ORACLE_DIR=/path/to/oracle/shots desktop/gpui/parity/run.sh
#
# Env:
#   HERMEX_GPUI_BIN   binary override (default: target/release, else target/debug)
#   THRESHOLD         minimum similarity (default 0.985)
#   ORACLE_THRESHOLD  minimum similarity vs upstream oracle (default 0.90)
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GPUI_DIR="$(cd "$DIR/.." && pwd)"
OUT="$DIR/shots"
BASE="$DIR/baseline"
DIFF="$DIR/diffs"
THRESHOLD="${THRESHOLD:-0.985}"
ORACLE_THRESHOLD="${ORACLE_THRESHOLD:-0.90}"

BIN="${HERMEX_GPUI_BIN:-}"
if [ -z "$BIN" ]; then
  if [ -x "$GPUI_DIR/target/release/hermex-gpui" ]; then
    BIN="$GPUI_DIR/target/release/hermex-gpui"
  else
    BIN="$GPUI_DIR/target/debug/hermex-gpui"
  fi
fi
if [ ! -x "$BIN" ]; then
  echo "run.sh: binary not found at $BIN (build with cargo build first)" >&2
  exit 64
fi

for tool in xvfb-run import compare xdotool; do
  command -v "$tool" >/dev/null || { echo "run.sh: missing tool: $tool" >&2; exit 69; }
done

mkdir -p "$OUT" "$DIFF" "$BASE"

# Deterministic fixture timestamps + environment.
export HERMEX_GPUI_FIXED_NOW="${HERMEX_GPUI_FIXED_NOW:-1767225600}" # 2026-01-01T00:00:00Z
export TZ=UTC LC_ALL=C.UTF-8 NO_AT_BRIDGE=1
export VK_ICD_FILENAMES="${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}"
SETTLE="${SETTLE:-5}"

# name|width|height|args...
SHOTS=(
  "chat_session_1280x780|1280|780|--fixture --session first --mode light --size 1280x780"
  "chat_session_1440x900|1440|900|--fixture --session first --mode light --size 1440x900"
  "chat_empty_1280x780|1280|780|--fixture --new-chat --mode light --size 1280x780"
  "chat_dark_1280x780|1280|780|--fixture --session first --mode dark --size 1280x780"
  "model_picker_1280x780|1280|780|--fixture --session first --mode light --model-picker --size 1280x780"
  "settings_appearance_1280x780|1280|780|--fixture --view settings:appearance --mode light --size 1280x780"
  "settings_general_1280x780|1280|780|--fixture --view settings:general --mode light --size 1280x780"
  "settings_providers_1280x780|1280|780|--fixture --view settings:providers --mode light --size 1280x780"
  "settings_skills_1280x780|1280|780|--fixture --view settings:skills --mode light --size 1280x780"
  "settings_cron_1280x780|1280|780|--fixture --view settings:cron --mode light --size 1280x780"
  "settings_logs_1280x780|1280|780|--fixture --view settings:logs --mode light --size 1280x780"
  "settings_environment_1280x780|1280|780|--fixture --view settings:environment --mode light --size 1280x780"
)

render_shot() {
  local name="$1" width="$2" height="$3" args="$4"
  local png="$OUT/$name.png"
  rm -f "$png"
  # shellcheck disable=SC2086
  timeout 40s xvfb-run -a -s "-screen 0 ${width}x${height}x24" sh -c '
    "$1" $4 &
    pid=$!
    sleep "$3"
    wid=$(xdotool search --name "^Hermex$" 2>/dev/null | head -1 || true)
    if [ -n "$wid" ]; then xdotool windowmove "$wid" 0 0 2>/dev/null || true; sleep 0.5; fi
    import -window root "$2" 2>/dev/null || true
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  ' sh "$BIN" "$png" "$SETTLE" "$args"
  if [ ! -s "$png" ]; then
    echo "run.sh: failed to capture $name" >&2
    return 1
  fi
}

similarity() {
  # similarity <a> <b> -> prints 1 - normalized RMSE in [0,1], or "n/a"
  local out norm
  out="$(compare -metric RMSE "$1" "$2" null: 2>&1 || true)"
  norm="$(printf '%s\n' "$out" | sed -n 's/.*(\([0-9.][0-9.]*\)).*/\1/p')"
  if [ -n "$norm" ]; then
    awk -v r="$norm" 'BEGIN { v = 1 - r; if (v < 0) v = 0; printf "%.6f\n", v }'
  else
    echo "n/a"
  fi
}

echo "Rendering ${#SHOTS[@]} screenshots -> $OUT"
for entry in "${SHOTS[@]}"; do
  IFS='|' read -r name width height args <<< "$entry"
  render_shot "$name" "$width" "$height" "$args"
  echo "  rendered $name"
done

status=0
rows=""
for entry in "${SHOTS[@]}"; do
  IFS='|' read -r name _ _ _ <<< "$entry"
  shot="$OUT/$name.png"
  base_score="n/a"
  oracle_score="n/a"
  state="ok"
  if [ "${UPDATE_BASELINE:-0}" = "1" ]; then
    cp "$shot" "$BASE/$name.png"
    state="baseline-updated"
  elif [ -f "$BASE/$name.png" ]; then
    base_score="$(similarity "$shot" "$BASE/$name.png")"
    if [ "$base_score" = "n/a" ] || awk -v a="$base_score" -v t="$THRESHOLD" 'BEGIN { exit !(a + 0 < t + 0) }'; then
      state="BASELINE-DIFF"
      status=1
      compare "$shot" "$BASE/$name.png" "$DIFF/$name.png" 2>/dev/null || true
    fi
  else
    state="no-baseline"
  fi
  if [ -n "${ORACLE_DIR:-}" ] && [ -f "$ORACLE_DIR/$name.png" ]; then
    oracle_score="$(similarity "$shot" "$ORACLE_DIR/$name.png")"
    if [ "$oracle_score" = "n/a" ] || awk -v a="$oracle_score" -v t="$ORACLE_THRESHOLD" 'BEGIN { exit !(a + 0 < t + 0) }'; then
      state="$state ORACLE-DIFF"
      status=1
      compare "$shot" "$ORACLE_DIR/$name.png" "$DIFF/$name-vs-oracle.png" 2>/dev/null || true
    fi
  fi
  rows+="| $name | $base_score | $oracle_score | $state |"$'\n'
done

{
  echo "| Shot | Baseline similarity | Oracle similarity | Status |"
  echo "| --- | --- | --- | --- |"
  printf '%s' "$rows"
} | tee "$DIR/last-run.md"

if [ -n "${ORACLE_DIR:-}" ]; then
  echo "Oracle comparison enabled (threshold $ORACLE_THRESHOLD) against $ORACLE_DIR"
else
  echo "No ORACLE_DIR set: baseline regression only (oracle comparison: parity/oracle_compare.sh)."
fi
echo "Baseline threshold: $THRESHOLD"
exit "$status"
