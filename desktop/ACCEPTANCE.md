# Hermex Desktop — Industry-Grade Acceptance Criteria

Definition of done for the desktop product (Tauri v2 shell + upstream v1.0.6 React renderer for a
1:1 Hermes UI, performance-first). No feature is "done" on source presence alone; each must be
reachable from the packaged app and covered by a deterministic check or a documented host smoke test.

## 1. UI / UX parity (1:1)
- [ ] Renderer is the pinned upstream `apps/desktop` React UI, built from the exact pin in
  `parity/UPSTREAM-PIN.json`; visual diff against upstream Electron oracle on boot, chat, session
  list, settings, terminal, and error states.
- [ ] Branding/identity: window title/icons/product name `Hermex` (Hermes by Zeryn Agents),
  identifier `network.vonix.hermex`, no Nous-only naming in user-facing UI except upstream credits.
- [ ] All upstream desktop locales/i18n, themes, zoom, keyboard shortcuts, accessibility labels and
  window-state persistence work identically.
- [ ] No broken/missing renderer assets; offline/boot failure shows the upstream recovery UI.

## 2. IPC / backend bridge completeness
- [ ] Every channel in `docs/DESKTOP-IPC-INVENTORY.md` (224 invoke / 38 send / 53 event, 237 handler
  sites) is mapped to a typed Rust/Tauri command or an intentional unsupported stub with a clear
  user-visible error. CI check fails on unclassified channels.
- [ ] `window.hermesDesktop` compatibility bridge passes upstream renderer contract tests
  (`apps/desktop` UI/unit tests that run without Electron where possible; oracle tests for the rest).
- [ ] Backend lifecycle: desktop starts/connects to bundled `hermex.exe` gateway + local HTTP/WS
  API, reports health/version, cleans up child processes on quit, and reconnects after crashes.
- [ ] Profile isolation: `HERMEX_HOME`/`.hermex` only; never reads/writes `.hermes` unless the user
  explicitly imports it (D18/D20).
- [ ] Gateway RPC coverage: every method/route the renderer calls exists in Hermex backend (close
  L18-01..05 and any desktop-only methods) with contract tests; missing methods fail gracefully.

## 3. Shell features
- [ ] Native window controls/menus, tray/menu bar, notifications (permission + click routing),
- [ ] Desktop lifetime defaults match Windows Hermes expectations: **closing the app quits the desktop process and its embedded backend** — no background service/tray/daemon left running by default (no autostart, no hidden gateway). Tray/autostart/scheduled-task modes are explicit opt-in flags only, and quit/shutdown is clean with no orphan child processes.
  file dialogs/attachments, clipboard, external links, deep-link/relaunch, single-instance.
- [ ] Terminal/PTY (Windows ConPTY helper + Linux PTY), file preview pane, browser/preview guest,
  session pop-out windows, pet/HUD overlays where upstream has them — either implemented or
  explicitly excluded in an ADR with a UI affordance that says so.
- [ ] Auto-update integration for Hermex (check/download/install/relaunch) tied to our release
  feed/schema, never silently replacing a user's normal Hermes install.

## 4. Packaging & distribution
- [ ] **Single Windows install experience**: one Hermex installer/MSIX installs Desktop + bundled
  backend (`hermex.exe` sidecar), bundled skills, launchers, and sets up `HERMEX_HOME`; optional CLI
  entry point; uninstaller without `-Purge` preserves `.hermex`. Secondary portable zip allowed.
- [ ] WebView2 bootstrapper handling; install dir `%LOCALAPPDATA%\Programs\Hermex`; MSIX identity
  `Vonix.Hermex` / `network.vonix.hermex`; no collision with a normal Hermes install (install dir,
  shortcuts, task, profile, registry, PATH).
- [ ] Signed binaries/installers (Authenticode/EV) and signed MSIX when a certificate is provided;
  SmartScreen/reputation notes documented; reproducible CI build artifacts with SHA-256/sbom.
- [ ] Linux packaging (AppImage/deb or tar) if desktop is offered on Linux; parity of profile
  isolation on Unix.

## 5. Performance & stability (must beat upstream Electron)
- [ ] Measured baseline vs upstream Electron: cold/warm startup time, RSS idle + active chat,
  install size, GPU/CPU idle; regression budget recorded in `parity/` or `docs/` with reproducible
  commands and numbers on the same Windows host.
- [ ] Long-session soak (chat streaming, terminal output, many attachments), reconnect/recovery,
  crash reporting/log bundle with no secrets; clean exit leaves no orphan `hermex.exe`/sidecar.
- [ ] Memory/disk safety: bounded asset cache/log rotation; backend process supervision.

## 6. Security & privacy
- [ ] Loopback-only dashboard/API, token auth, CSP configured for the webview, navigation/external
  URL policy, no `nodeIntegration` analogue (Tauri allowlist/capabilities minimal).
- [ ] Secrets never logged; profile/ACL protections on Windows match D18/D20; updater verifies
  checksums/signatures.

## 7. Verification & release gate
- [ ] CI jobs: root Rust `gate` (existing), desktop renderer build, Tauri build, IPC contract test,
  packaging test, release artifact verification. Tag `v<upstream>-rs` (or `-pN-rs`) publishes desktop
  + backend together when the desktop artifact is part of that release; preview tags stay
  `-ui-preview` pre-releases only.
- [ ] Owner Windows-host smoke checklist (D10): fresh-profile install, coexistence with normal
  Hermes, launch, chat, dashboard/session, terminal, notifications, uninstall keep/profile purge.
- [ ] `PORT-CHECKLIST.md` L19 items closed with evidence; ADRs updated for all divergences.

## Current status (honest)
- Done (static/CI): upstream v1.0.7 renderer builds in CI and embeds into a Windows Tauri v2 shell;
  in-process web server + gateway start on launch; `hermes:connection` / `hermes:gateway:ws-url*` /
  `hermes:api` / `hermes:app:version` / `hermes:log-error` bridge channels; default window
  1280×780 (min 960×620), centered, Rust-clamped to the monitor work area; closing exits the process
  and embedded services, no tray/autostart by default; unified `install.ps1` installs both
  `hermex.exe` + `hermex-desktop.exe` with Desktop as the default Start Menu shortcut and explicit
  `-Tray`/`-Autostart` opt-ins; `uninstall.ps1` removes both exes/shortcuts/task and preserves
  `.hermex` unless `-Purge`; MSIX manifest declares both full-trust apps; `desktop.yml` runs on
  `v*-rs` tags and attaches `hermex-desktop-windows.zip` + `.sha256`; perf harness
  `scripts/desktop-perf/measure-desktop.ps1` + `docs/DESKTOP-PERF.md` scaffolded; auto-updater off.
- Not done: remaining bridge channels, single-instance/deep-link, shell features (menus, notifications,
  dialogs, external links, PTY, preview pane), Windows-host runtime verification (window fit, install,
  uninstall, MSIX), signing, performance measurements on a Windows host, L18/L20 backend parity, D10
  host smoke.
