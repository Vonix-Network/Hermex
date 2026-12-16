<#
.SYNOPSIS
Install the Hermes Agent Rust candidate for the current Windows user.

.DESCRIPTION
Copies hermes-agent-rs.exe and the Windows launcher scripts into
%LOCALAPPDATA%\Programs\Hermes, adds that directory to the user PATH, creates
%USERPROFILE%\.hermes with a best-effort current-user-only ACL, and creates
Start Menu shortcuts (Hermes launcher and Hermes Tray). With -Autostart a
per-user Scheduled Task (HermesGateway) starts `gateway run` at logon; with
-Tray a Startup shortcut runs the tray app at logon.

.PARAMETER Source
Path to hermes-agent-rs.exe. Defaults to the standard cross-build locations.

.PARAMETER Autostart
Register the per-user Scheduled Task HermesGateway to run
`hermes-agent-rs.exe gateway run` at logon.

.PARAMETER Tray
Create a Startup-folder shortcut for the tray app (hermes-tray.ps1).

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

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hermes"
$ExeName = "hermes-agent-rs.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$TrayScript = Join-Path $InstallDir "hermes-tray.ps1"
$StartCmd = Join-Path $InstallDir "start-hermes.cmd"
$ProfileDir = Join-Path $env:USERPROFILE ".hermes"
$StartupDir = [Environment]::GetFolderPath("Startup")
$ShortcutPath = Join-Path $StartupDir "Hermes.lnk"
$TrayStartupShortcut = Join-Path $StartupDir "HermesTray.lnk"
$ProgramsDir = [Environment]::GetFolderPath("Programs")
$StartMenuDir = Join-Path $ProgramsDir "Hermes"
$TaskName = "HermesGateway"

if ([string]::IsNullOrWhiteSpace($Source)) {
    $candidates = @(
        (Join-Path $PSScriptRoot "$ExeName"),
        (Join-Path $PSScriptRoot "..\..\target\x86_64-pc-windows-gnu\release\$ExeName"),
        (Join-Path $env:LOCALAPPDATA "cache\hermes-agent-rs\target-win\x86_64-pc-windows-gnu\release\$ExeName")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $Source = $candidate
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($Source) -or -not (Test-Path -LiteralPath $Source -PathType Leaf)) {
    throw "$ExeName not found. Build it with scripts/windows-build.sh for x86_64-pc-windows-gnu, or pass -Source <path>."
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

foreach ($name in @("hermes-tray.ps1", "start-hermes.cmd", "uninstall.ps1")) {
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

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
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
    [Environment]::SetEnvironmentVariable("Path", ($entries -join ';'), "User")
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

$launchShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermes.lnk"))
$launchShortcut.TargetPath = $StartCmd
$launchShortcut.WorkingDirectory = $InstallDir
$launchShortcut.WindowStyle = 7
$launchShortcut.Description = "Start Hermes Agent gateway and open the dashboard"
$launchShortcut.Save()

$trayShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermes Tray.lnk"))
$trayShortcut.TargetPath = "powershell.exe"
$trayShortcut.Arguments = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$TrayScript`""
$trayShortcut.WorkingDirectory = $InstallDir
$trayShortcut.WindowStyle = 7
$trayShortcut.Description = "Hermes Agent tray menu"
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
        $shortcut.Description = "Hermes Agent gateway"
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
    $shortcut.Description = "Hermes Agent tray menu"
    $shortcut.Save()
    Write-Host "Created tray autostart shortcut $TrayStartupShortcut"
}

Write-Host "Run '$TargetExe --version' to verify. Profile home: $ProfileDir"
Write-Host "Start from the Start Menu ('Hermes' or 'Hermes Tray') or run '$StartCmd'."
