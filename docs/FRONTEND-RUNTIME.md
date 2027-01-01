# Frontend Runtime Architecture — Separate GPUI / Tauri Launchers and an Optional Headless Backend

**Status: design + read-only feasibility audit (2026-12-30). Nothing in this document is
implemented or measured beyond the repository facts cited inline. It is a proposal for a
pending lane (`RT-01…RT-07` in `PORT-CHECKLIST.md`), not a claim of shipped capability or
performance.** All current-state statements were verified by reading the working tree (and
`git show origin/feat/gpui-native-gui:...` for the GPUI branch); no builds, tests, installs,
or live process measurements were run for this audit.

## 1. Short answer

- **Separate GPUI and Tauri launchers sharing one profile/config/session store are feasible and
  mostly already separated at the crate boundary.** `hermex-gpui` (branch
  `origin/feat/gpui-native-gui`) is a standalone crate that depends on the root
  `hermes-agent-rs` library and GPUI, not on `desktop/tauri`; Tauri lives only in
  `desktop/tauri` (`tauri`, `wry`, `webview2-com`, `tao`). Launching only `hermex-gpui` today
  runs zero Tauri/WebView2 processes. **The main gap is packaging on Windows:** the shipped
  unified `hermex.exe` is the Tauri binary, so using it for CLI or a background backend still
  ships Tauri code; a CLI/backend-only binary (the root crate, `hermex`/`hermex-backend`) and a
  componentized installer are required for a guaranteed zero-Tauri footprint.
- **A backend without an open terminal is not available end-to-end today.** `hermex serve`
  is foreground-only (`src/cli/serve.rs`) with `--stop`/`--status` against a per-profile
  `serve.json`; it cannot detach itself. The Windows installer's opt-in `-Autostart` Scheduled
  Task and the Linux `packaging/hermex.service` systemd user unit both invoke
  `hermex gateway run`, but the current CLI parser has no `gateway` subcommand (only low-level
  `GatewayArgs` requiring `--bind`, `--control-socket`, `--readiness`), so that path is not a
  working user-facing service today. There is no Windows Service, Task Scheduler management,
  `launchd` plist installer, or `hermex service` command. An opt-in per-user service is the
  right design (see §5), never a default.
- **Local frontend attach to an already-running headless backend is not implemented today.**
  Tauri and GPUI always start their own in-process web server + gateway. Remote SSH attach
  exists (`desktop/tauri/src/remote.rs`: spawn `hermex serve --port 0 --json`, parse the
  readiness line, forward loopback ports), which proves the loopback HTTP/WS/ticket contract is
  usable — but there is no local discovery + token handoff, no attach client in either
  frontend, and no per-profile single-instance arbitration for `serve`/GPUI/Tauri backends.
- **Zero browser/WebView when the web UI is unused is achievable.** `hermex serve` never opens
  a browser; GPUI has no WebView; Tauri creates WebView2 only when the Tauri app is launched.
  The browser dashboard (`hermex dashboard`) is a separate server-rendered HTML page that opens
  the OS browser unless `--no-open` is passed. Static React renderer assets are embedded in the
  Tauri binary today; `WebServerConfig::static_dir` supports serving static files but neither
  `serve` nor `dashboard` sets it. Serving the web renderer from a shared backend should be
  explicit opt-in (`--web-ui`) and never auto-launch a browser.

## 2. Verified current state

### 2.1 Process and backend model

| Component | Entry point | Backend startup | Ports / discovery | Shuts down with frontend? |
|---|---|---|---|---|
| CLI / headless `serve` | root `src/main.rs` → `src/cli.rs::serve_command` (`src/cli/serve.rs`) | Foreground process; starts `WebServer` + `GatewayServer` in one Tokio runtime | Web loopback (default `127.0.0.1:9119`, `--port 0` ephemeral); gateway loopback ephemeral; readiness JSON printed (with token) + `serve.json` persisted without token | Foreground; Ctrl-C exits; `serve --stop` kills persisted PID (`taskkill /PID … /T /F` on Windows, `kill -TERM` on Unix) |
| Tauri desktop | `desktop/tauri/src/main.rs` → `hermex_desktop_lib::run` (`desktop/tauri/src/lib.rs`) | Eager in-process `start_backend()` before `tauri::Builder` runs; web server on its own 2-worker Tokio runtime thread, gateway on a second 2-worker runtime thread | Both loopback ephemeral; no on-disk discovery record; `GatewayConfig` uses `desktop-gateway` paths but `run_until_loopback` publishes no control endpoint; renderer talks to in-process `DesktopApi` via `hermes_bridge`, WS URL minted in-process | Yes: closing the window exits the process and both embedded services; no background service/tray/autostart by default |
| GPUI desktop (branch only) | `origin/feat/gpui-native-gui:desktop/gpui/src/main.rs` → `Backend::start` (`src/backend.rs`) | Eager in-process `WebServer` + embedded gateway (`start_gateway`, `run_until_loopback`); owns separate web, gateway and SSE-client Tokio runtimes | Loopback ephemeral; SSE chat over loopback TCP; no on-disk discovery record; no control endpoint | Yes: process owns backend; no daemon mode |
| Browser dashboard | `src/cli.rs::dashboard_command` | Foreground `WebServer` (server-rendered `/dashboard` HTML; `static_dir` left `None`) | Loopback bind from flags; writes `dashboard.url` with `?token=`; opens OS browser unless `--no-open` | Foreground; `--stop/--status` explicitly unsupported |

Relevant facts:

- `WebServerConfig` (`src/web_server.rs`) defaults `static_dir: None`, `bind_addr: 127.0.0.1:0`,
  and mints a 256-bit random token unless supplied. `bind()` rejects non-loopback addresses.
- `GatewayServer::bind` (`src/gateway.rs`) rejects non-loopback binds and owns a `TicketStore`.
  `GatewayRuntime::run()` uses the private control transport (`ControlTransport::PrivateUnix`);
  the Windows named-pipe implementation exists (`windows_control_pipe_name`,
  `#[cfg(windows)] start_control` with `ServerOptions::first_pipe_instance(true)` and a default
  user DACL), while embedded hosts call `run_until_loopback`, which deliberately publishes no
  control record. (`docs/WINDOWS-PORT-AUDIT.md` and `packaging/windows/README.md` still describe
  the pipe as missing; the code has moved ahead of those notes.)
- `src/cli/serve.rs`: `--host` is validated loopback-only; `--insecure` is accepted and
  ignored; `--skip-build` and `--isolated` are accepted but unused; `--json` prints one
  readiness JSON line (`pid`, `host`, `web_port`, `gateway_port`, `profile`, `version`, `token`,
  `started_at`) for SSH attach; `serve.json` persists the same document **without** `token`.
  There is no `--daemon`/detach, no single-instance lock, no static asset serving, and no
  browser launch.
- `src/gateway.rs` `TicketStore` mints 30-second single-use interactive tickets; `hermex serve`
  exposes `POST /api/remote/ticket` when `remote_tickets` is wired.
- Cron already has cross-process per-profile ownership (`src/cron/ownership.rs`):
  `<profile>/cron/owner.json` plus an on-disk `.owner.lock`, with PID/boot-id/lease checks, so
  two scheduler processes do not both run cron ticks. This protects cron only; it does not stop
  two full backends from starting and duplicating MCP children/caches or gateway state.
- `src/mcp_runtime.rs` caches discovered MCP tools per process and spawns stdio/HTTP MCP servers
  on demand; each backend process has its own cache and child processes.

### 2.2 Tauri desktop architecture and dependencies

- `desktop/tauri/Cargo.toml` depends on `tauri = "2"` and `hermes-agent-rs = { path = "../.." }`.
  Its lockfile contains `tauri`, `wry`, `webview2-com`, and `tao` (WebView2 is the Windows
  renderer). `tauri.conf.json` embeds `renderer-dist` (upstream React renderer; ~35 MB on disk)
  via the Tauri custom protocol and configures `webviewInstallMode: embedBootstrapper`.
- `desktop/tauri/src/lib.rs::start_backend` always starts the embedded web server and gateway;
  `run()` calls `backend()` before showing the window. There is no mode to attach to an
  external/local backend, no UI-less/Web-only build, and no headless Tauri mode.
- `desktop/tauri/src/main.rs` is the unified Windows entry point: `hermex desktop`/`gui`/deep
  link enters Tauri; everything else runs the CLI (`hermex_agent_rs::cli`). `.github/workflows/
  desktop.yml` copies `hermex-desktop.exe` to `hermex.exe` and replaces the CLI-only binary in
  the Windows release zip. Linux release assets are built from the root crate only (no desktop).
  Consequently the Windows CLI/`serve`/`gateway` process is a Tauri-linked binary even when no
  window is opened; WebView2 runtime processes are created by Tauri only when it runs the app.
- Bridge: `desktop/bridge/desktop-bridge.js` exposes `window.hermesDesktop` and routes calls
  through the single Tauri command `hermes_bridge` (`desktop/tauri/src/lib.rs`). Local API calls
  use the in-process `DesktopApi`; gateway WS URLs are minted from the in-process ticket store;
  remote SSH channels use `desktop/tauri/src/remote.rs`.
- Single instance: `desktop/tauri/src/instance.rs` binds a loopback TCP handshake port
  (`INSTANCE_PORT_BASE = 47820`, span 700, hashed from `HERMEX_HOME`/`HERMES_HOME`, overridable
  via `HERMEX_DESKTOP_INSTANCE_PORT`), forwards `hermes://` deep links and exits a second Tauri
  launch. This is Tauri-only and is not a profile lock for GPUI, `serve`, or the CLI.

### 2.3 GPUI branch architecture

- Branch `origin/feat/gpui-native-gui` (not merged into `main`; see the GPUI lane in
  `PORT-CHECKLIST.md`, `PORT_STATUS.md`, and `docs/PARITY-MATRIX.md`):
  `desktop/gpui/Cargo.toml` is a standalone `[workspace]` with binary `hermex-gpui`, depending
  on `gpui = "=0.3.0"`, `gpui_platform = "=0.3.0"` (`x11`, `wayland`), root
  `hermes-agent-rs`, `serde`, `serde_json`, `tokio`, `futures-util`, `unicode-segmentation`.
- `desktop/gpui/Cargo.lock` has **no** `tauri`, `wry`, `webview2-com`, or `tao` entries. It does
  contain `tauri-winrt-notification` (transitive via `notify-rust` for Windows toast
  notifications) and `windows-capture`/`zed-scap`; neither is the Tauri framework or WebView2,
  but the dependency/license review should call them out explicitly.
- `src/backend.rs` mirrors Tauri: eager in-process `WebServer` + `GatewayServer` on loopback
  ephemeral ports, plus a loopback SSE chat client. Profile resolution uses `HERMEX_HOME` else
  `~/.hermex` (same profile layout as Tauri and CLI). There is no attach/discovery/single-
  instance code and no background/daemon flag.
- Branch-authored claims (not verified on `main` or on Windows): Linux Xvfb + lavapipe release
  startup median ~515 ms (fixture) / ~512 ms (real profile), idle `VmRSS` ~180.8–194.2 MiB,
  8 unit tests, fmt/clippy clean, 12 baseline + 6 oracle screenshots (`PROGRESS.md`,
  `REPORT.md`). They are software-renderer Linux measurements and exclude WebView2 entirely;
  Windows numbers and real GPU presentation are unmeasured. Branch CI run `51580822989`
  (2026-12-24) passed compile/test on ubuntu/macos/windows; the branch pins nightly for
  gpui 0.3.0 unstable std APIs and is 106 commits behind `main`.

### 2.4 Web UI serving path today

- `src/web_server.rs::static_asset` serves files from `WebServerConfig.static_dir` for non-
  `/api` paths (path-safe, `no-cache`), and is unauthenticated by design (static assets only;
  `/api/*` and `/dashboard` require bearer/cookie/token). Both `serve` and `dashboard` leave
  `static_dir = None`, so no static React bundle is served today. `hermex webapp` only writes
  config (`webapp.*`), prints a link and tells the user to start `serve`; it notes the webapp
  uses the embedded desktop renderer but does not wire static serving. With no `static_dir`,
  `GET`/`HEAD /` now returns `302 Found` with `location: /dashboard` preserving the query
  string (`?token=` survives; the redirect issues no cookie, the protected `/dashboard` target
  does the auth/bootstrap), and `/dashboard/` serves the same authenticated dashboard as
  `/dashboard` (`6f22a5a`); with `static_dir` set, `/` still serves the static `index.html`.
- Tauri embeds its own copy of `renderer-dist` in the binary; it does not use the loopback
  web server for HTML/JS assets. `hermex dashboard` renders server-side HTML and opens the
  browser; `hermex serve` is API-only and never launches a browser.

### 2.5 Service/daemon/Task Scheduler/systemd/launchd today

| Surface | What exists | Gap |
|---|---|---|
| CLI `serve` | `serve --stop`, `serve --status`, foreground process, `serve.json` | No detach/service-run mode, no lock, no secure token file, no idle shutdown/restart |
| Linux | `packaging/hermex.service` systemd **user** unit (`ExecStart=%h/.local/bin/hermex gateway run`); `scripts/install.sh` writes it and prints instructions; uninstall path list includes the unit | `gateway run` is not a wired CLI subcommand (`GatewayArgs` is a plain args struct requiring `--bind --control-socket --readiness`); no `systemctl --user enable` automation, no `serve` unit, no `launchd` mapping |
| Windows | `packaging/windows/install.ps1 -Autostart` registers Scheduled Task `HermexGateway` running `<exe> gateway run` at logon (falls back to Startup shortcut); `-Tray` optional; `uninstall.ps1` deletes task/shortcuts; no Windows Service registration | Same `gateway run` gap; no service lifecycle commands; no listener/token file; docs note gateway control transport work as pending (older than the implemented named pipe) |
| macOS | No launchd installer found | Needed for parity |
| Gateway CLI help | `src/cli/help/gateway.txt` lists `run/ensure/attach/service-status/start/stop/restart/status/install/uninstall/...` | Implementation (`GatewayArgs`/`gateway_command`) only takes low-level bind/control/readiness flags (`--issue-ticket` explicitly rejected); help is not matched by clap |

No background service, tray, or autostart is installed by default; the documented default
(close desktop = stop embedded services) matches the current code. The opt-in service paths
are the broken/incomplete part.

### 2.6 Profile/port conflict behavior today

- Independent frontends **do not conflict on ports**: each process binds `127.0.0.1:0` for web
  and gateway (or `serve` default 9119 unless `--port 0`). Multiple backends therefore start
  silently side by side, each with its own ticket store, MCP runtime/cache, gateway state and
  HTTP server; cron is serialized only by `cron/ownership.rs`.
- There is no shared per-profile backend lock. Tauri's single-instance TCP handshake is
  per-profile-hash and Tauri-only; `serve` is not locked (two `serve` invocations overwrite
  `serve.json`; `--stop` kills whichever PID is in the file); GPUI has no single-instance check.
  Concurrent writers to the profile's SQLite/session/config files are not arbitrated by a
  runtime lock (cron and individual stores have their own locks).
- Attaching a local frontend to a running `serve` is impossible today because (a) `serve.json`
  has no token, (b) neither frontend has an attach client, and (c) Tauri's local bridge always
  uses in-process `DesktopApi`. Remote `remote.rs` does attach over SSH by capturing the
  readiness JSON line (including token) and forwarding ports; its `Hermex` protocol starts
  `hermex serve --port 0 --json` on the remote host and mints tickets via `/api/remote/ticket`.

### 2.7 Current security/measurement/update facts

- Loopback enforcement: `serve --host` rejects non-loopback; `WebServer::bind` rejects
  non-loopback; `GatewayServer::bind` rejects non-loopback. `--insecure` does nothing.
- Credentials: bearer token (32 random bytes, URL-safe base64 no-pad), constant-time compare;
  `/dashboard?token=` bootstraps a `hermes_web_session` cookie derived with SHA-256, never the
  raw token; `/api/remote/ticket` mints 30 s single-use WS tickets; gateway control pipe uses
  first-pipe-instance plus current-user default DACL; profile home uses `home::ensure` private
  tree/ACLs (0700 Unix; best-effort `icacls` on Windows). The readiness token is printed to
  stdout; `dashboard.url` contains the token and is chmod 0600 on Unix only; `serve.json` omits
  it.
- Measurements: `docs/DESKTOP-PERF.md` defines the Windows process-tree RSS methodology but its
  Tauri baseline is still `<pending>`; no verified Windows RAM/startup numbers exist in the
  repo. GPUI numbers are branch Linux claims only.
- Updates: Windows ships one unified Tauri-linked `hermex.exe`; `hermes:updates:apply`
  (`desktop/tauri/src/lib.rs` → `shell::updates_apply`) invokes the updater with
  `--yes --no-gateway-restart`; updater keeps `.prev` and verifies versions/SHA. GPUI is not in
  the release/update pipeline, and there is no split-binary/daemon update coordination.

## 3. Target architecture (proposal)

### 3.1 Components and hard isolation

```
                 (optional, user-opted-in, per-user)
        ┌──────────────────────────────────────────────┐
        │  hermex-backend  (no Tauri / no WebView2)    │
        │  = hermex serve  (REST + gateway WS + cron)  │
        │  one process per profile; loopback only      │
        │  runtime.json + runtime.token (user-only)    │
        └───────▲───────────────▲───────────────▲──────┘
                │ attach        │ attach        │ attach (browser, optional --web-ui)
     ┌──────────┴──────┐ ┌──────┴─────────┐ ┌───┴──────────────┐
     │ hermex-desktop  │ │ hermex-gpui    │ │ browser          │
     │ Tauri v2 +      │ │ GPUI native    │ │ (no process if   │
     │ WebView2 only   │ │ UI, no Tauri/  │ │  web UI unused)  │
     │ when launched   │ │ WebView2       │ │                  │
     └─────────────────┘ └────────────────┘ └──────────────────┘
       fallback: embedded WebServer+Gateway in whichever single frontend is launched
```

- **Three/four binaries, shared library:** `hermex` CLI (+ `hermex-backend` alias or
  subcommand; root crate, zero Tauri/GPUI deps), `hermex-desktop` (Tauri shell only; links
  `hermes-agent-rs` for shared types/fallback embedded backend), `hermex-gpui` (GPUI shell;
  links only `hermes-agent-rs` + GPUI), and the optional `hermex` CLI/backend service. The
  backend binary must never be the Tauri-linked executable.
- **Shared data:** all launchers resolve the same `ProfileHome` (`HERMEX_HOME` else
  `~/.hermex` on Windows/Unix for Hermex) and share config, sessions, skills, MCP config,
  credentials and cron state. No frontend-specific profile copy.
- **WebView/Tauri isolation:** GPUI and backend crates must not depend on `desktop/tauri`; CI
  should assert `cargo tree`/lockfiles and Windows imports for `hermex-gpui`/`hermex` contain
  no `tauri`/`wry`/`webview2-com` (note `tauri-winrt-notification` is a notification helper, not
  Tauri/WebView2). Tauri launches WebView2 only when `hermex-desktop` is started; closing it
  releases WebView2 processes. GPUI-only and backend-only have no WebView2/msedgewebview2 and
  no Tauri process.
- **Web UI:** opt-in static serving only. `serve --web-ui` sets `static_dir` to the installed
  renderer-dist (or the Tauri-embedded assets are not used); backend never launches a browser.
  `hermex dashboard` remains the server-rendered dashboard with `--no-open` supported; no
  browser process is created unless the user opens a URL or omits `--no-open` on `dashboard`.

### 3.2 Option matrix

| Option | Processes (idle) | Backend instances | WebView2 | Default? | RAM / footprint implication |
|---|---|---|---|---|---|
| **A. Tauri embedded (today)** | `hermex-desktop` + `msedgewebview2` children | 1 in Tauri process (2+2 Tokio worker threads + SSE) | Required while Tauri runs | Yes (current Windows) | Highest idle due to WebView2/Chromium runtime; not yet measured on Windows (`DESKTOP-PERF.md` pending). No background after close. |
| **B. GPUI embedded (branch)** | `hermex-gpui` only | 1 in GPUI process (web + gateway + SSE client runtimes) | None | No (branch) | Branch claims ~181–194 MiB idle on Linux software Vulkan (unverified/Windows unmeasured); avoids WebView2. No Tauri/WebView2. |
| **C. Shared headless backend + attached frontends (proposed default when frontend launched?)** | 1 `hermex-backend` + selected frontend(s) (Tauri still has WebView2; GPUI has none) | Exactly 1 per profile; N frontends share it | Only if Tauri frontend is open | Proposed for service-enabled / multi-frontend, not necessarily default | Eliminates duplicate MCP servers/caches, gateway state, and second backend per frontend; frontend still costs its own UI. Backend-only ~single headless process (measure). |
| **D. Opt-in per-user background service (proposed)** | 1 `hermex-backend` at logon/background, 0 frontends until opened | 1, survives terminal/frontend close | None | No — explicit install/enable only | One persistent backend for cron/messaging/background automation; frontends attach transiently. Must not run N copies; idle stop optional/off for service. |

Recommended memory policy: **never run two backends for one profile**. Default behavior
remains A (Tauri) or B (GPUI) as chosen by the launched launcher: embedded backend inside that
single frontend. If a backend is already running (service/`serve`), the frontend attaches to it
instead of spawning a second. The opt-in service (D) is for users who want background agents or
share one backend across Tauri, GPUI, CLI and browser; it is not needed for the single-launcher
case.

### 3.3 Per-profile runtime lock, discovery and attach contract

Add a small backend runtime control module (e.g. `src/runtime_control.rs`):

1. **State dir:** `<profile-home>/runtime/` created private via `home::ensure` (0700 / user
   ACL).
2. **Lock/arbitration:** one backend per profile acquires an exclusive OS lock/endpoint:
   - Windows: named pipe `\\.\pipe\hermex-runtime-<hash(profile-home)>` created with
     `first_pipe_instance(true)` + current-user DACL (reuse the pattern in `src/gateway.rs`),
     or a locked `runtime.lock` file held open; Unix: `runtime/control.sock` (0600) or
     `flock` lock file.
   - The winning backend writes `runtime.json`; a loser either exits "already running" or
     becomes a client/attach.
3. **Discovery record `runtime.json` (non-secret):**
   ```json
   {
     "protocol": 1,
     "pid": 1234,
     "profile": "default",
     "profile_home": "C:\\Users\\me\\.hermex",
     "instance_id": "hermex-serve",
     "build_version": "1.1.2-p2-rs",
     "web_port": 9123,
     "gateway_port": 45678,
     "token_file": "runtime/token",
     "capabilities": ["api", "gateway-ws", "remote-ticket", "web-ui"],
     "started_at": "2026-12-30T12:00:00Z"
   }
   ```
   Only loopback addresses are valid; host is always `127.0.0.1`/`::1`.
4. **Token file `runtime/token`:** 32-byte random token minted by the backend at startup,
   written with owner-only file permissions (0600 on Unix; explicit owner-only ACL on Windows
   in addition to the private home), replaced atomically on each start (rotation). Not in
   `runtime.json`, not printed to service logs, not in CLI argv. `serve --json`/SSH attach may
   keep returning the token to its parent process for remote attach; service mode should print
   only the path/readiness without exposing the token in journald/Task Scheduler logs.
5. **Attach flow (frontend or CLI):**
   - Read `runtime.json`, check same profile/protocol and loopback-only ports, read token file,
     call `GET /api/health` + `GET /api/status` with `Authorization: Bearer <token>` with a
     short timeout; verify `profile` and `build_version` match (or report a version mismatch
     and refuse/restart per policy).
   - If healthy: attach. Get WS URL by calling `POST /api/remote/ticket` (requires
     `remote_tickets` wired in `serve`, which it is) and dial `ws://127.0.0.1:<gateway_port>/
     api/ws?...`; route REST calls to `http://127.0.0.1:<web_port>/api/...`.
   - If absent/stale: remove stale files only if the owning PID is dead; otherwise surface a
     conflict. Then follow the launch policy: **embedded** (start in-process backend, acquire
     lock), **spawn backend** (start `hermex serve` detached and wait for readiness), or
     **attach-only** (fail with a clear message).
   - Frontend flags/policy: default embedded when no backend; `--attach` or configured
     `runtime.mode = attach|embedded|auto`; explicit `--no-embedded` for attach-only. The
     default must not silently start a background service.
6. **Frontend routing changes:**
   - Tauri `desktop/tauri/src/lib.rs`: replace unconditional `start_backend()` with
     `resolve_backend()` returning either in-process `BackendInfo` or a remote/local client
     descriptor. Proxy `hermes:api` over authenticated loopback HTTP when attached; add a
     gateway WS URL helper that calls `/api/remote/ticket`; keep shell-only channels in Tauri.
     In embedded mode retain current `DesktopApi` path.
   - GPUI `desktop/gpui/src/backend.rs`: today already calls loopback HTTP SSE and loops back
     through gateway; parameterize base URL/token/ticket fetch and skip starting embedded
     servers when attached. Keep the same `Backend` API so UI modules do not change.
   - CLI/browser: `hermex serve --status`/`--stop` should read `runtime.json`; optional `hermex
     attach`/`hermex open` can print the authenticated URL without embedding a token in shell
     history.

### 3.4 Service/background backend (opt-in, per-user)

Implement `hermex service {install,uninstall,start,stop,restart,status}` (new CLI command) and
a service-run entry point (`hermex serve --service` or `hermex backend run`) that never opens a
window, never touches WebView2/Tauri, binds loopback only, and logs without tokens.

- **Default:** no service/autostart installed or enabled. `service install` requires explicit
  `--user` and does not enable logon start unless `--autostart` (or `--enable`) is also given;
  `service start` only starts for the current session unless enabled. Uninstall stops the
  process, removes the unit/task/plist, removes `runtime/` token/state, and leaves user
  profile data unless the existing uninstall `--purge` path is requested.
- **Windows:** use a per-user **Task Scheduler logon task** (or Startup shortcut fallback) for
  the opt-in autostart, replacing the broken `gateway run` action with the service-run command.
  Do **not** make a Windows SCM service the default: SCM services run in session 0, cannot show
  UI, and under LocalSystem do not get the user's profile/credentials/DPAPI/ACL context; a
  service is only appropriate as a separate explicit dedicated-account deployment for headless
  automation, not local desktop use. Mitigate console flashes by using a Windows-subsystem
  backend binary or hidden launcher; `service status` reports PID, loopback ports, and version.
  `uninstall.ps1` must remove the task regardless of install flag.
- **Linux:** systemd **user** unit (`~/.config/systemd/user/hermex.service`) with
  `ExecStart=.../hermex serve --service` (not `gateway run`), `Restart=on-failure`,
  `NoNewPrivileges=yes`, `PrivateTmp=yes`; enable only with explicit `--autostart`/enable step.
  Optional `loginctl enable-linger` is a separate explicit opt-in, never implied by install.
- **macOS:** `~/Library/LaunchAgents/network.vonix.hermex.plist` (user LaunchAgent, not a
  system daemon); `RunAtLoad`/`KeepAlive` only when the user opts into autostart.
- **Lifecycle:** start on demand via `service start` or frontend spawn policy; stop via
  `service stop`/`serve --stop`; frontends can close independently without stopping an enabled
  service. Optional idle stop (`--idle-timeout`) is off by default for service mode (cron,
  messaging gateways, kanban dispatcher may need it alive) and may be enabled explicitly for
  on-demand backends with no active turns; never stop mid-turn. Log rotation/size bounds belong
  to the host service log or a bounded file.
- **Security rules:** 127.0.0.1/::1 only (hard rejection already exists); loopback + bearer
  token + user-only token file; no LAN/public bind or tunneling in service mode; rotate token
  on every backend start; never place tokens in command lines, URL logs, or world-readable
  files; reject second backend for a profile; set restrictive ACLs on `runtime/` and token
  file; keep OAuth/credential paths in the same private profile tree; do not use `--insecure`.
- **Upgrade/restart coordination:** the backend reports `build_version` in
  `runtime.json`/`/api/health` and via WS ready payload. Frontends that attach verify
  version + protocol; on mismatch, prompt/restart via policy. `hermex update` must stop any
  installed service before swapping a running binary, swap, then restart only if it was
  running; on Windows use the existing rename-aside/`.prev`/rollback path and wait for the
  backend lock to release. Split binaries (`hermex`, `hermex-desktop`, `hermex-gpui`) should be
  released/versioned in lockstep and the installer/updater must keep them coherent (a Tauri
  updater must not leave an old backend or GPUI binary attached to a new renderer). Until GPUI
  is wired into release/update, GPUI remains separately built and must reject mismatched
  backend versions rather than silently attaching.

## 4. Direct answers to the request

| Question | Answer (current) | Needed for target |
|---|---|---|
| Separate GPUI/Tauri launchers sharing profile/config/sessions? | **Yes structurally:** separate binaries/crates share `ProfileHome` layout (`HERMEX_HOME`/`~/.hermex`); GPUI branch is a standalone crate and has no Tauri/WebView2 deps. Shipping packaging is not yet split (Windows unified `hermex.exe` is Tauri). | Split Windows release/installer/launchers; keep `hermes-agent-rs` shared; component selection in installer. |
| Zero Tauri/WebView2 when GPUI-only? | **Yes today on the GPUI branch** (no Tauri/wry/webview2-com crates in its lockfile; no WebView2 process). But if GPUI is launched next to a Tauri process or the Windows unified `hermex.exe` is used as backend, Tauri code/WebView2 may still be present. | Never use unified Tauri exe for backend/GPUI; CI/import checks; ensure no Tauri process/tree in GPUI-only acceptance. |
| Zero browser/WebView when web UI unused? | **Yes for backend and GPUI** (`serve` never opens a browser; GPUI has no webview). Tauri inherently uses WebView2 when launched; `dashboard` opens browser unless `--no-open`. | Explicit opt-in `--web-ui` static serving; never launch browser from backend/service; keep dashboard opt-in behavior. |
| Backend without terminal open today? | **No.** `hermex serve` is foreground; opt-in Windows task/systemd unit exist in packaging but call unwired `gateway run`; no detach or service manager. | `serve --service`/detach + per-user service install/start/stop/status + lock/discovery/token. |
| Attach a frontend to running headless `serve` today? | **No locally.** Remote SSH attach works (`remote.rs`, readiness JSON token + forwarded ports + tickets). | Local discovery/token file + attach client in Tauri/GPUI (+ policy/arbitration). |
| Do independent frontends conflict on profile locks/ports? | **Ports no** (ephemeral per process; `serve` default 9119 can conflict if two default `serve` runs). **Profile lock no** for GPUI/serve; only Tauri has its TCP single-instance port; cron has an owner lock. Duplicate backends/MCP children are possible. | One runtime lock/endpoint per profile; attach-or-embedded arbitration; test N frontends → 1 backend. |
| Stable loopback API/auth discovery contract? | API/auth primitives exist (loopback HTTP `/api/*` bearer/cookie, `/api/health`, `/api/status`, `/api/remote/ticket`, gateway `/api/ws` tickets, `serve --json` readiness). Local stable discovery/token file and attach path are missing. | Versioned `runtime.json` + token file + health/version handshake documented/tested (§3.3). |

## 5. Implementation plan and minimal touchpoints

Feature boundaries: the root library stays Tauri-free; `desktop/tauri` remains the only Tauri
crate; `desktop/gpui` remains the only GPUI crate and depends only on `hermes-agent-rs`;
service/CLI functionality lives in the root crate. Avoid adding Tauri to root or GPUI; do not
embed a second backend in the same profile when attach succeeds.

| Phase | Scope | Minimal touchpoints | Acceptance / evidence |
|---|---|---|---|
| **RT-01** Runtime control contract | Profile runtime lock/endpoint, `runtime.json` + user-only token file, stale-PID recovery, loopback/health/version probe, token rotation; wire into `serve`. | New root `src/runtime_control.rs` (or `src/backend_control.rs`); `src/cli/serve.rs` (write/read/remove state, `--service-mode`, `--token-file`/state path, safe logging); reuse `src/gateway.rs` Windows pipe/DACL pattern; tests in `tests/runtime_control.rs` (unit tests; no live daemon left behind). | Two `serve` starts → second attaches/exits cleanly; stale `runtime.json` cleaned; token file 0600/owner ACL; non-loopback rejected; `cargo test --test runtime_control` (when implemented). |
| **RT-02** Binary/feature isolation | Split launchers: CLI/backend (`hermex`, no Tauri), Tauri `hermex-desktop`, GPUI `hermex-gpui`; Windows release must not replace CLI-only backend with Tauri exe; componentized installer/start-menu shortcuts. | root `Cargo.toml` (keep no Tauri), `desktop/tauri/Cargo.toml`/release workflows, `packaging/windows/install.ps1`, Linux install/packaging, docs/README; GPUI branch rebase/merge lane (GPUI-01…05). | `cargo tree -p hermex-gpui` / binary import/lockfile audit shows no `tauri`/`wry`/`webview2-com`/`tao`; GPUI-only process list has no `msedgewebview2.exe`/Tauri; installer component matrix. |
| **RT-03** Attach mode and arbitration | Tauri `resolve_backend` + HTTP/WS client path; GPUI `Backend` attach path; `--attach`/`auto`/`embedded` policy; single frontend instance semantics (keep Tauri deep-link, add GPUI if needed); one backend per profile. | `desktop/tauri/src/lib.rs` (`start_backend`, `connection_value`, bridge API/WS paths), `desktop/gpui/src/backend.rs` (attach/discovery, SSE/WS URL), optional `src/backend_client.rs`; bridge/GPUI tests. | With daemon running, opening Tauri/GPUI creates 0 extra backends and chat/REST/WS work; with daemon stopped, default launch embeds one backend; no duplicate MCP/cron; version mismatch handled. |
| **RT-04** Optional web UI static serving | `serve --web-ui` sets `static_dir` to installed renderer-dist; no browser auto-launch; `/api`/`/dashboard` auth preserved; static-only assets remain loopback-only. | `src/cli/serve.rs`, `src/web_server.rs` (config already supports `static_dir`; verify asset auth/caching), `src/cli/missing2.rs` webapp messaging; tests for static vs `/api` auth. | Fetching `/` with `static_dir` serves the static renderer index; without `static_dir` (`dashboard`/`serve`) `GET`/`HEAD /` returns `302 Found` → `/dashboard` preserving the query string, and the protected dashboard target does the auth (as of `6f22a5a`; `/dashboard/` is an authenticated alias); `/api/*` still 401 without token; no browser process spawned by `serve`/service. |
| **RT-05** Opt-in per-user service | `hermex service install/uninstall/start/stop/restart/status [--autostart]`; Windows logon Scheduled Task (not SCM service by default), Linux systemd user unit, macOS LaunchAgent; fix/retire broken `gateway run` references; uninstall cleanup. | new `src/cli/service.rs` + `Command::Service` in `src/cli.rs`, `src/cli/serve.rs` service-run; `packaging/hermex.service`, `packaging/windows/install.ps1`, `uninstall.ps1`, new launchd template; packaging tests. | Service disabled by default; explicit install/start works; survives terminal close when enabled; stop/uninstall removes task/unit/plist and token; no auto-start without opt-in; Windows host smoke evidence. |
| **RT-06** Lifecycle, security, upgrades | Independent stop/restart of frontend vs backend; optional idle timeout (off for service); token rotation/ACL review; version handshake and updater stop/restart coordination; split-binary version coherence. | `src/cli/serve.rs`, `src/runtime_control.rs`, `src/cli/update.rs`, `desktop/tauri/src/shell.rs`/`native.rs`, `desktop/gpui/src/backend.rs`, packaging/update docs; security tests. | Start/stop/restart matrix; token never in logs/argv; update while service running stops/replaces/restarts or reports clear state; stale daemon version rejected. |
| **RT-07** Measurement + acceptance | Extend `docs/DESKTOP-PERF.md`/harness with process-count and process-tree RSS matrix for Tauri, GPUI, backend-only, shared daemon; publish verified Windows/Linux numbers; update docs/matrix statuses only after measurements. | `scripts/desktop-perf/measure-desktop.ps1` + new runtime measurement script; `docs/DESKTOP-PERF.md`, `docs/FRONTEND-RUNTIME.md`, `PORT_STATUS.md`, `docs/PARITY-MATRIX.md`. | All acceptance rows in §6 recorded with artifact SHA/host; GPUI-06/RT-07 closes only with observed numbers. |

Do not claim any RT item complete from source presence alone; follow `PORT-CHECKLIST.md` "How a
line is closed".

## 6. Acceptance criteria (to be measured after implementation)

All checks run on the same Windows host (and Linux for systemd) with isolated profiles; record
artifact hashes, OS build, and process list snapshot.

1. **Process isolation**
   - GPUI-only (service off, no Tauri launched): process tree contains `hermex-gpui` (and no
     `hermex-desktop`/`hermex.exe` Tauri process); zero `msedgewebview2.exe`; zero WebView2
     processes; `cargo tree`/lockfile/import audit of `hermex-gpui` and `hermex` has no
     `tauri`/`wry`/`webview2-com`/`tao`.
   - Tauri-only (service off): process tree contains `hermex-desktop` + its WebView2 children;
     zero `hermex-gpui` processes.
   - Backend-only (service running or `hermex serve`): zero frontend processes; exactly one
     backend process; loopback listener only.
   - Web UI unused: no browser process launched by backend/service; no `--web-ui` static route
     unless explicitly requested.
2. **Single backend per profile**
   - With a running backend, launching Tauri, GPUI, and a CLI/API client produces exactly one
     backend process per profile; RSS/process counts do not grow by another full backend;
     MCP server child count does not double; one `cron/owner.json` owner.
   - With no backend, launching exactly one frontend embeds exactly one backend; launching a
     second frontend either attaches (if configured) or is arbitrated per policy, never
     silently starts a second backend.
3. **Service opt-in/lifecycle**
   - Fresh install: no Scheduled Task/unit/LaunchAgent, no autostart, no listening port after
     all processes exit.
   - `service install --user` (without autostart) does not start at logon; explicit
     `--autostart`/enable creates the opt-in entry. `service start` starts a terminal-
     independent backend; closing the terminal and all frontends leaves it running only when
     service mode was enabled. `service stop` stops it; frontends can still launch embedded
     afterward. `uninstall` removes the service entry, runtime token/state, and leaves data
     unless purge requested.
   - Windows: task runs in the user session (no SCM session-0 issue); Linux: user unit with no
     root; macOS: user LaunchAgent.
4. **Security**
   - Non-loopback `--host`/bind is rejected; no LAN/public address is exposed.
   - Token file is owner-only (Unix 0600; Windows ACL current user only); `runtime.json`
     contains no token; logs/argv contain no token; token rotates on backend restart; stale/
     malformed token file fails closed; missing/wrong bearer gets 401.
   - Browser static assets contain no profile data; `/api/*` and `/dashboard` still require
     token/cookie even with `--web-ui`.
5. **Version/update coherence**
   - Attached frontend verifies `build_version` + protocol; stale daemon is reported and
     either restarted only with explicit approval/policy or refused; never silently mixes
     incompatible backend/UI.
   - Update while service running stops it, swaps binaries (`.prev`/rollback), restarts it,
     and reports state; no orphaned old backend remains.
6. **Footprint budgets (measured, not asserted here)**
   - Extend `scripts/desktop-perf/measure-desktop.ps1` / `docs/DESKTOP-PERF.md` to capture idle
     and active working set **and** summed process-tree working set + process counts for each
     option (Tauri embedded, GPUI embedded, backend-only, shared daemon + each frontend), plus
     WebView2 child count. Baselines must be filled before claiming RAM savings; the only
     current numbers are the branch's Linux Xvfb claims (not Windows, not verified).

Example inspection commands (after implementation; not run for this audit):

```powershell
# Windows: process tree + working set for running Hermex processes
Get-CimInstance Win32_Process |
  Where-Object { $_.Name -match 'hermex|msedgewebview2' } |
  Select-Object Name, ProcessId, ParentProcessId, WorkingSetSize, CommandLine
```

```bash
# Linux: RSS and process list
ps -eo pid,ppid,rss,comm,args | grep -E 'hermex|hermex-gpui|hermex-desktop'
# GPUI/backend independence checks (post-implementation)
cargo tree --manifest-path desktop/gpui/Cargo.toml | grep -Ei 'tauri|wry|webview'
cargo tree --manifest-path Cargo.toml | grep -Ei 'tauri|wry|webview'
```

## 7. Risks and open questions

- **GPUI maturity/toolchain:** branch-only, nightly-required gpui 0.3.0, 106 commits behind
  `main`, Linux-only smoke evidence, v1.1.0-only oracle, simplified settings/OAuth/cron and
  attachment gaps. A GPUI launcher can share the backend but cannot yet claim identical UI
  features until GPUI-01…05/parity work lands; Windows custom titlebar/decorations need real
  VM smoke.
- **Windows packaging/console/WebView2:** unified Tauri `hermex.exe` currently means backend/CLI
  runs are Tauri-linked; WebView2 runtime is required only for Tauri but the embedded
  bootstrapper/installer must not force it on GPUI/backend-only installs. Scheduled Task
  consoles, Task Scheduler vs SCM/session-0 semantics, and per-user ACLs need Windows-host
  proof. Code signing is still pending (per `docs/CODE-SIGNING.md`).
- **Discovery/security:** local loopback is not a user boundary on a shared machine; the token
  file must be owner-only and never logged (especially by journald/Task Scheduler). Static
  assets are unauthenticated by design, so `--web-ui` must stay loopback-only and serve no
  data. Any future LAN/mobile access must remain a separate authenticated opt-in, not a bind
  change.
- **Lifecycle/update:** a persistent backend can hold ports/files/credentials while frontends
  update; updater must stop/restart it cleanly. Idle-stop must not interrupt cron, messaging
  gateways, or active turns. Windows cannot replace a running executable; `.prev` rollback
  must include all split binaries coherently.
- **Duplicate work not fully solved by backend sharing:** MCP runtime caches and stdio servers
  are per process (`src/mcp_runtime.rs`), and cron ownership only serializes cron. Shared
  backend solves duplicates for cooperating clients; non-cooperating legacy binaries or
  direct CLI paths still need the profile runtime lock to avoid a second backend.
- **Open design decisions for the owner:** default launch policy when a background service is
  installed (attach vs prefer embedded); whether `auto` may spawn a service from a frontend
  without an explicit `service install`; default idle timeout for non-service daemons; whether
  Windows backend gets a Windows-subsystem binary to avoid console flashes; how GPUI binary
  joins release/update channels (separate artifact vs unified installer component).

## 8. Verified vs proposed (summary)

- **Verified repo facts:** process models, ports, tokens/tickets, loopback checks, single-
  instance Tauri handshake, GPUI branch crate/dependency/backend structure and branch-only
  measurements, static-dir support vs unwired `serve`/`dashboard`, packaging systemd/Task
  Scheduler entries, `gateway run` CLI parser gap, cron ownership lock, updater/unified exe
  behavior. Sources are the files/symbols named in §2 and in `PORT-CHECKLIST.md` RT lane.
- **Proposed, not implemented:** profile runtime lock/discovery/token file, attach client,
  backend-only split binaries/installer, `--web-ui` static serving, `hermex service` commands
  and per-user logon/systemd/launchd service wrappers, idle stop, update coordination, and
  every RAM/process measurement. No implementation or performance claim is made in this
  document.
