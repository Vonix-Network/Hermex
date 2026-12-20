# Hermex Desktop — Industry-Grade Acceptance Criteria

Definition of done for the desktop product (Tauri v2 shell + pinned upstream v1.0.8 React renderer
for a 1:1 Hermes UI, performance-first). No feature is "done" on source presence alone; each must be
reachable from the packaged app and covered by a deterministic check or a documented host smoke test.

## 1. UI / UX parity (1:1)
- [x] Renderer is the pinned upstream v1.0.8 `apps/desktop` React UI, built from the pin in
  `parity/UPSTREAM-PIN.json`; `.github/workflows/desktop.yml` checks out upstream `v1.0.8`, builds
  with pnpm/vite and embeds `desktop-bridge.js`.
- [ ] Visual diff against the upstream Electron oracle on boot, chat, session list, settings,
  terminal, and error states.
- [x] Branding/identity: window title and product name `Hermex` (Hermes by Zeryn Agents), Tauri
  identifier `network.vonix.hermex`, MSIX identity `Vonix.Hermex`, installer shortcuts `Hermex` /
  `Hermex CLI` / `Hermex Tray`; upstream credits remain in the renderer.
- [ ] All upstream desktop locales/i18n, themes, zoom, keyboard shortcuts, accessibility labels and
  window-state persistence verified identical (default window fit to the monitor work area is
  implemented; bounds persistence and accessibility verification remain open).
- [ ] No broken/missing renderer assets; offline/boot failure recovery behavior verified on a
  Windows host.

## 2. IPC / backend bridge completeness
- [ ] Every channel in `docs/DESKTOP-IPC-INVENTORY.md` (224 invoke / 38 send / 53 event, 237 handler
  sites) is mapped to a typed Rust/Tauri command or a documented platform exclusion with a clear
  user-visible message, and CI fails on unclassified channels. Currently mapped: `hermes:connection`
  (`:for`, `:revalidate`), `hermes:gateway:ws-url*`, `hermes:api`, `hermes:app:version`,
  `hermes:log-error`, `hermes:window-control`; remaining channels are open.
- [ ] `window.hermesDesktop` compatibility bridge passes upstream renderer contract tests
  (`apps/desktop` UI/unit tests that run without Electron where possible; oracle tests for the rest).
- [x] Backend lifecycle: desktop starts the bundled Hermex web server and gateway in-process on
  loopback, mints gateway WS tickets, reports health/version through the bridge, and closes both
  services on quit (Windows-host orphan check tracked in §7).
- [x] Profile isolation: `HERMEX_HOME` / `.hermex` only; Windows ignores `HERMES_HOME`; the Unix
  desktop shell also defaults to `~/.hermex` and never reads/writes `.hermes` (D18/D20).
- [ ] Gateway RPC coverage: every method/route the renderer calls exists in the Hermex backend with
  contract tests; remaining gaps are tracked in `docs/FULL-PORT-GAPS.md` and `PORT-CHECKLIST.md`.

## 3. Shell features
- [x] Frameless top bar and custom window controls 1:1 with upstream: `decorations: false`,
  `customWindowControls: true`, and `hermes:window-control`
  (minimize / toggle-maximize / close / start-dragging / state); default window 1280×780 (minimum
  960×620), centered, clamped to the monitor work area.
- [ ] Native menus/tray/menu bar, notifications (permission + click routing), file
  dialogs/attachments, clipboard, external links, deep-link/relaunch, single-instance. (The opt-in
  `hermex-tray.ps1` tray menu ships separately; single-instance/deep-link remains open.)
- [x] Desktop lifetime defaults match Windows Hermes expectations: closing the app quits the
  desktop process and its embedded backend — no background service/tray/daemon by default (no
  autostart, no hidden gateway). Tray/autostart/scheduled-task modes are explicit opt-in installer
  flags only (`-Tray` / `-Autostart`); Windows-host orphan check is tracked in §7.
- [ ] Terminal/PTY (Windows ConPTY helper + Linux PTY), file viewer pane, embedded browser/guest
  pane, session pop-out windows, pet/HUD overlays where upstream has them — implemented or
  explicitly excluded in an ADR with a UI affordance that says so.
- [ ] Auto-update integration for Hermex (check/download/install/relaunch) tied to our release
  feed/schema, never silently replacing a user's normal Hermes install (updater currently off).

## 4. Packaging & distribution
- [x] **Single Windows install experience**: one Hermex installer/MSIX installs Desktop
  (`hermex-desktop.exe`) + bundled backend (`hermex.exe`), bundled skills, helper scripts and
  launchers, adds `%LOCALAPPDATA%\Programs\Hermex` to user PATH, and creates the isolated
  `%USERPROFILE%\.hermex` profile; uninstaller without `-Purge` preserves `.hermex`. A secondary
  portable zip (`hermex-desktop-windows.zip` + `.sha256`) is published per tag.
- [x] WebView2 bootstrapper handling; install dir `%LOCALAPPDATA%\Programs\Hermex`; MSIX identity
  `Vonix.Hermex` / Tauri identifier `network.vonix.hermex`; no collision with a normal Hermes
  install (install dir, shortcuts, task, profile, registry, PATH). Tauri bundle config uses
  `embedBootstrapper`; `install.ps1` detects the Evergreen runtime and runs a bundled
  `MicrosoftEdgeWebView2Setup.exe` when present (host verification tracked in §7).
- [ ] Signed binaries/installers (Authenticode/EV) and signed MSIX: requires the external
  code-signing certificate; `build-msix.ps1 -Sign` implements signtool signing when supplied.
  Unsigned builds ship with SHA-256 checksums until the certificate is provided. Reproducible CI
  artifacts + SBOM publication remain open.
- [x] Platform scope: Hermex Desktop is offered on Windows 10/11 x64; the backend/CLI ships on
  Windows x64 (`hermex-windows-x64.zip`) and Linux x64 (`hermes-agent-rs-linux-x64.tar.gz` +
  `packaging/linux` installer) with isolated `~/.hermex` on Unix. No Linux desktop artifact is
  offered in this release.

## 5. Performance & stability (must beat upstream Electron)
- [x] Measurement harness + methodology: `scripts/desktop-perf/measure-desktop.ps1` (+ README),
  `docs/DESKTOP-PERF.md` baseline table/regression policy, and static contract check in
  `tests/windows_packaging.rs`.
- [ ] Measured baseline vs upstream Electron on the same Windows host: cold/warm startup time,
  RSS idle + active chat, install size, GPU/CPU idle; numbers and regression budget recorded.
- [ ] Long-session soak (chat streaming, terminal output, many attachments), reconnect/recovery,
  crash reporting/log bundle with no secrets; clean exit leaves no orphan `hermex.exe`/sidecar.
- [ ] Memory/disk safety: bounded asset cache/log rotation; backend process supervision
  (`desktop-bridge.log` rotates at 512 KiB; full log rotation and supervision verification open).

## 6. Security & privacy
- [ ] Loopback-only dashboard/API, token auth, CSP configured for the webview, navigation/external
  URL policy, minimal Tauri capabilities. Loopback binds, bearer session auth and WS tickets are in
  place; CSP is currently unset (`csp: null`) and navigation/capability review remains open.
- [ ] Secrets never logged; profile/ACL protections on Windows match D18/D20; updater verifies
  checksums/signatures.

## 7. Verification & release gate
- [x] CI jobs: root Rust `gate` (`release.yml`: fmt + check + all-targets tests), desktop renderer
  build pinned to upstream `v1.0.8`, Windows Tauri build, static packaging contract tests
  (`tests/windows_packaging.rs`), and tag `v<upstream>-rs` releases that publish backend assets and
  attach `hermex-desktop-windows.zip` (+ `.sha256`) from `desktop.yml`.
- [ ] Owner Windows-host smoke checklist (D10): fresh-profile install, WebView2 detection, MSIX
  `Add-AppxPackage`, coexistence with normal Hermes, launch, chat, dashboard/session, terminal,
  notifications, orphan check after close, uninstall keep/profile purge.
- [ ] `PORT-CHECKLIST.md` L19 items closed with evidence; ADRs updated for all divergences.

## Current status (honest)
- Done (code/static/CI): upstream v1.0.8 renderer builds in CI and embeds into the Windows Tauri v2
  shell; in-process web server + gateway start on launch on loopback; frameless window with the
  upstream custom top bar/window controls; default window 1280×780 (min 960×620), centered, clamped
  to the monitor work area; closing exits the process and embedded services, no tray/autostart by
  default; `hermes:connection` / `hermes:gateway:ws-url*` / `hermes:api` / `hermes:app:version` /
  `hermes:log-error` / `hermes:window-control` bridge channels mapped; unified `install.ps1` installs
  `hermex.exe`, `hermex-desktop.exe`, helper scripts, skills, PATH entry, profile ACL and Start Menu
  shortcuts (Desktop default; `-Tray`/`-Autostart` opt-in) with WebView2 detection/bootstrapper;
  `uninstall.ps1` removes both exes/shortcuts/task/PATH and preserves `.hermex` unless `-Purge`;
  `AppxManifest.xml` + `build-msix.ps1` stage both full-trust apps, scripts and skills;
  `desktop.yml` pins upstream v1.0.8 and attaches `hermex-desktop-windows.zip` + `.sha256` on
  `v*-rs` tags; perf harness `scripts/desktop-perf/measure-desktop.ps1` + `docs/DESKTOP-PERF.md`;
  bounded bridge log rotation.
- Open: remaining bridge channels, single-instance/deep-link and other shell features (menus,
  notifications, dialogs, external links, PTY, viewer/guest panes), Windows-host runtime/MSIX
  verification, external code-signing certificate, Windows-host performance measurements, soak and
  security review, L18/L20/L21 backend parity, D10 host smoke.
