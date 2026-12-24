<#
.SYNOPSIS
Disposable Windows install/uninstall E2E smoke for the Hermex release kit.

.DESCRIPTION
Runs the actual packaging/windows/install.ps1 and installed uninstall.ps1 from a
locally built hermex-windows-x64.zip on a disposable windows-latest runner.

The harness isolates USERPROFILE/HOME/LOCALAPPDATA/APPDATA and the profile/PATH
values it writes. Shell known folders (Start Menu/Startup) resolve under the
isolated profile/APPDATA and their sandbox directories are created before the
installer runs. The HKCU user PATH registry value cannot be redirected by
environment variables, so the harness refuses pre-existing Hermex artifacts on
the host, snapshots the user PATH, and restores/removes runner-scoped artifacts
in a finally block.

Covered:
  * archive extraction and actual install.ps1 (default discovery + explicit flags)
  * installed CLI: --version, --help, status (profile home is .hermex)
  * deterministic same-candidate reinstall (.prev backup)
  * cross-version upgrade from the pinned v1.0.8-p9-rs release archive: archive
    checksum verification, previous identity/version check, nonsecret profile
    fixture state seeded before upgrade, proven binary/version transition and
    preserved state/dummy Hermes, then uninstall of the upgraded install
  * uninstall without -Purge preserves .hermex; uninstall -Purge removes .hermex
  * dummy normal-Hermes install dir, .hermes profile, PATH entry and Start Menu
    folder are never touched
  * default install creates no autostart Scheduled Task or Startup shortcut

.PARAMETER ArchivePath
Path to the locally built hermex-windows-x64.zip.

.PARAMETER PreviousArchivePath
Path to the pinned previous Hermex release hermex-windows-x64.zip
(v1.0.8-p9-rs by default) used for the cross-version upgrade.

.PARAMETER PreviousArchiveSha256
Pinned SHA-256 hex digest for PreviousArchivePath. The harness re-verifies the
archive against it before extracting or running anything.

.PARAMETER PreviousReleaseTag
Pinned previous release tag. Must be v1.0.8-p9-rs.

.PARAMETER PreviousExpectedVersion
Version string expected from the previously installed hermex.exe --version.
Defaults to the base 1.0.8 version carried by v1.0.8-p9-rs.

.PARAMETER ExpectedVersion
Version string expected in `hermex.exe --version`. Defaults to packaging/VERSION.

.PARAMETER DesktopFixture
Marks the staged hermex-desktop.exe as a CI copy/removal fixture. The desktop
shell is not launched either way.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$ArchivePath,
    [Parameter(Mandatory = $true)][string]$PreviousArchivePath,
    [Parameter(Mandatory = $true)][string]$PreviousArchiveSha256,
    [string]$PreviousReleaseTag = "v1.0.8-p9-rs",
    [string]$PreviousExpectedVersion = "1.0.8",
    [string]$ExpectedVersion = "",
    [switch]$DesktopFixture
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'This installer smoke may only run on a GitHub-hosted Windows runner.'
}

$script:Failures = 0
$script:HadScheduledTask = $false
$script:ExitCode = 0

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "=== $Message ==="
}

function Assert-Condition([bool]$Condition, [string]$Message) {
    if (-not $Condition) {
        throw "ASSERT FAILED: $Message"
    }
    Write-Host "PASS: $Message"
}

function Normalize-WindowsPath([string]$Value) {
    if ([string]::IsNullOrWhiteSpace($Value)) { return "" }
    try {
        return [System.IO.Path]::GetFullPath($Value).TrimEnd('\').ToLowerInvariant()
    } catch {
        return $Value.Trim().TrimEnd('\').ToLowerInvariant()
    }
}

function Get-TreeSnapshot([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return "<missing>" }
    $root = (Resolve-Path -LiteralPath $Path).Path
    $lines = New-Object System.Collections.Generic.List[string]
    $items = Get-ChildItem -LiteralPath $root -Recurse -Force | Sort-Object FullName
    foreach ($item in $items) {
        $relative = $item.FullName.Substring($root.Length).TrimStart('\', '/')
        if ($item.PSIsContainer) {
            $lines.Add("D|$relative")
        } else {
            $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash
            $lines.Add("F|$relative|$hash")
        }
    }
    return ($lines -join "`n")
}

function Get-UserPathSnapshot {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
    if ($null -eq $key) {
        return [pscustomobject]@{ Exists = $false; Raw = $null; Kind = $null }
    }
    try {
        $names = $key.GetValueNames()
        if ($names -contains "Path") {
            $raw = [string]$key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $kind = $key.GetValueKind("Path")
            return [pscustomobject]@{ Exists = $true; Raw = $raw; Kind = $kind }
        }
        return [pscustomobject]@{ Exists = $false; Raw = $null; Kind = $null }
    } finally {
        $key.Close()
    }
}

function Get-UserPathRaw {
    $snapshot = Get-UserPathSnapshot
    if ($snapshot.Exists) { return $snapshot.Raw }
    return ""
}

function Set-UserPathRaw([string]$Raw) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try {
        $key.SetValue("Path", $Raw, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    } finally {
        $key.Close()
    }
}

function Restore-UserPathSnapshot($Snapshot) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
    if ($null -eq $key) { return }
    try {
        if ($Snapshot.Exists) {
            $key.SetValue("Path", $Snapshot.Raw, $Snapshot.Kind)
        } else {
            $key.DeleteValue("Path", $false)
        }
    } finally {
        $key.Close()
    }
}

function Get-PathEntries([string]$Raw) {
    if ([string]::IsNullOrWhiteSpace($Raw)) { return @() }
    return @($Raw -split ';' | Where-Object { $_ -ne "" })
}

function Get-PathEntryCount([string[]]$Entries, [string]$Target) {
    $normalizedTarget = Normalize-WindowsPath $Target
    $count = 0
    foreach ($entry in $Entries) {
        if ((Normalize-WindowsPath $entry) -eq $normalizedTarget) { $count++ }
    }
    return $count
}

function Set-ProcessEnvironment([string]$Name, $Value) {
    if ($null -eq $Value) {
        [Environment]::SetEnvironmentVariable($Name, $null, "Process")
    } else {
        [Environment]::SetEnvironmentVariable($Name, [string]$Value, "Process")
    }
}

function Invoke-CapturedProcess {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$Arguments = @(),
        [string]$WorkingDirectory = "",
        [AllowEmptyString()][string]$StandardInput = $null
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = ($Arguments -join " ")
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    if ($null -ne $StandardInput) {
        $psi.RedirectStandardInput = $true
        $psi.StandardInputEncoding = (New-Object System.Text.UTF8Encoding($false))
    }
    $psi.CreateNoWindow = $true
    if (-not [string]::IsNullOrWhiteSpace($WorkingDirectory)) {
        $psi.WorkingDirectory = $WorkingDirectory
    }
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $psi
    try {
        [void]$process.Start()
        if ($null -ne $StandardInput) {
            $process.StandardInput.Write($StandardInput)
            $process.StandardInput.Close()
        }
        $stdout = $process.StandardOutput.ReadToEnd()
        $stderr = $process.StandardError.ReadToEnd()
        $process.WaitForExit()
        return [pscustomobject]@{
            ExitCode = $process.ExitCode
            Stdout = $stdout
            Stderr = $stderr
        }
    } finally {
        $process.Dispose()
    }
}

function Invoke-ScriptInSandbox {
    param(
        [Parameter(Mandatory = $true)][string]$ScriptPath,
        [string[]]$Arguments = @(),
        [Parameter(Mandatory = $true)][string]$WorkingDirectory
    )
    $hostExe = $script:ScriptHost
    Push-Location -LiteralPath $WorkingDirectory
    try {
        & $hostExe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ScriptPath @Arguments
        $code = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    if ($code -ne 0) {
        throw "PowerShell script failed with exit code ${code}: $ScriptPath $($Arguments -join ' ')"
    }
}

function Assert-FileHash([string]$Path, [string]$ExpectedHash, [string]$Message) {
    Assert-Condition (Test-Path -LiteralPath $Path -PathType Leaf) "$Message — file exists ($Path)"
    $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    Assert-Condition ($actual -eq $ExpectedHash) "$Message — SHA-256 matches"
}

function Test-ScheduledTaskExists([string]$Name) {
    if (-not (Get-Command Get-ScheduledTask -ErrorAction SilentlyContinue)) { return $false }
    $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    return ($null -ne $task)
}

$RepoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot "..\..")).Path
if ([string]::IsNullOrWhiteSpace($ExpectedVersion)) {
    $ExpectedVersion = (Get-Content -LiteralPath (Join-Path $RepoRoot "packaging\VERSION") -Raw).Trim()
}
$ArchivePath = (Resolve-Path -LiteralPath $ArchivePath).Path
Assert-Condition (Test-Path -LiteralPath $ArchivePath -PathType Leaf) "release archive exists: $ArchivePath"
$PinnedPreviousReleaseTag = "v1.0.8-p9-rs"
$PinnedPreviousArchiveSha256 = "dcfb5e34164aee1448a8a0ba3423980f558a89dc4af1e3659cfdfdf66706de2b"
$PreviousArchivePath = (Resolve-Path -LiteralPath $PreviousArchivePath).Path
Assert-Condition (Test-Path -LiteralPath $PreviousArchivePath -PathType Leaf) "previous release archive exists: $PreviousArchivePath"
$PreviousArchiveSha256 = $PreviousArchiveSha256.Trim().ToLowerInvariant()
Assert-Condition ($PreviousArchiveSha256 -match '^[0-9a-f]{64}$') "previous release checksum is a SHA-256 hex digest"
Assert-Condition ($PreviousReleaseTag -eq $PinnedPreviousReleaseTag) "previous release pin is $PinnedPreviousReleaseTag (got '$PreviousReleaseTag')"
Assert-Condition ($PreviousArchiveSha256 -eq $PinnedPreviousArchiveSha256) "previous release checksum argument matches pinned $PinnedPreviousReleaseTag digest"
$previousArchiveActual = (Get-FileHash -LiteralPath $PreviousArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
Assert-Condition ($previousArchiveActual -eq $PinnedPreviousArchiveSha256) "previous release archive SHA-256 matches pinned checksum ($PinnedPreviousArchiveSha256)"

$PowerShellCommand = Get-Command powershell.exe -ErrorAction SilentlyContinue
if ($PowerShellCommand) {
    $script:ScriptHost = $PowerShellCommand.Source
} else {
    $script:ScriptHost = Join-Path $PSHOME "pwsh.exe"
}
if (-not (Test-Path -LiteralPath $script:ScriptHost -PathType Leaf)) {
    throw "No PowerShell host executable found for running installer scripts"
}

$TempBase = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$SandboxRoot = Join-Path $TempBase ("hermex-install-smoke-" + [guid]::NewGuid().ToString("N"))
$SandboxHome = Join-Path $SandboxRoot "home"
$SandboxLocalAppData = Join-Path $SandboxHome "AppData\Local"
$SandboxAppData = Join-Path $SandboxHome "AppData\Roaming"
$HermexInstallDir = Join-Path $SandboxLocalAppData "Programs\Hermex"
$HermesInstallDir = Join-Path $SandboxLocalAppData "Programs\Hermes"
$HermexHomeDir = Join-Path $SandboxHome ".hermex"
$HermesHomeDir = Join-Path $SandboxHome ".hermes"
$SandboxProgramsDir = Join-Path $SandboxAppData "Microsoft\Windows\Start Menu\Programs"
$SandboxStartupDir = Join-Path $SandboxProgramsDir "Startup"
$SandboxStartMenuHermex = Join-Path $SandboxProgramsDir "Hermex"
$SandboxStartMenuHermes = Join-Path $SandboxProgramsDir "Hermes"
$SandboxStartupHermex = Join-Path $SandboxStartupDir "Hermex.lnk"
$SandboxStartupHermexTray = Join-Path $SandboxStartupDir "HermexTray.lnk"
$ExtractDir = Join-Path $SandboxRoot "kit"
$PreviousExtractDir = Join-Path $SandboxRoot "previous-kit"

$RealProgramsDir = [Environment]::GetFolderPath("Programs")
$RealStartupDir = [Environment]::GetFolderPath("Startup")
if ([string]::IsNullOrWhiteSpace($RealProgramsDir) -or [string]::IsNullOrWhiteSpace($RealStartupDir)) {
    throw "Could not resolve host shell known folders before simulating environment (Programs='$RealProgramsDir', Startup='$RealStartupDir')"
}
$RealStartMenuHermex = Join-Path $RealProgramsDir "Hermex"
$RealStartupHermex = Join-Path $RealStartupDir "Hermex.lnk"
$RealStartupHermexTray = Join-Path $RealStartupDir "HermexTray.lnk"

# Refuse to mutate a host that already has real Hermex artifacts. CI runners are clean;
# this keeps a mistaken local run from deleting a user's actual installation.
foreach ($path in @($RealStartMenuHermex, $RealStartupHermex, $RealStartupHermexTray)) {
    if (Test-Path -LiteralPath $path) {
        throw "Refusing to run: pre-existing Hermex artifact found on host: $path"
    }
}
$script:HadScheduledTask = Test-ScheduledTaskExists "HermexGateway"
if ($script:HadScheduledTask) {
    throw "Refusing to run: pre-existing Scheduled Task HermexGateway found on host"
}

$OriginalUserPath = Get-UserPathSnapshot
$EnvNames = @("USERPROFILE", "LOCALAPPDATA", "APPDATA", "HOME", "HERMEX_HOME", "HERMES_HOME")
$OriginalEnv = @{}
foreach ($name in $EnvNames) {
    $OriginalEnv[$name] = [Environment]::GetEnvironmentVariable($name, "Process")
}

Write-Host "Windows install smoke sandbox: $SandboxRoot"
Write-Host "Release archive: $ArchivePath"
Write-Host "Expected candidate version: $ExpectedVersion"
Write-Host "Previous release: $PreviousReleaseTag ($PreviousArchivePath)"
Write-Host "Previous release SHA-256: $PreviousArchiveSha256"
Write-Host "Expected previous version: $PreviousExpectedVersion"
if ($DesktopFixture) {
    Write-Host "Desktop artifact: CI-built hermex-desktop.exe fixture (install/copy/remove only; not launched)"
} else {
    Write-Host "Desktop artifact: hermex-desktop.exe (not launched)"
}

$script:StartMenuHermesSnapshotBefore = $null

try {
    Write-Step "Prepare isolated environment and dummy Hermes coexistence markers"
    foreach ($dir in @($SandboxHome, $SandboxLocalAppData, $SandboxAppData, $SandboxProgramsDir, $SandboxStartupDir, $HermesInstallDir, $HermesHomeDir)) {
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
    }

    $markerToken = "hermes-coexistence-marker-" + [guid]::NewGuid().ToString("N")
    $hermesInstallMarker = Join-Path $HermesInstallDir "HERMES-INSTALL-MARKER.txt"
    $hermesHomeMarker = Join-Path $HermesHomeDir "dummy-hermes-marker.txt"
    $hermesHomeConfig = Join-Path $HermesHomeDir "config.yaml"
    Set-Content -LiteralPath $hermesInstallMarker -Value $markerToken -Encoding ASCII
    Set-Content -LiteralPath (Join-Path $HermesInstallDir "hermes.exe") -Value "dummy Hermes executable marker; never executed" -Encoding ASCII
    Set-Content -LiteralPath $hermesHomeMarker -Value $markerToken -Encoding ASCII
    Set-Content -LiteralPath $hermesHomeConfig -Value "sentinel: $markerToken`n" -Encoding ASCII

    if (-not (Test-Path -LiteralPath $SandboxStartMenuHermes)) {
        New-Item -ItemType Directory -Force -Path $SandboxStartMenuHermes | Out-Null
        Set-Content -LiteralPath (Join-Path $SandboxStartMenuHermes "hermes-dummy-marker.txt") -Value $markerToken -Encoding ASCII
    }
    $script:StartMenuHermesSnapshotBefore = Get-TreeSnapshot $SandboxStartMenuHermes
    $hermesInstallSnapshotBefore = Get-TreeSnapshot $HermesInstallDir
    $hermesHomeSnapshotBefore = Get-TreeSnapshot $HermesHomeDir

    # Isolate all environment-driven paths; seed the user PATH with only the dummy
    # Hermes bin directory so preservation/removal can be asserted unambiguously.
    Set-ProcessEnvironment "USERPROFILE" $SandboxHome
    Set-ProcessEnvironment "LOCALAPPDATA" $SandboxLocalAppData
    Set-ProcessEnvironment "APPDATA" $SandboxAppData
    Set-ProcessEnvironment "HOME" $SandboxHome
    Set-ProcessEnvironment "HERMEX_HOME" $null
    Set-ProcessEnvironment "HERMES_HOME" $HermesHomeDir
    Set-UserPathRaw $HermesInstallDir

    Write-Step "Extract locally built release archive and verify actual installer"
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $ExtractDir -Force
    $kitInstall = Join-Path $ExtractDir "install.ps1"
    $kitUninstall = Join-Path $ExtractDir "uninstall.ps1"
    $kitHermexExe = Join-Path $ExtractDir "hermex.exe"
    $kitDesktopExe = Join-Path $ExtractDir "hermex-desktop.exe"
    foreach ($required in @($kitInstall, $kitUninstall, $kitHermexExe, $kitDesktopExe)) {
        Assert-Condition (Test-Path -LiteralPath $required -PathType Leaf) "release kit contains $(Split-Path -Leaf $required)"
    }
    $repoInstallHash = (Get-FileHash -LiteralPath (Join-Path $RepoRoot "packaging\windows\install.ps1") -Algorithm SHA256).Hash
    $kitInstallHash = (Get-FileHash -LiteralPath $kitInstall -Algorithm SHA256).Hash
    Assert-Condition ($kitInstallHash -eq $repoInstallHash) "archive install.ps1 is the actual current packaging/windows/install.ps1"
    $kitHermexHash = (Get-FileHash -LiteralPath $kitHermexExe -Algorithm SHA256).Hash
    $kitDesktopHash = (Get-FileHash -LiteralPath $kitDesktopExe -Algorithm SHA256).Hash

    Write-Step "Default install from extracted release kit"
    Invoke-ScriptInSandbox -ScriptPath $kitInstall -WorkingDirectory $ExtractDir

    Assert-Condition (-not (Test-Path -LiteralPath "$HermexInstallDir\hermex.exe.prev")) "first install leaves no hermex.exe.prev"
    Assert-Condition (-not (Test-Path -LiteralPath "$HermexInstallDir\hermex-desktop.exe.prev")) "first install leaves no hermex-desktop.exe.prev"
    foreach ($name in @("hermex.exe", "hermex-desktop.exe", "hermex-tray.ps1", "start-hermex.cmd", "uninstall.ps1")) {
        Assert-Condition (Test-Path -LiteralPath (Join-Path $HermexInstallDir $name) -PathType Leaf) "installed $name"
    }
    $installedSkills = Join-Path $HermexInstallDir "skills"
    Assert-Condition (Test-Path -LiteralPath $installedSkills -PathType Container) "installed bundled skills directory"
    $installedSkillFiles = @(Get-ChildItem -LiteralPath $installedSkills -Recurse -Filter "SKILL.md" -File -ErrorAction SilentlyContinue)
    Assert-Condition ($installedSkillFiles.Count -gt 0) "installed bundled skills tree contains SKILL.md entries"

    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe") $kitHermexHash "installed hermex.exe matches built candidate"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex-desktop.exe") $kitDesktopHash "installed hermex-desktop.exe matches kit artifact"
    Assert-FileHash (Join-Path $HermexInstallDir "uninstall.ps1") ((Get-FileHash -LiteralPath $kitUninstall -Algorithm SHA256).Hash) "installed uninstall.ps1 matches kit"

    Assert-Condition (Test-Path -LiteralPath $HermexHomeDir -PathType Container) "installer created isolated .hermex profile directory"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "installer left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "installer left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "installer left dummy Hermes Start Menu folder unchanged"

    foreach ($shortcut in @("Hermex.lnk", "Hermex CLI.lnk", "Hermex Tray.lnk")) {
        Assert-Condition (Test-Path -LiteralPath (Join-Path $SandboxStartMenuHermex $shortcut) -PathType Leaf) "Start Menu shortcut created: $shortcut"
    }
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermex)) "default install did not create Startup Hermex.lnk"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermexTray)) "default install did not create Startup HermexTray.lnk"
    Assert-Condition (-not (Test-ScheduledTaskExists "HermexGateway")) "default install did not register HermexGateway Scheduled Task"

    $installedEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $installedEntries $HermesInstallDir) -eq 1) "installer preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-PathEntryCount $installedEntries $HermexInstallDir) -eq 1) "installer added Hermex install directory to user PATH exactly once"

    Write-Step "Run installed CLI with isolated profile (HERMES_HOME is a decoy)"
    $installedCli = Join-Path $HermexInstallDir "hermex.exe"

    $versionResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("--version") -WorkingDirectory $SandboxHome
    Assert-Condition ($versionResult.ExitCode -eq 0) "installed hermex.exe --version exits 0"
    Assert-Condition ($versionResult.Stdout -match [regex]::Escape("Hermex v$ExpectedVersion")) "installed hermex.exe --version reports Hermex v$ExpectedVersion"
    Assert-Condition ($versionResult.Stdout -notmatch "/home/vibegonex") "installed hermex.exe --version does not leak the build-host path"

    $helpResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("--help") -WorkingDirectory $SandboxHome
    Assert-Condition ($helpResult.ExitCode -eq 0) "installed hermex.exe --help exits 0"
    Assert-Condition ($helpResult.Stdout -match "(?i)usage:") "installed hermex.exe --help prints usage"

    $statusResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("status") -WorkingDirectory $SandboxHome
    Assert-Condition ($statusResult.ExitCode -eq 0) "installed hermex.exe status exits 0"
    $statusJson = $statusResult.Stdout | ConvertFrom-Json
    Assert-Condition ((Normalize-WindowsPath ([string]$statusJson.home)) -eq (Normalize-WindowsPath $HermexHomeDir)) "status reports isolated USERPROFILE\.hermex as profile home"
    Assert-Condition ((Normalize-WindowsPath ([string]$statusJson.config)) -eq (Normalize-WindowsPath (Join-Path $HermexHomeDir "config.yaml"))) "status reports config.yaml under .hermex"

    Write-Step "Installed CLI chat parity smoke (bare default + scripted REPL)"
    $bareResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("--provider", "mock") -WorkingDirectory $SandboxHome -StandardInput ""
    Assert-Condition ($bareResult.ExitCode -eq 1) "installed hermex.exe bare (non-TTY) routes to chat, exit 1"
    Assert-Condition ($bareResult.Stderr -match "chat requires -q/--query") "installed hermex.exe bare reports the chat non-interactive contract instead of a help line"
    $chatResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("chat", "--repl", "--provider", "mock") -WorkingDirectory $SandboxHome -StandardInput "/usage`n/exit`n"
    Assert-Condition ($chatResult.ExitCode -eq 0) "installed hermex.exe scripted chat REPL exits 0"
    Assert-Condition ($chatResult.Stdout -match "hermex> ") "installed hermex.exe scripted chat REPL prints the hermex> prompt"
    Assert-Condition ($chatResult.Stdout -match "Usage \(this session\)") "installed hermex.exe /usage answers in the REPL"

    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "installed CLI ignored HERMES_HOME and left dummy .hermes unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "installed CLI left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "installed CLI left dummy Hermes Start Menu folder unchanged"

    Write-Step "Deterministic reinstall of the same candidate (NOT an older-version upgrade)"
    $profileMarker = Join-Path $HermexHomeDir "smoke-user-marker.txt"
    $profileMarkerValue = "preserve-me-" + [guid]::NewGuid().ToString("N")
    Set-Content -LiteralPath $profileMarker -Value $profileMarkerValue -Encoding ASCII
    Invoke-ScriptInSandbox -ScriptPath $kitInstall -Arguments @("-Source", $kitHermexExe, "-DesktopSource", $kitDesktopExe) -WorkingDirectory $ExtractDir

    Assert-Condition (Test-Path -LiteralPath "$HermexInstallDir\hermex.exe.prev" -PathType Leaf) "reinstall kept hermex.exe.prev"
    Assert-Condition (Test-Path -LiteralPath "$HermexInstallDir\hermex-desktop.exe.prev" -PathType Leaf) "reinstall kept hermex-desktop.exe.prev"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe") $kitHermexHash "reinstalled hermex.exe matches current candidate"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe.prev") $kitHermexHash "hermex.exe.prev matches current candidate"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex-desktop.exe") $kitDesktopHash "reinstalled hermex-desktop.exe matches kit artifact"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex-desktop.exe.prev") $kitDesktopHash "hermex-desktop.exe.prev matches kit artifact"
    Assert-Condition ((Get-Content -LiteralPath $profileMarker -Raw).Trim() -eq $profileMarkerValue) "reinstall preserved existing .hermex user marker"
    $reinstalledEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $reinstalledEntries $HermesInstallDir) -eq 1) "reinstall preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-PathEntryCount $reinstalledEntries $HermexInstallDir) -eq 1) "reinstall did not duplicate Hermex PATH entry"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "reinstall left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "reinstall left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "reinstall left dummy Hermes Start Menu folder unchanged"

    Write-Step "Uninstall without -Purge preserves .hermex and dummy Hermes"
    $installedUninstall = Join-Path $HermexInstallDir "uninstall.ps1"
    Invoke-ScriptInSandbox -ScriptPath $installedUninstall -WorkingDirectory $SandboxRoot

    Assert-Condition (-not (Test-Path -LiteralPath $HermexInstallDir)) "uninstall removed install directory"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartMenuHermex)) "uninstall removed Start Menu Hermex folder"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermex)) "uninstall left no Startup Hermex.lnk"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermexTray)) "uninstall left no Startup HermexTray.lnk"
    Assert-Condition (-not (Test-ScheduledTaskExists "HermexGateway")) "uninstall left no HermexGateway Scheduled Task"
    $keptEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $keptEntries $HermexInstallDir) -eq 0) "uninstall removed Hermex directory from user PATH"
    Assert-Condition ((Get-PathEntryCount $keptEntries $HermesInstallDir) -eq 1) "uninstall preserved dummy Hermes PATH entry"
    Assert-Condition (Test-Path -LiteralPath $HermexHomeDir -PathType Container) "uninstall without -Purge preserved .hermex profile"
    Assert-Condition (Test-Path -LiteralPath $profileMarker -PathType Leaf) "uninstall without -Purge preserved user marker in .hermex"
    Assert-Condition ((Get-Content -LiteralPath $profileMarker -Raw).Trim() -eq $profileMarkerValue) "preserved .hermex marker content unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "keep-uninstall left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "keep-uninstall left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "keep-uninstall left dummy Hermes Start Menu folder unchanged"

    Write-Step "Reinstall current candidate, then uninstall with -Purge"
    Invoke-ScriptInSandbox -ScriptPath $kitInstall -Arguments @("-Source", $kitHermexExe, "-DesktopSource", $kitDesktopExe) -WorkingDirectory $ExtractDir
    Assert-Condition (Test-Path -LiteralPath $installedCli -PathType Leaf) "reinstall after keep-uninstall restored hermex.exe"
    Assert-Condition (Test-Path -LiteralPath $profileMarker -PathType Leaf) "reinstall preserved .hermex profile created before uninstall"
    $postReinstallStatus = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("status") -WorkingDirectory $SandboxHome
    Assert-Condition ($postReinstallStatus.ExitCode -eq 0) "reinstalled hermex.exe status exits 0 with preserved profile"
    $postReinstallEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $postReinstallEntries $HermexInstallDir) -eq 1) "reinstall re-added Hermex PATH entry exactly once"
    Assert-Condition (Test-Path -LiteralPath (Join-Path $HermexInstallDir "uninstall.ps1") -PathType Leaf) "reinstall restored installed uninstall.ps1"

    $installedUninstall = Join-Path $HermexInstallDir "uninstall.ps1"
    Invoke-ScriptInSandbox -ScriptPath $installedUninstall -Arguments @("-Purge") -WorkingDirectory $SandboxRoot

    Assert-Condition (-not (Test-Path -LiteralPath $HermexInstallDir)) "purge-uninstall removed install directory"
    Assert-Condition (-not (Test-Path -LiteralPath $HermexHomeDir)) "uninstall -Purge removed .hermex profile"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartMenuHermex)) "purge-uninstall removed Start Menu Hermex folder"
    $purgedEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $purgedEntries $HermexInstallDir) -eq 0) "purge-uninstall removed Hermex directory from user PATH"
    Assert-Condition ((Get-PathEntryCount $purgedEntries $HermesInstallDir) -eq 1) "purge-uninstall preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "purge-uninstall left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "purge-uninstall left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "purge-uninstall left dummy Hermes Start Menu folder unchanged"

    Write-Step "Install pinned previous release $PreviousReleaseTag and seed nonsecret fixture state"
    Assert-Condition (-not (Test-Path -LiteralPath $HermexInstallDir)) "cross-version phase starts with no Hermex install directory"
    Assert-Condition (-not (Test-Path -LiteralPath $HermexHomeDir)) "cross-version phase starts with no .hermex profile"
    Expand-Archive -LiteralPath $PreviousArchivePath -DestinationPath $PreviousExtractDir -Force
    $previousKitHermexExe = Join-Path $PreviousExtractDir "hermex.exe"
    Assert-Condition (Test-Path -LiteralPath $previousKitHermexExe -PathType Leaf) "previous release kit contains hermex.exe"
    $previousKitHermexHash = (Get-FileHash -LiteralPath $previousKitHermexExe -Algorithm SHA256).Hash
    Assert-Condition ($previousKitHermexHash -ne $kitHermexHash) "previous release hermex.exe SHA-256 differs from current candidate"

    # The pinned v1.0.8-p9-rs archive predates the bundled desktop executable and the
    # current installer's sandbox known-folder fallback, so stage its released binary
    # with the current kit installer (still exercising the real upgrade overwrite).
    Invoke-ScriptInSandbox -ScriptPath $kitInstall -Arguments @("-Source", $previousKitHermexExe, "-DesktopSource", $kitDesktopExe) -WorkingDirectory $ExtractDir

    Assert-Condition (-not (Test-Path -LiteralPath "$HermexInstallDir\hermex.exe.prev")) "previous release install leaves no hermex.exe.prev"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe") $previousKitHermexHash "pre-upgrade installed hermex.exe matches pinned previous release archive"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "previous release install left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "previous release install left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "previous release install left dummy Hermes Start Menu folder unchanged"

    $previousInstalledCli = Join-Path $HermexInstallDir "hermex.exe"
    $previousVersionResult = Invoke-CapturedProcess -FilePath $previousInstalledCli -Arguments @("--version") -WorkingDirectory $SandboxHome
    Assert-Condition ($previousVersionResult.ExitCode -eq 0) "previous release hermex.exe --version exits 0"
    Assert-Condition ($previousVersionResult.Stdout -match [regex]::Escape("Hermes Agent v$PreviousExpectedVersion")) "previous release hermex.exe --version reports Hermes Agent v$PreviousExpectedVersion"
    $previousStatusResult = Invoke-CapturedProcess -FilePath $previousInstalledCli -Arguments @("status") -WorkingDirectory $SandboxHome
    Assert-Condition ($previousStatusResult.ExitCode -eq 0) "previous release hermex.exe status exits 0"
    $previousStatusJson = $previousStatusResult.Stdout | ConvertFrom-Json
    Assert-Condition ((Normalize-WindowsPath ([string]$previousStatusJson.home)) -eq (Normalize-WindowsPath $HermexHomeDir)) "previous release status reports isolated .hermex profile home"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "previous release CLI left dummy .hermes profile unchanged"

    # Nonsecret user fixture state that must survive the upgrade and keep-uninstall.
    $upgradeMarker = Join-Path $HermexHomeDir "upgrade-state-marker.txt"
    $upgradeConfig = Join-Path $HermexHomeDir "config.yaml"
    $upgradeSession = Join-Path $HermexHomeDir "sessions\upgrade-fixture-state.txt"
    $upgradeSkillDir = Join-Path $HermexHomeDir "skills\upgrade-user-fixture"
    $upgradeSkill = Join-Path $upgradeSkillDir "SKILL.md"
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $upgradeSession), $upgradeSkillDir | Out-Null
    $upgradeMarkerValue = "upgrade-preserve-" + [guid]::NewGuid().ToString("N")
    $upgradeSessionValue = "nonsecret-session-fixture-" + [guid]::NewGuid().ToString("N")
    $upgradeSkillValue = "# Upgrade fixture skill`n`nNonsecret user-authored skill state; no credentials.`n"
    Set-Content -LiteralPath $upgradeMarker -Value $upgradeMarkerValue -Encoding ASCII
    Set-Content -LiteralPath $upgradeConfig -Value "_config_version: 59`n# Nonsecret upgrade fixture state; no credentials.`nmax_concurrent_sessions: 3`n" -Encoding ASCII
    Set-Content -LiteralPath $upgradeSession -Value $upgradeSessionValue -Encoding ASCII
    Set-Content -LiteralPath $upgradeSkill -Value $upgradeSkillValue -Encoding ASCII
    $upgradeConfigHash = (Get-FileHash -LiteralPath $upgradeConfig -Algorithm SHA256).Hash
    $upgradeSessionHash = (Get-FileHash -LiteralPath $upgradeSession -Algorithm SHA256).Hash
    $upgradeSkillHash = (Get-FileHash -LiteralPath $upgradeSkill -Algorithm SHA256).Hash

    Write-Step "Upgrade from $PreviousReleaseTag to current candidate with current kit install.ps1"
    Invoke-ScriptInSandbox -ScriptPath $kitInstall -Arguments @("-Source", $kitHermexExe, "-DesktopSource", $kitDesktopExe) -WorkingDirectory $ExtractDir

    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe") $kitHermexHash "upgraded hermex.exe matches current candidate identity"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex.exe.prev") $previousKitHermexHash "upgrade kept previous release hermex.exe as hermex.exe.prev"
    Assert-Condition ($kitHermexHash -ne $previousKitHermexHash) "upgrade switched installed hermex.exe identity from pinned previous release to current candidate"
    Write-Host "Identity transition: $PreviousReleaseTag hermex.exe $previousKitHermexHash -> current candidate $kitHermexHash (previous retained at hermex.exe.prev)"
    Assert-FileHash (Join-Path $HermexInstallDir "hermex-desktop.exe") $kitDesktopHash "upgraded hermex-desktop.exe matches kit artifact"
    Assert-FileHash (Join-Path $HermexInstallDir "uninstall.ps1") ((Get-FileHash -LiteralPath $kitUninstall -Algorithm SHA256).Hash) "upgrade installed current uninstall.ps1"
    foreach ($shortcut in @("Hermex.lnk", "Hermex CLI.lnk", "Hermex Tray.lnk")) {
        Assert-Condition (Test-Path -LiteralPath (Join-Path $SandboxStartMenuHermex $shortcut) -PathType Leaf) "upgrade kept Start Menu shortcut: $shortcut"
    }
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermex)) "upgrade created no Startup Hermex.lnk"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermexTray)) "upgrade created no Startup HermexTray.lnk"
    Assert-Condition (-not (Test-ScheduledTaskExists "HermexGateway")) "upgrade did not register HermexGateway Scheduled Task"
    $upgradedEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $upgradedEntries $HermesInstallDir) -eq 1) "upgrade preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-PathEntryCount $upgradedEntries $HermexInstallDir) -eq 1) "upgrade did not duplicate Hermex PATH entry"

    Assert-Condition (Test-Path -LiteralPath $upgradeMarker -PathType Leaf) "upgrade preserved .hermex marker file"
    Assert-Condition ((Get-Content -LiteralPath $upgradeMarker -Raw).Trim() -eq $upgradeMarkerValue) "upgrade preserved nonsecret marker content"
    Assert-FileHash $upgradeConfig $upgradeConfigHash "upgrade preserved nonsecret config.yaml fixture"
    Assert-FileHash $upgradeSession $upgradeSessionHash "upgrade preserved nonsecret session fixture"
    Assert-FileHash $upgradeSkill $upgradeSkillHash "upgrade preserved nonsecret user skill fixture"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "upgrade left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "upgrade left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "upgrade left dummy Hermes Start Menu folder unchanged"

    $upgradedCli = Join-Path $HermexInstallDir "hermex.exe"
    $upgradedVersionResult = Invoke-CapturedProcess -FilePath $upgradedCli -Arguments @("--version") -WorkingDirectory $SandboxHome
    Assert-Condition ($upgradedVersionResult.ExitCode -eq 0) "upgraded hermex.exe --version exits 0"
    Assert-Condition ($upgradedVersionResult.Stdout -match [regex]::Escape("Hermex v$ExpectedVersion")) "upgraded hermex.exe --version reports Hermex v$ExpectedVersion"
    if ($PreviousExpectedVersion -ne $ExpectedVersion) {
        Assert-Condition ($previousVersionResult.Stdout -ne $upgradedVersionResult.Stdout) "upgrade changed reported version from v$PreviousExpectedVersion to v$ExpectedVersion"
    } else {
        Assert-Condition ($previousVersionResult.Stdout -eq $upgradedVersionResult.Stdout) "upgrade kept the shared base version v$ExpectedVersion after binary identity transition"
    }
    $upgradedStatusResult = Invoke-CapturedProcess -FilePath $upgradedCli -Arguments @("status") -WorkingDirectory $SandboxHome
    Assert-Condition ($upgradedStatusResult.ExitCode -eq 0) "upgraded hermex.exe status exits 0 with preserved fixture state"
    $upgradedStatusJson = $upgradedStatusResult.Stdout | ConvertFrom-Json
    Assert-Condition ((Normalize-WindowsPath ([string]$upgradedStatusJson.home)) -eq (Normalize-WindowsPath $HermexHomeDir)) "upgraded status reports isolated .hermex profile home"
    Assert-Condition ((Normalize-WindowsPath ([string]$upgradedStatusJson.config)) -eq (Normalize-WindowsPath $upgradeConfig)) "upgraded status uses preserved config.yaml fixture"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "upgraded CLI left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "upgraded CLI left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "upgraded CLI left dummy Hermes Start Menu folder unchanged"

    Write-Step "Uninstall upgraded Hermex without -Purge, preserving fixture state and dummy Hermes"
    $installedUninstall = Join-Path $HermexInstallDir "uninstall.ps1"
    Invoke-ScriptInSandbox -ScriptPath $installedUninstall -WorkingDirectory $SandboxRoot

    Assert-Condition (-not (Test-Path -LiteralPath $HermexInstallDir)) "post-upgrade uninstall removed install directory"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartMenuHermex)) "post-upgrade uninstall removed Start Menu Hermex folder"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermex)) "post-upgrade uninstall left no Startup Hermex.lnk"
    Assert-Condition (-not (Test-Path -LiteralPath $SandboxStartupHermexTray)) "post-upgrade uninstall left no Startup HermexTray.lnk"
    Assert-Condition (-not (Test-ScheduledTaskExists "HermexGateway")) "post-upgrade uninstall left no HermexGateway Scheduled Task"
    $postUpgradeEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $postUpgradeEntries $HermexInstallDir) -eq 0) "post-upgrade uninstall removed Hermex directory from user PATH"
    Assert-Condition ((Get-PathEntryCount $postUpgradeEntries $HermesInstallDir) -eq 1) "post-upgrade uninstall preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-Content -LiteralPath $upgradeMarker -Raw).Trim() -eq $upgradeMarkerValue) "post-upgrade keep-uninstall preserved .hermex fixture marker"
    Assert-FileHash $upgradeConfig $upgradeConfigHash "post-upgrade keep-uninstall preserved config.yaml fixture"
    Assert-FileHash $upgradeSession $upgradeSessionHash "post-upgrade keep-uninstall preserved session fixture"
    Assert-FileHash $upgradeSkill $upgradeSkillHash "post-upgrade keep-uninstall preserved user skill fixture"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "post-upgrade uninstall left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "post-upgrade uninstall left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "post-upgrade uninstall left dummy Hermes Start Menu folder unchanged"

    Write-Step "Final purge-uninstall cleanup after cross-version upgrade"
    Invoke-ScriptInSandbox -ScriptPath $kitUninstall -Arguments @("-Purge") -WorkingDirectory $SandboxRoot
    Assert-Condition (-not (Test-Path -LiteralPath $HermexInstallDir)) "final purge-uninstall left no install directory"
    Assert-Condition (-not (Test-Path -LiteralPath $HermexHomeDir)) "final purge-uninstall removed .hermex profile"
    $finalPurgedEntries = @(Get-PathEntries (Get-UserPathRaw))
    Assert-Condition ((Get-PathEntryCount $finalPurgedEntries $HermexInstallDir) -eq 0) "final purge-uninstall removed Hermex directory from user PATH"
    Assert-Condition ((Get-PathEntryCount $finalPurgedEntries $HermesInstallDir) -eq 1) "final purge-uninstall preserved dummy Hermes PATH entry"
    Assert-Condition ((Get-TreeSnapshot $HermesInstallDir) -eq $hermesInstallSnapshotBefore) "final purge-uninstall left dummy Hermes install directory unchanged"
    Assert-Condition ((Get-TreeSnapshot $HermesHomeDir) -eq $hermesHomeSnapshotBefore) "final purge-uninstall left dummy .hermes profile unchanged"
    Assert-Condition ((Get-TreeSnapshot $SandboxStartMenuHermes) -eq $script:StartMenuHermesSnapshotBefore) "final purge-uninstall left dummy Hermes Start Menu folder unchanged"

    Write-Step "Result"
    Write-Host "PASS: Windows install/uninstall smoke completed"
} catch {
    $script:ExitCode = 1
    [Console]::Error.WriteLine("FAIL: $($_.Exception.Message)")
    [Console]::Error.WriteLine($_.ScriptStackTrace)
} finally {
    # Restore runner/user state even on failure.
    try {
        foreach ($name in $EnvNames) {
            Set-ProcessEnvironment $name $OriginalEnv[$name]
        }
    } catch {
        Write-Warning "Failed to restore one or more process environment variables: $($_.Exception.Message)"
    }
    try {
        Restore-UserPathSnapshot $OriginalUserPath
    } catch {
        Write-Warning "Failed to restore HKCU user PATH: $($_.Exception.Message)"
    }
    foreach ($path in @($RealStartMenuHermex)) {
        if (Test-Path -LiteralPath $path) {
            try { Remove-Item -LiteralPath $path -Recurse -Force } catch { Write-Warning "Cleanup failed for ${path}: $($_.Exception.Message)" }
        }
    }
    foreach ($path in @($RealStartupHermex, $RealStartupHermexTray)) {
        if (Test-Path -LiteralPath $path) {
            try { Remove-Item -LiteralPath $path -Force } catch { Write-Warning "Cleanup failed for ${path}: $($_.Exception.Message)" }
        }
    }
    if ((-not $script:HadScheduledTask) -and (Test-ScheduledTaskExists "HermexGateway")) {
        try { Unregister-ScheduledTask -TaskName "HermexGateway" -Confirm:$false } catch { Write-Warning "Cleanup failed for scheduled task HermexGateway: $($_.Exception.Message)" }
    }
    if (-not [string]::IsNullOrWhiteSpace($SandboxRoot) -and (Test-Path -LiteralPath $SandboxRoot)) {
        try { Remove-Item -LiteralPath $SandboxRoot -Recurse -Force } catch { Write-Warning "Could not remove sandbox ${SandboxRoot}: $($_.Exception.Message)" }
    }

    Write-Host ""
    Write-Host "Known limitations / follow-up:"
    Write-Host "- Hosted disposable windows-latest only; Start Menu/Startup known folders are isolated under the sandbox profile/APPDATA, while HKCU user PATH is runner-scoped and restored in finally."
    Write-Host "- hermex-desktop.exe is a CI-built fixture for install/copy/remove only; real Tauri desktop build, WebView2, launch and desktop chat are not exercised."
    Write-Host "- Same-candidate reinstall remains a deterministic repeat install verifying .prev and preserved state; cross-version upgrade coverage uses the pinned v1.0.8-p9-rs release archive."
    Write-Host "- The pinned v1.0.8-p9-rs archive predates the bundled desktop executable and current sandbox known-folder fallback, so its released hermex.exe is staged with the current kit installer before the upgrade; real Tauri desktop build, WebView2, launch and desktop chat are not exercised."
    Write-Host "- Code signing/Authenticode, MSIX, -Autostart/-Tray opt-in paths, real Hermes installation, and provider/network flows remain follow-up coverage."
}

if ($script:ExitCode -ne 0) {
    exit $script:ExitCode
}
