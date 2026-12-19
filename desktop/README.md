# Hermex Desktop (Tauri v2 + upstream React renderer)

Performance-first desktop shell for **Hermes by Zeryn Agents**. This app reuses the upstream
Hermes v1.0.6 React/TypeScript renderer (`apps/desktop/src`, `apps/shared`) for an exact **1:1 UI**
and replaces the heavy Electron main process with a **Tauri v2 Rust shell** using the OS WebView2
runtime on Windows (lower RAM / faster startup / smaller install than Electron). The Electron app
stays as the behavior oracle only.

## Layout

| Path | Purpose |
| --- | --- |
| `tauri/` | Tauri v2 desktop shell (Rust crate, config, commands) |
| `tauri/renderer-dist/` | Renderer build output embedded into the app (generated; not committed) |
| `bridge/desktop-bridge.js` | Compatibility `window.hermesDesktop` bridge injected before the renderer |
| `../docs/DESKTOP-IPC-INVENTORY.md` | Generated list of every upstream IPC channel to port |

## Architecture

```
upstream v1.0.6 React renderer (1:1 UI, pinned to parity/UPSTREAM-PIN.json)
        │  window.hermesDesktop.*  (compat bridge)
        ▼
bridge/desktop-bridge.js  ──invoke('hermes_bridge', {channel, payload})──►  Tauri Rust core
                                                                              │
                                                                              ├─ Hermex backend (hermex.exe gateway / HTTP / WS)
                                                                              ├─ profile/config/secret paths (HERMEX_HOME isolation D18)
                                                                              ├─ window/menu/tray/notify/native dialogs
                                                                              └─ updater + launch bootstrap
```

- The renderer is built from the pinned upstream oracle snapshot in CI (Node + pnpm per upstream) and
  embedded as static assets — no Electron/Chromium runtime is shipped.
- Every upstream `preload.ts` IPC channel must map to a Tauri command or an explicit, documented
  unsupported stub. Inventory: **224 invoke / 38 send / 53 event channels, 237 handler sites**
  (see `docs/DESKTOP-IPC-INVENTORY.md`).
- Renderer/gateway traffic that already goes over HTTP/WebSocket should talk to Hermex directly;
  Electron-only shell features (window management, tray/menu, notifications, file dialogs, updater,
  backend spawn/lifecycle, terminal PTY) are ported into Rust/Tauri commands.

## Build phases

1. **Scaffold + inventory** — done: Tauri v2 crate, config, bridge shim, IPC inventory.
2. **Renderer build pipeline** — done: `desktop.yml` checks out the pinned upstream tag, builds the
   React renderer with pnpm/vite, embeds `bridge/desktop-bridge.js`, and feeds the Windows Tauri build.
3. **Backend bridge core** — in progress: in-process web server + gateway start on launch;
   `hermes:connection`, `hermes:gateway:ws-url*`, `hermes:api`, `hermes:app:version`,
   `hermes:log-error` mapped; remaining channels tracked in `docs/DESKTOP-IPC-INVENTORY.md`.
4. **Shell features** — partial: window defaults/work-area fit + clean exit on close done; menus/tray
   (opt-in), notifications, dialogs, external links, PTY, preview pane, single-instance/deep-link pending.
5. **Packaging & verification** — static contract done: unified `install.ps1`/`uninstall.ps1` install
   both exes with Desktop as default shortcut, MSIX manifest covers both apps, tag builds attach
   `hermex-desktop-windows.zip`. Windows-host smoke test (D10), signing, and performance numbers pending.

## Window & lifetime defaults (v1.0.7)

- Default window: `1280×780` logical, minimum `960×620`, centered, title `Hermex`. On startup
  `fit_window_to_work_area` (`tauri/src/lib.rs`) clamps the logical size to the current
  monitor's work area (taskbar excluded, 24 px edge margin) and re-centers, so the bottom of
  the window stays on-screen on 100%–125% scaled displays (e.g. 1536×864 logical work area).
- **No background/tray/autostart by default**: closing the window exits the process and its
  in-process web server + gateway. Tray/autostart are explicit opt-in flags of the Windows
  installer (`install.ps1 -Tray` / `-Autostart`), never installed by the desktop app.
- Single-instance and deep-link/relaunch are not yet wired: they need
  `tauri-plugin-single-instance` (or a Win32 named mutex), which is deliberately not added
  until the plugin/lockfile change is reviewed; tracked in `desktop/ACCEPTANCE.md` §3.
- Packaging: unified per-user Windows kit installs both `hermex-desktop.exe` and
  `hermex.exe`; Start Menu `Hermex` launches Desktop by default, `Hermex CLI` keeps
  `start-hermex.cmd`. Tag builds attach `hermex-desktop-windows.zip` + `.sha256` to the
  GitHub release (`desktop.yml`).
- Performance methodology + harness: `docs/DESKTOP-PERF.md`,
  `scripts/desktop-perf/measure-desktop.ps1` (Windows baseline numbers pending host run).

## Local build (after renderer pipeline)

Tauri v2 + Rust stable; on Linux needs WebKitGTK dev packages, on Windows WebView2 (present on
Windows 10/11). Do not commit `renderer-dist/` or `target/`; heavy builds belong on GitHub CI.
