# Hermex Desktop (Tauri v2 + upstream v1.0.8 React renderer)

Hermex Desktop is the full desktop product for **Hermes by Zeryn Agents**: the pinned upstream
Hermes v1.0.8 React/TypeScript renderer (`apps/desktop/src`, `apps/shared`) for an exact **1:1 UI**
on a lightweight **Tauri v2 Rust shell** using the OS WebView2 runtime on Windows (lower RAM /
faster startup / smaller install than Electron). The Electron app stays as the behavior oracle
only.

## Supported platforms and install

| Platform | Desktop | Backend / CLI |
| --- | --- | --- |
| Windows 10/11 x64 | `hermex-desktop.exe` (WebView2 runtime; bootstrapper handling in installer + Tauri config) | `hermex.exe` |
| Linux x64 | not offered in this release (Windows-first desktop scope) | `hermes-agent-rs-linux-x64.tar.gz` + `packaging/linux/install.sh` |

One per-user Windows kit installs both products:

```powershell
# from the extracted hermex-windows-x64.zip with hermex-desktop.exe placed beside install.ps1
powershell -ExecutionPolicy Bypass -File .\install.ps1
# opt-in background/tray modes (off by default)
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Autostart -Tray
```

`install.ps1` installs Desktop + backend + bundled skills + helper scripts into
`%LOCALAPPDATA%\Programs\Hermex`, adds the directory to user PATH, creates the isolated
`%USERPROFILE%\.hermex` profile with a user-only ACL, detects the WebView2 runtime (running a
bundled `MicrosoftEdgeWebView2Setup.exe` when present), and creates Start Menu shortcuts with
`Hermex` (Desktop) as the default. `uninstall.ps1` removes both executables, shortcuts, scheduled
task and PATH entry while preserving `.hermex` unless `-Purge` is passed. MSIX packaging lives in
`packaging/windows/AppxManifest.xml` + `build-msix.ps1` (full-trust Desktop + CLI applications,
scripts and skills staged). Tag builds publish `hermex-desktop-windows.zip` + `.sha256` alongside
the backend assets.

Binaries are currently unsigned; Authenticode/EV code-signing requires the external certificate.
Until it is supplied, releases ship with `.sha256` checksums and SmartScreen may warn.

## Layout

| Path | Purpose |
| --- | --- |
| `tauri/` | Tauri v2 desktop shell (Rust crate, config, commands) |
| `tauri/renderer-dist/` | Renderer build output embedded into the app (generated; not committed) |
| `bridge/desktop-bridge.js` | Compatibility `window.hermesDesktop` bridge injected before the renderer |
| `../docs/DESKTOP-IPC-INVENTORY.md` | Generated list of every upstream IPC channel |

## Architecture

```
upstream v1.0.8 React renderer (1:1 UI, pinned to parity/UPSTREAM-PIN.json)
        │  window.hermesDesktop.*  (compat bridge)
        ▼
bridge/desktop-bridge.js  ──invoke('hermes_bridge', {channel, payload})──►  Tauri Rust core
                                                                              │
                                                                              ├─ Hermex web server + gateway (in-process, loopback)
                                                                              ├─ profile/config/secret paths (HERMEX_HOME isolation D18)
                                                                              ├─ window controls / work-area fit
                                                                              └─ bridge transport + desktop log
```

- The renderer is built from the pinned upstream v1.0.8 tag in CI (Node + pnpm per upstream) and
  embedded as static assets — no Electron/Chromium runtime is shipped.
- Every upstream `preload.ts` IPC channel maps to a Tauri command or a documented platform
  exclusion. Inventory: **224 invoke / 38 send / 53 event channels, 237 handler sites**
  (see `docs/DESKTOP-IPC-INVENTORY.md`).
- Renderer/gateway traffic that already goes over HTTP/WebSocket talks to Hermex directly; shell
  capabilities (window management, tray/menu, notifications, file dialogs, terminal PTY, updater)
  are Rust/Tauri commands.

## Current implementation

1. **Tauri v2 shell + inventory** — Tauri v2 crate/config/bridge shim and IPC inventory in place.
2. **Renderer pipeline** — `desktop.yml` checks out pinned upstream `v1.0.8`, builds the React
   renderer with pnpm/vite, embeds `bridge/desktop-bridge.js`, and feeds the Windows Tauri build.
3. **Backend bridge** — in-process Hermex web server + gateway start on launch (loopback, bearer
   session auth, minted WS tickets); mapped channels: `hermes:connection` (`:for`, `:revalidate`),
   `hermes:gateway:ws-url*`, `hermes:api`, `hermes:app:version`, `hermes:log-error`,
   `hermes:window-control`. Remaining channels tracked in `desktop/ACCEPTANCE.md` §2.
4. **Shell** — frameless window with upstream v1.0.8 custom top bar/window controls, default
   1280×780 (min 960×620) centered and clamped to the monitor work area; closing exits the process
   and embedded services, no tray/autostart by default. Opt-in tray script ships in
   `packaging/windows/hermex-tray.ps1`. Menus/notifications/dialogs/PTY/guest panes and
   single-instance/deep-link are tracked in `desktop/ACCEPTANCE.md` §3.
5. **Packaging & verification** — unified Windows installer/MSIX scripts + portable zip, tag
   release attachment, static packaging contract tests (`tests/windows_packaging.rs`), and the
   desktop performance harness (`scripts/desktop-perf/measure-desktop.ps1`,
   `docs/DESKTOP-PERF.md`). Windows-host smoke (D10), performance numbers, signing, and the
   remaining bridge/parity items are tracked in `desktop/ACCEPTANCE.md`.

## Window & lifetime defaults

- Default window: `1280×780` logical, minimum `960×620`, centered, frameless with the upstream
  custom top bar, title `Hermex`. On startup `fit_window_to_work_area` (`tauri/src/lib.rs`) clamps
  the logical size to the current monitor's work area (taskbar excluded, 24 px edge margin) and
  re-centers, so the bottom of the window stays on-screen on 100%–125% scaled displays.
- **No background/tray/autostart by default**: closing the window exits the process and its
  in-process web server + gateway. Tray/autostart are explicit opt-in flags of the Windows
  installer (`install.ps1 -Tray` / `-Autostart`), never installed by the desktop app.
- Packaging: Start Menu `Hermex` launches Desktop by default, `Hermex CLI` keeps
  `start-hermex.cmd`; tag builds attach `hermex-desktop-windows.zip` + `.sha256` to the GitHub
  release (`desktop.yml`).
- Performance methodology + harness: `docs/DESKTOP-PERF.md`,
  `scripts/desktop-perf/measure-desktop.ps1`.

## Local build (after renderer pipeline)

Tauri v2 + Rust stable; on Linux needs WebKitGTK dev packages, on Windows WebView2 (present on
Windows 10/11) or the bundled bootstrapper. Do not commit `renderer-dist/` or `target/`; heavy
builds belong on GitHub CI.
