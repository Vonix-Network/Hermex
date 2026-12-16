<#
.SYNOPSIS
Install the Hermes Agent Rust candidate for the current Windows user.

.DESCRIPTION
Copies hermes-agent-rs.exe into %LOCALAPPDATA%\Programs\Hermes, adds that
directory to the user PATH, creates %USERPROFILE%\.hermes with a best-effort
current-user-only ACL, and optionally creates a Startup-folder shortcut.

.PARAMETER Source
Path to hermes-agent-rs.exe. Defaults to the standard cross-build locations.

.PARAMETER Autostart
Create a Startup-folder shortcut running `hermes-agent-rs.exe gateway run`.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -Autostart
#>
[CmdletBinding()]
param(
    [string]$Source = "",
    [switch]$Autostart
)

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:LOCALAPPDATA "Programs\Hermes"
$ExeName = "hermes-agent-rs.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$ProfileDir = Join-Path $env:USERPROFILE ".hermes"
$StartupDir = [Environment]::GetFolderPath("Startup")
$ShortcutPath = Join-Path $StartupDir "Hermes.lnk"

if ([string]::IsNullOrWhiteSpace($Source)) {
    $candidates = @(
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
    throw "hermes-agent-rs.exe not found. Build it with scripts/windows-build.sh for x86_64-pc-windows-gnu, or pass -Source <path>."
}

$Source = (Resolve-Path -LiteralPath $Source).Path

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
    Copy-Item -LiteralPath $TargetExe -Destination ($TargetExe + ".prev") -Force
    Write-Host "Kept previous binary at $TargetExe.prev"
}
Copy-Item -LiteralPath $Source -Destination $TargetExe -Force
Write-Host "Installed $TargetExe"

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

if ($Autostart) {
    New-Item -ItemType Directory -Force -Path $StartupDir | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($ShortcutPath)
    $shortcut.TargetPath = $TargetExe
    $shortcut.Arguments = "gateway run"
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.WindowStyle = 7
    $shortcut.Description = "Hermes Agent gateway"
    $shortcut.Save()
    Write-Host "Created autostart shortcut $ShortcutPath (starts 'gateway run' at logon)"
}

Write-Host "Run '$TargetExe --version' to verify. Profile home: $ProfileDir"
