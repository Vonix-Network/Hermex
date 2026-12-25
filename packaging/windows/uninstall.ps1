<#
.SYNOPSIS
Uninstall Hermex Desktop + CLI for the current Windows user.

.DESCRIPTION
Removes the Scheduled Task HermexGateway, Startup-folder shortcuts, Start Menu
shortcuts, removes %LOCALAPPDATA%\Programs\Hermex from the user PATH, deletes
the install directory (hermex.exe and hermex-desktop.exe, helper scripts and the
bundled skills copy), and leaves %USERPROFILE%\.hermex intact unless -Purge is
supplied — that profile home holds the seeded `.hermex\skills` tree and every
user-edited skill.

.PARAMETER Purge
Also delete the profile home %USERPROFILE%\.hermex (configuration, state,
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

trap {
    $invocation = $_.InvocationInfo
    $failedScript = if ($invocation -and -not [string]::IsNullOrWhiteSpace($invocation.ScriptName)) { [System.IO.Path]::GetFileName($invocation.ScriptName) } else { "uninstall.ps1" }
    $failedLine = if ($invocation -and $invocation.ScriptLineNumber) { $invocation.ScriptLineNumber } else { 0 }
    [Console]::Error.WriteLine("${failedScript}:${failedLine}: $($_.Exception.Message)")
    exit 1
}

function Get-ShellKnownFolderPath {
    param(
        [Parameter(Mandatory = $true)][ValidateSet("Programs", "Startup")][string]$Name
    )
    $resolved = [Environment]::GetFolderPath($Name)
    if (-not [string]::IsNullOrWhiteSpace($resolved)) {
        return $resolved
    }
    $roaming = $env:APPDATA
    if ([string]::IsNullOrWhiteSpace($roaming) -and -not [string]::IsNullOrWhiteSpace($env:USERPROFILE)) {
        $roaming = Join-Path $env:USERPROFILE "AppData\Roaming"
    }
    if (-not [string]::IsNullOrWhiteSpace($roaming)) {
        $programs = Join-Path $roaming "Microsoft\Windows\Start Menu\Programs"
        if ($Name -eq "Programs") {
            return $programs
        }
        return (Join-Path $programs "Startup")
    }
    throw "Could not resolve the Windows shell '$Name' known folder: [Environment]::GetFolderPath('$Name') returned empty and neither APPDATA nor USERPROFILE is set."
}

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hermex"
$InstalledExes = @(
    (Join-Path $InstallDir "hermex.exe"),
    (Join-Path $InstallDir "hermex-desktop.exe")
)
$ProfileDir = Join-Path $env:USERPROFILE ".hermex"
$StartupDir = Get-ShellKnownFolderPath "Startup"
$ShortcutPaths = @(
    (Join-Path $StartupDir "Hermex.lnk"),
    (Join-Path $StartupDir "HermexTray.lnk")
)
$StartMenuDir = Join-Path (Get-ShellKnownFolderPath "Programs") "Hermex"
$DesktopRoot = try { [Environment]::GetFolderPath("Desktop") } catch { "" }
$DesktopShortcutPath = if ([string]::IsNullOrWhiteSpace($DesktopRoot)) { "" } else { Join-Path $DesktopRoot "Hermex.lnk" }
$TaskName = "HermexGateway"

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
    Write-Host "Removed Start Menu shortcuts $StartMenuDir (Hermex Desktop, Hermex Chat, Hermex CLI, Hermex Dashboard, Hermex Tray)"
}

if (-not [string]::IsNullOrWhiteSpace($DesktopShortcutPath) -and (Test-Path -LiteralPath $DesktopShortcutPath -PathType Leaf)) {
    Remove-Item -LiteralPath $DesktopShortcutPath -Force
    Write-Host "Removed Desktop shortcut $DesktopShortcutPath"
}

$userPath = try {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
    if ($key) {
        $raw = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $key.Close()
        [string]$raw
    } else { "" }
} catch { [Environment]::GetEnvironmentVariable("Path", "User") }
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
        $envKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
        $envKey.SetValue("Path", ($kept -join ";"), [Microsoft.Win32.RegistryValueKind]::ExpandString)
        $envKey.Close()
        Write-Host "Removed $InstallDir from the user PATH"
    }
}

foreach ($exe in $InstalledExes) {
    if (Test-Path -LiteralPath $exe -PathType Leaf) {
        try {
            Remove-Item -LiteralPath $exe -Force
            Write-Host "Removed $exe"
        } catch {
            Write-Warning "Could not remove $exe (is $([System.IO.Path]::GetFileName($exe)) still running?): $($_.Exception.Message)"
        }
    }
}

if (Test-Path -LiteralPath $InstallDir) {
    try {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed $InstallDir"
    } catch {
        Write-Warning "Could not remove $InstallDir (is hermex.exe, hermex-desktop.exe or hermex-tray.ps1 still running?): $($_.Exception.Message)"
    }
}

if ($Purge) {
    if (Test-Path -LiteralPath $ProfileDir) {
        Remove-Item -LiteralPath $ProfileDir -Recurse -Force
        Write-Host "Purged profile home $ProfileDir"
    }
} elseif (Test-Path -LiteralPath $ProfileDir) {
    Write-Host "Preserved profile home $ProfileDir (including seeded and user-edited skills; rerun with -Purge to delete it)"
}
