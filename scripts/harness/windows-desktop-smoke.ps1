<#
.SYNOPSIS
Fail-closed packaged Hermex Desktop launch smoke for a real Windows GitHub-hosted runner.

.DESCRIPTION
Verifies the packaged hermex-desktop-windows.zip sidecar checksum, extracts the zip into a
temporary sandbox, points HERMEX_HOME at a sandbox profile while pointing HERMES_HOME at a
decoy profile, launches the exact extracted hermex-desktop.exe, and checks that:
  * a visible, responding top-level window with a nonzero handle appears whose title
    contains "Hermex"
  * an msedgewebview2.exe descendant process exists and was created after launch
  * WM_CLOSE posted to the exact matched main window handle destroys that handle and the
    launched process then exits 0 without forced cleanup
  * the decoy HERMES_HOME directory tree is byte-for-byte unchanged

This smoke does NOT test renderer DOM, chat, or desktop functionality; it only proves the
packaged executable launches on a real Windows host with profile isolation intact.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$ArchivePath,

    [string]$Sha256Path = "",

    [int]$TimeoutSeconds = 90,

    [int]$CloseTimeoutSeconds = 30
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This desktop smoke may only run on a GitHub-hosted Windows runner.'
}
if ($TimeoutSeconds -lt 10) { throw '-TimeoutSeconds must be >= 10' }
if ($CloseTimeoutSeconds -lt 10) { throw '-CloseTimeoutSeconds must be >= 10' }

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "=== $Message ==="
}

function Assert-Condition([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "FAIL: $Message" }
    Write-Host "PASS: $Message"
}

function Get-DirectorySnapshot([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return "<missing>" }
    $root = (Resolve-Path -LiteralPath $Path).Path
    $lines = New-Object System.Collections.Generic.List[string]
    foreach ($item in @(Get-ChildItem -LiteralPath $root -Recurse -Force | Sort-Object FullName)) {
        $relative = $item.FullName.Substring($root.Length).TrimStart('\')
        if ($item.PSIsContainer) {
            $lines.Add("D|$relative")
        } else {
            $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash.ToLower()
            $lines.Add("F|$relative|$hash")
        }
    }
    return ($lines -join "`n")
}

function Get-DescendantProcesses([int]$RootProcessId) {
    $all = @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, Name, CreationDate -ErrorAction SilentlyContinue)
    $result = New-Object System.Collections.Generic.List[object]
    $seen = New-Object System.Collections.Generic.HashSet[int]
    $queue = New-Object System.Collections.Generic.Queue[int]
    [void]$seen.Add($RootProcessId)
    $queue.Enqueue($RootProcessId)
    while ($queue.Count -gt 0) {
        $current = $queue.Dequeue()
        foreach ($proc in $all) {
            if ([int]$proc.ParentProcessId -eq $current) {
                $childId = [int]$proc.ProcessId
                if ($seen.Add($childId)) {
                    $result.Add($proc)
                    $queue.Enqueue($childId)
                }
            }
        }
    }
    return $result.ToArray()
}

function Stop-ProcessTree([int]$RootProcessId) {
    $descendants = @(Get-DescendantProcesses $RootProcessId)
    [array]::Reverse($descendants)
    foreach ($proc in $descendants) {
        try { Stop-Process -Id ([int]$proc.ProcessId) -Force -ErrorAction SilentlyContinue } catch {}
    }
    try { Stop-Process -Id $RootProcessId -Force -ErrorAction SilentlyContinue } catch {}
}

if (-not ('HermexDesktopSmokeNative' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class HermexDesktopSmokeNative
{
    private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);

    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowTextLength(IntPtr hWnd);

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr hWnd, StringBuilder text, int maxCount);

    [DllImport("user32.dll")]
    private static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam, uint flags, uint timeout, out IntPtr result);

    [DllImport("user32.dll")]
    private static extern bool IsWindow(IntPtr hWnd);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);

    private const uint WM_CLOSE = 0x0010;

    public static bool IsNativeWindowValid(long handle)
    {
        if (handle == 0) return false;
        return IsWindow(new IntPtr(handle));
    }

    public static bool IsIntendedWindow(long handle, int targetProcessId, string requiredTitle)
    {
        if (handle == 0) return false;
        IntPtr hWnd = new IntPtr(handle);
        if (!IsWindow(hWnd) || !IsWindowVisible(hWnd)) return false;
        uint ownerPid;
        GetWindowThreadProcessId(hWnd, out ownerPid);
        if (ownerPid != (uint)targetProcessId) return false;
        int length = GetWindowTextLength(hWnd);
        if (length <= 0) return false;
        StringBuilder title = new StringBuilder(length + 1);
        GetWindowText(hWnd, title, title.Capacity);
        return title.ToString().Contains(requiredTitle);
    }

    public static bool PostCloseMessage(long handle)
    {
        if (!IsNativeWindowValid(handle)) return false;
        return PostMessage(new IntPtr(handle), WM_CLOSE, IntPtr.Zero, IntPtr.Zero);
    }

    public static string[] GetVisibleWindows(int targetProcessId)
    {
        List<string> windows = new List<string>();
        EnumWindows(delegate(IntPtr hWnd, IntPtr lParam)
        {
            if (hWnd == IntPtr.Zero) return true;
            uint ownerPid;
            GetWindowThreadProcessId(hWnd, out ownerPid);
            if (ownerPid != (uint)targetProcessId) return true;
            if (!IsWindowVisible(hWnd)) return true;
            int length = GetWindowTextLength(hWnd);
            if (length <= 0) return true;
            StringBuilder title = new StringBuilder(length + 1);
            GetWindowText(hWnd, title, title.Capacity);
            IntPtr result;
            bool responding = SendMessageTimeout(hWnd, 0, IntPtr.Zero, IntPtr.Zero, 2, 2000, out result) != IntPtr.Zero;
            windows.Add((responding ? "1" : "0") + "|" + hWnd.ToInt64() + "|" + title.ToString());
            return true;
        }, IntPtr.Zero);
        return windows.ToArray();
    }
}
'@
}

Write-Step "Validate inputs and sidecar checksum"
$ArchivePath = (Resolve-Path -LiteralPath $ArchivePath).Path
Assert-Condition (Test-Path -LiteralPath $ArchivePath -PathType Leaf) "desktop archive exists: $ArchivePath"
if ([string]::IsNullOrWhiteSpace($Sha256Path)) { $Sha256Path = "$ArchivePath.sha256" }
$Sha256Path = (Resolve-Path -LiteralPath $Sha256Path).Path
Assert-Condition (Test-Path -LiteralPath $Sha256Path -PathType Leaf) "sidecar checksum file exists: $Sha256Path"

$sidecarText = (Get-Content -LiteralPath $Sha256Path -Raw).Trim()
$sidecarMatch = [regex]::Match($sidecarText, '^([0-9a-fA-F]{64})\s+([^\s]+)$')
Assert-Condition $sidecarMatch.Success "sidecar checksum has expected '<sha256>  <filename>' format"
$expectedHash = $sidecarMatch.Groups[1].Value.ToLowerInvariant()
$sidecarFile = $sidecarMatch.Groups[2].Value
$archiveName = Split-Path -Leaf $ArchivePath
Assert-Condition ($sidecarFile -eq $archiveName) "sidecar filename matches archive ($archiveName)"
$actualHash = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
Assert-Condition ($actualHash -eq $expectedHash) "desktop archive SHA-256 matches sidecar checksum ($actualHash)"

$existing = @(Get-Process -Name "hermex-desktop" -ErrorAction SilentlyContinue)
Assert-Condition ($existing.Count -eq 0) "no pre-existing hermex-desktop process is running"

$tempBase = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$sandboxRoot = Join-Path $tempBase ("hermex-desktop-smoke-" + [guid]::NewGuid().ToString("N"))
$extractDir = Join-Path $sandboxRoot "extract"
$sandboxHermexHome = Join-Path $sandboxRoot "hermex-home"
$decoyHermesHome = Join-Path $sandboxRoot "hermes-decoy"
$decoySentinel = Join-Path $decoyHermesHome "decoy-sentinel.txt"
$script:LaunchedProcess = $null
$originalEnv = @{}
foreach ($name in @("HERMEX_HOME", "HERMES_HOME")) {
    $originalEnv[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}

try {
    New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
    Write-Step "Extract packaged archive"
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $extractDir -Force

    $exeCandidates = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter "hermex-desktop.exe")
    Assert-Condition ($exeCandidates.Count -eq 1) "archive contains exactly one hermex-desktop.exe"
    $exePath = (Resolve-Path -LiteralPath $exeCandidates[0].FullName).Path
    $extractPrefix = (Resolve-Path -LiteralPath $extractDir).Path.TrimEnd('\') + '\'
    Assert-Condition ($exePath.StartsWith($extractPrefix, [System.StringComparison]::OrdinalIgnoreCase)) "exact extracted executable path is inside the temp extraction directory: $exePath"
    Assert-Condition (Test-Path -LiteralPath $exePath -PathType Leaf) "extracted executable exists"

    New-Item -ItemType Directory -Force -Path $sandboxHermexHome | Out-Null
    New-Item -ItemType Directory -Force -Path $decoyHermesHome | Out-Null
    Set-Content -LiteralPath $decoySentinel -Value "hermes-decoy-untouched" -Encoding ASCII
    $decoySnapshotBefore = Get-DirectorySnapshot $decoyHermesHome

    Write-Step "Launch exact extracted executable with isolated profiles"
    $env:HERMEX_HOME = $sandboxHermexHome
    $env:HERMES_HOME = $decoyHermesHome
    Write-Host "Launching: $exePath"
    Write-Host "HERMEX_HOME=$env:HERMEX_HOME"
    Write-Host "HERMES_HOME=$env:HERMES_HOME (decoy, must stay unchanged)"
    $launchUtc = (Get-Date).ToUniversalTime()
    $script:LaunchedProcess = Start-Process -FilePath $exePath -WorkingDirectory (Split-Path -Parent $exePath) -PassThru
    $rootProcessId = [int]$script:LaunchedProcess.Id

    Write-Step "Wait for responding Hermex main window and WebView2 descendant"
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    $matchedWindow = $null
    $matchedWebView = $null
    while ((Get-Date) -lt $deadline) {
        $script:LaunchedProcess.Refresh()
        if ($script:LaunchedProcess.HasExited) {
            throw "FAIL: hermex-desktop.exe exited before showing its main window (exit code $($script:LaunchedProcess.ExitCode))"
        }

        if (-not $matchedWindow) {
            $mainWindowHandle = [long]$script:LaunchedProcess.MainWindowHandle
            $mainWindowTitle = [string]$script:LaunchedProcess.MainWindowTitle
            if ($mainWindowHandle -ne 0 -and $mainWindowTitle.Contains("Hermex") -and $script:LaunchedProcess.Responding) {
                $windows = @([HermexDesktopSmokeNative]::GetVisibleWindows($rootProcessId))
                foreach ($window in $windows) {
                    $parts = $window.Split('|', 3)
                    if ($parts.Count -ne 3) { continue }
                    $responding = $parts[0] -eq '1'
                    $handle = [long]$parts[1]
                    $title = $parts[2]
                    if ($handle -eq $mainWindowHandle -and $responding -and $title.Contains("Hermex")) {
                        $matchedWindow = [pscustomobject]@{ Handle = $handle; Title = $title; Responding = $responding }
                        break
                    }
                }
            }
        }

        if (-not $matchedWebView) {
            foreach ($proc in @(Get-DescendantProcesses $rootProcessId)) {
                if ([string]$proc.Name -ieq 'msedgewebview2.exe') {
                    $created = $null
                    if ($proc.CreationDate) {
                        $created = ([datetime]$proc.CreationDate).ToUniversalTime()
                    }
                    if ($null -ne $created -and $created -ge $launchUtc) {
                        $matchedWebView = [pscustomobject]@{ ProcessId = [int]$proc.ProcessId; ParentProcessId = [int]$proc.ParentProcessId; Name = [string]$proc.Name; CreatedUtc = $created }
                        break
                    }
                }
            }
        }

        if ($matchedWindow -and $matchedWebView) { break }
        Start-Sleep -Milliseconds 500
    }

    $script:LaunchedProcess.Refresh()
    $matchedTitle = if ($matchedWindow) { [string]$matchedWindow.Title } else { "<none>" }
    $matchedWebViewPid = if ($matchedWebView) { [string]$matchedWebView.ProcessId } else { "<none>" }
    $mainWindowHandle = [long]$script:LaunchedProcess.MainWindowHandle
    $mainWindowTitle = [string]$script:LaunchedProcess.MainWindowTitle
    Assert-Condition ($null -ne $matchedWindow -and $matchedWindow.Handle -ne 0) "nonzero visible top-level main window found"
    Assert-Condition ($mainWindowHandle -ne 0) "process MainWindowHandle is nonzero"
    Assert-Condition ($null -ne $matchedWindow -and $matchedWindow.Responding) "main window responds to WM_NULL"
    Assert-Condition ($mainWindowTitle.Contains("Hermex") -and $matchedTitle.Contains("Hermex")) "main window title contains 'Hermex' (MainWindowTitle: '$mainWindowTitle', matched: '$matchedTitle')"
    Assert-Condition ($script:LaunchedProcess.Responding) "hermex-desktop.exe process is responding"
    Assert-Condition ($null -ne $matchedWebView) "msedgewebview2.exe descendant launched after app start (pid $matchedWebViewPid)"

    Write-Step "Close intended main window and verify clean exit"
    $intendedWindowHandle = [long]$matchedWindow.Handle
    Assert-Condition ([HermexDesktopSmokeNative]::IsIntendedWindow($intendedWindowHandle, $rootProcessId, "Hermex")) "exact main window handle $intendedWindowHandle still belongs to the launched process and displays 'Hermex' before close"
    $closePosted = [HermexDesktopSmokeNative]::PostCloseMessage($intendedWindowHandle)
    Assert-Condition $closePosted "WM_CLOSE posted to exact main window handle $intendedWindowHandle"
    $windowClosed = $false
    $closeDeadline = (Get-Date).AddSeconds($CloseTimeoutSeconds)
    while ((Get-Date) -lt $closeDeadline) {
        if (-not [HermexDesktopSmokeNative]::IsNativeWindowValid($intendedWindowHandle)) { $windowClosed = $true }
        $script:LaunchedProcess.Refresh()
        if ($script:LaunchedProcess.HasExited) { break }
        Start-Sleep -Milliseconds 200
    }
    if (-not [HermexDesktopSmokeNative]::IsNativeWindowValid($intendedWindowHandle)) { $windowClosed = $true }
    $script:LaunchedProcess.Refresh()
    $cleanExitObserved = [bool]$script:LaunchedProcess.HasExited
    $cleanExitCode = if ($cleanExitObserved) { [int]$script:LaunchedProcess.ExitCode } else { $null }
    Assert-Condition $windowClosed "intended main window handle $intendedWindowHandle was destroyed after WM_CLOSE"
    Assert-Condition $cleanExitObserved "launched hermex-desktop.exe exited after window close without forced cleanup"
    Assert-Condition ($cleanExitCode -eq 0) "hermex-desktop.exe exited successfully (exit code $cleanExitCode)"
    $remaining = @(Get-Process -Id $rootProcessId -ErrorAction SilentlyContinue)
    Assert-Condition ($remaining.Count -eq 0) "launched process is no longer running"
    Start-Sleep -Milliseconds 500

    Write-Step "Verify decoy HERMES_HOME unchanged"
    $decoySnapshotAfter = Get-DirectorySnapshot $decoyHermesHome
    Assert-Condition (Test-Path -LiteralPath $decoySentinel -PathType Leaf) "decoy HERMES_HOME sentinel still exists"
    Assert-Condition ($decoySnapshotAfter -eq $decoySnapshotBefore) "decoy HERMES_HOME tree is unchanged"

    Write-Host ""
    Write-Host "PASS: packaged Hermex Desktop launch smoke complete (process launch, window, WebView2, profile isolation only; DOM/chat not tested)"
}
finally {
    if ($script:LaunchedProcess) {
        try {
            $script:LaunchedProcess.Refresh()
            if (-not $script:LaunchedProcess.HasExited) {
                Stop-ProcessTree ([int]$script:LaunchedProcess.Id)
            }
        } catch {}
    }
    foreach ($name in @("HERMEX_HOME", "HERMES_HOME")) {
        if ($null -eq $originalEnv[$name]) {
            Remove-Item -Path "Env:$name" -ErrorAction SilentlyContinue
        } else {
            Set-Item -Path "Env:$name" -Value $originalEnv[$name]
        }
    }
    if (Test-Path -LiteralPath $sandboxRoot) {
        try { Remove-Item -LiteralPath $sandboxRoot -Recurse -Force -ErrorAction SilentlyContinue } catch {}
    }
}
