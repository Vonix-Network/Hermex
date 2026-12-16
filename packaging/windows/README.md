# Hermex (Hermes Agent Rust candidate) — Windows packaging notes

Status: **cross-builds, installs as a per-user CLI, and ships a tray launcher + autostart task; not yet a native Windows desktop replacement.**
The library and binary compile for `x86_64-pc-windows-gnu`; runtime shell selection,
profile-home fallback (`USERPROFILE\.hermex`) and best-effort `icacls` profile ACLs
exist. `install.ps1` / `uninstall.ps1`, `start-hermex.cmd` and `hermex-tray.ps1` ship the
per-user CLI, Start Menu shortcuts, tray menu and logon autostart. The tray menu opens
the built-in browser dashboard as the desktop UI. What remains missing: Windows gateway
control transport (named pipe), ConPTY, a native Win32 window/tray binary, the upstream
Electron desktop shell, signing/update helper, and runtime verification on a real Windows
10/11 host. L14-04 remains **partial** for those items.

## Why Hermex and an isolated profile

The Windows distribution is branded **Hermex** (`Hermes` + `Vonix` + `Rust`) so it can be
installed alongside a normal Hermes installation without colliding:

| Item | Normal Hermes | Hermex (this distribution) |
|---|---|---|
| Install directory | `%LOCALAPPDATA%\Programs\Hermes` | `%LOCALAPPDATA%\Programs\Hermex` |
| Installed executable | `hermes-agent-rs.exe` | `hermex.exe` |
| Default profile home | `%USERPROFILE%\.hermes` | `%USERPROFILE%\.hermex` |
| Scheduled Task | `HermesGateway` | `HermexGateway` |
| Start Menu shortcuts | `Hermes`, `Hermes Tray` | `Hermex`, `Hermex Tray` |
| Tray autostart | `HermesTray.lnk` | `HermexTray.lnk` |
| MSIX identity | `Vonix.HermesAgent` | `Vonix.Hermex` |

The CLI/binary internals are unchanged; only distribution branding and the Windows
default profile home differ. `HERMES_HOME` still overrides the default profile root on
every platform; unix keeps `.hermes`.

## Build and stage the zip

Build the release binary and stage the zip on the Linux cross-build host (or build
natively on Windows):

```bash
cd /home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
export CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target-win
scripts/windows-build.sh
# staged directory: dist/windows/hermex-windows-x64/
# zip (when `zip` is installed): dist/windows/hermex-windows-x64.zip
# manual zip when `zip` is absent:
#   powershell Compress-Archive -Path dist\windows\hermex-windows-x64\* `
#     -DestinationPath dist\windows\hermex-windows-x64.zip
```

The zip contains `hermex.exe` (the release binary renamed from
`hermes-agent-rs.exe`), `install.ps1`, `uninstall.ps1`, `hermex-tray.ps1`,
`start-hermex.cmd` and this README.

## Install / start / uninstall

Copy the zip/staging directory to the Windows machine, extract it, then install per-user
(no admin required):

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
# gateway at logon via Scheduled Task "HermexGateway"
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Autostart
# tray app at logon via Startup shortcut
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Tray
# both
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Autostart -Tray
# or point at the cargo-built binary explicitly (installed as hermex.exe)
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Source .\hermes-agent-rs.exe
```

`install.ps1` copies the binary to
`%LOCALAPPDATA%\Programs\Hermex\hermex.exe` (keeping the previous binary as
`hermex.exe.prev`), copies `hermex-tray.ps1`, `start-hermex.cmd` and
`uninstall.ps1` there, adds `%LOCALAPPDATA%\Programs\Hermex` to the user `PATH`, creates
`%USERPROFILE%\.hermex` if missing, and restricts its ACL with `icacls`
(`/inheritance:r /grant:r <user>:(OI)(CI)F`). It creates Start Menu shortcuts in
`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Hermex`: **Hermex** (runs
`start-hermex.cmd`: starts `gateway run` hidden, then opens the dashboard) and
**Hermex Tray** (`powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden
-File hermex-tray.ps1`). `-Autostart` registers the per-user Scheduled Task
`HermexGateway` running `hermex.exe gateway run` at logon (falls back to a
Startup shortcut `Startup\Hermex.lnk` if Scheduled Task cmdlets are unavailable); `-Tray`
adds `Startup\HermexTray.lnk`.

Start manually:

```powershell
# hidden gateway + dashboard in the default browser (port 9120, override with HERMES_DASHBOARD_PORT)
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\hermex-tray.ps1"
& "$env:LOCALAPPDATA\Programs\Hermex\start-hermex.cmd"
```

Tray menu (`hermex-tray.ps1`, dependency-free WinForms `NotifyIcon` +
`ContextMenuStrip`, `#Requires -Version 5.1`):

| Item | Action |
|---|---|
| Open Dashboard | `Start-Process http://127.0.0.1:9120` (or `-Port` / `HERMES_DASHBOARD_PORT`) |
| Start Gateway | spawns `hermex.exe gateway run` hidden; disabled while running |
| Stop Gateway | kills the child started by the tray; disabled while stopped |
| Edit Config | opens `%USERPROFILE%\.hermex\config.yaml` in Notepad |
| Exit | exits the tray (does not stop an externally started gateway) |

The tray polls the child process every 2 s, disables Start/Stop appropriately, and exits
with code 1 and a clear message if Windows Forms is unavailable.

Uninstall:

```powershell
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\uninstall.ps1"
# also delete %USERPROFILE%\.hermex (config, credentials, state, sessions)
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermex\uninstall.ps1" -Purge
```

`uninstall.ps1` removes Scheduled Task `HermexGateway`, Startup shortcuts
`Hermex.lnk` / `HermexTray.lnk`, the Start Menu `Hermex` folder, removes the install
directory `%LOCALAPPDATA%\Programs\Hermex` from the user `PATH`, deletes the install
directory (warns if files are still running), and preserves `%USERPROFILE%\.hermex`
unless `-Purge` is passed. A normal Hermes install (`Programs\Hermes`, `.hermes`,
`HermesGateway`, `Hermes` Start Menu folder) is never touched.

## MSIX package (full-trust desktop bridge)

`packaging/windows/AppxManifest.xml` + `packaging/windows/build-msix.ps1` build a
full-trust MSIX (`Identity Name="Vonix.Hermex" Publisher="CN=Vonix"`, version
patched from `packaging/VERSION`, `rescap:Capability Name="runFullTrust"`,
`Application Id="Hermex" Executable="hermex.exe"
EntryPoint="Windows.FullTrustApplication"`, display name `Hermex`). The script stages
the exe and helper scripts into `dist\msix\`, generates solid-color PNG logos into
`dist\msix\Assets\` with `System.Drawing`, validates the manifest XML, finds
`MakeAppx.exe` (Windows SDK or `-MakeAppxPath`), and packs `dist\Hermex.msix`. Missing
SDK exits 2 with a message naming the required component / `-MakeAppxPath`.

```powershell
# pack (run on Windows with the Windows 10/11 SDK installed)
powershell -ExecutionPolicy Bypass -File .\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe
# optional Authenticode signing
powershell -ExecutionPolicy Bypass -File .\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe -Sign -CertPath .\vonix.pfx -CertPassword $env:CERT_PASSWORD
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

## What an installer must ship

| Item | Ship? | Contract |
|---|---|---|
| `hermex.exe` | Yes | Release binary built by `scripts/windows-build.sh` (`x86_64-pc-windows-gnu`) as `hermes-agent-rs.exe` and staged as `hermex.exe`. Installed per-user under `%LOCALAPPDATA%\Programs\Hermex\hermex.exe` by `install.ps1`; previous copy kept as `.prev`. A machine-wide `%ProgramFiles%` install is not automated. |
| Runtime libraries | Verify on Windows | Rust links statically; `rusqlite` uses bundled SQLite compiled by MinGW (`libsqlite3` is not a runtime DLL), and `rustix` is Linux-only. Check `x86_64-w64-mingw32-objdump -p hermex.exe` on the release build and confirm only Windows system DLLs are imported; if `libgcc_s_seh-1.dll` or `libwinpthread-1.dll` appear, link the GNU runtime statically or ship them. No MSVC redistributable is needed for the mingw build. |
| Default config | Built-in, no `config.yaml` | `src/config_defaults.yaml` is compiled into the binary (`include_str!`). Do not ship credentials, `.env` or a pre-populated profile; first run creates the profile (`hermex setup`). |
| Profile home | Created + ACL | `ProfileHome::resolve` reads `HERMES_HOME`, else `HOME/.hermes` on unix, else (Windows) `USERPROFILE\.hermex` (`src/home.rs`). `home::ensure_private_tree` creates missing components, refuses symlinks/non-directories, and on Windows applies best-effort `icacls` owner-only ACLs to created/protected directories (unix keeps 0700 owner-only enforcement). `install.ps1` creates `%USERPROFILE%\.hermex` and restricts its ACL. |
| Managed/default config overlay | Optional | POSIX builds read `$HERMES_MANAGED_DIR` or `/etc/hermes`. If machine-wide defaults are needed, set `HERMES_MANAGED_DIR` to `%PROGRAMDATA%\Hermes` and ACL it read-only for users; do not reuse `/etc/hermes`. |
| Service / background gateway | Partial | Linux ships a systemd **user** unit (`packaging/hermes-agent.service`) running `hermes gateway run`. Windows ships a per-user Scheduled Task `HermexGateway` (`install.ps1 -Autostart`) plus `start-hermex.cmd`; there is no Windows Service (SCM) entry. Note `gateway run` still requires the explicit `--bind/--control-socket/--readiness` arguments and requests the Unix control socket transport; non-unix `start_control` returns `Unsupported` (`src/gateway.rs:3601`), so the gateway cannot start on Windows until named-pipe control transport (or an explicit loopback-only mode) lands. |
| Autostart | Ships | `install.ps1 -Autostart` registers Scheduled Task `HermexGateway` (logon, `gateway run`; Startup shortcut `Startup\Hermex.lnk` fallback); `-Tray` adds `Startup\HermexTray.lnk`; `uninstall.ps1` removes both. Gateway execution is still blocked on the control transport above. |
| Tray / single-instance manager | PowerShell tray ships | `hermex-tray.ps1` is a dependency-free WinForms `NotifyIcon` + `ContextMenuStrip` (Open Dashboard, Start Gateway, Stop Gateway, Edit Config, Exit) that tracks its gateway child. No single-instance mutex and no native Win32 tray binary; double-launching the tray creates a second icon. |
| Desktop UI | Browser dashboard + tray launcher; Electron missing | `start-hermex.cmd` / tray open the built-in browser dashboard at `http://127.0.0.1:9120`; the tray menu is the desktop launcher. `hermes desktop` / `hermes gui` still shells out to the upstream Electron app (`apps/desktop`, `pnpm install`, packaged release) which is not present in this repository; desktop host bridge tools use Unix sockets (`src/tools/desktop_bridge.rs`) and need a named-pipe bridge. L12-04 remains open. |
| CLI on PATH | Yes | `install.ps1` appends `%LOCALAPPDATA%\Programs\Hermex` to the user `PATH`. `hermex.exe --version`, `status`, `doctor` work from PowerShell and cmd. PowerShell completion is not shipped. |
| Update / rollback helper | Missing | Linux swaps the binary only (`scripts/install.sh`, `packaging/UPDATE.md`, `packaging/CHANNELS.md`). Windows cannot overwrite a running `.exe`; the updater must rename the running binary or use a helper process, keep a previous copy, verify channel/version stamps and restart the gateway schedule/service. Authenticode signing belongs here. |
| Uninstaller | Yes | `uninstall.ps1` removes Scheduled Task `HermexGateway`, Startup shortcuts (`Hermex.lnk`, `HermexTray.lnk`), Start Menu `Hermex` shortcuts, binary and launcher files, PATH entry; preserves `%USERPROFILE%\.hermex` by default, `-Purge` deletes it. |
| Store / MSIX | Manifest + build script ship | `AppxManifest.xml` declares the full-trust desktop-bridge identity (`Vonix.Hermex`, `runFullTrust`, `Windows.FullTrustApplication`, `hermex.exe`) and `build-msix.ps1` stages/generates logos/packs `dist\Hermex.msix` via MakeAppx, with optional `-Sign` via signtool. Missing: Windows-host build/`Add-AppxPackage` proof and a real code-signing certificate / Partner Center publisher DN. |

## Current blockers to a real Windows desktop replacement

1. Gateway control transport is AF_UNIX only; `gateway run` returns
   `Unsupported` on Windows (named pipe transport required), and the CLI requires
   explicit `--bind`, `--control-socket` and `--readiness` arguments.
2. Terminal/process model: Windows uses `cmd.exe /C` for local terminal and
   process tools, `taskkill /T /F` for tree teardown, and `script` PTY is
   Linux-only (no ConPTY); cron/worker termination uses `rustix` process groups
   and still needs Job Objects.
3. Desktop host tools and device/ssh/docker bridges use Unix sockets; the
   Electron shell itself is not in this repo (browser dashboard + PowerShell tray
   are the interim desktop UI).
4. No Windows runtime test has been executed (no Windows runner or VM in this
   environment); `docs/WINDOWS-PORT-AUDIT.md` lists the full surface inventory.
5. Installer lacks Windows Service registration, updater/rollback helper and
   signing; the tray is a PowerShell script rather than a native Win32 binary,
   has no single-instance mutex, and `Start Gateway` passes only `gateway run`
   (so it fails until the gateway transport/argument defaulting lands).
6. MSIX packaging (`AppxManifest.xml`, `build-msix.ps1`) is committed but has not
   been packed or installed on a Windows host; code signing certificate and
   Partner Center publisher identity are still required for distribution.

## Verification expectations once ported

On a Windows 10/11 x64 test machine (clean VM, no MinGW installed):

```powershell
hermex.exe --version
hermex.exe status
hermex.exe doctor
hermex.exe setup
hermex.exe chat   # against a configured provider
```

Also verify: ACL on `%USERPROFILE%\.hermex` (only the user has access), a normal
Hermes install at `Programs\Hermes` / `.hermes` is unaffected, Start Menu shortcuts
(`Hermex`, `Hermex Tray`) launch the launcher/tray, the tray menu starts/stops its
gateway child and opens `http://127.0.0.1:9120`, gateway starts via the Scheduled Task
and survives logoff/reboot (if configured), autostart toggle works, update replaces a
running binary and rollback restores it, uninstall removes task/shortcuts/PATH entry and
leaves/purges the profile as requested.
