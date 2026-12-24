# Hermex GPUI Desktop - Visual Parity Harness

## What this is

`desktop/gpui/parity/run.sh` renders the GPUI desktop under Xvfb + lavapipe (Vulkan software rasterizer) in deterministic fixture mode and compares the screenshots with ImageMagick 6 normalized RMSE similarity (`1 - RMSE`, where identical images score `1.000000`):

- **Baseline gate (always on):** each shot is compared against `parity/baseline/<name>.png`. Any similarity below `THRESHOLD` (default `0.985`) fails the run and writes a diff image to `parity/diffs/`. Refresh intended visual changes with `UPDATE_BASELINE=1 desktop/gpui/parity/run.sh`.
- **Upstream oracle gate (opt-in):** when `ORACLE_DIR` points at screenshots of the upstream Hermes Desktop with the same file names, each GPUI shot is also compared against the oracle at `ORACLE_THRESHOLD` (default `0.90`).
- Results are written to `parity/last-run.md` as a Markdown table.

Determinism: the harness sets `TZ=UTC`, `LC_ALL=C.UTF-8`, `NO_AT_BRIDGE=1`, `HERMEX_GPUI_FIXED_NOW=1767225600`, and `VK_ICD_FILENAMES` (lavapipe). Fixture mode uses an isolated temporary `HERMEX_HOME`, fake API keys, a seeded config and four seeded sessions, so no real profile or network is touched.

## Shots

| Shot | Size | Flags | Surface |
| --- | --- | --- | --- |
| `chat_session_1280x780` | 1280x780 | `--fixture --session first` | Chat transcript: user bubble, markdown headings/code, tool card, composer, sidebar recents |
| `chat_session_1440x900` | 1440x900 | `--fixture --session first --size 1440x900` | Responsive transcript width at larger size |
| `chat_empty_1280x780` | 1280x780 | `--fixture --new-chat` | Empty-state hero + suggestion chips |
| `chat_dark_1280x780` | 1280x780 | `--fixture --session first --mode dark` | Dark mode resolution |
| `model_picker_1280x780` | 1280x780 | `--fixture --session first --model-picker` | Model picker overlay |
| `settings_appearance_1280x780` | 1280x780 | `--view settings:appearance` | Mode selector + 10 preset swatch cards |
| `settings_general_1280x780` | 1280x780 | `--view settings:general` | Config JSON editor |
| `settings_providers_1280x780` | 1280x780 | `--view settings:providers` | Provider/model list |
| `settings_skills_1280x780` | 1280x780 | `--view settings:skills` | Skills list |
| `settings_cron_1280x780` | 1280x780 | `--view settings:cron` | Cron jobs |
| `settings_logs_1280x780` | 1280x780 | `--view settings:logs` | Logs |
| `settings_environment_1280x780` | 1280x780 | `--view settings:environment` | Masked env keys + reveal/delete/add |

## Honest oracle limitation

The upstream oracle tree (`hermes-agent-rust/hermes-agent-upstream-v1.1.0/apps/desktop`) ships React/Electron sources only: there is no built `dist/` and no `node_modules/`, and the oracle tree is strictly read-only (no installs/builds allowed inside it). Electron also cannot be launched meaningfully in this headless container without a display stack beyond Xvfb.

Consequences:

1. Cross-app pixel similarity against the upstream React/Electron renderer is **not** produced by default. `ORACLE_DIR` exists so a human or CI runner with an externally built upstream app can drop in screenshots and get the comparison table without touching this repo.
2. What **is** verified here: deterministic GPUI renders (baseline regression gate) plus structural parity encoded in source:
   - 10 theme presets and their light/dark palettes copied from `apps/shared/src/theme-presets.ts`.
   - Layout constants: 237px sidebar, 40px frameless titlebar, 1280x780 default, 960x620 minimum.
   - Functional surfaces: sidebar recents, chat transcript with markdown/code highlighting/streaming, composer, model picker, tool cards, settings tabs, attachments, light/dark themes.
   - Real backend: the app runs against the in-process `hermex-web` server + gateway over loopback (REST + SSE `/api/chat`), not mocks; fixture mode only swaps the provider and profile home.

## Behaviour notes verified outside the screenshots

- **Transcript opening scroll:** the transcript is pinned to the bottom whenever the session loads or new deltas arrive, matching upstream's assistant-ui `stick-to-bottom` default. When a session overflows the viewport, the top line is clipped by the scroll offset (visible in `chat_session_1280x780`, where the first paragraph starts above the viewport); this is scroll position, not a header overlay bug.
- **System theme:** `Theme::resolve` derives light/dark from the active preset background luminance (`CHARCOAL`/`DARK` presets resolve dark), observes platform appearance changes via `observe_window_appearance`, and is covered by `theme::tests::system_mode_follows_platform_flag`.
- **Config Save status:** saving valid JSON through Settings → General writes the profile config, reloads the merged config, and keeps the `Saved` status until an explicit Reload; validated live with `Ctrl+A` editor replacement, Save, and Reload.
- **Attachments:** the paperclip calls the real `POST /api/files` upload endpoint (server returns a random storage key; the composer chip keeps the user's original filename and human-readable size). `HERMEX_GPUI_ATTACH_PATH=/path/file` is a headless-test hook that bypasses only the native file dialog and feeds that path into the same read → upload → chip/send path; unset in production.
- **Clipboard/keybindings:** Linux/Windows use `ctrl-*` and macOS uses `cmd-*`; `Ctrl+A` replace-all was verified in the General JSON editor.

## Running

```bash
# Prereqs on Ubuntu: xvfb, imagemagick, mesa-vulkan-drivers (lavapipe)
cd desktop/gpui && cargo build --release
desktop/gpui/parity/run.sh
# Refresh baseline after intended UI changes:
UPDATE_BASELINE=1 desktop/gpui/parity/run.sh
# Compare against external upstream screenshots:
ORACLE_DIR=/path/to/upstream/shots desktop/gpui/parity/run.sh
```

## Last baseline run (release binary, 2026-12-23)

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
| settings_logs_1280x780 | 0.997427 | n/a | ok |
| settings_environment_1280x780 | 1.000000 | n/a | ok |

Threshold: 0.985. `settings_logs` varies slightly between runs because log lines carry live timestamps/counts; it remains well above the gate. `settings_appearance` baseline was refreshed after pinning fixture mode to `--mode light` (the old baseline was captured in `system` mode, showing System selected and `light` labels on every preset card).
