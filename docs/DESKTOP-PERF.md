# Hermex Desktop — performance baseline & methodology

Status: **harness + methodology in place; Windows-host numbers pending owner/Windows-agent
run.** This file is the record for `desktop/ACCEPTANCE.md` §5 ("must beat upstream
Electron"): cold/warm startup, idle/active RSS, install size, and regression budgets on the
same Windows host as the upstream Electron oracle.

## Harness

- Windows: `scripts/desktop-perf/measure-desktop.ps1` (PowerShell 5.1+; stops only its
  own launches, refuses to run if another `hermex-desktop` is active).
- Linux notes (no Linux desktop artifact yet): `scripts/desktop-perf/README.md`.
- Static contract: `tests/windows_packaging.rs::desktop_perf_harness_and_doc_exist`.

## Methodology

1. **Host**: Windows 10/11 x64, clean VM or dedicated user session, no other heavy apps,
   power plan "High performance"/plugged in, same machine as the upstream Electron
   `apps/desktop` oracle run. Record OS build, CPU, RAM, GPU, display scale (e.g. 1920×1080
   @ 125% = 1536×864 logical), and WebView2 runtime version.
2. **Artifact**: exact `hermex-desktop.exe` build (sha256 recorded by the script) plus the
   upstream Electron release build of `apps/desktop` at the pinned upstream tag.
3. **Cold start**: reboot (or purge the standby list with Sysinternals
   `EmptyStandbyList.exe`), launch once, measure time from process start to the main window
   handle appearing (`Stopwatch` around `Start-Process`; iteration 1 of the script). Report
   median of ≥3 reboots if possible; a single cold-ish run is acceptable for the first
   baseline if noted.
4. **Warm start**: close the app, wait 2 s, relaunch; report median of ≥3 iterations
   (iterations 2..N).
5. **Idle RSS**: 20 s after the window appears with no interaction; sum `WorkingSet64` over
   `hermex-desktop.exe` and its WebView2 descendants (`Win32_Process.ParentProcessId`).
6. **Active RSS**: use the app for 60 s (open a session, send a chat turn with a configured
   provider or observe streaming, open settings/terminal). Record the peak process-tree
   RSS; note that a live provider turn adds backend memory.
7. **Install size**: recursive size of `%LOCALAPPDATA%\Programs\Hermex` (both
   `hermex.exe` + `hermex-desktop.exe` + scripts/skills), `hermex-desktop.exe` size, and
   zip size (`Compress-Archive`; matches the release asset proxy). For Electron, use the
   unpacked installer directory (app + resources) on the same host.
8. **Clean exit**: confirm no `hermex-desktop.exe`/`hermex.exe` remains in Task Manager
   after closing the window (counts toward "no orphan child processes").

### Commands

```powershell
# baseline (after per-user install or from extracted hermex-desktop-windows.zip)
powershell -ExecutionPolicy Bypass -File .\scripts\desktop-perf\measure-desktop.ps1 `
  -IdleSeconds 20 -ActiveSeconds 60 -OutJson .\desktop-perf-baseline.json
```

```powershell
# WebView2 runtime version
Get-ItemProperty "HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" |
  Select-Object pv
```

## Baseline results (Windows host — TO BE FILLED)

> Run the harness above on the release-candidate build and replace the `<pending>` cells.
> Keep the JSON next to the PR/issue or in the release notes; do not hand-type values
> without the matching `.sha256`.

| Metric | Hermex Desktop (Tauri v2) | Upstream Electron oracle | Budget (Hermex must) |
|---|---|---|---|
| Host / OS build / CPU / RAM | `<pending>` | same host | same host |
| Display scale | `<pending>` | same host | 100%–125% checked |
| Artifact SHA-256 (`hermex-desktop.exe`) | `<pending>` | `<pending>` | recorded |
| Cold start to main window (ms) | `<pending>` | `<pending>` | ≤ Electron − 20% |
| Warm start to main window (ms, median) | `<pending>` | `<pending>` | ≤ Electron |
| Idle RSS, full process tree (MB) | `<pending>` | `<pending>` | ≤ Electron × 0.6 |
| Active RSS peak (MB) | `<pending>` | `<pending>` | ≤ Electron |
| Install dir size (MB, both exes) | `<pending>` | `<pending>` | ≤ Electron × 0.5 |
| `hermex-desktop.exe` / zip size (MB) | `<pending>` | n/a | recorded |
| Idle CPU (%) | `<pending>` | `<pending>` | ≤ 1% |
| Orphans after close (process count) | `<pending>` | n/a | 0 |

## Regression policy

- A PR that changes startup path, renderer bundle size, or embedded backend initialization
  reruns the harness on the same Windows host and updates the baseline row; >10% regression
  on cold/warm startup or idle RSS vs the recorded baseline blocks release until explained
  or fixed.
- The window must also fit the monitor work area on 100% and 125% scaling: default
  logical size 1280×780 (min 960×620), clamped in `desktop/tauri/src/lib.rs`
  (`fit_window_to_work_area`) to the monitor work area minus a 24 px margin.
