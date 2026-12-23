<#
.SYNOPSIS
Packaged Hermex Desktop Windows chat/restart acceptance test.
.DESCRIPTION
Checksum-verifies and extracts hermex-desktop-windows.zip in a disposable sandbox, then runs
windows-desktop-chat.mjs to drive the real WebView2 renderer against a loopback SSE fixture.
It requires streaming deltas before the provider tail, final reply text, app restart, and
restored persisted reply without a second provider request. Hosted Windows runner only.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$ArchivePath,
    [string]$Sha256Path = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This desktop chat test may only run on a GitHub-hosted Windows runner.'
}

function Get-DirectorySnapshot([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '<missing>' }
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

$ArchivePath = (Resolve-Path -LiteralPath $ArchivePath).Path
if ([string]::IsNullOrWhiteSpace($Sha256Path)) { $Sha256Path = "$ArchivePath.sha256" }
$Sha256Path = (Resolve-Path -LiteralPath $Sha256Path).Path
$sidecarText = (Get-Content -LiteralPath $Sha256Path -Raw).Trim()
$sidecarMatch = [regex]::Match($sidecarText, '^([0-9a-fA-F]{64})\s+([^\s]+)$')
if (-not $sidecarMatch.Success) { throw "FAIL: sidecar checksum format: $Sha256Path" }
$expectedHash = $sidecarMatch.Groups[1].Value.ToLowerInvariant()
if ($sidecarMatch.Groups[2].Value -ne (Split-Path -Leaf $ArchivePath)) {
    throw "FAIL: sidecar filename does not match archive $ArchivePath"
}
$actualHash = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actualHash -ne $expectedHash) { throw "FAIL: desktop archive SHA-256 mismatch: $actualHash" }
Write-Host "PASS: desktop archive SHA-256 matches sidecar ($actualHash)"

$existing = @(Get-Process -Name "hermex-desktop" -ErrorAction SilentlyContinue)
if ($existing.Count -ne 0) { throw "FAIL: pre-existing hermex-desktop process is running" }

$tempBase = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$sandboxRoot = Join-Path $tempBase ("hermex-desktop-chat-" + [guid]::NewGuid().ToString("N"))
$extractDir = Join-Path $sandboxRoot "extract"
$profileDir = Join-Path $sandboxRoot "hermex-home"
$decoyDir = Join-Path $sandboxRoot "hermes-decoy"
try {
    New-Item -ItemType Directory -Force -Path $extractDir, $profileDir, $decoyDir | Out-Null
    $decoySentinel = Join-Path $decoyDir "decoy-sentinel.txt"
    Set-Content -LiteralPath $decoySentinel -Value "hermes-decoy-untouched" -Encoding ASCII
    $decoySnapshotBefore = Get-DirectorySnapshot $decoyDir
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $extractDir -Force
    $exeCandidates = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter "hermex-desktop.exe")
    if ($exeCandidates.Count -ne 1) { throw "FAIL: expected one hermex-desktop.exe in archive, found $($exeCandidates.Count)" }
    $exePath = (Resolve-Path -LiteralPath $exeCandidates[0].FullName).Path
    $extractPrefix = (Resolve-Path -LiteralPath $extractDir).Path.TrimEnd('\') + '\'
    if (-not $exePath.StartsWith($extractPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "FAIL: extracted executable path escapes temp extraction directory: $exePath"
    }
    $nodeScript = Join-Path $PSScriptRoot "windows-desktop-chat.mjs"
    if (-not (Test-Path -LiteralPath $nodeScript -PathType Leaf)) { throw "FAIL: missing $nodeScript" }
    $node = Get-Command node -ErrorAction Stop
    Write-Host "Launching packaged desktop chat test: $exePath"
    & $node.Source $nodeScript $exePath $profileDir $decoyDir
    if ($LASTEXITCODE -ne 0) { throw "FAIL: packaged desktop chat test exited $LASTEXITCODE" }
    $decoySnapshotAfter = Get-DirectorySnapshot $decoyDir
    if (-not (Test-Path -LiteralPath $decoySentinel -PathType Leaf)) { throw "FAIL: decoy HERMES_HOME sentinel was removed" }
    if ($decoySnapshotAfter -ne $decoySnapshotBefore) { throw "FAIL: decoy HERMES_HOME tree changed" }
    Write-Host "PASS: decoy HERMES_HOME tree is unchanged"
    Write-Host "PASS: packaged desktop chat/restart test completed"
}
finally {
    if (Test-Path -LiteralPath $sandboxRoot) {
        try { Remove-Item -LiteralPath $sandboxRoot -Recurse -Force -ErrorAction SilentlyContinue } catch {}
    }
}
