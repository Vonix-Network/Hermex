# Hermes by Zeryn Agents — Rust (Hermex)

A full **1:1+ (same and improved)** Rust implementation of Hermes Agent, built by **Zeryn Agents**. It keeps the feel, CLI surface, skills, and agent power of upstream Hermes while adding Hermex's stability, isolation, and performance improvements.

- **Upstream oracle:** pinned in [`parity/UPSTREAM-PIN.json`](parity/UPSTREAM-PIN.json) (currently Hermes **v1.0.7**, commit `364f6582025d4c9c85690e1030924699f175b02d`)
- **Windows distribution name:** **Hermex** (`hermex.exe`) so it can be installed beside a normal Hermes installation without collisions
- **Identity:** Hermes, an Agent by Zeryn Agents — a full 1:1+ (same and improved) version of Hermes Agent (ADR **D16**)
- **Binary:** `hermes-agent-rs` (Linux) / `hermex.exe` (Windows)
- **No Python runtime required:** standalone Rust binary

---

## Highlights

- **Full agent runtime in Rust** — session loop, tools, memory, skills, providers, gateway, MCP, persistence, cron, terminal/process, plugins, and parity-checked CLI families.
- **Bundled skills** — upstream Hermes skills are bundled and seeded into the profile's `skills/` folder; the Hermex skill pack adds:
  - `skills/hermex/hermex-agent` — Hermex operation hub
  - `skills/hermex/hermes-plugin-to-rust` — convert Hermes Python plugins to Rust
  - `skills/hermex/hermes-plugin-build` — build/test/package plugins and skills
  - `skills/hermex/hermex-self-upgrade` — the upstream catch-up loop
- **Working local dashboard** — `hermex dashboard` serves the server-rendered dashboard + API on loopback (`http://127.0.0.1:9120/dashboard`), with token bootstrap (`/dashboard?token=…` → session cookie), loopback-only binding and authenticated API.
- **Hermex isolation (ADR D14/D18/D20)** — separate install dir, profile home, shortcuts, task name, MSIX identity, temp/socket prefixes; Windows profile home is `%USERPROFILE%\.hermex`. `HERMEX_HOME` always wins; on Windows Hermes' global `HERMES_HOME` is ignored so Hermex can never be redirected into an existing `.hermes` profile. `install.ps1`/`uninstall.ps1` preserve existing user PATH entries via the raw registry value.
- **Parity evidence, not claims** — deterministic tests, captured oracle CLI corpus, obligations/inventory reconciliation, and ADR records live in this repo; see [Parity & Evidence](#parity--evidence).

---

## Installing

### Windows (Hermex package)

1. Download `hermex-windows-x64.zip` from the [latest release](https://github.com/Vonix-Network/hermes-rust-port/releases).
2. Verify with the adjacent `.sha256` file if desired.
3. Extract the zip and run from PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
# optional: -Autostart (Scheduled Task HermexGateway) and/or -Tray (tray shortcut)
```

Installed layout:

| Item | Path |
| --- | --- |
| Install dir | `%LOCALAPPDATA%\Programs\Hermex\hermex.exe` |
| Profile home | `%USERPROFILE%\.hermex` (override with `HERMEX_HOME`) |
| Dashboard | `hermex dashboard --port 9120` → `http://127.0.0.1:9120/dashboard` |
| Launchers | `Hermex` shortcut, `Hermex Tray` startup shortcut, Scheduled Task `HermexGateway` |
| MSIX | `Vonix.Hermex` (`packaging/windows/AppxManifest.xml`) |

> **Coexisting with a normal Hermes install:** Hermex uses distinct install/profile/launcher names and ignores `HERMES_HOME` on Windows. If your normal Hermes dashboard already uses port 9120, start Hermex with `--port 9121` (or stop the other dashboard first). Never run `uninstall.ps1 -Purge` unless you intend to delete `.hermex` (it deletes only `.hermex`).
>
> The binary is unsigned; SmartScreen may warn — choose **More info → Run anyway** if you trust the build.

### Linux

```bash
tar -xzf hermes-agent-rs-linux-x64.tar.gz
cd hermes-agent-rs-linux-x64
./packaging/linux/install.sh --source "$PWD"   # installs `hermex` in ~/.local (profile ~/.hermex)
hermex --version
```

Or run the binary directly: `./hermes-agent-rs --version`.

Linux profiles default to `~/.hermes`; set `HERMEX_HOME=/path/to/profile` to run an isolated Hermex profile alongside another Hermes install. (On Unix, `HERMES_HOME` remains a fallback for oracle-parity tooling.)

---

## Quick Start

```bash
hermex --help                  # full CLI (or hermes-agent-rs on Linux)
hermex dashboard --port 9120   # starts the local dashboard and opens the tokenized URL
hermex tools list --json       # tool catalogue / availability
hermex config show             # effective configuration
hermex skills list             # installed skills
```

The first run/official profile ensure seeds `SOUL.md` (with the Zeryn Agents identity) and copies bundled skills into `<profile>/skills` without overwriting user-edited skills.

### Profile override

| Variable | Behaviour |
| --- | --- |
| `HERMEX_HOME` | Highest-priority profile directory (all platforms) |
| `HERMES_HOME` | Unix fallback for oracle parity/tests; **ignored on Windows** |
| default | `%USERPROFILE%\.hermex` (Windows) / `~/.hermes` (Unix) |

Hermex-scoped overrides also exist for `HERMEX_STATE_DIR`, `HERMEX_CACHE_DIR`, `HERMEX_SCRATCH`, `HERMEX_DATA_DIR_SUFFIX`, `HERMEX_DESKTOP_BRIDGE_SOCKET`, `HERMEX_CONPTY_HELPER`, `HERMEX_IGNORE_USER_CONFIG`, and `HERMEX_DASHBOARD_PORT`.

---

## Hermex Desktop (UI addition)

`hermex-desktop.exe` is the Hermex desktop product: the upstream Hermes v1.0.7 React/TypeScript
renderer embedded in a lightweight **Tauri v2** Rust shell (OS WebView2; no Electron runtime). It
starts the Hermex web server and gateway in-process on loopback ephemeral ports, maps
`window.hermesDesktop` to Rust/Tauri commands, and uses only the isolated Hermex profile
(`HERMEX_HOME`/`.hermex`). Closing the app stops the desktop process and embedded services by default.
The unified Windows installer (`packaging/windows/install.ps1` / MSIX) installs the desktop app + CLI
(`hermex.exe`) together. See `desktop/README.md`, `desktop/ACCEPTANCE.md` and
`docs/RELEASE-READINESS.md` for status/remaining items (preview: provider OAuth/chat binding etc.).

## Release naming

| Situation | Tag / package version | Windows MSIX numeric |
| --- | --- | --- |
| Upstream Hermes release port | `v1.0.7-rs` (package `1.0.7`) | `1.0.7.0` |
| Local patch on that upstream | `v1.0.7-p1-rs`, `v1.0.7-p2-rs`, … (`1.0.7-p1`, …) | `1.0.7.1`, `1.0.7.2`, … |
| Next upstream release | `v1.0.8-rs` (reset patch counter) | `1.0.8.0` |

- The `-rs` suffix marks the Rust port build; `-pN` marks local patches between upstream releases and never represents a new upstream version.
- The release workflow triggers on `v*-rs` tags. `release` publishes assets only after both `build` and `gate` jobs pass.
- `--version` prints the captured upstream oracle banner for CLI parity; authoritative package version is in `packaging/VERSION` / the release tag.

---

## Auto-updater

The upstream catch-up automation lives in the **Vonix web app** scripts and runs a **single-lane OMP** coding agent when a new stable upstream Hermes GitHub release appears (tests, CI gate, and release publishing stay in GitHub Actions):

- Script: `~/DEV/vonix-webapp/scripts/hermex-autoupdater.sh` (source: `Vonix-Network/vonix-webapp`, `scripts/`), scheduled by user systemd timer `hermex-autoupdater.timer` every 15 minutes.
- Toggle command: `HermexAutoUpdater on|off|toggle|status|run` (installed at `~/.local/bin/HermexAutoUpdater`).
- Idle ticks cost zero LLM tokens; local patch tags (`-pN-rs`) and `waived-*` upstream tags never trigger it.
- When a run finishes, a clean summary is posted to Discord channel `hermex-updates` via the Vonix web app Discord bot. Full operator documentation: `~/DEV/vonix-webapp/docs/HERMEX-AUTO-UPDATER.md`.

---

## Repository layout

| Path | Contents |
| --- | --- |
| `src/` | Rust implementation (agent loop, CLI, gateway, tools, skills, providers, persistence, dashboard/web server, platform code) |
| `tests/` | Deterministic unit/integration/parity suites (`cargo test --all-targets`) |
| `skills/` | Bundled upstream skills + `skills/hermex/` pack |
| `packaging/windows/` | `install.ps1`, `uninstall.ps1`, `hermex-tray.ps1`, `start-hermex.cmd`, `conpty-helper.ps1`, `AppxManifest.xml`, `build-msix.ps1`, README |
| `scripts/parity/` | `gate.sh`, `verify-all.sh`, `docs-check.sh`, `record-cases.py`, `diff-cli.py`, obligations/coverage/port-map/reconcile/rules generators |
| `parity/` | `UPSTREAM-PIN.json`, `AUDIT.md`, `RULES.md`, `OBLIGATIONS-RECONCILED.md`, `PORT-MAP.md`, `CLI-COVERAGE.md`, `SCHEMA-DIFF.md`, captured `app-cases/` corpus, inventory |
| `PORT-CHECKLIST.md` | Plan of record: L0–L18 lanes, checked items with evidence (`ev:`) |
| `PORT-DECISIONS.md` | ADRs (D1–D23: pin policy, isolation, identity, dashboard, automation) |
| `PORT_STATUS.md` | Candidate ledger / verification status |
| `PORTING.md` | Parity contract and oracle workflow |
| `CHANGELOG.md` | Release notes (upstream delta + Hermex patches) |
| `docs/` | Windows port audit, review notes, ADR drafts |
| `.github/workflows/release.yml` | CI: `gate` + `build` (Linux/Windows) + `release` |

---

## Building & testing

Requirements: Rust toolchain (stable, 1.82+), Git; no Python needed to run the binary.

```bash
# debug / release build
cargo build --locked
cargo build --release --locked

# full test suite (the CI gate job does exactly this on a clean runner)
cargo fmt --all -- --check
cargo check --all-targets --locked
cargo test --all-targets --locked --no-fail-fast
```

Parity verification against the pinned upstream oracle snapshot:

```bash
# full gate (fmt, check, all-target tests) + CLI parity + standalone no-Python check
scripts/parity/verify-all.sh

# individual helpers
scripts/parity/gate.sh --repo "$PWD" --target "$CARGO_TARGET_DIR"
python3 scripts/parity/diff-cli.py --cases parity/app-cases --rust <binary>
scripts/parity/docs-check.sh --upstream <oracle-path>
```

> The full gate links 130+ test targets; on memory/disk-constrained hosts use `CARGO_BUILD_JOBS=1` and `CARGO_PROFILE_TEST_DEBUG=0` (the CI workflow does this, frees runner disk, and runs `--jobs 1`). Heavy gate runs are expected on GitHub CI; local update cycles use fmt + targeted tests.

### GitHub CI

| Job | Purpose |
| --- | --- |
| `gate` | fmt check, `cargo check --all-targets`, `cargo test --all-targets --locked --no-fail-fast --jobs 1` (debug=0, disk freed) |
| `build` | Linux `hermes-agent-rs-linux-x64.tar.gz` and Windows `hermex-windows-x64.zip` (with `skills/` and packaging) |
| `release` | Publishes GitHub release assets only when **both** `build` and `gate` succeed on a `v*-rs` tag |

---

## Parity & evidence

- **Current candidate verification:** `CLI_PARITY 18/18` against the v1.0.7 oracle, `DOCS_OK`, targeted v1.0.7 tests green; full gate pending CI.
- **Checklist:** `PORT-CHECKLIST.md` records every lane and its closing evidence (`ev:` commit/tests). L18-01..05 (the v1.0.6 upstream runtime/CLI/gateway/tools/persistence delta) remain open; L20 tracks the v1.0.7 delta with the remaining unmapped backend surfaces recorded as reasoned gaps.
- **Windows-host install smoke test:** tracked as owner follow-up under ADR D10; code is cross-built/CI-tested on `windows-latest`, actual install→launch proof runs on the owner's Windows machine.
- **Container runtime proof:** deferred under ADR D11 (no Docker/Podman/Buildah on the build host); Dockerfile contract is static-tested.
- **Key ADRs:** D1 oracle parity, D6–D8/D13/D17/D26 upstream pin progression, D10/D11 deferred host proofs, D12 host-path policy, D14/D15 Hermex identity split, D16 Zeryn Agents 1:1+ identity, D18 `HERMEX_HOME` isolation, D19 dashboard/launcher, D20 isolation audit, D21–D23 automation evolution, D24 desktop, D25 companion.

---

## Security notes

- The dashboard binds to **loopback** by default and requires the startup token for `/dashboard` and `/api/*` (browser bootstrap: open the printed/`dashboard.url` tokenized URL; the server sets an HttpOnly session cookie). Unauthenticated `/dashboard` returns `401`.
- Hermex does not read, write, lock, or change ACLs on `~/.hermes` unless you explicitly set `HERMEX_HOME` to it; `bundle_migration` only reads `.hermes` for opt-in import.
- Secrets stay in environment files (`~/.hermes/...` profile `.env` / `~/.omp/.env` / `~/.config/hermex/autoupdater.env`, mode `0600`) and are never printed by the tooling.
- `uninstall.ps1` without `-Purge` removes the app/task/shortcuts/PATH entry but keeps `.hermex`; `-Purge` deletes the `.hermex` profile.

---

## Contributing

- **One shared checkout** — no per-agent folder worktrees; workers/lanes own non-colliding files.
- **Plan of record** — claim and close work in `PORT-CHECKLIST.md`; a line closes only with reachable production code, deterministic tests/parity, green gate, and recorded evidence.
- **Decisions are recorded** — new divergences/improvements go in `PORT-DECISIONS.md` as ADRs; changelog entries summarise upstream deltas + Hermex patches.
- **Upstream updates** — follow `PORTING.md` / `skills/hermex/hermex-self-upgrade/SKILL.md`: fresh oracle snapshot, measure delta, Ln checklist + ADR, re-pin corpus/obligations, port with targeted tests, CI gate, tag `v<upstream>-rs`.
- **Never** commit credentials or edit another profile's data/skills/cron; keep changes minimal, tested, and linked to checklist/ADR evidence.
