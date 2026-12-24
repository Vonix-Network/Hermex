# Hermex GPUI Desktop Progress

Branch: `feat/gpui-native-gui`
Crate: `desktop/gpui` (standalone workspace, binary `hermex-gpui`, `gpui = "=0.3.0"`, nightly toolchain per `rust-toolchain.toml`).

## Status

| Area | State | Notes |
| --- | --- | --- |
| Crate scaffold (`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`) | done | Standalone `[workspace]`, path dep on root `hermes-agent-rs` |
| Theme engine (`src/theme.rs`) | done | 10 upstream presets x light/dark, 26 tokens each |
| Style constants + fonts (`src/style.rs`) | done | Sidebar 237px, titlebar 40px, 1280x780 default |
| Embedded SVG icon set (`assets/icons`, `src/icons.rs`) | done | 32 monochrome SVGs |
| Text editor (`src/text_input.rs`) | done | `EntityInputHandler`, IME, selection, undo, clipboard, Enter/Shift+Enter |
| Markdown renderer (`src/markdown.rs`) | done | Headings, lists, quotes, tables, inline styles, fenced code + highlighting + copy |
| Backend wiring (`src/backend.rs`) | done | In-process `hermex-web` + gateway, REST + SSE chat client, fixture profile |
| App shell (`src/app.rs`) | done | Event pump, titlebar, root layout, theme prefs persistence |
| Sidebar (`src/sidebar.rs`) | done | New chat, recents, model badge, settings toggle, status |
| Chat view (`src/chat.rs`) | done | Transcript, live streaming block, tool cards, composer, attachments, model picker |
| Settings (`src/settings.rs`) | done | Appearance, General, Providers & Models, Skills, Cron, Logs, Environment |
| Binary entry (`src/main.rs`) | done | CLI flags, window options, backend bootstrap |
| First compile + Xvfb smoke screenshot | done | `cargo build`/`cargo test` pass; 12 deterministic Xvfb shots |
| Parity harness (`desktop/gpui/parity/`, `PARITY.md`) | done | ImageMagick 6 normalized-RMSE baseline gate + opt-in oracle gate; 12 shots |
| Performance report (`REPORT.md`) | done | startup-to-ready and idle VmRSS measured from the release binary |
| CI workflow (`.github/workflows/gpui.yml`) | done | Ubuntu/macOS/Windows matrix, fmt/clippy/test/release + Linux Xvfb smoke |

## Verification Log

- Toolchain note: `gpui 0.3.0` (published with edition 2024) uses unstable std APIs (`std::mem::DropGuard`, `str::trim_prefix` in `gpui-macros`), so `desktop/gpui/rust-toolchain.toml` pins `nightly`.
- `cargo fmt -- --check` — clean.
- `cargo clippy --all-targets -- -D warnings` — exit 0 (`hermex-gpui` zero warnings; root path dependency emits its pre-existing warnings).
- `cargo test` — 8 passed (markdown blocks/inline/highlighting, SSE parser/drain, theme contrast/upstream tokens/system mode).
- Live Xvfb checks:
  - General config editor: `Ctrl+A` replaced all JSON with `{"model":{"provider":"openrouter","default":"openai/gpt-4o-mini"}}`; Save wrote the profile and showed `Saved`; Reload cleared `Saved`.
  - Attachment: `HERMEX_GPUI_ATTACH_PATH=/tmp/attach_test.txt` paperclip click uploaded via `POST /api/files`, chip showed `attach_test.txt (17 B)`, send produced a user bubble with `[Attached file: attach_test.txt]` and streamed fixture reply.
  - Theme System mode: resolves light/dark from the active preset background luminance and follows platform appearance.
- Parity harness: `desktop/gpui/parity/run.sh` passed all 12 baseline shots after refreshing the `--mode light` baseline; run table in `PARITY.md`.

## Known Gaps (updated as work lands)

- Upstream React oracle has no built `dist/`/`node_modules` and must stay read-only, so screenshot parity uses deterministic GPUI renders + structural token checks; see `PARITY.md`.
- Windows-specific GPUI paths (custom titlebar drag, `window_decorations`) need real Windows smoke; Linux X11/Wayland tested on this host. Cross-compiling on Ubuntu/Wine is not a substitute for a real Windows VM per `AGENTS.md`.
- Native file picker dialog cannot be driven under bare Xvfb; `HERMEX_GPUI_ATTACH_PATH` exercises the same read→upload→chip→send path in headless tests only.
- Attachment uploads are bytes-only with server-generated storage keys; the composer chip keeps the original filename and the message embeds `[Attached file: <name>]`. Image thumbnails/lightbox, paste-as-attachment, and session workspace staging from upstream v1.1.0 are not implemented.
- Settings pages cover the seven upstream categories at token/structural parity; deeply nested provider OAuth/model-management flows and cron job editing forms are simplified compared with upstream.
- macOS/Windows CI jobs compile/test the crate but GUI smoke screenshots are Linux-only.
