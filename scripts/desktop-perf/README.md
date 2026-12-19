# Hermex Desktop performance harness

Measures Hermex Desktop (`hermex-desktop.exe`) on a real Windows 10/11 host and records the
numbers required by `docs/DESKTOP-PERF.md` / `desktop/ACCEPTANCE.md` §5.

## Windows (PowerShell 5.1+)

```powershell
# extract the Windows kit and install per-user first (see packaging/windows/README.md)
powershell -ExecutionPolicy Bypass -File .\scripts\desktop-perf\measure-desktop.ps1 `
  -IdleSeconds 20 -ActiveSeconds 60 -OutJson .\desktop-perf-results.json

# or measure a staged binary directly
powershell -ExecutionPolicy Bypass -File .\scripts\desktop-perf\measure-desktop.ps1 `
  -ExePath .\hermex-desktop.exe -Iterations 5 -OutJson .\desktop-perf-results.json
```

What it measures:

| Metric | Method |
|---|---|
| startup (cold-ish / warm) | `Stopwatch` from `Start-Process` until `MainWindowHandle != 0`; iteration 1 is cold-ish, 2..N warm. For a true cold start, purge the standby list (e.g. Sysinternals `EmptyStandbyList.exe` before iteration 1) and note it. |
| idle RSS | sum of `WorkingSet64` over `hermex-desktop.exe` + its `Win32_Process.ParentProcessId` descendants (includes WebView2 child processes), sampled after `-IdleSeconds`. |
| active RSS | peak of the same process-tree sum while the operator uses the app for `-ActiveSeconds` (chat turn, settings page). |
| install size | recursive file size of the install directory (`%LOCALAPPDATA%\Programs\Hermex`), `hermex-desktop.exe` size, and `Compress-Archive` zip size as the portable/download proxy. |
| artifact identity | exe SHA-256 so a baseline can be tied to an exact build. |

The script refuses to run while another `hermex-desktop` process is running and kills only
the process trees it launches. Output is a console summary plus the JSON written to
`-OutJson`; paste the summary into `docs/DESKTOP-PERF.md`.

## Linux notes

There is no Linux Tauri artifact yet (Windows-first desktop scope; see
`docs/DESKTOP-PERF.md`). When a Linux `hermex-desktop` binary is built (WebKitGTK), measure
equivalents with ordinary tools on an idle desktop session:

```bash
# startup (wall time until the window maps; Wayland/X11)
/usr/bin/time -f '%e s' ./hermex-desktop &
xdotool search --sync --class hermex | head -1

# idle/active RSS of the process tree (RSS in KiB)
pid=$(pgrep -n hermex-desktop)
ps -o rss= -p "$pid" | awk '{printf "%.1f MB\n", $1/1024}'
# include WebKit child processes (children of $pid)
pstree -p "$pid"; ps -o pid,rss,comm --ppid "$pid"
/usr/bin/time -v ./hermex-desktop  # Max RSS at exit

# install size
du -sh /path/to/hermex-desktop /path/to/hermex-install
```

Record the same fields (startup cold/warm, idle/active RSS, install size, artifact SHA-256)
in `docs/DESKTOP-PERF.md` if Linux desktop packaging is approved.
