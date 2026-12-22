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
  * deterministic same-candidate reinstall (.prev backup; NOT an older-version upgrade)
  * uninstall without -Purge preserves .hermex; uninstall -Purge removes .hermex
  * dummy normal-Hermes install dir, .hermes profile, PATH entry and Start Menu
    folder are never touched
  * default install creates no autostart Scheduled Task or Startup shortcut

.PARAMETER ArchivePath
Path to the locally built hermex-windows-x64.zip.

.PARAMETER ExpectedVersion
Version string expected in `hermex.exe --version`. Defaults to packaging/VERSION.

.PARAMETER DesktopFixture
Marks the staged hermex-desktop.exe as a CI copy/removal fixture. The desktop
shell is not launched either way.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$ArchivePath,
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
        [string]$WorkingDirectory = ""
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = ($Arguments -join " ")
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    if (-not [string]::IsNullOrWhiteSpace($WorkingDirectory)) {
        $psi.WorkingDirectory = $WorkingDirectory
    }
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $psi
    try {
        [void]$process.Start()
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
    Assert-Condition ($versionResult.Stdout -match [regex]::Escape("Hermes Agent v$ExpectedVersion")) "installed hermex.exe --version reports Hermes Agent v$ExpectedVersion"

    $helpResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("--help") -WorkingDirectory $SandboxHome
    Assert-Condition ($helpResult.ExitCode -eq 0) "installed hermex.exe --help exits 0"
    Assert-Condition ($helpResult.Stdout -match "(?i)usage:") "installed hermex.exe --help prints usage"

    $statusResult = Invoke-CapturedProcess -FilePath $installedCli -Arguments @("status") -WorkingDirectory $SandboxHome
    Assert-Condition ($statusResult.ExitCode -eq 0) "installed hermex.exe status exits 0"
    $statusJson = $statusResult.Stdout | ConvertFrom-Json
    Assert-Condition ((Normalize-WindowsPath ([string]$statusJson.home)) -eq (Normalize-WindowsPath $HermexHomeDir)) "status reports isolated USERPROFILE\.hermex as profile home"
    Assert-Condition ((Normalize-WindowsPath ([string]$statusJson.config)) -eq (Normalize-WindowsPath (Join-Path $HermexHomeDir "config.yaml"))) "status reports config.yaml under .hermex"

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
    Write-Host "- Reinstall is a deterministic same-candidate repeat install verifying .prev and preserved state; it is NOT an upgrade from an older release."
    Write-Host "- Code signing/Authenticode, MSIX, -Autostart/-Tray opt-in paths, real Hermes installation, and provider/network flows remain follow-up coverage."
}

if ($script:ExitCode -ne 0) {
    exit $script:ExitCode
}
