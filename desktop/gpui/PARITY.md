# Hermex GPUI Desktop - Visual Parity Harness

## What this is

Two harnesses under `desktop/gpui/parity/` render the GPUI desktop under Xvfb + lavapipe
(Vulkan software rasterizer) in deterministic fixture mode and compare the screenshots with
ImageMagick 6 metrics:

- **`parity/run.sh` — baseline regression gate (default, 12 shots):** renders the GPUI screens
  and compares each shot against `parity/baseline/<name>.png` using normalized RMSE similarity
  (`1 - RMSE`, identical = `1.000000`). Below `THRESHOLD` (default `0.985`) fails the run and
  writes a diff image to `parity/diffs/`. Refresh intended visual changes with
  `UPDATE_BASELINE=1 desktop/gpui/parity/run.sh`. Optional `ORACLE_DIR` compares same-named
  external screenshots too.
- **`parity/oracle_compare.sh` — oracle parity gate (6 screens):** renders the six screen/theme
  combinations for which the real Hermes Desktop v1.1.0 oracle was captured and compares each
  against `parity/oracle/<name>.png`. It writes under `parity/vs/`:
  `<name>-gpui.png`, `<name>-side-by-side.png` (oracle left, GPUI right), `<name>-diff.png`,
  and `last-run.md` (MAE 0–255 and RMSE similarity table). Oracle files and their provenance are
  in `parity/oracle/` (see `PROVENANCE.md`).

Determinism: both harnesses set `TZ=UTC`, `LC_ALL=C.UTF-8`, `NO_AT_BRIDGE=1`,
`HERMEX_GPUI_FIXED_NOW=1767225600`, `VK_ICD_FILENAMES` (lavapipe), and move the frameless
window to `(0, 0)` with `xdotool` before capturing the root window. Fixture mode uses an isolated
temporary `HERMEX_HOME`, fake API keys, a seeded config, and four seeded sessions, so no real
profile or network is touched.

## Baseline shots (`parity/run.sh`)

| Shot | Size | Flags | Surface |
| --- | --- | --- | --- |
| `chat_session_1280x780` | 1280x780 | `--fixture --session first --mode light` | Light conversation transcript, portal rail + sidebar, composer |
| `chat_session_1440x900` | 1440x900 | `--fixture --session first --mode light --size 1440x900` | Responsive transcript width at larger size |
| `chat_empty_1280x780` | 1280x780 | `--fixture --new-chat --mode light` | Light landing hero + suggestion chips |
| `chat_dark_1280x780` | 1280x780 | `--fixture --session first --mode dark` | Dark conversation transcript + composer |
| `model_picker_1280x780` | 1280x780 | `--fixture --session first --mode light --model-picker` | Model picker overlay |
| `settings_appearance_1280x780` | 1280x780 | `--view settings:appearance` | Mode selector + 10 preset swatch cards |
| `settings_general_1280x780` | 1280x780 | `--view settings:general` | Config JSON editor |
| `settings_providers_1280x780` | 1280x780 | `--view settings:providers` | Provider/model list |
| `settings_skills_1280x780` | 1280x780 | `--view settings:skills` | Skills list |
| `settings_cron_1280x780` | 1280x780 | `--view settings:cron` | Cron jobs |
| `settings_logs_1280x780` | 1280x780 | `--view settings:logs` | Logs |
| `settings_environment_1280x780` | 1280x780 | `--view settings:environment` | Masked env keys + reveal/delete/add |

Note: the baseline filenames predate the portal redesign and are kept for CI stability; their
content is now the redone portal shell (200px global rail, 340px Chats sidebar, 48px titlebar,
top tab bar, textured stage, composer). All 12 baselines were refreshed on 2026-12-24.

## Oracle screenshots and provenance

The upstream snapshot ships React/Electron sources only (no built `dist/`/`node_modules/` and it
is read-only), so the oracle renderer was built from a copy in the scratch cache
(`/home/vibegonex/.hermes/profiles/murphy/cache/scratch/hermes-oracle-build/apps/desktop/dist`)
and served through `hermes-oracle webapp --no-open --skip-build --port 9131` against an isolated
profile (`HOME=/tmp/hor HERMEX_HOME=/tmp/hor`), with onboarding/splash/guidance overlays
suppressed and four seeded sessions. Six 1280×780 screenshots were captured in headless Chrome
156 at device scale factor 1:

| Oracle PNG (`parity/oracle/`) | Route | Theme | GPUI fixture flags |
| --- | --- | --- | --- |
| `landing-dark-1280x780.png` | `#/` | dark | `--fixture --new-chat --mode dark` |
| `landing-light-1280x780.png` | `#/` | light | `--fixture --new-chat --mode light` |
| `conversation-dark-1280x780.png` | `#/s-q4-launch` | dark | `--fixture --session first --mode dark` |
| `conversation-light-1280x780.png` | `#/s-q4-launch` | light | `--fixture --session first --mode light` |
| `settings-dark-1280x780.png` | `#/settings` | dark | `--fixture --view settings --mode dark` |
| `model-picker-dark-1280x780.png` | `#/` + model pill click | dark | `--fixture --new-chat --mode dark --model-picker` |

Full capture details (upstream commit `064c0c9df2d1df27a813b5978bcd11fd757dcb2d`, browser flags,
seeded sessions, DOM snapshots under `parity/oracle/dom/`) are in
`parity/oracle/PROVENANCE.md`.

## Oracle comparison results (release binary, 2026-12-24)

`desktop/gpui/parity/oracle_compare.sh` against `parity/oracle/*.png`:

| Screen | MAE (0-255) | RMSE similarity (1-RMSE) |
| --- | ---: | ---: |
| landing-dark-1280x780 | 1.30 | 0.9636 |
| landing-light-1280x780 | 1.34 | 0.9620 |
| conversation-dark-1280x780 | 2.31 | 0.9469 |
| conversation-light-1280x780 | 2.33 | 0.9469 |
| settings-dark-1280x780 | 1.58 | 0.9641 |
| model-picker-dark-1280x780 | 1.20 | 0.9673 |

These are whole-image metrics against real oracle renders, not self-baselines. The remaining
residual is dominated by text rasterization (GPUI/swash hinting vs Chrome/Skia) and the required
brand spelling diff (`Hermex`/`ZERYN AGENTS` vs `Hermes`/`NOUS RESEARCH`). Structural regions
were checked separately: rail active pill/icon/label boxes, tab label extents, model-picker panel
geometry, settings region bounding boxes, and transcript line bands match the oracle (best shift
0,0; text band x-extents within 0–2 px, equal y bands).

## Behaviour notes verified outside the screenshots

- **Transcript opening scroll:** the transcript is pinned to the bottom whenever the session loads
  or new deltas arrive, matching upstream's assistant-ui `stick-to-bottom` default.
- **System theme:** `Theme::resolve` derives light/dark from the active preset background
  luminance (`CHARCOAL`/`DARK` presets resolve dark), observes platform appearance changes via
  `observe_window_appearance`, and is covered by `theme::tests::system_mode_follows_platform_flag`.
- **Config Save status:** saving valid JSON through Settings → General writes the profile config,
  reloads the merged config, and keeps the `Saved` status until an explicit Reload.
- **Attachments:** the paperclip calls the real `POST /api/files` upload endpoint (server returns
  a random storage key; the composer chip keeps the user's original filename and human-readable
  size). `HERMEX_GPUI_ATTACH_PATH=/path/file` is a headless-test hook that bypasses only the native
  file dialog and feeds that path into the same read → upload → chip/send path; unset in
  production.
- **Clipboard/keybindings:** Linux/Windows use `ctrl-*` and macOS uses `cmd-*`; `Ctrl+A`
  replace-all was verified in the General JSON editor.

## Running

```bash
# Prereqs on Ubuntu: xvfb, imagemagick, xdotool, mesa-vulkan-drivers (lavapipe)
cd desktop/gpui && cargo build --release
./parity/run.sh                         # 12-shot baseline regression gate
UPDATE_BASELINE=1 ./parity/run.sh       # refresh baseline after intended UI changes
./parity/oracle_compare.sh              # 6-screen oracle comparison + parity/vs artifacts
# Compare baseline shot names against external upstream screenshots:
ORACLE_DIR=/path/to/upstream/shots ./parity/run.sh
```

## Last baseline run (release binary, 2026-12-24)

`desktop/gpui/parity/run.sh` against the refreshed baselines, exit code 0:

| Shot | Baseline similarity | Oracle similarity | Status |
| --- | ---: | ---: | --- |
| chat_session_1280x780 | 1.000000 | n/a | ok |
| chat_session_1440x900 | 1.000000 | n/a | ok |
| chat_empty_1280x780 | 1.000000 | n/a | ok |
| chat_dark_1280x780 | 1.000000 | n/a | ok |
| model_picker_1280x780 | 1.000000 | n/a | ok |
| settings_appearance_1280x780 | 1.000000 | n/a | ok |
| settings_general_1280x780 | 1.000000 | n/a | ok |
| settings_providers_1280x780 | 1.000000 | n/a | ok |
| settings_skills_1280x780 | 1.000000 | n/a | ok |
| settings_cron_1280x780 | 1.000000 | n/a | ok |
| settings_logs_1280x780 | 0.998176 | n/a | ok |
| settings_environment_1280x780 | 1.000000 | n/a | ok |

Threshold: 0.985. `settings_logs` varies slightly between runs because log lines carry live
timestamps/counts (0.998176 on this run, 0.997427 on the prior run); it remains well above the
gate. All other baselines scored 1.000000.
