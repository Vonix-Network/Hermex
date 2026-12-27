# Hermex Release Readiness — remaining work tracker

Single checklist of everything still required to call the combined **v1.1.0-rs + Hermex Desktop**
release industry-grade and finish this phase. Items already covered by the active port lanes or
desktop v12 testing are marked with their source. Desktop renderer remains pinned to upstream
v1.0.8 in `.github/workflows/desktop.yml` (D24/D27/D28).

## A. Backend upstream parity (v1.0.6 L18 + v1.0.7 L20 + v1.0.8 L21 + v1.1.0 L22)
- [ ] **L18-01..05** — v1.0.6 upstream runtime/CLI/gateway/tools/persistence deltas (active lanes:
      `v108-agent-cli`, `v108-gateway-api`, `v108-tools-persist`).
- [ ] **L20-04..06** — v1.0.7 gateway attachments/prompt suggestions/side questions; runtime/provider/
      error-classification (Gemini/Vertex URL helpers etc); persistence/dashboard-auth/migrate delta.
- [ ] **L21-04..06** — v1.0.8 webhook batching; cloud/gateway/skills CLI delta; model picker lists,
      plugin/session/projects delta and Windows update/ACL/relaunch surfaces (real Windows runner
      verification required per `AGENTS.md`).
- [ ] **L22-04..06** — v1.1.0 targeted CLI subcommand delta; plugin SDK/connectors/backend dataset
      and tool delta; upstream desktop renderer (desktop lane owns pin) and Windows update/ACL
      surfaces (real Windows runner verification required per `AGENTS.md`). Skill revocation
      (L22-02), version/parity refresh (L22-01) and help/corpus refresh (L22-03) are closed.
- [ ] Integrate lane commits; run full CI `gate` (all-targets tests), CLI parity, docs-check,
      obligations/coverage/port-map refresh; close checklist lines with evidence commits.
- [ ] Known cleanup from Windows reports: `--version`/`config show` leak Linux oracle build path +
      `Python/OpenAI SDK/Up to date` (sanitize packaged output without breaking oracle corpus/D12);
      `tools list` count 89 vs `oracle_tool_count` 85 delta; benign `Restore image draft: "undefined"
      is not valid JSON` console noise.
- [ ] Dashboard auth token file (`dashboard.url`) hardening on Windows profile ACL (0600-equivalent).

## B. Hermex Desktop (Tauri v2 + upstream v1.0.7 React UI)
- [ ] **Onboarding/provider setup**: provider picker visible; built-in OAuth start/poll/submit flows
      for Nous/OpenAI Codex/xAI/MiniMax etc; API-key entry path; save config and refresh
      `setup.status`/`setup.runtime_check`; provider configured → readiness true.
- [ ] **Chat works end-to-end**: bind configured provider route/model into the embedded gateway
      (`GatewayConfig.provider`) so `prompt.submit` executes real turns; session create/resume,
      streaming events, approvals/clarify, terminal tool, persistence across restart; test with a
      configured provider in an isolated profile.
- [ ] **Bridge completeness**: map every channel in `docs/DESKTOP-IPC-INVENTORY.md` to typed Tauri
      commands or documented intentional stubs; remove reliance on lazy Proxy fallback for anything
      user-visible; bridge contract tests; no `HERMEX_DESKTOP_UNIMPLEMENTED` on boot/chat/settings paths.
- [ ] **Shell features**: native window controls, menus/tray/menu bar, notifications (click routing),
      file dialogs/attachments, clipboard, external links, deep links/relaunch, single-instance,
      terminal/PTY (Windows ConPTY), preview pane/pop-outs, updater UI. Tray/autostart opt-in only.
- [x] **Lifetime/display**: default window must fit common 100%–125% scaled displays (v10 showed
      1818×1102 physical window on a 1536×864 logical/1920×1080 screen — bottom off-screen); clamp
      default size to monitor work area and persist bounds. Closed app exits process + embedded
      services (verified v8); no background service/tray by default.
      *Status (v108-desktop-shell-packaging): config now 1280×780 (min 960×620), centered, with
      `fit_window_to_work_area` clamping to the monitor work area on startup; bounds persistence and
      Windows-host verification still open.*
- [ ] **L19 closure**: update L19-02..06 with evidence (renderer pipeline, scaffold, bridge core,
      shell features, packaging) per checklist rule; mark what remains as explicit ADR gaps.

## C. Packaging & release

**Standing release approval (Pargon, 26 Dec 2026 18:55 EST, verbatim):** "I approve. I approve
pushing new releases anytime it finishes. It can do that on its own without me. And it can go
ahead afterwards. You can go ahead and install that release on this Windows computer. And then it
can begin making sure that it's up to date with the Hermes upstream." Effective standing rule:
when parity/feature/fix work passes local gates, the builder may push a `v*-rs` tag and publish
the resulting Hermex release without asking for per-release approval.
- [ ] **Unified Windows installer/MSIX**: one Hermex installer/MSIX installs Desktop exe + bundled
      backend (`hermex.exe` sidecar/self-contained) + skills + launchers (Start Menu/Desktop shortcut,
      optional tray/autostart flags), WebView2 bootstrapper; `%LOCALAPPDATA%\Programs\Hermex`,
      `HERMEX_HOME\.hermex`; MSIX identity `Vonix.Hermex` / `network.vonix.hermex`; uninstaller keeps
      `.hermex` unless `-Purge`; optional portable zip; no separate competing installers.
      *Status: static contract in place — `install.ps1` installs `hermex.exe` + `hermex-desktop.exe`
      (Desktop default Start Menu shortcut, `-Tray`/`-Autostart` opt-in), `uninstall.ps1` removes
      both, `AppxManifest.xml` declares both full-trust apps, `tests/windows_packaging.rs` passes;
      WebView2 bootstrapper + Windows-host install/uninstall/MSIX verification still open.*
- [ ] **Release pipeline**: integrate desktop build artifact into release assets together with
      `hermex-windows-x64.zip`/Linux tar; update release body to mention UI addition; tag
      **`v1.1.0-rs`** only after CI gate + desktop build pass; verify SHA-256s.
      *Status: `desktop.yml` now runs on `v*-rs` tags and attaches `hermex-desktop-windows.zip` +
      `.sha256` to the release (`gh release upload`, release body updated in `release.yml`); live
      tag-run verification still pending.*
- [ ] **Signing (external blocker)**: Authenticode/EV certificate + MSIX signing cert required from
      owner for signed binaries; until provided, ship unsigned builds clearly labelled.
- [ ] Update README/CHANGELOG/PORT_STATUS/D26 + docs-check; remove obsolete statements that desktop
      UI isn't included; post clean update summary to `#hermex-updates` via Vonix web app bot.
- [ ] Linux desktop packaging decision (AppImage/deb/tar) if desktop is offered on Linux; otherwise
      document Windows-first desktop scope in ADR.

## D. Performance / QA / security verification
- [ ] Measure Hermex Desktop vs upstream Electron on same Windows host: cold/warm startup, idle +
      active RSS, install size, CPU; record numbers + regression budget.
      *Status: harness `scripts/desktop-perf/measure-desktop.ps1` + methodology/placeholder table
      in `docs/DESKTOP-PERF.md`; Windows-host baseline run still pending.*
- [ ] Soak: long chat streaming, terminal output, attachments, reconnect/recovery, clean exit no
      orphan `hermex.exe`/webview; bounded logs/cache; crash reporting redacted.
- [ ] Security: loopback-only binds, token auth, CSP/capability minimization, external navigation
      policy, secrets never logged, profile ACLs on Windows, updater checksum/signature verification.
- [ ] Owner Windows-host smoke checklist (D10) on the final combined kit: fresh profile install,
      coexistence with normal Hermes, setup/provider, chat, terminal, notifications, uninstall
      keep/purge; then release sign-off.
- [ ] Re-enable auto-updater **only after** release is verified: `HermexAutoUpdater on` (timer starts),
      confirm latest watcher equals pinned v1.1.0 CLI backend (desktop renderer pin v1.0.8), keep D25 Companion repo deferred.

## Explicitly deferred (not blockers for this phase)
- **D25 Companion repo** — remote server controller with no local backend, supporting both regular
  Hermes and Hermex; recorded in PORT-DECISIONS for later.
- **D11 container runtime proof** — no container engine on host; static contract tests only unless a
  runner is provided.
