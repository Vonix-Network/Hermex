#!/usr/bin/env bash
# Render the GPUI desktop in deterministic fixture mode and compare each screen
# against the committed Hermes Desktop v1.1.0 oracle screenshots.
#
# Outputs under parity/vs/:
#   <name>-gpui.png         GPUI render (1280x780)
#   <name>-side-by-side.png oracle (left) + GPUI (right)
#   <name>-diff.png         ImageMagick visual diff
#   last-run.md             metrics table
#
# Oracle files live in parity/oracle/<name>.png (see PROVENANCE.md there).
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GPUI_DIR="$(cd "$DIR/.." && pwd)"
ORACLE="$DIR/oracle"
OUT="$DIR/vs"

BIN="${HERMEX_GPUI_BIN:-}"
if [ -z "$BIN" ]; then
  if [ -x "$GPUI_DIR/target/release/hermex-gpui" ]; then
    BIN="$GPUI_DIR/target/release/hermex-gpui"
  else
    BIN="$GPUI_DIR/target/debug/hermex-gpui"
  fi
fi
if [ ! -x "$BIN" ]; then
  echo "oracle_compare.sh: binary not found at $BIN (build with cargo build first)" >&2
  exit 64
fi

for tool in xvfb-run import compare convert xdotool; do
  command -v "$tool" >/dev/null || { echo "oracle_compare.sh: missing tool: $tool" >&2; exit 69; }
done

mkdir -p "$OUT"
export HERMEX_GPUI_FIXED_NOW="${HERMEX_GPUI_FIXED_NOW:-1767225600}" # 2026-01-01T00:00:00Z
export TZ=UTC LC_ALL=C.UTF-8 NO_AT_BRIDGE=1
export VK_ICD_FILENAMES="${VK_ICD_FILENAMES:-/usr/share/vulkan/icd.d/lvp_icd.json}"
SETTLE="${SETTLE:-5}"

# name|args (all 1280x780)
SHOTS=(
  "landing-dark-1280x780|--fixture --new-chat --mode dark --size 1280x780"
  "landing-light-1280x780|--fixture --new-chat --mode light --size 1280x780"
  "conversation-dark-1280x780|--fixture --session first --mode dark --size 1280x780"
  "conversation-light-1280x780|--fixture --session first --mode light --size 1280x780"
  "settings-dark-1280x780|--fixture --view settings --mode dark --size 1280x780"
  "model-picker-dark-1280x780|--fixture --new-chat --mode dark --model-picker --size 1280x780"
)

render_shot() {
  local name="$1" args="$2"
  local png="$OUT/$name-gpui.png"
  rm -f "$png"
  # shellcheck disable=SC2086
  timeout 40s xvfb-run -a -s "-screen 0 1280x780x24" sh -c '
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
    echo "oracle_compare.sh: failed to capture $name" >&2
    return 1
  fi
}

normalized_metric() {
  # normalized_metric <metric> <a> <b> -> normalized value in [0,1]
  local metric="$1" a="$2" b="$3" out norm
  out="$(compare -metric "$metric" "$a" "$b" null: 2>&1 || true)"
  norm="$(printf '%s\n' "$out" | sed -n 's/.*(\([0-9.][0-9.]*\)).*/\1/p')"
  printf '%s\n' "${norm:-n/a}"
}

echo "Rendering ${#SHOTS[@]} screenshots -> $OUT"
rows=""
failed=0
for entry in "${SHOTS[@]}"; do
  IFS='|' read -r name args <<< "$entry"
  oracle="$ORACLE/$name.png"
  if [ ! -f "$oracle" ]; then
    echo "oracle_compare.sh: missing oracle $oracle" >&2
    exit 66
  fi
  render_shot "$name" "$args"
  shot="$OUT/$name-gpui.png"
  convert "$oracle" "$shot" +append "$OUT/$name-side-by-side.png"
  compare "$oracle" "$shot" "$OUT/$name-diff.png" 2>/dev/null || true

  rmse="$(normalized_metric RMSE "$oracle" "$shot")"
  mae="$(normalized_metric MAE "$oracle" "$shot")"
  similarity="$(awk -v r="$rmse" 'BEGIN { if (r == "n/a" || r == "") { print "n/a" } else { v = 1 - r; if (v < 0) v = 0; printf "%.4f\n", v } }')"
  mae255="$(awk -v m="$mae" 'BEGIN { if (m == "n/a" || m == "") { print "n/a" } else { printf "%.2f\n", m * 255 } }')"
  echo "  $name  MAE=$mae255  RMSE-similarity=$similarity"
  rows+="| $name | $mae255 | $similarity |"$'\n'
done

{
  echo "| Screen | MAE (0-255) | RMSE similarity (1-RMSE) |"
  echo "| --- | ---: | ---: |"
  printf '%s' "$rows"
} | tee "$OUT/last-run.md"

echo "Artifacts: $OUT/<screen>-{gpui,side-by-side,diff}.png"
exit "$failed"
