# Hermes Agent (Rust candidate) — Windows packaging notes

Status: **not installable as a Windows desktop replacement yet.** The crate
cross-checks for `x86_64-pc-windows-gnu` but currently fails with 17 compile
errors (see `docs/WINDOWS-PORT-AUDIT.md`), and the Windows installer, service
manager integration, tray/autostart and desktop UI packaging below do not exist.
L14-04 remains **partial**: no installer, no Windows service/autostart, no
desktop UI on Windows.

## What an installer must ship

| Item | Ship? | Contract |
|---|---|---|
| `hermes.exe` | Yes | Release binary built by `scripts/windows-build.sh` (`x86_64-pc-windows-gnu`, currently emitted as `hermes-agent-rs.exe` and renamed to `hermes.exe` at install). Install per-user under `%LOCALAPPDATA%\Programs\Hermes\bin\hermes.exe` (no admin) or per-machine under `%ProgramFiles%\Hermes\bin\hermes.exe` (admin, ACL restricted). Keep the previous binary for rollback. |
| Runtime libraries | Verify | The crate links Rust statically; `rusqlite` uses bundled SQLite compiled by MinGW (`libsqlite3` is not a runtime DLL), and `rustix` is Linux-only. Check `x86_64-w64-mingw32-objdump -p hermes.exe` on the release build and confirm only Windows system DLLs are imported; avoid requiring a MinGW runtime DLL (`libgcc_s_seh-1.dll`, `libwinpthread-1.dll`) on the target laptop — link the GNU runtime statically or verify the target has it. No MSVC redistributable should be required for the mingw build. |
| Default config | Built-in, no `config.yaml` | `src/config_defaults.yaml` is compiled into the binary (`include_str!`). Do not ship credentials, `.env` or a pre-populated profile. First run creates the profile (`hermes setup`); an installer may ship a commented template or shortcut only. |
| Profile home | Create directory + ACL | Current binary resolves `HERMES_HOME`, else `HOME/.hermes` (`src/home.rs:34-49`). Windows normally has `USERPROFILE`/`LOCALAPPDATA`, not `HOME`, so either the installer sets `HERMES_HOME` (for example `%LOCALAPPDATA%\Hermes`) as a user environment variable, or the binary must add a `USERPROFILE\.hermes` fallback (recommended `%LOCALAPPDATA%\Hermes`). Profile layout inside: `config.yaml`, `.env`, `state.db`, `sessions/`, `logs/`, `logs/curator/`, `memories/`, `cron/`, `profiles/<name>/`, `active_profile`, `kanban.db`, plugin data. The installer must apply a private ACL: current user full control, inheritance disabled, `Users`/`Authenticated Users`/`Everyone` removed (0600/0700 parity). The binary's current private-tree enforcement is an explicit non-unix error stub (`src/home.rs:220-225`), so this is mandatory on the installer or binary side. |
| Managed/default config overlay | Optional | POSIX builds read `$HERMES_MANAGED_DIR` or `/etc/hermes` (`src/config.rs:415-422`, `config_store.rs:133`). If the installer needs machine-wide defaults, set `HERMES_MANAGED_DIR` to `%PROGRAMDATA%\Hermes` and ACL it read-only for users; do not reuse `/etc/hermes`. |
| Service / background gateway | Missing | Linux ships a systemd **user** unit (`packaging/hermes-agent.service`) running `hermes gateway run`. Windows needs either a Windows Service (SCM entry with a dedicated/current-user service account) or a per-user Scheduled Task/startup shortcut; gracefully handle stop/restart/rollback. Note that `hermes gateway run` currently requests the Unix control socket transport and the non-unix `start_control` returns `Unsupported` (`src/gateway.rs:3601`), so the gateway cannot start on Windows until named-pipe control transport (or an explicit loopback-only mode) lands. |
| Autostart | Missing | Optional per-user autostart ("Start Hermes at login") via Startup folder/Task Scheduler or `Run` registry key, removable by the uninstaller. Linux's systemd enable is the equivalent contract. |
| Tray / single-instance manager | Missing | No tray icon, menu (`Open Hermes`, `Gateway status`, `Quit`) or single-instance mutex exists in this crate. Needed for a desktop replacement that keeps the gateway alive without a console window. |
| Desktop UI (Electron shell) | Missing | `hermes desktop` / `hermes gui` shells out to the upstream Electron app (`apps/desktop`, `pnpm install`, packaged release) which is not present in this repository; `hermes desktop` cannot build or launch a self-contained app here. The desktop host bridge tools use Unix sockets (`src/tools/desktop_bridge.rs`), so Windows needs a named-pipe host bridge. Ship the Electron app + runtime as an installer component or define the port's UI out of scope explicitly; L12-04 (desktop shell, window lifecycle, tray/menu) is still open. |
| CLI on PATH | Yes | Add install `bin` to the user `PATH`, or provide an App Execution Alias/shim. `hermes --version`, `hermes status`, `hermes doctor` must work from PowerShell and cmd. Suggest PowerShell completion in addition to existing shell completion. |
| Update / rollback helper | Missing | Linux swaps the binary only (`scripts/install.sh`, `packaging/UPDATE.md`, `packaging/CHANNELS.md`). Windows cannot overwrite a running `.exe`; the updater must rename the running binary or use a helper process, keep a previous copy, verify channel/version stamps and restart the gateway schedule/service. Authenticode signing belongs here for any distribution channel. |
| Uninstaller | Missing | Remove binary, PATH entry, autostart/service registration and uninstall metadata; preserve the profile home by default, with an opt-in purge (Linux `--uninstall` vs `--uninstall --purge`). |
| Store / MSIX | Out of scope currently | No MSIX manifest, Store identity or signing pipeline exists; `docs/ADR-L14-DRAFT.md` recorded L14-04 as out of scope on the Linux-only host. Revisit only with a Windows CI runner and the pinned upstream `scripts/install.ps1`/`install.cmd` contract. |

## Current blockers to a real Windows desktop replacement

1. Compile blockers: 17 first-pass errors across `util.rs`, `profile_lifecycle.rs`,
   `cli.rs`, `gateway/delta.rs`, `provider/auth.rs`, `tools/code_execution.rs`
   (details in `docs/WINDOWS-PORT-AUDIT.md`); tests/bins are unchecked because
   the lib fails first.
2. Profile home path/ACL: no `USERPROFILE` fallback; non-unix private-tree
   enforcement is an error stub.
3. Gateway control transport is AF_UNIX only; `hermes gateway run` returns
   `Unsupported` on Windows.
4. Terminal/process model: `/bin/sh` default shell, `PATH_FALLBACK`, POSIX
   process-group signals/rustix kills, no ConPTY; cron/worker termination needs
   Job Objects.
5. Desktop host tools and device/ssh/docker bridges use Unix sockets; the
   Electron shell itself is not in this repo.
6. Installer/service/tray/autostart/update/uninstaller components listed above
   do not exist; no Windows runtime test has been executed (no Windows runner
   or VM in this environment).

## Verification expectations once ported

On a Windows 10/11 x64 test machine (clean VM, no MinGW installed):

```powershell
hermes --version
hermes status
hermes doctor
hermes setup
hermes chat   # against a configured provider
```

Also verify: ACL on the profile home (only the user has access), gateway starts
via the service/task and survives logoff/reboot (if configured), autostart
toggle works, update replaces a running binary and rollback restores it,
uninstall leaves/purges the profile as requested.
