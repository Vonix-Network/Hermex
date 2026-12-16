# Hermes Agent (Rust candidate) — Windows packaging notes

Status: **cross-builds and installs as a CLI, not yet a Windows desktop replacement.**
The library and binary compile for `x86_64-pc-windows-gnu`; runtime shell selection,
profile-home fallback (`USERPROFILE\.hermes`) and best-effort `icacls` profile ACLs
exist, and `install.ps1` / `uninstall.ps1` ship the per-user CLI. What remains missing:
Windows gateway control transport (named pipe), ConPTY/tray/desktop UI, and runtime
verification on a real Windows 10/11 host. L14-04 remains **partial** for those items.

## Install / uninstall

Build the release binary on the Linux cross-build host (or build natively on Windows):

```bash
cd /home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
export CARGO_BUILD_JOBS=1 CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target-win
cargo build --release --offline --locked --target x86_64-pc-windows-gnu
# artifact: $CARGO_TARGET_DIR/x86_64-pc-windows-gnu/release/hermes-agent-rs.exe
```

Copy `hermes-agent-rs.exe` to the Windows machine, then install per-user
(no admin required):

```powershell
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe
# optional: start `gateway run` at logon via a Startup-folder shortcut
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Autostart
```

`install.ps1` copies `hermes-agent-rs.exe` to
`%LOCALAPPDATA%\Programs\Hermes\hermes-agent-rs.exe` (keeping the previous binary as
`hermes-agent-rs.exe.prev`), adds `%LOCALAPPDATA%\Programs\Hermes` to the user `PATH`,
creates `%USERPROFILE%\.hermes` if missing, and restricts its ACL with `icacls`
(`/inheritance:r /grant:r <user>:(OI)(CI)F`). With `-Autostart` it writes
`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\Hermes.lnk` running
`gateway run`. Authenticode signing and a rollback helper are still missing.

Uninstall:

```powershell
powershell -ExecutionPolicy Bypass -File .\packaging\windows\uninstall.ps1
# also delete %USERPROFILE%\.hermes (config, credentials, state, sessions)
powershell -ExecutionPolicy Bypass -File .\packaging\windows\uninstall.ps1 -Purge
```

`uninstall.ps1` removes the Startup shortcut, removes the install directory from the
user `PATH`, deletes the install directory (warns if the binary is still running), and
preserves `%USERPROFILE%\.hermes` unless `-Purge` is passed.

## What an installer must ship

| Item | Ship? | Contract |
|---|---|---|
| `hermes-agent-rs.exe` | Yes | Release binary built by `scripts/windows-build.sh` (`x86_64-pc-windows-gnu`). Installed per-user under `%LOCALAPPDATA%\Programs\Hermes\hermes-agent-rs.exe` by `install.ps1`; previous copy kept as `.prev`. A machine-wide `%ProgramFiles%` install is not automated. |
| Runtime libraries | Verify on Windows | Rust links statically; `rusqlite` uses bundled SQLite compiled by MinGW (`libsqlite3` is not a runtime DLL), and `rustix` is Linux-only. Check `x86_64-w64-mingw32-objdump -p hermes-agent-rs.exe` on the release build and confirm only Windows system DLLs are imported; if `libgcc_s_seh-1.dll` or `libwinpthread-1.dll` appear, link the GNU runtime statically or ship them. No MSVC redistributable is needed for the mingw build. |
| Default config | Built-in, no `config.yaml` | `src/config_defaults.yaml` is compiled into the binary (`include_str!`). Do not ship credentials, `.env` or a pre-populated profile; first run creates the profile (`hermes setup`). |
| Profile home | Created + ACL | `ProfileHome::resolve` reads `HERMES_HOME`, else `HOME/.hermes`, else (Windows) `USERPROFILE\.hermes` (`src/home.rs`). `home::ensure_private_tree` creates missing components, refuses symlinks/non-directories, and on Windows applies best-effort `icacls` owner-only ACLs to created/protected directories (unix keeps 0700 owner-only enforcement). `install.ps1` creates `%USERPROFILE%\.hermes` and restricts its ACL. |
| Managed/default config overlay | Optional | POSIX builds read `$HERMES_MANAGED_DIR` or `/etc/hermes`. If machine-wide defaults are needed, set `HERMES_MANAGED_DIR` to `%PROGRAMDATA%\Hermes` and ACL it read-only for users; do not reuse `/etc/hermes`. |
| Service / background gateway | Missing | Linux ships a systemd **user** unit (`packaging/hermes-agent.service`) running `hermes gateway run`. Windows needs a Windows Service (SCM entry) or Scheduled Task with stop/restart/rollback. Note `hermes gateway run` still requests the Unix control socket transport and non-unix `start_control` returns `Unsupported` (`src/gateway.rs:3601`), so the gateway cannot start on Windows until named-pipe control transport (or an explicit loopback-only mode) lands. |
| Autostart | Partial | `install.ps1 -Autostart` creates a per-user Startup-folder shortcut running `gateway run`; `uninstall.ps1` removes it. Blocked on the gateway control transport above before it is functional. |
| Tray / single-instance manager | Missing | No tray icon, menu (`Open Hermes`, `Gateway status`, `Quit`) or single-instance mutex exists in this crate. |
| Desktop UI (Electron shell) | Missing | `hermes desktop` / `hermes gui` shells out to the upstream Electron app (`apps/desktop`, `pnpm install`, packaged release) which is not present in this repository. The desktop host bridge tools use Unix sockets (`src/tools/desktop_bridge.rs`), so Windows needs a named-pipe host bridge. L12-04 remains open. |
| CLI on PATH | Yes | `install.ps1` appends `%LOCALAPPDATA%\Programs\Hermes` to the user `PATH`. `hermes-agent-rs.exe --version`, `status`, `doctor` work from PowerShell and cmd. PowerShell completion is not shipped. |
| Update / rollback helper | Missing | Linux swaps the binary only (`scripts/install.sh`, `packaging/UPDATE.md`, `packaging/CHANNELS.md`). Windows cannot overwrite a running `.exe`; the updater must rename the running binary or use a helper process, keep a previous copy, verify channel/version stamps and restart the gateway schedule/service. Authenticode signing belongs here. |
| Uninstaller | Yes | `uninstall.ps1` removes binary, PATH entry and autostart shortcut; preserves `%USERPROFILE%\.hermes` by default, `-Purge` deletes it. |
| Store / MSIX | Out of scope currently | No MSIX manifest, Store identity or signing pipeline exists; revisit only with a Windows CI runner and the pinned upstream `scripts/install.ps1`/`install.cmd` contract. |

## Current blockers to a real Windows desktop replacement

1. Gateway control transport is AF_UNIX only; `hermes gateway run` returns
   `Unsupported` on Windows (named pipe transport required).
2. Terminal/process model: Windows uses `cmd.exe /C` for local terminal and
   process tools, `taskkill /T /F` for tree teardown, and `script` PTY is
   Linux-only (no ConPTY); cron/worker termination uses `rustix` process groups
   and still needs Job Objects.
3. Desktop host tools and device/ssh/docker bridges use Unix sockets; the
   Electron shell itself is not in this repo.
4. No Windows runtime test has been executed (no Windows runner or VM in this
   environment); `docs/WINDOWS-PORT-AUDIT.md` lists the full surface inventory.
5. Installer lacks Windows Service registration, updater/rollback helper,
   signing and tray/single-instance manager.

## Verification expectations once ported

On a Windows 10/11 x64 test machine (clean VM, no MinGW installed):

```powershell
hermes-agent-rs.exe --version
hermes-agent-rs.exe status
hermes-agent-rs.exe doctor
hermes-agent-rs.exe setup
hermes-agent-rs.exe chat   # against a configured provider
```

Also verify: ACL on `%USERPROFILE%\.hermes` (only the user has access), gateway
starts via the service/task and survives logoff/reboot (if configured), autostart
toggle works, update replaces a running binary and rollback restores it,
uninstall leaves/purges the profile as requested.
