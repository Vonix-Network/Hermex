<#
.SYNOPSIS
Packaged Hermex Desktop Windows chat/restart acceptance test.
.DESCRIPTION
Runs windows-desktop-chat.mjs to drive the real WebView2 renderer against a loopback SSE
fixture. With -ExePath it uses a prebuilt CDP-enabled test executable (no registry override
or zip extraction). With -ArchivePath it checksum-verifies and extracts
hermex-desktop-windows.zip in a disposable sandbox and applies the per-app WebView2 registry
argument. It requires streaming deltas before the provider tail, final reply text, app
restart, and restored persisted reply without a second provider request. Hosted Windows
runner only.
#>
[CmdletBinding()]
param(
    [string]$ArchivePath = "",
    [string]$Sha256Path = "",
    [string]$ExePath = "",
    [ValidateRange(1, 65535)][int]$CdpPort = 9223
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This desktop chat test may only run on a GitHub-hosted Windows runner.'
}

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    if ([string]::IsNullOrWhiteSpace($ArchivePath)) {
        throw 'FAIL: either -ExePath or -ArchivePath is required.'
    }
    $exeMode = $false
} else {
    if (-not [string]::IsNullOrWhiteSpace($ArchivePath)) {
        throw 'FAIL: -ExePath and -ArchivePath are mutually exclusive.'
    }
    $exeMode = $true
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

if ($exeMode) {
    $exePath = (Resolve-Path -LiteralPath $ExePath).Path
    if (-not (Test-Path -LiteralPath $exePath -PathType Leaf)) { throw "FAIL: missing executable: $exePath" }
    if ((Split-Path -Leaf $exePath) -ine "hermex-desktop.exe") { throw "FAIL: expected hermex-desktop.exe, got: $exePath" }
    if (-not [string]::IsNullOrWhiteSpace($Sha256Path)) { throw 'FAIL: -Sha256Path only applies with -ArchivePath.' }
    Write-Host "PASS: using prebuilt CDP test executable ($exePath)"
} else {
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
}

$existing = @(Get-Process -Name "hermex-desktop" -ErrorAction SilentlyContinue)
if ($existing.Count -ne 0) { throw "FAIL: pre-existing hermex-desktop process is running" }

$regPath = "HKCU:\Software\Policies\Microsoft\Edge\WebView2\AdditionalBrowserArguments"
$regName = "hermex-desktop.exe"
$hadKey = $false
$hadValue = $false
$previousValue = $null
if (-not $exeMode) {
    $hadKey = Test-Path -LiteralPath $regPath
    if ($hadKey) {
        $previous = Get-ItemProperty -LiteralPath $regPath -Name $regName -ErrorAction SilentlyContinue
        if ($null -ne $previous) {
            $previousValue = $previous.$regName
            $hadValue = $true
        }
    }
}
$previousCdpEnv = [Environment]::GetEnvironmentVariable("HERMEX_CDP_PORT", "Process")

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
    # In -ExePath mode the test executable already has additionalBrowserArgs baked into its
    # Tauri window config, so no registry override or archive extraction is needed.
    if (-not $exeMode) {
        Expand-Archive -LiteralPath $ArchivePath -DestinationPath $extractDir -Force
        $exeCandidates = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter "hermex-desktop.exe")
        if ($exeCandidates.Count -ne 1) { throw "FAIL: expected one hermex-desktop.exe in archive, found $($exeCandidates.Count)" }
        $exePath = (Resolve-Path -LiteralPath $exeCandidates[0].FullName).Path
        $extractPrefix = (Resolve-Path -LiteralPath $extractDir).Path.TrimEnd('\') + '\'
        if (-not $exePath.StartsWith($extractPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "FAIL: extracted executable path escapes temp extraction directory: $exePath"
        }
        New-Item -Path $regPath -Force | Out-Null
        Set-ItemProperty -LiteralPath $regPath -Name $regName -Value "--remote-debugging-port=$CdpPort --remote-allow-origins=* --disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection"
    }
    $nodeScript = Join-Path $PSScriptRoot "windows-desktop-chat.mjs"
    if (-not (Test-Path -LiteralPath $nodeScript -PathType Leaf)) { throw "FAIL: missing $nodeScript" }
    $node = Get-Command node -ErrorAction Stop
    $env:HERMEX_CDP_PORT = "$CdpPort"
    Write-Host "Launching packaged desktop chat test: $exePath (loopback CDP port $CdpPort)"
    & $node.Source $nodeScript $exePath $profileDir $decoyDir
    if ($LASTEXITCODE -ne 0) { throw "FAIL: packaged desktop chat test exited $LASTEXITCODE" }
    $decoySnapshotAfter = Get-DirectorySnapshot $decoyDir
    if (-not (Test-Path -LiteralPath $decoySentinel -PathType Leaf)) { throw "FAIL: decoy HERMES_HOME sentinel was removed" }
    if ($decoySnapshotAfter -ne $decoySnapshotBefore) { throw "FAIL: decoy HERMES_HOME tree changed" }
    Write-Host "PASS: decoy HERMES_HOME tree is unchanged"
    Write-Host "PASS: packaged desktop chat/restart test completed"
}
finally {
    if (-not $exeMode) {
        if ($hadValue) {
            Set-ItemProperty -LiteralPath $regPath -Name $regName -Value $previousValue -ErrorAction SilentlyContinue
        } else {
            Remove-ItemProperty -LiteralPath $regPath -Name $regName -ErrorAction SilentlyContinue
            if (-not $hadKey -and (Test-Path -LiteralPath $regPath)) {
                $remaining = @(Get-Item -LiteralPath $regPath).Property
                if ($remaining.Count -eq 0) { Remove-Item -LiteralPath $regPath -Force -ErrorAction SilentlyContinue }
            }
        }
    }
    if ($null -eq $previousCdpEnv) {
        Remove-Item Env:HERMEX_CDP_PORT -ErrorAction SilentlyContinue
    } else {
        Set-Item Env:HERMEX_CDP_PORT -Value $previousCdpEnv -ErrorAction SilentlyContinue
    }
    if (Test-Path -LiteralPath $sandboxRoot) {
        try { Remove-Item -LiteralPath $sandboxRoot -Recurse -Force -ErrorAction SilentlyContinue } catch {}
    }
}
