# Windows portability audit — `x86_64-pc-windows-gnu`

Status: **compile port landed, runtime port partial.** The first-pass audit below
recorded 17 library-crate errors; those were fixed (`q11`, commit `538410f`) and the
crate now cross-compiles for `x86_64-pc-windows-gnu`. `q14` added Windows shell
selection (`cmd.exe /C` for local terminal and process tools, `taskkill /T /F` tree
teardown), `USERPROFILE\.hermes` fallback and best-effort `icacls` profile ACLs, and
per-user `packaging/windows/install.ps1` / `uninstall.ps1`. `r02` added a
dependency-free PowerShell tray (`hermes-tray.ps1`: NotifyIcon menu for dashboard, gateway
start/stop, config edit), `start-hermes.cmd` launcher, Start Menu shortcuts, the
`HermesGateway` Scheduled Task (`install.ps1 -Autostart` / `-Tray`), cleanup in
`uninstall.ps1`, and zip staging under `dist/windows/` in `scripts/windows-build.sh`.
`r05` added the MSIX path: `packaging/windows/AppxManifest.xml` (full-trust desktop
bridge, `Vonix.HermesAgent`, `runFullTrust`, `Windows.FullTrustApplication`, version
sourced from `packaging/VERSION`) and `packaging/windows/build-msix.ps1` (stages exe
and scripts, generates logo PNGs with `System.Drawing`, locates `MakeAppx.exe`, packs
`dist/HermesAgent.msix`, optional `-Sign` via signtool).
L14-04 remains **partial**: gateway named-pipe control transport, ConPTY/Job Objects,
native Win32 tray/window and Electron desktop shell, updater/signing certificate, and
Windows-host runtime/build/install verification are still missing. The MSIX manifest
and build script are statically contract-tested but have not been packed or installed
on a Windows host. See `packaging/windows/README.md` for the gap list.

## Method

Host: Linux `7.0.11-76070011-generic`, Rust toolchain `1.99.1` with
`x86_64-pc-windows-gnu` installed and `x86_64-w64-mingw32-gcc` on `PATH`.

```bash
cd /home/vibegonex/DEV/hermes-agent-rust-worktrees/hermes-full-v1.0.3-completion
export CARGO_BUILD_JOBS=1
export CARGO_TARGET_DIR=$HOME/.hermes/profiles/murphy/cache/scratch/hermes-port-gate/target-win
cargo check --all-targets --offline --locked --target x86_64-pc-windows-gnu 2>&1 | tee /tmp/win-check.log
```

The cold run hit the 300 s single-job deadline while compiling dependencies; the
warmed run completed in 90.7 s and produced the log used below. Result:

- `hermes-agent-rs` (lib): **17 errors, 19 warnings**; compilation stops at the
  library crate, so `--all-targets` did not check the binary or the 104 test
  targets. Fixing these 17 errors will expose a second wave from lib/bin/tests.
- Static inventory across `src/**/*.rs`: **44 files** use `cfg(unix)` or
  `std::os::unix`, **120** `std::os::unix` lines plus **145** `cfg(unix)` lines
  (265 lines total), and there are **0** `cfg(windows)` lines.

## 1. Compile errors (first pass, exact counts)

Errors grouped by file and kind. Line numbers are from `/tmp/win-check.log`.

| Priority | File | Errors | Error kinds (codes, lines) | Minimal fix |
|---|---|---:|---|---|
| P0 | `src/util.rs` | **10** | unix imports **3** (`E0433`: 1292, 2022, 3631); permissions/mode **7** (`E0599`: `OpenOptionsExt::mode` 1401/3733, `PermissionsExt::from_mode` 1412/2178, `MetadataExt::mode` 2093/2108, `DirBuilderExt::mode` 2162) | Gate the unconditional `use std::os::unix::fs::{...}` in `atomic`, `dirs` and `logging` with `#[cfg(unix)]`. Add one cfg-split permission helper (`#[cfg(unix)]` keeps `from_mode`/`mode`; `#[cfg(not(unix))]` sets the readonly flag or no-ops and reports `mode` as `0o600`/`0o700`). This is compile-only hardening on Windows: real 0600/0700 semantics need NTFS ACLs. |
| P0 | `src/profile_lifecycle.rs` | **3** | unix imports/privacy **1** (`E0603`: 13 imports `ensure_private_tree`); permissions **2** (`E0599`: `Permissions::mode` 1109, `Permissions::from_mode` 1110) | Make the `#[cfg(not(unix))]` `home::ensure_private_tree` definition `pub(crate)` and give it a real Windows implementation (ACL) instead of the error stub. In `copy_export_tree`, gate the executable-bit copy (`metadata.permissions().mode() & 0o100` + `from_mode(0o700)`) behind `#[cfg(unix)]` or drop the executable bit on Windows. |
| P0 | `src/cli.rs` | **1** | unix imports/privacy **1** (`E0603`: 1631 calls `crate::home::ensure_private_tree`) | Same `pub(crate)` visibility fix on the non-unix `ensure_private_tree` definition in `src/home.rs:221`. |
| P0 | `src/gateway/delta.rs` | **1** | permissions/mode **1** (`E0599`: `OpenOptionsExt::mode(0o600)` 1290, `.pool_claim_started` marker) | Put the `.mode(0o600)` call inside `#[cfg(unix)]`; create the file with `create_new(true)` and harden it by ACL on Windows. |
| P0 | `src/provider/auth.rs` | **1** | error conversion/process-free path **1** (`E0277`: 1795 `fs::remove_file(path)?` in the `#[cfg(not(unix))]` replace branch) | Map the IO error into `AuthError::new(format!("cannot remove stored credentials at {}: {error}", path.display()))`, or implement `From<std::io::Error>` for `AuthError` if that matches the error contract. |
| P0 | `src/tools/code_execution.rs` | **1** | signals/process **1** (`E0282`: 843, `Option` type inference in the `#[cfg(not(unix))]` exit-status closure) | Return `None::<i32>` (or annotate the closure result as `Option<i32>`) in the non-unix branch of `status.and_then(...)`. |
| | **Total** | **17** | `E0433` 3, `E0599` 10, `E0603` 2, `E0277` 1, `E0282` 1 | |

Notable warnings from the same run: 19 total, mostly dead code/imports in
`#[cfg(not(unix))]` stubs (`File` in `cron/store.rs`, `oneshot` in `gateway.rs`,
`mpsc`/`Write` in `terminal/sudo.rs`, unused vars in `util`/`web_fs`/`react`).
They confirm the non-unix paths are placeholders, not completed ports.

## 2. Unix surface inventory by file (all 44 files)

Priority reflects desktop-replacement impact, not only compile risk.

| Priority | File | `cfg(unix)` + `os::unix` lines | Unix surface (imports/APIs) | Minimal Windows treatment |
|---|---|---:|---|---|
| P0 | `src/tools/code_execution.rs` | 30 | `PermissionsExt`/`MetadataExt`/`DirBuilderExt`/`CommandExt`/`ExitStatusExt`, `UnixListener`, `/tmp`, symlink, container sandbox | Gate all permission/symlink/exit-signal code; Windows needs a different sandbox (Job Object + restricted token) or a typed `Unsupported` for container-only paths. |
| P0 | `src/gateway.rs` | 25 | `AF_UNIX` control listener/`UnixStream`, `MetadataExt` uid/peer-uid checks, socket/pointer/readiness 0600/0700, `tokio::signal::unix` | Replace the private Unix control transport with a Windows named pipe (`tokio::net::windows::named_pipe`, default DACL for current user) and peer SID validation; `run()` currently always requests `ControlTransport::PrivateUnix` and the non-unix `start_control` returns `Unsupported` (`gateway.rs:3601`). `ctrl_c` shutdown already exists. |
| P0 | `src/profile_lifecycle.rs` | 22 | permissions/mode, symlink create/replace, `/etc`/shell references, `OpenOptionsExt` | Reuse the cfg-split permission helper; map symlink creation to Windows symlink/junction only with privilege or fail typed; keep non-unix stub for symlink export. |
| P0 | `src/home.rs` | 9 | uid/mode directory enforcement, symlink refusal, `OpenOptionsExt`; non-unix `ensure_private_tree` is an error stub (`home.rs:220-225`) | Add `USERPROFILE`/`LOCALAPPDATA` resolution (currently only `HERMES_HOME` or `HOME`, `home.rs:34-49`); implement private-tree creation via Windows ACLs and make the stub `pub(crate)`. |
| P0 | `src/terminal/local.rs` | 12 | `CommandExt::process_group(0)`, `ExitStatusExt::signal`, `rustix` SIGTERM/SIGKILL process-group teardown, `PermissionsExt`, `/bin/sh` + `PATH_FALLBACK=/usr/local/bin:/usr/bin:/bin` | Use `cmd.exe`/PowerShell and `PATHEXT`-based PATH fallback; create a Job Object per command and terminate the job on timeout; map exit codes instead of signals. |
| P1 | `src/cron/store.rs` | 11 | 0700/0600 checks via `MetadataExt`/`PermissionsExt`, symlink/regular-file refusal, `OpenOptionsExt` | Centralize ACL checks and reparse-point refusal; compile the symlink checks on Windows via `file_type().is_symlink()` and FSCTL reparse checks. |
| P1 | `src/persistence.rs` | 10 | SQLite via `rusqlite` (`bundled`), 0600/0700 file/dir permissions, `OpenOptionsExt`, symlink checks | `rusqlite` bundled compiles `libsqlite3` with `x86_64-w64-mingw32-gcc` (no runtime `sqlite3.dll` expected); gate mode checks/ACL hardening. |
| P1 | `src/web_fs.rs` | 10 | `MetadataExt` uid/mode ownership checks, symlink handling | Gate ownership/mode checks; use Windows ACL/reparse checks for write safety. |
| P1 | `src/cli.rs` | 8 | 0600 atomic writes, symlink metadata refusals, `/proc/self/status` effective UID, private parent validation, `CommandExt` | Replace UID with Windows SID/ACL check; treat drive prefixes/root components correctly in `validate_private_write_parent`; gate unix imports. |
| P1 | `src/provider/auth.rs` | 8 | 0600 credential files, `DirBuilderExt`/`OpenOptionsExt`, symlink refusal, `AuthError` path | Same ACL helper; fix the non-unix `remove_file` error mapping (above). |
| P1 | `src/tools/process.rs` | 8 | process groups, `ExitStatusExt`, `DirBuilderExt`, shell spawning, `PermissionsExt` | Job Objects + Windows shell selection; cfg-split permission helper. |
| P1 | `src/terminal/ssh.rs` | 8 | key file permissions, `MetadataExt`, process groups, `XDG_RUNTIME_DIR`, shell | SSH backend depends on external `ssh`/Unix exec; gate permissions and runtime-dir lookup; document unsupported until Windows test. |
| P1 | `src/terminal/docker.rs` | 7 | `CommandExt`, `MetadataExt`, `/tmp`, rustix, shell, symlink | Docker socket/exec is Unix-host oriented; gate or use named pipe (`\\.\pipe\docker_engine`) and Windows path translation. |
| P1 | `src/tools/a2a.rs` | 6 | 0600/0700 permissions | cfg-split permission helper. |
| P1 | `src/tools/desktop_bridge.rs` | 6 | `UnixStream` host bridge, socket probe `FileTypeExt`, permissions | Transport is Unix-socket only; non-unix returns `unsupported_host` (`desktop_bridge.rs:278,367`). Needs Windows named-pipe bridge to the desktop host. |
| P1 | `src/terminal/pty.rs` | 3 | PTY spawn is POSIX-only; non-unix returns `Unsupported` (`pty.rs:728`) | Add ConPTY backend if terminal `tty=true` is required on Windows. |
| P2 | `src/cli/families.rs` | 5 | `process_group`, shell fallback `cmd /C` already exists, permission bits, sqlite refs | Mostly portable; verify `kill_tree` on Windows (`child.kill()` only) and permission sites. |
| P2 | `src/terminal/sudo.rs` | 5 | sudo-only backend, `DirBuilderExt`, `PermissionsExt`, rustix; non-unix `Unsupported` | Keep typed `Unsupported` on Windows; gate imports. |
| P2 | `src/gateway/delta.rs` | 4 | `OpenOptionsExt`, `PermissionsExt` | Fix P0 `mode` call; ACL hardening for pool claim. |
| P2 | `src/config_store.rs` | 4 | 0600 writes, `MetadataExt`, `/etc/hermes/config.yaml` fallback | Add `%PROGRAMDATA%\Hermes\config.yaml` managed path or rely on `HERMES_MANAGED_DIR`; ACL helper. |
| P2 | `src/cron/monitor.rs` | 4 | `CommandExt`, `PermissionsExt`, shell | Job Objects for worker teardown; permission helper. |
| P2 | `src/memory_providers.rs` | 4 | `PermissionsExt`, symlink checks | Permission helper + reparse checks. |
| P2 | `src/skills_sync.rs` | 4 | file permissions/symlinks, non-unix branch exists | Permission helper; verify sync behavior on Windows. |
| P2 | `src/tools/filesystem.rs` | 4 | `FileTypeExt`, `OpenOptionsExt`, sqlite, symlink checks | Gate special-file checks; ACL helper. |
| P2 | `src/tools/profile.rs` | 4 | `PermissionsExt`/`OpenOptionsExt`, symlink | ACL helper; reparse-point checks. |
| P2 | `src/tools/react.rs` | 4 | `PermissionsExt`, sqlite | Permission helper. |
| P2 | `src/cron/lifecycle_guard.rs` | 3 | `PermissionsExt`, `/proc`/process command patterns (including Windows killer patterns already modelled) | Gate permission code; audit Windows process-tree matching. |
| P2 | `src/provider/plugin.rs` | 3 | `OpenOptionsExt`, rustix refs | Gate unix file options; rustix is `target_os="linux"` only in `Cargo.toml`, so Windows must not reference it outside `cfg(unix)`. |
| P2 | `src/speech.rs` | 3 | `CommandExt`, `/bin/sh`, rustix, signal handling | Windows shell for TTS helpers; child-process termination. |
| P2 | `src/util.rs` | 3 | 3 unconditional `std::os::unix` imports (10 errors), atomic/dirs/logging | See P0 error table. |
| P2 | `src/cli/repl.rs` | 2 | atomic private write, `OpenOptionsExt`, symlink refusal | Permission helper. |
| P2 | `src/cli/update.rs` | 2 | atomic binary replace permissions, symlink checks | Windows self-update must replace a running process via rename/helper; ACL helper. |
| P2 | `src/config.rs` | 2 | `PermissionsExt` 0600 write, `/etc/hermes` managed overlay | Permission helper; Windows managed path (`%PROGRAMDATA%\Hermes` or `HERMES_MANAGED_DIR`). |
| P2 | `src/cron/runner.rs` | 2 | `CommandExt`, shell | Job Objects for cron worker children. |
| P2 | `src/media_input.rs` | 2 | `PermissionsExt` on temp files | Permission helper. |
| P2 | `src/plugins.rs` | 2 | `OpenOptionsExt`, permission checks, symlink | Permission helper; plugin subprocess/pipe paths. |
| P2 | `src/terminal/device.rs` | 2 | `UnixStream` device bridge; non-unix `SocketDeviceTransport` returns `Unreachable` (`device.rs:426`) | Named-pipe transport for paired devices. |
| P2 | `src/terminal/modal.rs` | 2 | `CommandExt`, shell | Windows shell + process group replacement. |
| P2 | `src/tools/cron.rs` | 2 | `PermissionsExt`, symlink checks | Permission helper. |
| P2 | `src/tools/kanban.rs` | 2 | `PermissionsExt`, sqlite | Permission helper. |
| P2 | `src/tools/project.rs` | 2 | `PermissionsExt`, sqlite; already has `USERPROFILE` fallback in one helper (`project.rs:167`) | Permission helper. |
| P2 | `src/tools/web.rs` | 2 | `PermissionsExt` | Permission helper. |
| P2 | `src/ui_preferences.rs` | 2 | `PermissionsExt` | Permission helper. |
| P2 | `src/web_server.rs` | 2 | `PermissionsExt`, shell | Permission helper; web server bind/paths look portable. |

## 3. Runtime blockers beyond the compile errors

1. **Profile home resolution** (`src/home.rs:34-49`) reads `HERMES_HOME` then
   `HOME`; Windows shells normally set `USERPROFILE`/`LOCALAPPDATA`, not `HOME`,
   so an unset `HOME` fails with `"HERMES_HOME or HOME is required"`. An
   installer can set `HERMES_HOME`, or the binary should fall back to
   `USERPROFILE\.hermes` (recommended `%LOCALAPPDATA%\Hermes`).
2. **Private directory enforcement** (`src/home.rs:220-225`) is an explicit
   error stub on non-unix; `ProfileHome::ensure` and `cli::ensure_private_dir`
   call it, so profile-mutating commands fail even after compilation succeeds.
   Needs a Windows ACL implementation (owner-only DACL, no inherited
   `Users`/`Authenticated Users` access).
3. **Gateway control transport** (`src/gateway.rs:3057,3601`): `run()` and
   `run_until()` always request `ControlTransport::PrivateUnix`; on non-unix,
   `start_control` returns `Unsupported`. `hermes gateway run` therefore cannot
   start on Windows. Only the test harness `run_until_loopback` skips the
   control socket, and there is no CLI flag for it. Named pipes are the
   intended replacement (the CLI help already says "Windows named-pipe
   transport is outside this candidate", `src/cli.rs:621`).
4. **Process/PTY model**: local terminal falls back to `/bin/sh` and
   `PATH_FALLBACK=/usr/local/bin:/usr/bin:/bin` and kills process groups with
   `rustix` signals; PTY is POSIX-only; cron cancellation uses
   `rustix::process::kill_process_group` (`src/cron/cancel.rs:109`). On Windows
   use `cmd.exe`/PowerShell, Job Objects for tree termination/timeouts, and
   ConPTY for `tty=true`.
5. **Unix-socket subsystems**: gateway control, desktop bridge, device bridge,
   ssh/docker/terminal transports and code-execution sandbox assume AF_UNIX,
   `/tmp`, `/proc`, uid/mode and container mounts. Windows needs named pipes or
   explicit typed `Unsupported` for those tools.
6. **Managed config path**: `src/config.rs:415-422` and
   `src/config_store.rs:133` default to `/etc/hermes`; Windows should use
   `%PROGRAMDATA%\Hermes` or require `HERMES_MANAGED_DIR`.
7. **SQLite/native**: `rusqlite` uses `features = ["bundled"]`; the C SQLite
   amalgamation cross-compiles with `x86_64-w64-mingw32-gcc`. No system
   `sqlite3` DLL should be required, but verify `objdump -p` DLL imports and
   runtime behavior on Windows. `rustix` is declared only under
   `cfg(target_os = "linux")`, so all `rustix::` uses must stay inside
   `#[cfg(unix)]`; Windows must not pull it in.
8. **Filesystem semantics**: symlink refusal must also consider NTFS reparse
   points/junctions; `metadata().permissions().readonly()` replaces mode bits
   for the readonly flag; `hard_link` and `rename` exist but locking/antivirus
   sharing violations need retry handling for atomic replace. `unsafe_code =
   "forbid"` in `Cargo.toml` means DACL/named-pipe security-descriptor work
   needs a safe wrapper (`tokio` named pipes are safe) or an explicit policy
   decision for a Windows FFI crate.
9. **Native certificate loading**: `rustls-native-certs` is cross-platform, but
   the Windows certificate-store path has not been exercised here; verify TLS
   provider calls on a Windows runner.
10. **Test coverage**: tests contain `#[cfg(unix)]` permission/symlink fixtures;
    no Windows runner is available on this host. Add a Windows CI job that runs
    `cargo test --locked --target x86_64-pc-windows-gnu` (or an MSVC runner)
    after the compile wave.

## 4. Suggested porting order

1. P0 compile errors (17) + `home::ensure_private_tree` visibility/Windows ACL
   stub so `cargo check --all-targets` reaches bin/tests and reveals wave two.
2. Centralize `mode`/permission helpers (`util::atomic`, `util::dirs`, profile
   home, auth, cron store) behind `#[cfg(unix)]` / `#[cfg(windows)]`; gate
   remaining unguarded `std::os::unix` imports.
3. Home path resolution (`USERPROFILE`/`LOCALAPPDATA`) and Windows ACL
   enforcement for profile/state files.
4. Windows gateway control transport (named pipe) and service supervision;
   then terminal/shell/Job Object process handling.
5. Installer, autostart/service, tray and desktop shell packaging per
   `packaging/windows/README.md`; validate on a real Windows 10/11 laptop.
