#Requires -Version 5.1
<#
.SYNOPSIS
Hermex one-command installer for Windows x64 — official bootstrap.

.DESCRIPTION
Downloads the latest Hermex release from GitHub, verifies the published SHA-256 of
every archive it uses, unpacks the Windows kit, and runs the install.ps1 bundled
with that release. Installs Hermex (single hermex.exe: CLI chat + desktop UI) into
%LOCALAPPDATA%\Programs\Hermex with the profile in %USERPROFILE%\.hermex. An
existing Hermes Agent install (~/.hermes, HERMES_HOME) is never read or modified.

Canonical entry point: https://hermex.vonix.network/installer (which pulls this
script from Vonix-Network/Hermex main), or run this file directly:

  irm https://raw.githubusercontent.com/Vonix-Network/Hermex/main/packaging/bootstrap/install.ps1 | iex

  # opt-in flags (a piped script takes no arguments — set env vars instead):
  $env:HERMEX_INSTALL_TRAY = "1"; irm https://hermex.vonix.network/installer | iex
  $env:HERMEX_INSTALL_AUTOSTART = "1"; irm https://hermex.vonix.network/installer | iex
  $env:HERMEX_INSTALL_VERSION = "v1.1.0-p9-rs"; irm https://hermex.vonix.network/installer | iex
  $env:HERMEX_INSTALL_VERSION = "v1.1.1-rs"; irm https://hermex.vonix.network/installer | iex

  # or call it as a script block to pass real parameters:
  & ([scriptblock]::Create((irm https://hermex.vonix.network/installer))) -Tray

.PARAMETER Autostart
Register the per-user Scheduled Task HermexGateway to run `hermex.exe gateway run` at logon.

.PARAMETER Tray
Create a Startup-folder shortcut for the Hermex tray launcher.

.PARAMETER Version
Release tag to install (default: latest published release).
#>
[CmdletBinding()]
param(
    [switch]$Autostart,
    [switch]$Tray,
    [string]$Version = "latest"
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Repo = "Vonix-Network/Hermex"
$Ua = "hermex-installer/1.0"
try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch { }

# Env-var equivalents so `irm ... | iex` (which cannot take arguments) keeps the flags.
if ($env:HERMEX_INSTALL_TRAY -eq "1") { $Tray = $true }
if ($env:HERMEX_INSTALL_AUTOSTART -eq "1") { $Autostart = $true }
if ($env:HERMEX_INSTALL_VERSION) { $Version = $env:HERMEX_INSTALL_VERSION }

if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
    throw "This is the Windows installer, but this host is not Windows. On Linux or macOS run: curl -fsSL https://hermex.vonix.network/installer | sh"
}

if (-not [Environment]::Is64BitOperatingSystem) {
    throw "Hermex has no 32-bit Windows build. Prebuilt binaries are x64 today."
}
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($arch -and $arch -ne "AMD64") {
    throw "Hermex has no prebuilt for Windows $arch yet (x64 only today). Releases: https://github.com/$Repo/releases"
}

function Get-HermexFile([string]$Uri, [string]$OutFile) {
    Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ "User-Agent" = $Ua } -ErrorAction Stop
}

function Test-HermexSha256([string]$File, [string]$ShaFile, [string]$Name) {
    $text = (Get-Content -LiteralPath $ShaFile -Raw) -replace "`r", ""
    $expect = (($text.Trim() -split "\s+")[0]).ToLowerInvariant()
    if ($expect -notmatch '^[0-9a-f]{64}$') {
        throw "Published SHA-256 file for $Name is malformed. Nothing was installed."
    }
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $File).Hash.ToLowerInvariant()
    if ($actual -ne $expect) {
        throw "SHA-256 mismatch for $Name. Expected $expect, got $actual. Nothing was installed."
    }
    Write-Host "  sha256 ok   $Name"
}

$base = if ($Version -eq "latest") {
    "https://github.com/$Repo/releases/latest/download"
} else {
    "https://github.com/$Repo/releases/download/$Version"
}

$kitZip = "hermex-windows-x64.zip"
# Legacy releases shipped the desktop shell as a second archive; current releases
# fold it into hermex-windows-x64.zip (one hermex.exe). Only fetched when published.
$legacyDeskZip = "hermex-desktop-windows.zip"
$stage = Join-Path $env:TEMP ("hermex-install-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $stage | Out-Null

try {
    Write-Host "Downloading Hermex ($Version) from $Repo ..."
    Get-HermexFile "$base/$kitZip.sha256" (Join-Path $stage "$kitZip.sha256")
    Get-HermexFile "$base/$kitZip" (Join-Path $stage $kitZip)
    Test-HermexSha256 (Join-Path $stage $kitZip) (Join-Path $stage "$kitZip.sha256") $kitZip
    $kitDir = Join-Path $stage "hermex-windows-x64"
    Expand-Archive -LiteralPath (Join-Path $stage $kitZip) -DestinationPath $kitDir -Force

    $kitInstaller = Get-ChildItem -LiteralPath $kitDir -Recurse -Filter "install.ps1" -File | Select-Object -First 1
    if (-not $kitInstaller) { throw "install.ps1 was not found in $kitZip. Nothing was installed." }

    $hasLegacyDesktop = $true
    try {
        Get-HermexFile "$base/$legacyDeskZip.sha256" (Join-Path $stage "$legacyDeskZip.sha256")
    } catch {
        $hasLegacyDesktop = $false
    }
    if ($hasLegacyDesktop) {
        Get-HermexFile "$base/$legacyDeskZip" (Join-Path $stage $legacyDeskZip)
        Test-HermexSha256 (Join-Path $stage $legacyDeskZip) (Join-Path $stage "$legacyDeskZip.sha256") $legacyDeskZip
        $deskDir = Join-Path $stage "hermex-desktop-windows"
        Expand-Archive -LiteralPath (Join-Path $stage $legacyDeskZip) -DestinationPath $deskDir -Force
        $desktopExe = Get-ChildItem -LiteralPath $deskDir -Recurse -Filter "hermex-desktop.exe" -File | Select-Object -First 1
        if (-not $desktopExe) { throw "hermex-desktop.exe was not found in $legacyDeskZip. Nothing was installed." }
        # Legacy unified installer expects the desktop shell beside install.ps1.
        Copy-Item -LiteralPath $desktopExe.FullName -Destination (Join-Path $kitInstaller.DirectoryName "hermex-desktop.exe") -Force
    }

    Write-Host "Installing Hermex ..."
    # Run the bundled installer in memory. Stock Windows execution policy (Restricted)
    # blocks invoking a .ps1 file from disk ("UnauthorizedAccess"), while in-memory
    # scriptblocks — the same mechanism as `irm ... | iex` — run with no policy change.
    # The installer finds its helper files via $PSScriptRoot, so insert an assignment
    # right after its param block pointing at the extracted kit directory.
    $kitDirPath = $kitInstaller.DirectoryName
    $installerText = Get-Content -LiteralPath $kitInstaller.FullName -Raw
    $tokens = $null
    $parseErrors = $null
    $installerAst = [System.Management.Automation.Language.Parser]::ParseInput($installerText, [ref]$tokens, [ref]$parseErrors)
    if ($parseErrors -and $parseErrors.Count -gt 0) {
        throw "The bundled install.ps1 could not be parsed ($($parseErrors[0].Message)). Nothing was installed."
    }
    $rootLiteral = "'" + $kitDirPath.Replace("'", "''") + "'"
    $rootAssignment = "`n`$PSScriptRoot = $rootLiteral`n"
    if ($installerAst.ParamBlock) {
        $at = $installerAst.ParamBlock.Extent.EndOffset
        $installerText = $installerText.Substring(0, $at) + $rootAssignment + $installerText.Substring($at)
    } else {
        $installerText = $rootAssignment + $installerText
    }
    & ([scriptblock]::Create($installerText)) -Autostart:$Autostart -Tray:$Tray

    $installedExe = Join-Path $env:LOCALAPPDATA "Programs\Hermex\hermex.exe"
    if (-not (Test-Path -LiteralPath $installedExe -PathType Leaf)) {
        throw "The Hermex installer finished but $installedExe was not found. Nothing was installed."
    }
    # The release installer writes the user PATH registry value directly (keeping
    # REG_EXPAND_SZ); broadcast WM_SETTINGCHANGE so a fresh Start-menu terminal picks
    # up the PATH entry without a sign-out. Also clear MOTW if a browser-downloaded
    # kit left one (does not affect Smart App Control, which checks the signature).
    try {
        if (-not ("Hermex.Win32.NativeMethods" -as [type])) {
            Add-Type -Namespace Hermex.Win32 -Name NativeMethods -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);
'@ -ErrorAction Stop
        }
        $broadcast = [IntPtr]::Zero
        [void][Hermex.Win32.NativeMethods]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [IntPtr]::Zero, "Environment", 2, 5000, [ref]$broadcast)
    } catch { }
    Get-ChildItem -LiteralPath (Split-Path -Parent $installedExe) -File -ErrorAction SilentlyContinue | ForEach-Object {
        try { Unblock-File -LiteralPath $_.FullName -ErrorAction SilentlyContinue } catch { }
    }
    try {
        $sig = Get-AuthenticodeSignature -LiteralPath $installedExe
        if ($sig.Status -eq "Valid" -and $sig.SignerCertificate) {
            Write-Host "Signature: valid — $($sig.SignerCertificate.Subject)"
        } else {
            Write-Warning "hermex.exe is not Authenticode-signed ($($sig.Status)). Windows 11 Smart App Control on stock machines blocks unsigned apps; see docs/CODE-SIGNING.md."
        }
    } catch {
        Write-Warning "Could not read the Authenticode signature of ${installedExe}: $($_.Exception.Message)"
    }
    Write-Host ""
    Write-Host "Hermex is installed."
    Write-Host "  Open 'Hermex' from the Start Menu, or run:  hermex --version"
    Write-Host "  Install dir: $env:LOCALAPPDATA\Programs\Hermex"
    Write-Host "  Profile:     $env:USERPROFILE\.hermex   (your existing .hermes is untouched)"
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
