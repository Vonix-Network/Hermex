<#
.SYNOPSIS
Uninstall the Hermes Agent Rust candidate for the current Windows user.

.DESCRIPTION
Removes the Scheduled Task HermesGateway, Startup-folder shortcuts, Start Menu
shortcuts, removes %LOCALAPPDATA%\Programs\Hermes from the user PATH, deletes
the install directory, and leaves %USERPROFILE%\.hermes intact unless -Purge
is supplied.

.PARAMETER Purge
Also delete the profile home %USERPROFILE%\.hermes (configuration, state,
sessions, credentials).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\uninstall.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\uninstall.ps1 -Purge
#>
[CmdletBinding()]
param(
    [switch]$Purge
)

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hermes"
$ProfileDir = Join-Path $env:USERPROFILE ".hermes"
$StartupDir = [Environment]::GetFolderPath("Startup")
$ShortcutPaths = @(
    (Join-Path $StartupDir "Hermes.lnk"),
    (Join-Path $StartupDir "HermesTray.lnk")
)
$StartMenuDir = Join-Path ([Environment]::GetFolderPath("Programs")) "Hermes"
$TaskName = "HermesGateway"

if (Get-Command Get-ScheduledTask -ErrorAction SilentlyContinue) {
    $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($task) {
        try {
            Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
            Write-Host "Removed Scheduled Task $TaskName"
        } catch {
            Write-Warning "Could not remove Scheduled Task ${TaskName}: $($_.Exception.Message)"
        }
    }
} elseif (Get-Command schtasks.exe -ErrorAction SilentlyContinue) {
    & schtasks.exe /Delete /TN $TaskName /F 2>$null | Out-Null
    if ($LASTEXITCODE -eq 0) {
        Write-Host "Removed Scheduled Task $TaskName"
    }
}

foreach ($shortcutPath in $ShortcutPaths) {
    if (Test-Path -LiteralPath $shortcutPath -PathType Leaf) {
        Remove-Item -LiteralPath $shortcutPath -Force
        Write-Host "Removed autostart shortcut $shortcutPath"
    }
}

if (Test-Path -LiteralPath $StartMenuDir) {
    Remove-Item -LiteralPath $StartMenuDir -Recurse -Force
    Write-Host "Removed Start Menu shortcuts $StartMenuDir"
}

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not [string]::IsNullOrWhiteSpace($userPath)) {
    $normalizedInstall = $InstallDir.TrimEnd('\').ToLowerInvariant()
    $kept = @()
    $removed = $false
    foreach ($entry in ($userPath -split ';')) {
        if ($entry -eq "") {
            continue
        }
        if ($entry.TrimEnd('\').ToLowerInvariant() -eq $normalizedInstall) {
            $removed = $true
        } else {
            $kept += $entry
        }
    }
    if ($removed) {
        [Environment]::SetEnvironmentVariable("Path", ($kept -join ';'), "User")
        Write-Host "Removed $InstallDir from the user PATH"
    }
}

if (Test-Path -LiteralPath $InstallDir) {
    try {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed $InstallDir"
    } catch {
        Write-Warning "Could not remove $InstallDir (is hermes-agent-rs.exe or hermes-tray.ps1 still running?): $($_.Exception.Message)"
    }
}

if ($Purge) {
    if (Test-Path -LiteralPath $ProfileDir) {
        Remove-Item -LiteralPath $ProfileDir -Recurse -Force
        Write-Host "Purged profile home $ProfileDir"
    }
} elseif (Test-Path -LiteralPath $ProfileDir) {
    Write-Host "Preserved profile home $ProfileDir (rerun with -Purge to delete it)"
}
