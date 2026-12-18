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

1. **Scaffold + inventory** (this commit): Tauri v2 crate, config, bridge shim, IPC inventory.
2. **Renderer build pipeline**: CI step that checks out the pinned upstream tag, installs pnpm/Node,
   builds `apps/desktop` renderer (`vite build` / upstream build scripts), copies `dist` into
   `desktop/tauri/renderer-dist`, and embeds it in the Windows Tauri build.
3. **Backend bridge core**: Tauri commands for `hermes:connection`, `hermes:gateway:ws-url*`,
   `hermes:api`, profile/config/skills/dashboard, spawn/health for `hermex.exe gateway`; align
   missing gateway RPC methods (L18 delta) required by the renderer.
4. **Shell features**: window state/controls, application menu/tray, notifications, file dialogs,
   external links, terminal/PTY, clipboard, preview pane.
5. **Packaging & verification**: MSIX/installer output, Hermex identity/paths (`%LOCALAPPDATA%\\Programs\\Hermex`,
   `HERMEX_HOME`), Windows-host smoke test (D10), replace Electron tray launchers; 1:1 UI diff against
   upstream Electron oracle.

## Local build (after renderer pipeline)

Tauri v2 + Rust stable; on Linux needs WebKitGTK dev packages, on Windows WebView2 (present on
Windows 10/11). Do not commit `renderer-dist/` or `target/`; heavy builds belong on GitHub CI.
