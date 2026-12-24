# Hermex GPUI Desktop Progress

Branch: `feat/gpui-native-gui`
Crate: `desktop/gpui` (standalone workspace, binary `hermex-gpui`, `gpui = "=0.3.0"`, nightly toolchain per `rust-toolchain.toml`).

## Status

| Area | State | Notes |
| --- | --- | --- |
| Crate scaffold (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`) | done | Standalone `[workspace]`, path dep on root `hermes-agent-rs` |
| Theme engine (`src/theme.rs`) | done | 10 upstream presets × light/dark, portal tokens, 26 tokens each |
| Style constants + fonts (`src/style.rs`) | done | Portal shell: 48px titlebar, 200px rail, 340px sidebar, 14px body; bundled Oswald / Mona Sans / JetBrains Mono |
| Embedded assets (`assets/icons`, `assets/fonts`, `src/icons.rs`) | done | Portal icon SVGs, agent-card/orb/wing artwork, 128×128 noise tiles, font files |
| Text editor (`src/text_input.rs`) | done | `EntityInputHandler`, IME, selection, undo, clipboard, Enter/Shift+Enter |
| Markdown renderer (`src/markdown.rs`) | done | Headings, lists, quotes, tables, inline styles, fenced code + highlighting + copy |
| Backend wiring (`src/backend.rs`) | done | In-process `hermex-web` + gateway, REST + SSE chat client, fixture profile |
| App shell (`src/app.rs`) | done | Frameless titlebar, global nav rail, top tab bar, stage noise, status bar, theme prefs persistence |
| Sidebar (`src/sidebar.rs`) | done | `Hermex` wordmark + `ZERYN AGENTS`, new chat, search, pinned/recent rows, agent card, draft row, noise backdrop |
| Chat view (`src/chat.rs`) | done | Portal transcript, streaming markdown, tool cards, composer, attachments, model picker |
| Settings (`src/settings.rs`) | done | Appearance, General, Providers & Models, Skills, Cron, Logs, Environment restyled to portal overview layout |
| Binary entry (`src/main.rs`) | done | CLI flags, window options, backend bootstrap |
| First compile + Xvfb smoke screenshot | done | `cargo build`/`cargo test` pass; 12 deterministic Xvfb shots |
| Parity harness (`desktop/gpui/parity/`, `PARITY.md`) | done | Baseline gate (12 shots) + oracle comparison against 6 captured Hermes Desktop v1.1.0 screens (`oracle_compare.sh`, `parity/vs/` artifacts) |
| Performance report (`REPORT.md`) | done | Startup-to-ready and idle VmRSS measured from the release binary |
| CI workflow (`.github/workflows/gpui.yml`) | done | Ubuntu/macOS/Windows matrix, fmt/clippy/test/release + Linux Xvfb smoke |

## Visual parity (portal redesign, 2026-12-24)

- Oracle: built Hermes Desktop v1.1.0 renderer served on `127.0.0.1:9131`, captured headlessly at
  1280×780 for landing dark/light, conversation dark/light, settings dark, and model picker dark;
  screenshots and provenance live in `desktop/gpui/parity/oracle/`.
- Whole-image diff against the real oracle (release binary, MAE 0–255 / RMSE similarity):
  landing dark 1.30 / 0.9636, landing light 1.34 / 0.9620, conversation dark 2.31 / 0.9469,
  conversation light 2.33 / 0.9469, settings dark 1.58 / 0.9641, model picker dark 1.20 / 0.9673.
- Structural checks: rail active pill/icon/label bounding boxes, chat tab label extents,
  model-picker panel geometry, settings region bboxes, and transcript line bands match the oracle
  (best shift 0,0; text bands x-extent within 0–2 px, equal y bands).
- Residual diff is text antialiasing (GPUI/swash vs Chrome/Skia) plus the mandated brand spelling
  (`Hermex`/`ZERYN AGENTS` vs `Hermes`/`NOUS RESEARCH`).
- Side-by-side and diff artifacts are produced under `desktop/gpui/parity/vs/` by
  `parity/oracle_compare.sh`; exact metrics are in `desktop/gpui/PARITY.md`.

## Verification Log

- Toolchain note: `gpui 0.3.0` (published with edition 2024) uses unstable std APIs (`std::mem::DropGuard`, `str::trim_prefix` in `gpui-macros`), so `desktop/gpui/rust-toolchain.toml` pins `nightly`.
- `cargo fmt -- --check` — clean.
- `cargo clippy --all-targets -- -D warnings` — exit 0 (`hermex-gpui` zero warnings; root path dependency emits its pre-existing warnings).
- `cargo test` — 8 passed (markdown blocks/inline/highlighting, SSE parser/drain, theme contrast/upstream tokens/system mode).
- Parity harness:
  - `parity/run.sh` — 12/12 baseline shots pass (similarity ≥ 0.985; table in `PARITY.md`).
  - `parity/oracle_compare.sh` — 6/6 oracle screens rendered; metrics and artifacts as above.
- Live Xvfb checks:
  - General config editor: `Ctrl+A` replaced all JSON with `{"model":{"provider":"openrouter","default":"openai/gpt-4o-mini"}}`; Save wrote the profile and showed `Saved`; Reload cleared `Saved`.
  - Attachment: `HERMEX_GPUI_ATTACH_PATH=/tmp/attach_test.txt` paperclip click uploaded via `POST /api/files`, chip showed `attach_test.txt (17 B)`, send produced a user bubble with `[Attached file: attach_test.txt]` and streamed fixture reply.
  - Theme System mode: resolves light/dark from the active preset background luminance and follows platform appearance.
- Performance: see `REPORT.md` (release binary startup-to-visible-window and idle RSS on Xvfb + lavapipe).

## Known Gaps

- Oracle coverage is six screens (landing dark/light, conversation dark/light, settings root dark,
  model picker dark). Other settings tabs, tool-approval dialogs, and transient states are verified
  against upstream source tokens and the 12-shot baseline, not pixel-captured oracle screenshots.
- Pixel residual against Chrome is dominated by font rasterization (swash vs Skia) and the required
  `Hermex`/`ZERYN AGENTS` brand text; this is not chased below the current margins.
- Windows-specific GPUI paths (custom titlebar drag, `window_decorations`) need real Windows smoke;
  Linux X11/Wayland tested on this host. Cross-compiling on Ubuntu/Wine is not a substitute for a
  real Windows VM per `AGENTS.md`.
- Native file picker dialog cannot be driven under bare Xvfb; `HERMEX_GPUI_ATTACH_PATH` exercises
  the same read→upload→chip→send path in headless tests only.
- Attachment uploads are bytes-only with server-generated storage keys; the composer chip keeps the
  original filename and the message embeds `[Attached file: <name>]`. Image thumbnails/lightbox,
  paste-as-attachment, and session workspace staging from upstream v1.1.0 are not implemented.
- Settings pages cover the seven upstream categories at portal token/structural parity; deeply
  nested provider OAuth/model-management flows and cron job editing forms are simplified compared
  with upstream.
- macOS/Windows CI jobs compile/test the crate but GUI smoke screenshots are Linux-only.
- `parity/baseline/` shot names predate the redesign (kept for a stable CI contract); their
  contents were refreshed to the portal shell on 2026-12-24.
