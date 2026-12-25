# Hermex — Handoff to the Windows agent (v1.1.0-p4-rs)

Date: 2026-12-25. Source prompt: `docs/HERMEX-FULL-TEST-DEV-CONTINUE-PROMPT.md` (Pargon, Dec 25 ~03:33 EST).
Handoff authority: Pargon via Venix.

## Release

- Tag / release: **`v1.1.0-p4-rs`** — https://github.com/Vonix-Network/Hermex/releases/tag/v1.1.0-p4-rs
- Exact commit: `28ed133` (main merge of PR #12; release/desktop workflows ran on this tag commit)
- Unified Windows zip (CLI + Desktop together): https://github.com/Vonix-Network/Hermex/releases/download/v1.1.0-p4-rs/hermex-windows-x64.zip
  SHA-256 `c298672f059adf5ca55121ab89138e828af755a3668a339de2eff0e36c1aa9fa` (42,689,232 bytes)
- Desktop-only zip: https://github.com/Vonix-Network/Hermex/releases/download/v1.1.0-p4-rs/hermex-desktop-windows.zip
  SHA-256 `d2ca8c285de3f48c3c6e6fc53db0b11bf1a2814f0175e4720d76f474c36f3f33`
- Linux tar: https://github.com/Vonix-Network/Hermex/releases/download/v1.1.0-p4-rs/hermes-agent-rs-linux-x64.tar.gz
  SHA-256 `67522f189da5b3fdd8abfee873a4a05adc838d9d6ad7f005fdc6053b73582b18`
- Checksums: `.sha256` sidecars + `SHA256SUMS` on the release (all verified from the public URLs).

## What changed since p3

p3 was already installed + verified live on Pargon's laptop (zero-error clean boot). p4 adds the
remaining open defects from the Dec 25 prompt:

1. **Local agents under remote (returning)** — fixed. The desktop bridge no longer answers a
   remote-scoped request (`connectionId` other than `local`) with local data: `/api/profiles` for a
   remote scope returns an empty profile list, other remote-scoped routes return their empty shape
   or a clear local-build error; `hermes:connection`, `hermes:gateway:ws-url`, and `hermes:api`
   reject remote `connectionId`s natively. Local profiles stay only under **This computer**.
   Regression test: `desktop/bridge/desktop-bridge.test.mjs`.
2. **SSH setup Hermex/Hermes selector** — restored in the connection-registry SSH editor
   (Settings → Gateways → Add connection → SSH, and edit), with the same selector in the classic
   gateway settings form: `Auto-detect (Hermex first)` / `Hermex home (~/.hermex)` /
   `Hermes home (~/.hermes)`, saved as `remoteFlavor`. Saved SSH connection tests now call the Rust
   `hermes:ssh:probe` with host/user/port/flavor (probe accepts `remoteFlavor`).
3. **Desktop hang / watchdog** — added. The bridge sends `hermes:health:heartbeat` every 2s; the
   native shell writes `desktop-heartbeat.json`, logs stalls/boot timeouts to
   `desktop-bridge.log`, and reloads the webview (45s boot grace, 20s stall timeout, 20s backoff,
   max 5 reloads). Backend startup failures and unexpected gateway transport exits are logged.
   Unit tests cover detection (`desktop/tauri/src/health.rs`).
4. **Slow boot** — `/api/profiles/sessions/sidebar` now loads all session usage totals in one SQL
   read (`SessionStore::usage_totals_all`) instead of one transaction per session; the bridge logs
   any `hermes:api` call ≥1s as `slow-api` with path + duration for further profiling. Live boot
   time on Pargon's laptop is still to be measured on p4.
5. **Resume `not_found`** — durable-session hydration now searches sibling profile stores under the
   gateway root when the active store lacks the session id, switching to the owning profile before
   returning the snapshot. Not reproduced on p3 boot; if it recurs, capture exact log lines/ids.
6. Ticket close button is a separate lane per the prompt; not touched here.

## Test evidence (p4 commit `28ed133`)

- PR #12: **All required checks pass** — Rust fmt, Test all targets (Linux), Test all targets
  (Windows), Linux runtime harness, Clippy ratchet, Cargo deny, Desktop Tauri tests (Windows),
  Latency benchmarks, Brand audit ratchet, windows-install-e2e, renderer, Hermex desktop (Tauri v2,
  Windows).
- Tag workflows: `build-release` (Linux + Windows build, gate, draft release) and `desktop`
  (renderer, Tauri Windows build, attach-release bundling desktop exe into the unified zip) both
  green.
- Public asset verification: all three archives downloaded from the release URLs; `SHA256SUMS`
  verified OK; `hermex-windows-x64.zip` contains `hermex.exe` (27,179,008 bytes) and
  `hermex-desktop.exe` (56,240,640 bytes) — desktop hash matches the standalone desktop zip.
- Built renderer artifact (CI): `<title>Hermex</title>`, 0 `Hermes` labels in JS assets, Hermex
  brand labels and `hermex update` copy present; Target installation selector present in both SSH
  forms (`Auto-detect (Hermex first)` / `Hermex home (~/.hermex)` / `Hermes home (~/.hermes)`).
- Bridge contract probes: 67 assertions, contract inventory 0 gaps, bridge audit 20/20; bridge
  unit tests cover heartbeat, remote-scope isolation, SSH probe, version/roster/journal.
- Windows install e2e (CI) green on same commit; p3 live boot on Pargon's laptop had zero error
  lines (Venix verified 2026-12-25).
- Changelog: `CHANGELOG.md` section `v1.1.0-p4-rs` lists every change.

## Still open (not in p4)

- Full 1:1 parity remainder from the prompt: 41 refused commands, remaining chat flags and slash
  commands, RB-02 CLI/help (CLI help text still shows `hermes ...` in places), RB-04 Linux
  packaging, RB-01 Unix home migration (`~/.hermes → ~/.hermex` with legacy detection + opt-in
  migration), `HERMES_* → HERMEX_*` env var warning/fallback, TW/P tasks.
- Slow-boot live measurement on Pargon's laptop; `slow-api` entries now identify any endpoint >1s.
- Live watchdog validation on Windows (unit-tested detection; needs a real hang/reload test).
- Ticket close button lane (separate dispatch).

## Install on Pargon's laptop (DESKTOP-QQOELTK)

1. Close all existing Hermex Desktop/console windows (check Task Manager for `hermex-desktop.exe`
   and `hermex.exe`).
2. Download https://github.com/Vonix-Network/Hermex/releases/download/v1.1.0-p4-rs/hermex-windows-x64.zip
   and verify SHA-256 `c298672f059adf5ca55121ab89138e828af755a3668a339de2eff0e36c1aa9fa`.
3. Extract the zip (it contains both `hermex.exe` and the matching `hermex-desktop.exe`).
4. In PowerShell in that folder:
   `powershell -ExecutionPolicy Bypass -File .\install.ps1`
   (installs to `%LOCALAPPDATA%\Programs\Hermex`, keeps `.prev` backups, creates Start Menu
   shortcuts and Desktop `Hermex.lnk`).
5. Launch from the Desktop **Hermex** shortcut.

## Verification checklist on the real screen (Windows agent)

- [ ] Launch from Desktop `Hermex.lnk`; window title Hermex; top bar shows `v1.1.0-p3`/`p4`
      (no `unknown (update)`, no plain `Unknown` approval chip).
- [ ] Branding: Hermex throughout (sidebar/document/pane/header, Message Hermex, Talk to Hermex,
      Market, Settings account); update copy says `hermex update` (no `hermes update`).
- [ ] Agents: **This computer** lists only local profiles (default + any local profiles); a saved
      remote/SSH connection group shows only its own agents (none of This computer's profiles).
      New agent is enabled for This computer and for reachable SSH agents.
- [ ] SSH setup: Settings → Gateways → Add connection → SSH shows the Target installation selector
      with Auto-detect (Hermex first) / Hermex home (~/.hermex) / Hermes home (~/.hermes); saving
      persists it; Test probes via SSH and reports flavor/version.
- [ ] Settings → Agent settings / local-device section opens without `e.state is not a function`.
- [ ] Fresh `%USERPROFILE%\.hermex\desktop-bridge.log`: zero error lines on clean boot; no
      `Resume failed not_found`; no `e.state`; no 1006; no repeated spam. `slow-api` entries (if any)
      name any API call ≥1s.
- [ ] `%USERPROFILE%\.hermex\desktop-heartbeat.json` exists, `healthy: true`, `heartbeatAgeMs` stays
      low (< ~3s), `heartbeatSeq` increases.
- [ ] Boot time: note `renderer.ready` elapsed and config phase from the log; compare to p3's
      12,576ms / 7,914ms config.
- [ ] Hang resilience (optional/if safe): wedge the app's WebView2 renderer (not Pargon's browser)
      and confirm watchdog lines appear in `desktop-bridge.log` (`renderer heartbeat stalled ...;
      reloading webview`) and the window recovers after reload; `desktop-heartbeat.json` `reloads`
      increments.
- [ ] Uninstall test (disposable or after backup): removes exes/shortcuts including Desktop
      `Hermex.lnk`; preserve `.hermex` by default.
- [ ] Do not close or disturb Pargon's browser or any call while testing.

Report back with the fresh log lines, boot timings, and any screen-only failures.
