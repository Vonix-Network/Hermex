<#
.SYNOPSIS
Uninstall the Hermes Agent Rust candidate for the current Windows user.

.DESCRIPTION
Removes the Startup-folder shortcut, removes %LOCALAPPDATA%\Programs\Hermes from
the user PATH, deletes the install directory, and leaves %USERPROFILE%\.hermes
intact unless -Purge is supplied.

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
$ShortcutPath = Join-Path $StartupDir "Hermes.lnk"

if (Test-Path -LiteralPath $ShortcutPath -PathType Leaf) {
    Remove-Item -LiteralPath $ShortcutPath -Force
    Write-Host "Removed autostart shortcut $ShortcutPath"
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
        Write-Warning "Could not remove $InstallDir (is hermes-agent-rs.exe still running?): $($_.Exception.Message)"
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
