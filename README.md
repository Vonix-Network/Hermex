<p align="center">
  <img src="assets/hermex-banner.png" alt="Hermex Agent — Hermes Rust port by Zeryn Agents" width="100%">
</p>

<h1 align="center">Hermex Agent</h1>

<p align="center">
  <strong>The Hermes Agent, rebuilt in Rust.</strong><br>
  Fast, secure, and concurrent — a standalone agent framework by <strong>Zeryn Agents</strong>,
  with no Python runtime required.
</p>

<p align="center">
  <a href="https://github.com/Vonix-Network/Hermex/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/Vonix-Network/Hermex?label=release&color=d97706"></a>
  <a href="https://github.com/Vonix-Network/Hermex/actions/workflows/release.yml"><img alt="Build and release workflow" src="https://img.shields.io/github/actions/workflow/status/Vonix-Network/Hermex/release.yml?label=build%20%2F%20gate&color=d97706"></a>
  <img alt="Rust 1.82 or newer" src="https://img.shields.io/badge/Rust-1.82%2B-dea584?logo=rust&logoColor=white">
  <img alt="Windows and Linux" src="https://img.shields.io/badge/platform-Windows%20%7C%20Linux-334155">
  <a href="LICENSE"><img alt="MIT license" src="https://img.shields.io/badge/license-MIT-334155"></a>
</p>

<p align="center">
  <a href="#download-and-install">Download</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#hermex-desktop">Desktop</a> ·
  <a href="#parity-and-status">Parity &amp; status</a> ·
  <a href="#building-from-source">Build from source</a> ·
  <a href="#contributing">Contributing</a>
</p>

---

Hermex is a **1:1+ Rust port of [Hermes Agent](https://github.com/NousResearch/hermes-agent)**:
the same CLI surface, skills, and agent power as upstream, rebuilt as a native binary with
stronger isolation, a local dashboard, a Tauri desktop app, and parity evidence tracked in-repo
instead of claimed. It installs **beside** a normal Hermes installation without collisions —
separate binary name, install directory, profile home, shortcuts, and scheduled-task identity.

> **Current pin:** upstream Hermes **v1.1.1**
> (commit [`4f19896848cf`](parity/UPSTREAM-PIN.json)) · **Latest Hermex release:**
> [`releases/latest`](https://github.com/Vonix-Network/Hermex/releases/latest) ·
> **Status:** full Hermex Desktop + backend release line — see
> [Parity and status](#parity-and-status) for verified scope and remaining open items.

## Highlights

- **Full agent runtime in Rust** — session loop, tools, memory, skills, model providers,
  gateway, MCP, persistence, cron, terminal/process control, and plugins in one binary.
  `unsafe` code is forbidden by lint.
- **No Python runtime** — a standalone native executable: `hermex.exe` on Windows,
  `hermes-agent-rs` (installed as `hermex`) on Linux.
- **Bundled skills** — upstream Hermes skills are seeded into your profile on first run,
  plus the Hermex pack: operation hub, Python-plugin-to-Rust conversion, plugin
  build/test/package, and the upstream self-upgrade loop.
- **Local dashboard** — `hermex dashboard` serves an authenticated dashboard and API on
  loopback only (`http://127.0.0.1:9120/dashboard` by default), bootstrapped with a
  one-time token URL that sets a session cookie.
- **Hermex Desktop** — the upstream React UI in a lightweight **Tauri v2** shell
  (OS WebView2, no Electron runtime), with the web server and gateway running in-process.
- **Real isolation from Hermes** — `HERMEX_HOME` always wins; on Windows the global
  `HERMES_HOME` is ignored entirely, so Hermex can never be redirected into an existing
  `.hermes` profile. Installers preserve your existing `PATH` entries.
- **Parity evidence, not claims** — a pinned upstream oracle, a recorded CLI corpus,
  obligations/coverage reconciliation, and an evidence-backed checklist live in this repo.

## Download and install

Prebuilt packages are on the [releases page](https://github.com/Vonix-Network/Hermex/releases/latest),
each with a `.sha256` checksum file. Verify downloads before installing if you want the
extra assurance.

| Platform | Package | Contents |
| --- | --- | --- |
| Windows x64 | `hermex-windows-x64.zip` | `hermex.exe`, PowerShell installer/uninstaller, tray + autostart launchers, MSIX manifest, `LICENSE`, third-party notices, bundled skills |
| Windows x64 (desktop) | `hermex-desktop-windows.zip` | `hermex-desktop.exe` — Hermex Desktop Tauri v2 shell; place beside `install.ps1` for the unified Desktop + CLI install |
| Linux x64 | `hermes-agent-rs-linux-x64.tar.gz` | `hermes-agent-rs` binary, packaging, `LICENSE`, third-party notices, bundled skills |

### Windows

1. Download `hermex-windows-x64.zip` (and `hermex-desktop-windows.zip` if you want the
   desktop app) from the [latest release](https://github.com/Vonix-Network/Hermex/releases/latest).
2. Extract the Windows zip. For the unified install, also extract
   `hermex-desktop.exe` next to `install.ps1`.
3. Run the installer from PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
# optional flags: -Autostart (Scheduled Task "HermexGateway") and/or -Tray (tray shortcut)
```

| Item | Path |
| --- | --- |
| Install directory | `%LOCALAPPDATA%\Programs\Hermex` |
| Profile home | `%USERPROFILE%\.hermex` (override with `HERMEX_HOME`) |
| Dashboard | `hermex dashboard --port 9120` → `http://127.0.0.1:9120/dashboard` |
| Shortcuts | `Hermex` (Desktop), `Hermex CLI`, optional `Hermex Tray` |
| MSIX identity | `Vonix.Hermex` |

> **Coexisting with Hermes:** names, profile, and launchers are all distinct, and
> `HERMES_HOME` is ignored on Windows. If your Hermes dashboard already uses port 9120,
> start Hermex with `--port 9121`. Uninstalling keeps `.hermex`; only
> `uninstall.ps1 -Purge` deletes the profile — and it deletes *only* `.hermex`.
>
> **Upgrade / reinstall:** extract a newer kit and run its `install.ps1`. Both binaries are
> replaced (the previous copies are kept as `hermex.exe.prev` / `hermex-desktop.exe.prev`),
> launchers, PATH entry and bundled skills refresh, and `.hermex` (config, sessions,
> credentials, user-edited skills) is preserved. The installer also detects the Microsoft
> Edge WebView2 Runtime and runs a bundled `MicrosoftEdgeWebView2Setup.exe` when present.
>
> **MSIX:** `packaging/windows/AppxManifest.xml` + `build-msix.ps1` build a full-trust MSIX
> (`Vonix.Hermex`) containing Hermex Desktop, `hermex.exe`, helper scripts and bundled
> skills; sign it with `-Sign -CertPath` and install per-user with `Add-AppxPackage`.
>
> **Unsigned builds:** release binaries are not code-signed yet; Authenticode/EV signing
> awaits the external certificate, so SmartScreen may warn. Choose **More info → Run
> anyway** only if you trust the build and its checksum.

### Linux

```bash
tar -xzf hermes-agent-rs-linux-x64.tar.gz
cd hermes-agent-rs-linux-x64
./packaging/linux/install.sh --source "$PWD"   # installs `hermex` under ~/.local
hermex --version
```

The Linux installer uses an isolated `~/.hermex` profile and leaves `~/.hermes`
untouched; uninstalling keeps `.hermex` unless you pass `--purge`. You can also run the
binary directly: `./hermes-agent-rs --version`.

## Quick start

```bash
hermex --help                  # full CLI surface
hermex dashboard --port 9120   # local dashboard (opens the tokenized URL)
hermex tools list --json       # tool catalogue and availability
hermex config show             # effective configuration
hermex skills list             # installed skills
```

On first run, Hermex seeds your profile with `SOUL.md` (the Zeryn Agents identity) and
copies the bundled skills into `<profile>/skills` — without overwriting skills you have
edited. Configure your model provider from the dashboard or your profile config, then
start a session from the CLI, dashboard, or desktop app.

### Profile location

| Variable | Behaviour |
| --- | --- |
| `HERMEX_HOME` | Highest-priority profile directory, on every platform |
| `HERMES_HOME` | Unix fallback for upstream-parity tooling; **ignored on Windows** |
| Default | `%USERPROFILE%\.hermex` (Windows) · `~/.hermex` via the Linux installer |

Hermex-scoped overrides also exist for state, cache, and scratch directories, the desktop
bridge socket, the ConPTY helper, and the dashboard port (`HERMEX_STATE_DIR`,
`HERMEX_CACHE_DIR`, `HERMEX_SCRATCH`, `HERMEX_DATA_DIR_SUFFIX`,
`HERMEX_DESKTOP_BRIDGE_SOCKET`, `HERMEX_CONPTY_HELPER`, `HERMEX_IGNORE_USER_CONFIG`,
`HERMEX_DASHBOARD_PORT`).

## Hermex Desktop

`hermex.exe` is the unified Hermex Desktop + backend product: the pinned upstream Hermes v1.1.1
React/TypeScript renderer embedded in a **Tauri v2** Rust shell. It starts the Hermex web
server and gateway in-process on loopback, maps the renderer's `window.hermesDesktop`
bridge to Rust/Tauri commands, and uses only the isolated Hermex profile. The window is
frameless with the upstream custom top bar/window controls, defaults to 1280×780
(minimum 960×620) centered and clamped to the monitor work area, and closing it stops the
desktop process and embedded services — no background service or tray unless you opt in
at install time (`-Tray` / `-Autostart`).

**Supported platforms and packaging:** Hermex Desktop is packaged for Windows 10/11 x64
with the Microsoft Edge WebView2 Runtime (detected by the installer; bootstrapper
supported). One per-user install (`install.ps1`) or full-trust MSIX (`build-msix.ps1`)
ships Desktop + backend/CLI + bundled skills + launchers in
`%LOCALAPPDATA%\Programs\Hermex`; tag builds additionally publish
`hermex-desktop-windows.zip` + `.sha256`. The backend/CLI also ships for Linux x64 via
`hermes-agent-rs-linux-x64.tar.gz`. Release binaries are unsigned pending the external
code-signing certificate; every asset ships with a SHA-256 checksum.

Architecture, installer options and build notes live in
[`desktop/README.md`](desktop/README.md); the verified checklist and remaining open items
(Windows-host smoke, remaining bridge/shell channels, signing, performance numbers) are
tracked in [`desktop/ACCEPTANCE.md`](desktop/ACCEPTANCE.md) and
[`docs/RELEASE-READINESS.md`](docs/RELEASE-READINESS.md).

## Parity and status

Hermex is developed against a **pinned upstream oracle**, not against memory:

- **Pin:** [`parity/UPSTREAM-PIN.json`](parity/UPSTREAM-PIN.json) — currently Hermes
  v1.1.1, commit `4f19896848cf7d09d934ec99c12f1c2e6c7de6ec`.
- **Recorded CLI corpus:** replays **18/18** against its recorded oracle cases
  ([`parity/`](parity/)); v1.1.1 parity evidence is tracked in `docs/PARITY-MATRIX.md` and
  `docs/APP-FUNCTIONAL-SWEEP.md`.
- **Plan of record:** [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md) — every lane and item,
  closed only with reachable code, deterministic tests, a green gate, and recorded
  evidence. [`PORT_STATUS.md`](PORT_STATUS.md) is the port ledger;
  [`PORT-DECISIONS.md`](PORT-DECISIONS.md) records the architecture decisions (identity,
  isolation, dashboard, desktop, automation).
- **Known gaps are written down:** remaining owner-account/owner-decision items (third-party
  OAuth accounts, Azure Artifact Signing, production backup replay, visual Electron-oracle diff)
  and platform limits (no container runtime on the build host) are tracked openly in
  [`PORT_STATUS.md`](PORT_STATUS.md), [`docs/PARITY-MATRIX.md`](docs/PARITY-MATRIX.md), and
  [`docs/MIGRATION-TO-HERMEX.md`](docs/MIGRATION-TO-HERMEX.md) rather than hidden.

### Release naming

| Situation | Tag | Meaning |
| --- | --- | --- |
| Upstream release port | `v1.1.1-rs` and local patches `v1.1.1-pN-rs` | Rust port of upstream Hermes v1.1.1 |
| Historical upstream | `v1.1.0-rs`, `v1.1.0-pN-rs` | Earlier upstream pin |
| Next upstream release | next upstream `v*-rs` | Patch counter resets |

The `-rs` suffix marks the Rust port; `-pN` never represents a new upstream version.
Release assets publish only after both the build matrix and the full test gate pass in
CI. Changes per release are in [`CHANGELOG.md`](CHANGELOG.md).

## Building from source

Requirements: **Rust stable 1.82+** and Git. No Python is needed to build or run the
binary (a few parity/harness scripts use it).

```bash
git clone https://github.com/Vonix-Network/Hermex.git
cd Hermex

cargo build --release --locked
./target/release/hermes-agent-rs --version
```

Run the same checks CI runs:

```bash
cargo fmt --all -- --check
cargo check --all-targets --locked
cargo test --all-targets --locked --no-fail-fast
```

> The full gate links 130+ test targets. On memory- or disk-constrained machines use
> `CARGO_BUILD_JOBS=1` and `CARGO_PROFILE_TEST_DEBUG=0`; heavy gate runs are expected on
> GitHub CI, with fmt + targeted tests for local iteration.

Parity and runtime verification:

```bash
scripts/parity/verify-all.sh        # gate + recorded CLI corpus + no-Python check
scripts/harness/run.sh --binary target/release/hermes-agent-rs   # isolated-profile runtime harness
```

See [`docs/HARNESS.md`](docs/HARNESS.md) for harness coverage and
[`PORTING.md`](PORTING.md) for the oracle/parity workflow.

## Repository layout

| Path | Contents |
| --- | --- |
| `src/` | Rust implementation — agent loop, CLI, gateway, tools, skills, providers, persistence, dashboard/web server, platform code |
| `desktop/` | Tauri v2 desktop shell and the `window.hermesDesktop` bridge |
| `tests/` | Deterministic unit, integration, and parity suites |
| `skills/` | Bundled upstream skills plus the `skills/hermex/` pack |
| `assets/` | Provider catalogue and project artwork (including the banner above) |
| `packaging/` | Windows installer/MSIX, Linux installer, version and update contract |
| `parity/` | Upstream pin, recorded CLI corpus, obligations, coverage, and audit evidence |
| `scripts/` | Parity gate/verification, runtime harness, desktop and packaging helpers |
| `docs/` | Release readiness, harness, desktop performance, and audit notes |
| `PORT-CHECKLIST.md` | Plan of record, with evidence for every closed item |
| `PORT-DECISIONS.md` | Architecture decision records |
| `PORT_STATUS.md` | Port ledger and verification status |
| `CHANGELOG.md` | Release notes — upstream deltas plus Hermex patches |

## Security notes

- The dashboard binds to **loopback** by default and requires its startup token for
  `/dashboard` and `/api/*`; unauthenticated requests return `401`. The tokenized URL
  bootstraps an HttpOnly session cookie once.
- Hermex does not read, write, lock, or change ACLs on `~/.hermes` unless you explicitly
  point `HERMEX_HOME` at it. Import from a Hermes profile is opt-in.
- Secrets live in your profile `.env` (mode `0600` where the platform supports it) and
  are never printed by the tooling. Never commit credentials to this repo.
- Release archives ship with `.sha256` checksums; Windows binaries are currently
  unsigned (see the install notes above).

## Contributing

- **Plan of record first** — claim and close work in
  [`PORT-CHECKLIST.md`](PORT-CHECKLIST.md); an item closes only with reachable production
  code, deterministic tests/parity, a green gate, and recorded evidence.
- **Record decisions** — divergences and improvements go in
  [`PORT-DECISIONS.md`](PORT-DECISIONS.md) as ADRs, and every change gets a
  [`CHANGELOG.md`](CHANGELOG.md) entry.
- **Upstream updates** follow [`PORTING.md`](PORTING.md): fresh oracle snapshot, measure
  the delta, checklist + ADR, re-pin corpus and obligations, port with targeted tests,
  CI gate, then tag `v<upstream>-rs`.
- **Keep it isolated** — never edit another profile's data, skills, or cron, and never
  commit credentials. Changes stay minimal, tested, and linked to checklist/ADR evidence.

## Code signing policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation.

Windows release binaries built from this repository in GitHub Actions are
submitted for Authenticode signing through SignPath Foundation, so the
publisher shown by Windows is **SignPath Foundation**. Only binaries built
from this repository's own source by its automated GitHub Actions release
workflow are signed; every release signing request is manually approved by an
approver before the signed artifacts are published, and each asset also ships
with a SHA-256 checksum.

Signing roles:

- **Authors:** Richard Cooper ([Vonix-Network](https://github.com/Vonix-Network))
- **Reviewers:** Richard Cooper ([Vonix-Network](https://github.com/Vonix-Network))
- **Approvers:** Richard Cooper ([Vonix-Network](https://github.com/Vonix-Network))

Team members with signing roles use multi-factor authentication on GitHub and
SignPath. Contributions from non-committers are reviewed before merge.

## Privacy

Hermex runs locally; see [PRIVACY.md](PRIVACY.md) for what is stored on your
machine and what is sent to the model and service providers you configure.

## License

[MIT](LICENSE), with the upstream fork notice: forks and redistributions need their own
Google Cloud OAuth client and must not reuse Nous Research's client credentials. Hermex
is an independent Zeryn Agents project and is not affiliated with or endorsed by Nous
Research.

**Google OAuth / fork credentials.** Hermex ships no Google Cloud OAuth client ID or
secret and does not reuse Nous Research's registered Google client (including the
upstream Google AI Ultra plugin's Nous Portal client handoff). Gemini access uses your
own `GOOGLE_API_KEY` / `GEMINI_API_KEY` or your own Vertex service-account JSON/ADC. Any
Google OAuth integration you enable requires your own Google Cloud OAuth client created
in the Google Cloud Console and configured in your profile; the MIT license does not
grant permission to reuse Nous Research's credentials.

**Sessions and tools.** Chat sessions load the profile `SOUL.md`, `MEMORY.md`/`USER.md`, skills
index, and tool guidance into the system prompt on every provider turn (CLI, dashboard, and
desktop gateway). Production tools (files, terminal, web, memory, skills, cron, delegation) are
enabled by default for CLI chat/REPL and desktop sessions; use the hidden `--no-tools` flag or
explicit capability toolsets to narrow a CLI invocation.

**OAuth client policy.** Hermex does not bundle public third-party CLI OAuth client
IDs. Codex subscription OAuth requires your own provider-issued client ID in
`HERMEX_CODEX_OAUTH_CLIENT_ID`, xAI OAuth requires `HERMEX_XAI_OAUTH_CLIENT_ID`,
and MiniMax OAuth requires `HERMEX_MINIMAX_OAUTH_CLIENT_ID` (set in
`~/.hermex/.env` or the process environment; CLI `--client-id` is also accepted
where available). Qwen OAuth only imports an existing external Qwen CLI login
(`~/.qwen/oauth_creds.json`) and sends no OAuth client credentials. Without a
configured client ID, those sign-in flows fail with setup guidance instead of using
a shared client; API-key paths remain fully supported. Release archives and
installed directories include `LICENSE` and `THIRD-PARTY-NOTICES.md`; see
[`docs/COMPLIANCE.md`](docs/COMPLIANCE.md).

---

<p align="center">
  <sub>Hermex Agent · Hermes Rust port by Zeryn Agents · Fast · Secure · Concurrent</sub>
</p>
