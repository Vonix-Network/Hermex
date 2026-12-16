# Hermes Agent (Rust candidate) — Windows packaging notes

Status: **cross-builds, installs as a per-user CLI, and ships a tray launcher + autostart task; not yet a native Windows desktop replacement.**
The library and binary compile for `x86_64-pc-windows-gnu`; runtime shell selection,
profile-home fallback (`USERPROFILE\.hermes`) and best-effort `icacls` profile ACLs
exist. `install.ps1` / `uninstall.ps1`, `start-hermes.cmd` and `hermes-tray.ps1` ship the
per-user CLI, Start Menu shortcuts, tray menu and logon autostart. The tray menu opens
the built-in browser dashboard as the desktop UI. What remains missing: Windows gateway
control transport (named pipe), ConPTY, a native Win32 window/tray binary, the upstream
Electron desktop shell, signing/update helper, and runtime verification on a real Windows
10/11 host. L14-04 remains **partial** for those items.

## Build and stage the zip

Build the release binary and stage the zip on the Linux cross-build host (or build
natively on Windows):

```bash
cd /home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
export CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target-win
scripts/windows-build.sh
# staged directory: dist/windows/hermes-agent-rs-windows-x64/
# zip (when `zip` is installed): dist/windows/hermes-agent-rs-windows-x64.zip
# manual zip when `zip` is absent:
#   powershell Compress-Archive -Path dist\windows\hermes-agent-rs-windows-x64\* `
#     -DestinationPath dist\windows\hermes-agent-rs-windows-x64.zip
```

The zip contains `hermes-agent-rs.exe`, `install.ps1`, `uninstall.ps1`,
`hermes-tray.ps1`, `start-hermes.cmd` and this README.

## Install / start / uninstall

Copy the zip/staging directory to the Windows machine, extract it, then install per-user
(no admin required):

```powershell
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe
# gateway at logon via Scheduled Task "HermesGateway"
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Autostart
# tray app at logon via Startup shortcut
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Tray
# both
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Autostart -Tray
```

`install.ps1` copies `hermes-agent-rs.exe` to
`%LOCALAPPDATA%\Programs\Hermes\hermes-agent-rs.exe` (keeping the previous binary as
`hermes-agent-rs.exe.prev`), copies `hermes-tray.ps1`, `start-hermes.cmd` and
`uninstall.ps1` there, adds `%LOCALAPPDATA%\Programs\Hermes` to the user `PATH`, creates
`%USERPROFILE%\.hermes` if missing, and restricts its ACL with `icacls`
(`/inheritance:r /grant:r <user>:(OI)(CI)F`). It creates Start Menu shortcuts in
`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Hermes`: **Hermes** (runs
`start-hermes.cmd`: starts `gateway run` hidden, then opens the dashboard) and
**Hermes Tray** (`powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden
-File hermes-tray.ps1`). `-Autostart` registers the per-user Scheduled Task
`HermesGateway` running `hermes-agent-rs.exe gateway run` at logon (falls back to a
Startup shortcut if Scheduled Task cmdlets are unavailable); `-Tray` adds
`Startup\HermesTray.lnk`.

Start manually:

```powershell
# hidden gateway + dashboard in the default browser (port 9120, override with HERMES_DASHBOARD_PORT)
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermes\hermes-tray.ps1"
& "$env:LOCALAPPDATA\Programs\Hermes\start-hermes.cmd"
```

Tray menu (`hermes-tray.ps1`, dependency-free WinForms `NotifyIcon` +
`ContextMenuStrip`, `#Requires -Version 5.1`):

| Item | Action |
|---|---|
| Open Dashboard | `Start-Process http://127.0.0.1:9120` (or `-Port` / `HERMES_DASHBOARD_PORT`) |
| Start Gateway | spawns `hermes-agent-rs.exe gateway run` hidden; disabled while running |
| Stop Gateway | kills the child started by the tray; disabled while stopped |
| Edit Config | opens `%USERPROFILE%\.hermes\config.yaml` in Notepad |
| Exit | exits the tray (does not stop an externally started gateway) |

The tray polls the child process every 2 s, disables Start/Stop appropriately, and exits
with code 1 and a clear message if Windows Forms is unavailable.

Uninstall:

```powershell
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermes\uninstall.ps1"
# also delete %USERPROFILE%\.hermes (config, credentials, state, sessions)
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\Programs\Hermes\uninstall.ps1" -Purge
```

`uninstall.ps1` removes Scheduled Task `HermesGateway` (or the legacy Startup shortcut),
`Startup\Hermes.lnk` / `Startup\HermesTray.lnk`, the Start Menu `Hermes` folder, removes
the install directory from the user `PATH`, deletes the install directory (warns if
files are still running), and preserves `%USERPROFILE%\.hermes` unless `-Purge` is passed.

## MSIX package (full-trust desktop bridge)

`packaging/windows/AppxManifest.xml` + `packaging/windows/build-msix.ps1` build a
full-trust MSIX (`Identity Name="Vonix.HermesAgent" Publisher="CN=Vonix"`, version
patched from `packaging/VERSION`, `rescap:Capability Name="runFullTrust"`,
`Application Id="Hermes" Executable="hermes-agent-rs.exe"
EntryPoint="Windows.FullTrustApplication"`). The script stages the exe and helper
scripts into `dist\msix\`, generates solid-color PNG logos into `dist\msix\Assets\`
with `System.Drawing`, validates the manifest XML, finds `MakeAppx.exe` (Windows SDK
or `-MakeAppxPath`), and packs `dist\HermesAgent.msix`. Missing SDK exits 2 with a
message naming the required component / `-MakeAppxPath`.

```powershell
# pack (run on Windows with the Windows 10/11 SDK installed)
powershell -ExecutionPolicy Bypass -File .\packaging\windows\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe
# optional Authenticode signing
powershell -ExecutionPolicy Bypass -File .\packaging\windows\build-msix.ps1 `
  -Source .\hermes-agent-rs.exe -Sign -CertPath .\vonix.pfx -CertPassword $env:CERT_PASSWORD
# install the signed package per-user
Add-AppxPackage -Path .\dist\HermesAgent.msix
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
| `hermes-agent-rs.exe` | Yes | Release binary built by `scripts/windows-build.sh` (`x86_64-pc-windows-gnu`). Installed per-user under `%LOCALAPPDATA%\Programs\Hermes\hermes-agent-rs.exe` by `install.ps1`; previous copy kept as `.prev`. A machine-wide `%ProgramFiles%` install is not automated. |
| Runtime libraries | Verify on Windows | Rust links statically; `rusqlite` uses bundled SQLite compiled by MinGW (`libsqlite3` is not a runtime DLL), and `rustix` is Linux-only. Check `x86_64-w64-mingw32-objdump -p hermes-agent-rs.exe` on the release build and confirm only Windows system DLLs are imported; if `libgcc_s_seh-1.dll` or `libwinpthread-1.dll` appear, link the GNU runtime statically or ship them. No MSVC redistributable is needed for the mingw build. |
| Default config | Built-in, no `config.yaml` | `src/config_defaults.yaml` is compiled into the binary (`include_str!`). Do not ship credentials, `.env` or a pre-populated profile; first run creates the profile (`hermes setup`). |
| Profile home | Created + ACL | `ProfileHome::resolve` reads `HERMES_HOME`, else `HOME/.hermes`, else (Windows) `USERPROFILE\.hermes` (`src/home.rs`). `home::ensure_private_tree` creates missing components, refuses symlinks/non-directories, and on Windows applies best-effort `icacls` owner-only ACLs to created/protected directories (unix keeps 0700 owner-only enforcement). `install.ps1` creates `%USERPROFILE%\.hermes` and restricts its ACL. |
| Managed/default config overlay | Optional | POSIX builds read `$HERMES_MANAGED_DIR` or `/etc/hermes`. If machine-wide defaults are needed, set `HERMES_MANAGED_DIR` to `%PROGRAMDATA%\Hermes` and ACL it read-only for users; do not reuse `/etc/hermes`. |
| Service / background gateway | Partial | Linux ships a systemd **user** unit (`packaging/hermes-agent.service`) running `hermes gateway run`. Windows ships a per-user Scheduled Task `HermesGateway` (`install.ps1 -Autostart`) plus `start-hermes.cmd`; there is no Windows Service (SCM) entry. Note `hermes gateway run` still requires the explicit `--bind/--control-socket/--readiness` arguments and requests the Unix control socket transport; non-unix `start_control` returns `Unsupported` (`src/gateway.rs:3601`), so the gateway cannot start on Windows until named-pipe control transport (or an explicit loopback-only mode) lands. |
| Autostart | Ships | `install.ps1 -Autostart` registers Scheduled Task `HermesGateway` (logon, `gateway run`; Startup shortcut fallback); `-Tray` adds `Startup\HermesTray.lnk`; `uninstall.ps1` removes both. Gateway execution is still blocked on the control transport above. |
| Tray / single-instance manager | PowerShell tray ships | `hermes-tray.ps1` is a dependency-free WinForms `NotifyIcon` + `ContextMenuStrip` (Open Dashboard, Start Gateway, Stop Gateway, Edit Config, Exit) that tracks its gateway child. No single-instance mutex and no native Win32 tray binary; double-launching the tray creates a second icon. |
| Desktop UI | Browser dashboard + tray launcher; Electron missing | `start-hermes.cmd` / tray open the built-in browser dashboard at `http://127.0.0.1:9120`; the tray menu is the desktop launcher. `hermes desktop` / `hermes gui` still shells out to the upstream Electron app (`apps/desktop`, `pnpm install`, packaged release) which is not present in this repository; desktop host bridge tools use Unix sockets (`src/tools/desktop_bridge.rs`) and need a named-pipe bridge. L12-04 remains open. |
| CLI on PATH | Yes | `install.ps1` appends `%LOCALAPPDATA%\Programs\Hermes` to the user `PATH`. `hermes-agent-rs.exe --version`, `status`, `doctor` work from PowerShell and cmd. PowerShell completion is not shipped. |
| Update / rollback helper | Missing | Linux swaps the binary only (`scripts/install.sh`, `packaging/UPDATE.md`, `packaging/CHANNELS.md`). Windows cannot overwrite a running `.exe`; the updater must rename the running binary or use a helper process, keep a previous copy, verify channel/version stamps and restart the gateway schedule/service. Authenticode signing belongs here. |
| Uninstaller | Yes | `uninstall.ps1` removes Scheduled Task `HermesGateway`, Startup shortcuts (`Hermes.lnk`, `HermesTray.lnk`), Start Menu `Hermes` shortcuts, binary and launcher files, PATH entry; preserves `%USERPROFILE%\.hermes` by default, `-Purge` deletes it. |
| Store / MSIX | Manifest + build script ship | `AppxManifest.xml` declares the full-trust desktop-bridge identity (`Vonix.HermesAgent`, `runFullTrust`, `Windows.FullTrustApplication`) and `build-msix.ps1` stages/generates logos/packs `dist\HermesAgent.msix` via MakeAppx, with optional `-Sign` via signtool. Missing: Windows-host build/`Add-AppxPackage` proof and a real code-signing certificate / Partner Center publisher DN. |

## Current blockers to a real Windows desktop replacement

1. Gateway control transport is AF_UNIX only; `hermes gateway run` returns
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
hermes-agent-rs.exe --version
hermes-agent-rs.exe status
hermes-agent-rs.exe doctor
hermes-agent-rs.exe setup
hermes-agent-rs.exe chat   # against a configured provider
```

Also verify: ACL on `%USERPROFILE%\.hermes` (only the user has access), Start Menu
shortcuts (`Hermes`, `Hermes Tray`) launch the launcher/tray, the tray menu starts/stops
its gateway child and opens `http://127.0.0.1:9120`, gateway starts via the Scheduled Task
and survives logoff/reboot (if configured), autostart toggle works, update replaces a
running binary and rollback restores it, uninstall removes task/shortcuts/PATH entry and
leaves/purges the profile as requested.
