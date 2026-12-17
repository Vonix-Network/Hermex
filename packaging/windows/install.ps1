<#
.SYNOPSIS
Install the Hermex (Hermes Agent Rust candidate) distribution for the current Windows user.

.DESCRIPTION
Copies hermex.exe (renamed from the built hermes-agent-rs.exe), the Windows
launcher scripts and the bundled skills tree into %LOCALAPPDATA%\Programs\Hermex,
adds that directory to the user PATH, creates %USERPROFILE%\.hermex with a
best-effort current-user-only ACL, and creates Start Menu shortcuts (Hermex launcher and Hermex Tray). With
-Autostart a per-user Scheduled Task (HermexGateway) starts `gateway run` at
logon; with -Tray a Startup shortcut runs the tray app at logon.

.PARAMETER Source
Path to hermex.exe (or the built hermes-agent-rs.exe). Defaults to the standard
cross-build locations.

.PARAMETER Autostart
Register the per-user Scheduled Task HermexGateway to run
`hermex.exe gateway run` at logon.

.PARAMETER Tray
Create a Startup-folder shortcut for the tray app (hermex-tray.ps1).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Autostart

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Tray
#>
[CmdletBinding()]
param(
    [string]$Source = "",
    [switch]$Autostart,
    [switch]$Tray
)

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hermex"
$ExeName = "hermex.exe"
$BuiltExeName = "hermes-agent-rs.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$TrayScript = Join-Path $InstallDir "hermex-tray.ps1"
$StartCmd = Join-Path $InstallDir "start-hermex.cmd"
$ProfileDir = Join-Path $env:USERPROFILE ".hermex"
$StartupDir = [Environment]::GetFolderPath("Startup")
$ShortcutPath = Join-Path $StartupDir "Hermex.lnk"
$TrayStartupShortcut = Join-Path $StartupDir "HermexTray.lnk"
$ProgramsDir = [Environment]::GetFolderPath("Programs")
$StartMenuDir = Join-Path $ProgramsDir "Hermex"
$TaskName = "HermexGateway"

if ([string]::IsNullOrWhiteSpace($Source)) {
    $candidates = @(
        (Join-Path $PSScriptRoot "$ExeName"),
        (Join-Path $PSScriptRoot "$BuiltExeName"),
        (Join-Path $PSScriptRoot "..\..\target\x86_64-pc-windows-gnu\release\$BuiltExeName"),
        (Join-Path $env:LOCALAPPDATA "cache\hermes-agent-rs\target-win\x86_64-pc-windows-gnu\release\$BuiltExeName")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $Source = $candidate
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($Source) -or -not (Test-Path -LiteralPath $Source -PathType Leaf)) {
    throw "$ExeName not found. Build it with scripts/windows-build.sh for x86_64-pc-windows-gnu, or pass -Source <path> (hermes-agent-rs.exe is accepted and installed as $ExeName)."
}

$Source = (Resolve-Path -LiteralPath $Source).Path

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
    Copy-Item -LiteralPath $TargetExe -Destination ($TargetExe + ".prev") -Force
    Write-Host "Kept previous binary at $TargetExe.prev"
}
if ($Source.TrimEnd('\').ToLowerInvariant() -ne $TargetExe.TrimEnd('\').ToLowerInvariant()) {
    Copy-Item -LiteralPath $Source -Destination $TargetExe -Force
}
Write-Host "Installed $TargetExe"

foreach ($name in @("hermex-tray.ps1", "start-hermex.cmd", "uninstall.ps1")) {
    $from = Join-Path $PSScriptRoot $name
    $to = Join-Path $InstallDir $name
    if (-not (Test-Path -LiteralPath $from -PathType Leaf)) {
        throw "Packaging script not found next to install.ps1: $from"
    }
    if ($from.TrimEnd('\').ToLowerInvariant() -ne $to.TrimEnd('\').ToLowerInvariant()) {
        Copy-Item -LiteralPath $from -Destination $to -Force
    }
    Write-Host "Installed $to"
}

# Bundled skills ship beside hermex.exe: the seeded copy in the profile is refreshed
# from here on profile ensure, preserving user-edited skills.
$InstallSkills = Join-Path $InstallDir "skills"
$bundledSkills = @(
    (Join-Path $PSScriptRoot "skills"),
    (Join-Path $PSScriptRoot "..\..\skills")
) | Where-Object { Test-Path -LiteralPath $_ -PathType Container } | Select-Object -First 1
if ($bundledSkills) {
    $resolvedSkills = (Resolve-Path -LiteralPath $bundledSkills).Path
    if ($resolvedSkills.TrimEnd('\').ToLowerInvariant() -ne $InstallSkills.TrimEnd('\').ToLowerInvariant()) {
        if (Test-Path -LiteralPath $InstallSkills) {
            Remove-Item -LiteralPath $InstallSkills -Recurse -Force
        }
        Copy-Item -LiteralPath $resolvedSkills -Destination $InstallSkills -Recurse -Force
    }
    Write-Host "Installed bundled skills $InstallSkills"
} else {
    Write-Warning "Bundled skills directory not found next to install.ps1; profile will start without seeded skills."
}

function Get-UserPathRaw {
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
        if ($key) {
            $raw = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $key.Close()
            return [string]$raw
        }
    } catch {}
    return [Environment]::GetEnvironmentVariable("Path", "User")
}

function Set-UserPathRaw([string]$Value) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    $key.SetValue("Path", $Value, [Microsoft.Win32.RegistryValueKind]::ExpandString)
    $key.Close()
}

$userPath = Get-UserPathRaw
$entries = @()
if (-not [string]::IsNullOrWhiteSpace($userPath)) {
    foreach ($entry in ($userPath -split ';')) {
        if ($entry -ne "") {
            $entries += $entry
        }
    }
}
$normalizedInstall = $InstallDir.TrimEnd('\').ToLowerInvariant()
$onPath = $false
foreach ($entry in $entries) {
    if ($entry.TrimEnd('\').ToLowerInvariant() -eq $normalizedInstall) {
        $onPath = $true
        break
    }
}
if (-not $onPath) {
    $entries += $InstallDir
    Set-UserPathRaw ($entries -join ';')
    Write-Host "Added $InstallDir to the user PATH (open a new shell to pick it up)."
}

if (-not (Test-Path -LiteralPath $ProfileDir -PathType Container)) {
    New-Item -ItemType Directory -Force -Path $ProfileDir | Out-Null
    Write-Host "Created profile home $ProfileDir"
}

$icacls = Get-Command icacls.exe -ErrorAction SilentlyContinue
if ($icacls -and -not [string]::IsNullOrWhiteSpace($env:USERNAME)) {
    try {
        & $icacls.Source $ProfileDir /inheritance:r /grant:r "$($env:USERNAME):(OI)(CI)F" | Out-Null
        Write-Host "Restricted ACLs on $ProfileDir to $env:USERNAME"
    } catch {
        Write-Warning "Could not restrict ACLs on $ProfileDir: $($_.Exception.Message)"
    }
} else {
    Write-Warning "icacls.exe is unavailable; could not restrict ACLs on $ProfileDir."
}

# Start Menu shortcuts: launcher and tray.
New-Item -ItemType Directory -Force -Path $StartMenuDir | Out-Null
$wsh = New-Object -ComObject WScript.Shell

$launchShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex.lnk"))
$launchShortcut.TargetPath = $StartCmd
$launchShortcut.WorkingDirectory = $InstallDir
$launchShortcut.WindowStyle = 7
$launchShortcut.Description = "Start Hermex gateway and open the dashboard"
$launchShortcut.Save()

$trayShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex Tray.lnk"))
$trayShortcut.TargetPath = "powershell.exe"
$trayShortcut.Arguments = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$TrayScript`""
$trayShortcut.WorkingDirectory = $InstallDir
$trayShortcut.WindowStyle = 7
$trayShortcut.Description = "Hermex tray menu"
$trayShortcut.Save()
Write-Host "Created Start Menu shortcuts in $StartMenuDir"

if ($Autostart) {
    $registered = $false
    try {
        $action = New-ScheduledTaskAction -Execute $TargetExe -Argument "gateway run" -WorkingDirectory $InstallDir
        $trigger = New-ScheduledTaskTrigger -AtLogOn -User "$env:USERDOMAIN\$env:USERNAME"
        $settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
        Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $settings -Force | Out-Null
        $registered = $true
        Write-Host "Registered Scheduled Task $TaskName (runs 'gateway run' at logon)"
    } catch {
        Write-Warning "Could not register Scheduled Task ${TaskName}: $($_.Exception.Message); falling back to a Startup shortcut"
    }
    if (-not $registered) {
        New-Item -ItemType Directory -Force -Path $StartupDir | Out-Null
        $shortcut = $wsh.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $TargetExe
        $shortcut.Arguments = "gateway run"
        $shortcut.WorkingDirectory = $InstallDir
        $shortcut.WindowStyle = 7
        $shortcut.Description = "Hermex gateway"
        $shortcut.Save()
        Write-Host "Created autostart shortcut $ShortcutPath (starts 'gateway run' at logon)"
    }
}

if ($Tray) {
    New-Item -ItemType Directory -Force -Path $StartupDir | Out-Null
    $shortcut = $wsh.CreateShortcut($TrayStartupShortcut)
    $shortcut.TargetPath = "powershell.exe"
    $shortcut.Arguments = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$TrayScript`""
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.WindowStyle = 7
    $shortcut.Description = "Hermex tray menu"
    $shortcut.Save()
    Write-Host "Created tray autostart shortcut $TrayStartupShortcut"
}

Write-Host "Run '$TargetExe --version' to verify. Profile home: $ProfileDir"
Write-Host "Start from the Start Menu ('Hermex' or 'Hermex Tray') or run '$StartCmd'."
