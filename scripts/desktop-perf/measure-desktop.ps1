#Requires -Version 5.1
<#
.SYNOPSIS
Measure Hermex Desktop (hermex-desktop.exe) startup time, process-tree RSS and install size.

.DESCRIPTION
Run on a Windows 10/11 host with the packaged desktop binary. For each iteration the
script launches hermex-desktop.exe, measures time-to-main-window (Stopwatch), samples the
WorkingSet64 total of the hermex-desktop process tree (including WebView2 children
discovered via Win32_Process.ParentProcessId), records idle RSS after -IdleSeconds, and
optionally records active RSS while the operator uses the app for -ActiveSeconds. It also
records the exe SHA-256, the total size of the install directory, and the size of a
portable Compress-Archive zip of the binary.

Iteration 1 is the "cold-ish" launch (first launch after the script starts); iterations
2..N are warm launches. True cold-start measurement requires an idle/standby-list purge
before iteration 1 (see docs/DESKTOP-PERF.md); the script does not need elevation.

.PARAMETER ExePath
Path to hermex-desktop.exe. Defaults to
%LOCALAPPDATA%\Programs\Hermex\hermex-desktop.exe, then .\hermex-desktop.exe.

.PARAMETER IdleSeconds
Seconds to wait after the window appears before sampling idle RSS (default 15).

.PARAMETER ActiveSeconds
Seconds to keep the app open for interactive use before the final RSS sample (0 = skip).

.PARAMETER Iterations
Number of launch cycles (default 3; first is cold-ish, rest warm).

.PARAMETER OutJson
Optional path to write the results JSON (e.g. docs\desktop-perf-baseline.json).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\scripts\desktop-perf\measure-desktop.ps1 `
  -IdleSeconds 20 -ActiveSeconds 60 -OutJson .\desktop-perf-results.json
#>
[CmdletBinding()]
param(
    [string]$ExePath = "",
    [int]$Iterations = 3,
    [int]$IdleSeconds = 15,
    [int]$ActiveSeconds = 0,
    [string]$OutJson = ""
)

$ErrorActionPreference = "Stop"
if ($Iterations -lt 1) { throw "-Iterations must be >= 1" }
if ($IdleSeconds -lt 0) { throw "-IdleSeconds must be >= 0" }
if ($ActiveSeconds -lt 0) { throw "-ActiveSeconds must be >= 0" }

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    $candidates = @(
        (Join-Path $env:LOCALAPPDATA "Programs\Hermex\hermex-desktop.exe"),
        (Join-Path (Get-Location) "hermex-desktop.exe")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { $ExePath = $candidate; break }
    }
}
if ([string]::IsNullOrWhiteSpace($ExePath) -or -not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "hermex-desktop.exe not found. Pass -ExePath <path> (installed at %LOCALAPPDATA%\Programs\Hermex\hermex-desktop.exe)."
}
$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$InstallDir = Split-Path -Parent $ExePath

$existing = @(Get-Process -Name "hermex-desktop" -ErrorAction SilentlyContinue)
if ($existing.Count -gt 0) {
    throw "A hermex-desktop process is already running (PID $($existing[0].Id)); close it before measuring (the script terminates its own launches)."
}

function Get-DescendantProcessIds([int]$RootPid) {
    $all = @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId -ErrorAction SilentlyContinue)
    $result = New-Object System.Collections.Generic.List[int]
    $queue = New-Object System.Collections.Generic.Queue[int]
    $queue.Enqueue($RootPid)
    while ($queue.Count -gt 0) {
        $current = $queue.Dequeue()
        foreach ($proc in $all) {
            if ([int]$proc.ParentProcessId -eq $current) {
                $childId = [int]$proc.ProcessId
                if (-not $result.Contains($childId)) {
                    $result.Add($childId)
                    $queue.Enqueue($childId)
                }
            }
        }
    }
    return $result.ToArray()
}

function Get-TreeRss([int]$RootPid) {
    $ids = @($RootPid) + @(Get-DescendantProcessIds $RootPid)
    $total = [long]0
    $alive = 0
    foreach ($procId in $ids) {
        $proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
        if ($proc) {
            try { $total += [long]$proc.WorkingSet64 } catch {}
            $alive++
        }
    }
    return [pscustomobject]@{ Bytes = $total; Processes = $alive; Pids = $ids }
}

function Stop-Tree([int]$RootPid) {
    $ids = @(Get-DescendantProcessIds $RootPid) + @($RootPid)
    [array]::Reverse($ids)
    foreach ($procId in $ids) {
        $proc = Get-Process -Id $procId -ErrorAction SilentlyContinue
        if ($proc) {
            try { Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue } catch {}
        }
    }
    Start-Sleep -Milliseconds 500
}

function Get-DirectoryBytes([string]$Path) {
    $sum = [long]0
    $files = 0
    if (Test-Path -LiteralPath $Path) {
        foreach ($item in Get-ChildItem -LiteralPath $Path -Recurse -File -ErrorAction SilentlyContinue) {
            $sum += [long]$item.Length
            $files++
        }
    }
    return [pscustomobject]@{ Bytes = $sum; Files = $files }
}

$exeInfo = Get-Item -LiteralPath $ExePath
$exeHash = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash.ToLower()
$installBytes = Get-DirectoryBytes $InstallDir

$tempZip = Join-Path ([System.IO.Path]::GetTempPath()) ("hermex-desktop-" + [guid]::NewGuid().ToString("N") + ".zip")
$zipBytes = [long]0
try {
    Compress-Archive -Path $ExePath -DestinationPath $tempZip -Force
    $zipBytes = (Get-Item -LiteralPath $tempZip).Length
} finally {
    if (Test-Path -LiteralPath $tempZip) { Remove-Item -LiteralPath $tempZip -Force }
}

$runs = @()
for ($i = 1; $i -le $Iterations; $i++) {
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $proc = Start-Process -FilePath $ExePath -PassThru
    $windowMs = $null
    $deadline = (Get-Date).AddSeconds(90)
    while ((Get-Date) -lt $deadline) {
        $proc.Refresh()
        if ($proc.HasExited) { break }
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            $stopwatch.Stop()
            $windowMs = [math]::Round($stopwatch.Elapsed.TotalMilliseconds, 1)
            break
        }
        Start-Sleep -Milliseconds 20
    }
    $stopwatch.Stop()
    if (-not $windowMs) {
        $windowMs = -1.0
        Write-Warning "Iteration ${i}: main window not observed within 90s"
    }

    Start-Sleep -Seconds $IdleSeconds
    $idle = Get-TreeRss $proc.Id

    $activePeakBytes = [long]$idle.Bytes
    if ($ActiveSeconds -gt 0) {
        Write-Host ("Iteration {0}: app is open - use it (chat/settings) for {1}s..." -f $i, $ActiveSeconds)
        $until = (Get-Date).AddSeconds($ActiveSeconds)
        while ((Get-Date) -lt $until) {
            $sample = Get-TreeRss $proc.Id
            if ($sample.Bytes -gt $activePeakBytes) { $activePeakBytes = $sample.Bytes }
            Start-Sleep -Milliseconds 500
        }
    }

    $run = [pscustomobject]@{
        iteration = $i
        kind = if ($i -eq 1) { "cold-ish" } else { "warm" }
        startup_to_window_ms = $windowMs
        idle_rss_bytes = $idle.Bytes
        idle_rss_mb = [math]::Round($idle.Bytes / 1MB, 1)
        idle_process_count = $idle.Processes
        active_rss_peak_bytes = $activePeakBytes
        active_rss_peak_mb = [math]::Round($activePeakBytes / 1MB, 1)
    }
    $runs += $run
    Write-Host ("Iteration {0} ({1}): startup={2} ms idle_rss={3} MB peak_rss={4} MB processes={5}" -f `
        $run.iteration, $run.kind, $run.startup_to_window_ms, $run.idle_rss_mb, $run.active_rss_peak_mb, $run.idle_process_count)
    Stop-Tree $proc.Id
    Start-Sleep -Seconds 2
}

$warmRuns = @($runs | Where-Object { $_.kind -eq "warm" })
$result = [pscustomobject]@{
    measured_at = (Get-Date).ToString("o")
    host = [pscustomobject]@{
        computer = $env:COMPUTERNAME
        os = [System.Environment]::OSVersion.VersionString
        logical_processors = [System.Environment]::ProcessorCount
        user = $env:USERNAME
    }
    exe = [pscustomobject]@{
        path = $ExePath
        bytes = $exeInfo.Length
        sha256 = $exeHash
    }
    install_dir = [pscustomobject]@{
        path = $InstallDir
        bytes = $installBytes.Bytes
        files = $installBytes.Files
        portable_zip_bytes = $zipBytes
    }
    startup_cold_ms = $runs[0].startup_to_window_ms
    startup_warm_ms = if ($warmRuns.Count -gt 0) { ($warmRuns | Measure-Object -Property startup_to_window_ms -Average).Average } else { $null }
    idle_rss_mb = if ($warmRuns.Count -gt 0) { ($warmRuns | Measure-Object -Property idle_rss_mb -Average).Average } else { $runs[0].idle_rss_mb }
    idle_processes = $runs[-1].idle_process_count
    active_rss_peak_mb = ($runs | Measure-Object -Property active_rss_peak_mb -Maximum).Maximum
    runs = $runs
}

Write-Host ""
Write-Host "Summary:"
Write-Host ("  cold-ish startup : {0} ms" -f $result.startup_cold_ms)
if ($result.startup_warm_ms) { Write-Host ("  warm startup avg : {0:N0} ms" -f $result.startup_warm_ms) }
Write-Host ("  idle RSS avg     : {0:N1} MB ({1} processes)" -f $result.idle_rss_mb, $result.idle_processes)
Write-Host ("  active peak RSS  : {0:N1} MB" -f $result.active_rss_peak_mb)
Write-Host ("  install size     : {0:N1} MB ({1} files), exe {2:N1} MB, portable zip {3:N1} MB" -f `
    ($result.install_dir.bytes / 1MB), $result.install_dir.files, ($exeInfo.Length / 1MB), ($zipBytes / 1MB))
Write-Host ("  exe sha256       : {0}" -f $exeHash)

if (-not [string]::IsNullOrWhiteSpace($OutJson)) {
    $outDir = Split-Path -Parent $OutJson
    if ($outDir -and -not (Test-Path -LiteralPath $outDir)) {
        New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    }
    $result | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $OutJson -Encoding UTF8
    Write-Host "Wrote $OutJson"
}
