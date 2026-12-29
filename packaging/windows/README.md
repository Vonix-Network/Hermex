# Hermex (Hermes Agent Rust + Hermex Desktop) — Windows packaging notes

Status: **unified per-user Windows kit. Installs both the Hermex Tauri v2 desktop UI
(`hermex.exe`) and the bundled backend/CLI (`hermex.exe`) into
`%LOCALAPPDATA%\Programs\Hermex`. Start Menu shortcut `Hermex` launches Hermex Desktop by
default; the classic CLI/dashboard launcher (`start-hermex.cmd` → `Hermex CLI`) and tray
menu remain available. No background service, tray icon or autostart is installed unless
`-Autostart`/`-Tray` is passed explicitly. Hermex Desktop requires the Microsoft Edge
WebView2 Runtime; `install.ps1` detects it and runs a bundled
`MicrosoftEdgeWebView2Setup.exe` when present (otherwise warns with the requirement).**

The library and binary compile for `x86_64-pc-windows-gnu`; runtime shell selection,
profile-home fallback (`USERPROFILE\.hermex`) and best-effort `icacls` profile ACLs
exist. Runtime verification on a real Windows 10/11 host (install → launch desktop →
chat → uninstall) is still an owner/Windows-agent follow-up; the Win32/WebView2/ACL
behaviour of `hermex.exe` cannot be validated on Linux. See
`docs/WINDOWS-PORT-AUDIT.md` and `desktop/ACCEPTANCE.md`. Release binaries are
Authenticode-signed in the release pipeline once the Artifact Signing repo
variables/secrets are configured — unsigned `hermex.exe` is blocked by Windows 11
Smart App Control on stock machines; diagnosis, options and setup are in
[`docs/CODE-SIGNING.md`](../../docs/CODE-SIGNING.md).

## Why Hermex and an isolated profile

The Windows distribution is branded **Hermex** (`Hermes` + `Vonix` + `Rust`) so it can be
installed alongside a normal Hermes installation without colliding:

| Item | Normal Hermes | Hermex (this distribution) |
|---|---|---|
| Install directory | `%LOCALAPPDATA%\Programs\Hermes` | `%LOCALAPPDATA%\Programs\Hermex` |
| Installed executable(s) | `hermes-agent-rs.exe` | `hermex.exe` (backend/CLI) + `hermex.exe` (desktop UI) |
| Default profile home | `%USERPROFILE%\.hermes` | `%USERPROFILE%\.hermex` |
| Scheduled Task | `HermesGateway` | `HermexGateway` |
| Start Menu shortcuts | `Hermes`, `Hermes Tray` | `Hermex` (Desktop), `Hermex CLI`, `Hermex Tray` |
| Tray autostart | `HermesTray.lnk` | `HermexTray.lnk` |
| MSIX identity | `Vonix.HermesAgent` | `Vonix.Hermex` |

The CLI/binary internals are unchanged; only distribution branding and the Windows
default profile home differ. `HERMEX_HOME` still overrides the default profile root on
every platform; unix keeps `.hermes`.

## Build and stage the zip

Build the release backend binary and stage the zip on the Linux cross-build host (or
build natively on Windows):

```bash
cd /home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
export CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target-win
scripts/windows-build.sh
# staged directory: dist/windows/hermex-windows-x64/
# zip (when `zip` is installed): dist/windows/hermex-windows-x64.zip
```

`hermex.exe` is built by the `desktop` GitHub workflow
(`.github/workflows/desktop.yml`, Windows job) and published as
`hermex-desktop-windows.zip` + `.sha256` on `v*-rs` tags. To assemble the unified kit
locally, place `hermex.exe` beside `install.ps1` (in the extracted zip/staging
directory) or pass `-DesktopSource <path>`. `install.ps1` requires both binaries.

```
hermex.exe            # backend/CLI (from scripts/windows-build.sh)
hermex.exe    # Tauri v2 desktop shell (from desktop.yml / tauri build)
install.ps1
uninstall.ps1
hermex-tray.ps1
start-hermex.cmd
conpty-helper.ps1
README.md
LICENSE
THIRD-PARTY-NOTICES.md
skills/
```

## Install / start / uninstall

Copy the kit to the Windows machine, extract it, then install per-user (no admin
required):

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
# optional: gateway at logon via Scheduled Task "HermexGateway"
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Autostart
# optional: tray app at logon via Startup shortcut
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Tray
# both (explicit opt-in)
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Autostart -Tray
# or point at the cargo/Tauri-built binaries explicitly
powershell -ExecutionPolicy Bypass -File .\install.ps1 `
  -Source .\hermes-agent-rs.exe -DesktopSource .\hermex.exe
```

`install.ps1` copies both binaries to `%LOCALAPPDATA%\Programs\Hermex\` (keeping the
previous copies as `hermex.exe.prev` / `hermex.exe.prev`), copies
`hermex-tray.ps1`, `start-hermex.cmd`, `uninstall.ps1` (plus `conpty-helper.ps1` and
`README.md` when present in the kit) there, adds `%LOCALAPPDATA%\Programs\Hermex` to the
user `PATH`, creates `%USERPROFILE%\.hermex` if missing, and restricts its ACL with
`icacls` (`/inheritance:r /grant:r <user>:(OI)(CI)F`). It detects the Microsoft Edge
WebView2 Runtime and runs a bundled `MicrosoftEdgeWebView2Setup.exe` (`/silent /install`)
when the runtime is missing.
It creates Start Menu shortcuts in `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Hermex`:

| Shortcut | Target | Purpose |
|---|---|---|
| **Hermex** | `%LOCALAPPDATA%\Programs\Hermex\hermex.exe` | Hermex Desktop (default) — starts embedded web server + gateway in-process; closing exits. |
| **Hermex CLI** | `start-hermex.cmd` | Classic CLI: starts `hermex.exe dashboard --port` hidden and opens the browser dashboard. |
| **Hermex Tray** | `powershell.exe ... -File hermex-tray.ps1` | Optional tray menu (opt-in; not started at logon unless `-Tray`). |

No background service, tray icon or autostart is installed by default. `-Autostart`
registers the per-user Scheduled Task `HermexGateway` running `hermex.exe gateway run` at
logon (falls back to a Startup shortcut `Startup\Hermex.lnk` if Scheduled Task cmdlets
are unavailable); `-Tray` adds `Startup\HermexTray.lnk`.

Start manually:

```powershell
# Hermex Desktop (Tauri UI)
& "$env:LOCALAPPDATA\Programs\Hermex\hermex.exe"
# classic browser dashboard (port 9120, override with HERMEX_DASHBOARD_PORT)
& "$env:LOCALAPPDATA\Programs\Hermex\start-hermex.cmd"
# optional tray menu
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\hermex-tray.ps1"
```

Tray menu (`hermex-tray.ps1`, dependency-free WinForms `NotifyIcon` +
`ContextMenuStrip`, `#Requires -Version 5.1`):

| Item | Action |
|---|---|
| Open Dashboard | `Start-Process http://127.0.0.1:9120` (or `-Port` / `HERMEX_DASHBOARD_PORT`) |
| Start Gateway | spawns `hermex.exe gateway run` hidden; disabled while running |
| Stop Gateway | kills the child started by the tray; disabled while stopped |
| Edit Config | opens `%USERPROFILE%\.hermex\config.yaml` in Notepad |
| Exit | exits the tray (does not stop an externally started gateway) |

Uninstall:

```powershell
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\uninstall.ps1"
# also delete %USERPROFILE%\.hermex (config, credentials, state, sessions)
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\uninstall.ps1" -Purge
```

`uninstall.ps1` removes Scheduled Task `HermexGateway`, Startup shortcuts
`Hermex.lnk` / `HermexTray.lnk`, the Start Menu `Hermex` folder, removes
`%LOCALAPPDATA%\Programs\Hermex` from the user `PATH`, deletes both `hermex.exe` and
`hermex.exe` plus the rest of the install directory (warns if files are still
running), and preserves `%USERPROFILE%\.hermex` unless `-Purge` is passed. A normal
Hermes install (`Programs\Hermes`, `.hermes`, `HermesGateway`, `Hermes` Start Menu
folder) is never touched.

## MSIX package (full-trust desktop bridge)

`packaging/windows/AppxManifest.xml` + `packaging/windows/build-msix.ps1` build a
full-trust MSIX (`Identity Name="Vonix.Hermex" Publisher="CN=Vonix"`, version patched
from `packaging/VERSION`, `rescap:Capability Name="runFullTrust"`). The manifest
declares two full-trust applications: `Application Id="Hermex"
Executable="hermex.exe" EntryPoint="Windows.FullTrustApplication"` (desktop UI,
display name `Hermex`) and `Application Id="HermexCLI" Executable="hermex.exe"
EntryPoint="Windows.FullTrustApplication"` (backend/CLI, display name `Hermex CLI`).
The script stages both exes, helper scripts and the bundled `skills\` tree into
`dist\msix\`, generates solid-color PNG logos into `dist\msix\Assets\` with
`System.Drawing`, validates the manifest XML, finds `MakeAppx.exe` (Windows SDK or
`-MakeAppxPath`), and packs `dist\Hermex.msix`. A `MicrosoftEdgeWebView2Setup.exe`
beside the script is staged when present.
Missing SDK exits 2 with a message naming the required component / `-MakeAppxPath`.

```powershell
# pack (run on Windows with the Windows 10/11 SDK installed)
powershell -ExecutionPolicy Bypass -File .\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe -DesktopSource .\hermex.exe
# optional Authenticode signing
powershell -ExecutionPolicy Bypass -File .\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe -DesktopSource .\hermex.exe `
  -Sign -CertPath .\vonix.pfx -CertPassword $env:CERT_PASSWORD
# install the signed package per-user
Add-AppxPackage -Path .\dist\Hermex.msix
```

For sideloading, the package must be signed by a certificate trusted on the machine
(or use developer mode / `Add-AppxPackage -Register dist\msix\AppxManifest.xml` after
signing). For Store submission, replace `Identity Publisher="CN=Vonix"` with the
Partner Center publisher DN and submit the signed `.msix` through Microsoft Partner
Center; Store packages still require the matching publisher certificate and
Windows 10 1809+ (`10.0.17763.0`). Signing certificate and Windows-host install proof
remain open items.

## What the installer ships

| Item | Ship? | Contract |
|---|---|---|
| `hermex.exe` | Yes | Release backend/CLI binary built by `scripts/windows-build.sh` (`x86_64-pc-windows-gnu`) as `hermes-agent-rs.exe` and staged as `hermex.exe`. Installed per-user under `%LOCALAPPDATA%\Programs\Hermex\hermex.exe` by `install.ps1`; previous copy kept as `.prev`. A machine-wide `%ProgramFiles%` install is not automated. |
| `hermex.exe` | Yes | Tauri v2 desktop shell built by `.github/workflows/desktop.yml` (embedded upstream v1.0.8 React renderer, `renderer-dist/`). Installed beside `hermex.exe` by `install.ps1`; Start Menu `Hermex` launches it by default. Published as `hermex-desktop-windows.zip` + `.sha256` on tag builds. |
| Runtime libraries | Verify on Windows | Rust links statically; `rusqlite` uses bundled SQLite compiled by MinGW (`libsqlite3` is not a runtime DLL), and `rustix` is Linux-only. Check `x86_64-w64-mingw32-objdump -p hermex.exe` on the release build and confirm only Windows system DLLs are imported; if `libgcc_s_seh-1.dll` or `libwinpthread-1.dll` appear, link the GNU runtime statically or ship them. Desktop requires the Microsoft Edge WebView2 Runtime (Tauri bundle config uses `embedBootstrapper`; `install.ps1` detects the runtime and runs a bundled `MicrosoftEdgeWebView2Setup.exe` when present). |
| Default config | Built-in, no `config.yaml` | `src/config_defaults.yaml` is compiled into the binary (`include_str!`). Do not ship credentials, `.env` or a pre-populated profile; first run creates the profile (`hermex setup`). |
| Profile home | Created + ACL | `ProfileHome::resolve` reads `HERMEX_HOME`, else `HOME/.hermes` on unix, else (Windows) `USERPROFILE\.hermex` (`src/home.rs`). `home::ensure_private_tree` creates missing components, refuses symlinks/non-directories, and on Windows applies best-effort `icacls` owner-only ACLs to created/protected directories (unix keeps 0700 owner-only enforcement). `install.ps1` creates `%USERPROFILE%\.hermex` and restricts its ACL. |
| Managed/default config overlay | Optional | POSIX builds read `$HERMES_MANAGED_DIR` or `/etc/hermes`. If machine-wide defaults are needed, set `HERMES_MANAGED_DIR` to `%PROGRAMDATA%\Hermes` and ACL it read-only for users; do not reuse `/etc/hermes`. |
| Service / background gateway | Opt-in only | Desktop starts its embedded loopback web server + gateway in-process and exits on close; no background service/tray/autostart by default. Linux ships a systemd **user** unit (`packaging/hermes-agent.service`). Windows ships only the explicit `-Autostart` Scheduled Task `HermexGateway` (`hermex.exe gateway run`) and `-Tray` Startup shortcut. `gateway run` still needs the Windows control-transport work recorded in `docs/WINDOWS-PORT-AUDIT.md`. |
| Tray / single-instance manager | Opt-in tray; single-instance open | `hermex-tray.ps1` is a dependency-free WinForms `NotifyIcon` + `ContextMenuStrip`. Tray is only started by the user or `-Tray`; no tray by default. Single-instance/deep-link for `hermex.exe` remains open (no extra Tauri plugin added yet). |
| Desktop UI | Hermex Desktop (`hermex.exe`) | Tauri v2 shell + pinned upstream React renderer embedded in the binary; default Start Menu shortcut. Classic browser dashboard remains via `start-hermex.cmd` (`Hermex CLI`). |
| CLI on PATH | Yes | `install.ps1` appends `%LOCALAPPDATA%\Programs\Hermex` to the user `PATH`; `hermex.exe --version`, `status`, `doctor` work from PowerShell and cmd. PowerShell completion is not shipped. |
| Update / rollback helper | Missing | Linux swaps the binary only (`scripts/install.sh`, `packaging/UPDATE.md`, `packaging/CHANNELS.md`). Windows cannot overwrite a running `.exe`; the updater must rename the running binary or use a helper process, keep a previous copy, verify channel/version stamps. Authenticode signing belongs here. |
| Uninstaller | Yes | `uninstall.ps1` removes Scheduled Task `HermexGateway`, Startup shortcuts (`Hermex.lnk`, `HermexTray.lnk`), Start Menu `Hermex` shortcuts, both `hermex.exe` and `hermex.exe` plus helper files, PATH entry; preserves `%USERPROFILE%\.hermex` by default, `-Purge` deletes it. |
| Store / MSIX | Manifest + build script ship | `AppxManifest.xml` declares full-trust `Vonix.Hermex` with desktop (`Hermex` → `hermex.exe`) and CLI (`HermexCLI` → `hermex.exe`) applications; `build-msix.ps1` stages both exes, helper scripts and bundled skills, generates logos and packs `dist\Hermex.msix` via MakeAppx, with optional `-Sign` via signtool. Missing: Windows-host build/`Add-AppxPackage` proof and the external code-signing certificate / Partner Center publisher DN. |

## Current blockers / verification notes

1. Windows runtime verification has not been executed on a real Windows host from this
   Linux environment. `hermex.exe` (Tauri/WebView2 window fit, process exit,
   bridge), ACLs, named pipes/ConPTY and `install.ps1`/`uninstall.ps1`/MSIX need a clean
   Windows 10/11 VM run (owner/Windows-agent).
2. Gateway control transport is AF_UNIX/POSIX-oriented for external `gateway run`;
   the desktop shell starts loopback servers in-process. See `docs/WINDOWS-PORT-AUDIT.md`.
3. No Windows Service registration, updater/rollback helper, Authenticode signing, or
   single-instance/deep-link for the desktop shell yet.

## Verification expectations once ported

On a Windows 10/11 x64 test machine (clean VM, no MinGW installed):

```powershell
hermex.exe --version
hermex.exe status
hermex.exe doctor
hermex.exe setup
hermex.exe chat   # against a configured provider
```

Also verify: `Hermex` Start Menu shortcut launches `hermex.exe` with the window
fitting the display work area; closing it leaves no `hermex.exe`/`hermex.exe`
process; ACL on `%USERPROFILE%\.hermex` (only the user has access); a normal Hermes
install at `Programs\Hermes` / `.hermes` is unaffected; no Scheduled Task/Startup entry
exists without `-Autostart`/`-Tray`; uninstall removes both exes, shortcuts/task/PATH
entry and leaves/purges the profile as requested.
