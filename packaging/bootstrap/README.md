# Official one-command installers (remote bootstrap)

These two scripts are the official "one command" installers for Hermex. They are
hosted on `main` in this repo and pulled at call time by the website route
`https://hermex.vonix.network/installer`, so the site never carries a stale copy
of the install logic:

- `install.ps1` — Windows x64 (PowerShell 5.1+)
- `install.sh` — Linux x86_64 (glibc, POSIX sh)

```powershell
# Windows PowerShell
irm https://hermex.vonix.network/installer | iex
```

```sh
# Linux
curl -fsSL https://hermex.vonix.network/installer | sh
```

Both bootstraps do the same thing:

1. Resolve the release base URL (`releases/latest/download`, or
   `releases/download/<tag>` when `HERMEX_INSTALL_VERSION` / `HERMEX_VERSION` is set).
2. Download the release archive and its published `.sha256`; verify SHA-256
   before anything is unpacked (malformed or mismatched checksum aborts with
   `Nothing was installed.`).
3. Unpack the archive and run the installer script bundled **with that release**
   (`install.ps1` / `packaging/linux/install.sh`), so the install logic and the
   archive layout can never drift apart.
   On Windows the bundled `install.ps1` is read from the extracted kit and run as an
   **in-memory scriptblock** (the same mechanism as `irm … | iex`) — never invoked as
   a `.ps1` file, so a stock `Restricted` execution policy needs no change.
   `$PSScriptRoot` is injected right after its `param()` block pointing at the
   extracted kit directory so helper files (skills, tray script, uninstall, …) resolve.
4. Keep the existing install locations: `%LOCALAPPDATA%\Programs\Hermex` +
   `%USERPROFILE%\.hermex` on Windows, `~/.local/bin/hermex` +
   `~/.local/lib/hermex` + `~/.hermex` on Linux — an existing `~/.hermes` is
   never touched.
5. On Windows, after the install: broadcast `WM_SETTINGCHANGE` (`Environment`) so a
   fresh Start-menu terminal sees the new user PATH without a sign-out, clear
   Mark-of-the-Web best-effort, and print the Authenticode signature state
   (`Signature: valid — <subject>`, or a warning while releases are unsigned —
   Windows 11 Smart App Control blocks unsigned `hermex.exe`; see
   [`docs/CODE-SIGNING.md`](../../docs/CODE-SIGNING.md)).

Recent releases publish a single `hermex.exe` in `hermex-windows-x64.zip` and
`hermex-linux-x64.tar.gz`; older releases (desktop split, `hermes-agent-rs-*`
naming) are still accepted by the bootstraps.

Environment flags (a piped script cannot take arguments):

| Variable | Platform | Meaning |
| --- | --- | --- |
| `HERMEX_INSTALL_VERSION` / `HERMEX_VERSION` | both | pin a release tag instead of latest |
| `HERMEX_INSTALL_TRAY=1` | Windows | opt-in tray startup shortcut |
| `HERMEX_INSTALL_AUTOSTART=1` | Windows | opt-in `HermexGateway` logon task |
| `HERMEX_PREFIX` | Linux | install prefix (default `~/.local`) |

The website route `/installer/<windows|linux|macos>` and `?os=` still pin a
platform explicitly; `macos` runs the POSIX script, which stops with a clear
"no prebuilt yet" message.

CI: `.github/workflows/official-installer-e2e.yml` runs the real one-liner on
`windows-latest` (Windows PowerShell 5.1) and `ubuntu-latest` and asserts the
installed `hermex --version`, install directory and isolated `.hermex` profile.
