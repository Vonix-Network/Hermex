#Requires -Version 5.1
<#
.SYNOPSIS
# Hermex one-command installer for Windows x64 - official bootstrap.

.DESCRIPTION
Downloads the latest Hermex release from GitHub, verifies the published SHA-256 of
every archive it uses, unpacks the Windows kit, and runs the install.ps1 bundled
with that release. Installs Hermex (single hermex.exe: CLI chat + desktop UI) into
%LOCALAPPDATA%\Programs\Hermex with the profile in %USERPROFILE%\.hermex. An
existing Hermes Agent install (~/.hermes, HERMES_HOME) is never read or modified.

Canonical entry point: https://hermex.vonix.network/installer (which pulls this
script from Vonix-Network/Hermex main), or run this file directly:

  irm https://raw.githubusercontent.com/Vonix-Network/Hermex/main/packaging/bootstrap/install.ps1 | iex

  # opt-in flags (a piped script takes no arguments - set env vars instead):
  $env:HERMEX_INSTALL_TRAY = "1"; irm https://hermex.vonix.network/installer | iex
  $env:HERMEX_INSTALL_AUTOSTART = "1"; irm https://hermex.vonix.network/installer | iex
  $env:HERMEX_INSTALL_VERSION = "v1.1.2-rs"; irm https://hermex.vonix.network/installer | iex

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

# Windows PowerShell 5.1 launched from PowerShell 7 inherits a PSModulePath pointing at
# PowerShell 7 modules; restore the built-in 5.1 module paths for this run and put the
# caller's value back in finally (the bootstrap can be invoked through `iex` in-session).
$script:HermexPreviousPsModulePath = $env:PSModulePath
$script:HermexResetPsModulePath = $false
if ($PSVersionTable.PSVersion.Major -le 5) {
    $hermexSystemModules = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\Modules"
    $hermexProgramModules = if ($env:ProgramFiles) { Join-Path $env:ProgramFiles "WindowsPowerShell\Modules" } else { $hermexSystemModules }
    $env:PSModulePath = "$hermexProgramModules;$hermexSystemModules"
    $script:HermexResetPsModulePath = $true
}

# Branded console UI with a live step list and progress bars. Interactive terminals get the
# redrawn TUI; redirected/CI/NO_COLOR/piped runs fall back to plain output.
$script:HermexTui = @{ Enabled = $false; Console = $false; Title = ""; Subtitle = ""; Steps = @() }
function Initialize-HermexTui {
    param([string]$Title, [string]$Subtitle, [string[]]$StepLabels)
    $redirected = $true
    try { $redirected = [Console]::IsOutputRedirected } catch {}
    $force = ($env:HERMEX_FORCE_TUI -eq "1")
    $enabled = (-not $env:HERMEX_NO_TUI) -and ($force -or ((-not $redirected) -and -not $env:CI))
    $steps = @()
    foreach ($label in $StepLabels) { $steps += @{ Label = $label; State = "pending"; Detail = "" } }
    $script:HermexTui = @{ Enabled = $enabled; Console = (-not $redirected); Title = $Title; Subtitle = $Subtitle; Steps = $steps }
}
function Write-HermexTuiLine {
    param([string]$Text, [string]$Color = "Gray")
    if (-not $script:HermexTui.Enabled) { return }
    if ($script:HermexTui.Console) { Write-Host $Text -ForegroundColor $Color } else { Write-Output $Text }
}
function Show-HermexTui {
    if (-not $script:HermexTui.Enabled) { return }
    if ($script:HermexTui.Console) {
        try { [Console]::Clear() } catch {}
        try { [Console]::SetCursorPosition(0, 0) } catch {}
        Write-HermexTuiLine ("  +" + ("-" * 60) + "+") "DarkCyan"
        Write-HermexTuiLine ("  |  HERMEX  " + $script:HermexTui.Title.PadRight(49) + "|") "Cyan"
        Write-HermexTuiLine ("  |  " + $script:HermexTui.Subtitle.PadRight(56) + "|") "DarkGray"
        Write-HermexTuiLine ("  +" + ("-" * 60) + "+") "DarkCyan"
        Write-HermexTuiLine ""
    } else {
        Write-Output ""
        Write-Output ("=== HERMEX  " + $script:HermexTui.Title + " ===")
        Write-Output ("  " + $script:HermexTui.Subtitle)
    }
    $index = 0
    foreach ($step in $script:HermexTui.Steps) {
        $index++
        $marker = "[ ]"; $color = "DarkGray"
        switch ($step.State) {
            "active" { $marker = "[>]"; $color = "Yellow" }
            "done" { $marker = "[ok]"; $color = "Green" }
            "failed" { $marker = "[!!]"; $color = "Red" }
        }
        Write-HermexTuiLine ("  {0} {1:D2}. {2}" -f $marker, $index, $step.Label) $color
        if ($step.Detail) { Write-HermexTuiLine ("         " + $step.Detail) "DarkGray" }
    }
    if ($script:HermexTui.Console) {
        Write-HermexTuiLine ""
        Write-HermexTuiLine "  Keyboard: Ctrl+C cancels before install; Enter closes the final screen." "DarkGray"
    }
}
function Update-HermexTui {
    param([int]$Index, [string]$State, [string]$Detail = "")
    if (-not $script:HermexTui.Enabled) { return }
    if ($Index -ge 0 -and $Index -lt $script:HermexTui.Steps.Count) {
        $script:HermexTui.Steps[$Index].State = $State
        if ($PSBoundParameters.ContainsKey("Detail")) { $script:HermexTui.Steps[$Index].Detail = $Detail }
    }
    Show-HermexTui
}
function Show-HermexTuiProgress {
    param([int]$Index, [int]$Percent, [string]$Detail = "")
    if (-not $script:HermexTui.Enabled) { return }
    $p = [Math]::Max(0, [Math]::Min(100, $Percent))
    $filled = [int][Math]::Round($p * 24 / 100)
    $bar = ("[" + ("#" * $filled) + ("-" * (24 - $filled)) + "] {0,3}%" -f $p)
    $d = if ($Detail) { "$bar  $Detail" } else { $bar }
    Update-HermexTui -Index $Index -State "active" -Detail $d
}
function Complete-HermexTui {
    param([bool]$Success, [string]$Message, [string]$NextSteps = "")
    if (-not $script:HermexTui.Enabled) { return }
    Show-HermexTui
    $prefix = if ($Success) { "[ok]" } else { "[!!]" }
    $color = if ($Success) { "Green" } else { "Red" }
    Write-Host ""
    if ($script:HermexTui.Console) { Write-Host ("  $prefix $Message") -ForegroundColor $color } else { Write-Output ("$prefix $Message") }
    if ($NextSteps) {
        if ($script:HermexTui.Console) { Write-Host $NextSteps } else { Write-Output $NextSteps }
    }
    if ($script:HermexTui.Console) {
        Write-Host ""
        Write-Host "  Press Enter to close." -ForegroundColor DarkGray
        try { [void][Console]::ReadLine() } catch {}
    }
}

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

Initialize-HermexTui -Title "Installer" -Subtitle "Hermex for Windows | official one-command installer" -StepLabels @(
    "Resolve release",
    "Download archive",
    "Verify checksum and signature",
    "Unpack and install Hermex",
    "Self-verify installation"
)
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
    Update-HermexTui -Index 0 -State "active" -Detail "Release: $Version | repository: $Repo"
    Update-HermexTui -Index 0 -State "done" -Detail ("Download base: " + $base)
    Write-Host "Downloading Hermex ($Version) from $Repo ..."
    Update-HermexTui -Index 1 -State "active" -Detail "Fetching $kitZip.sha256"
    Show-HermexTuiProgress -Index 1 -Percent 15 -Detail "downloading checksum sidecar"
    Get-HermexFile "$base/$kitZip.sha256" (Join-Path $stage "$kitZip.sha256")
    Show-HermexTuiProgress -Index 1 -Percent 50 -Detail "downloading $kitZip"
    Get-HermexFile "$base/$kitZip" (Join-Path $stage $kitZip)
    Show-HermexTuiProgress -Index 1 -Percent 100 -Detail "archive downloaded"
    Update-HermexTui -Index 1 -State "done" -Detail ("Downloaded " + $kitZip)
    Update-HermexTui -Index 2 -State "active" -Detail "Checking SHA-256 against published sidecar"
    Test-HermexSha256 (Join-Path $stage $kitZip) (Join-Path $stage "$kitZip.sha256") $kitZip
    Update-HermexTui -Index 2 -State "active" -Detail "Checking Authenticode signature when present"
    $kitDir = Join-Path $stage "hermex-windows-x64"
    Expand-Archive -LiteralPath (Join-Path $stage $kitZip) -DestinationPath $kitDir -Force
    $kitExe = Get-ChildItem -LiteralPath $kitDir -Recurse -Filter "hermex.exe" -File | Select-Object -First 1
    if ($kitExe) {
        $kitSig = Get-AuthenticodeSignature -LiteralPath $kitExe.FullName
        $kitSigStatus = [string]$kitSig.Status
        if ($kitSigStatus -ne "Valid" -and $kitSigStatus -ne "NotSigned") {
            throw "Authenticode signature verification failed for hermex.exe ($kitSigStatus). Nothing was installed."
        }
        if ($kitSigStatus -eq "Valid") {
            Update-HermexTui -Index 2 -State "done" -Detail ("SHA-256 + signature valid (" + $kitSig.SignerCertificate.Subject + ")")
        } else {
            Update-HermexTui -Index 2 -State "done" -Detail "SHA-256 verified; binary is unsigned (checksum matched)"
            Write-Warning "hermex.exe is not Authenticode-signed ($kitSigStatus); SHA-256 matched the published sidecar. See docs/CODE-SIGNING.md."
        }
    } else {
        Update-HermexTui -Index 2 -State "done" -Detail "SHA-256 verified"
    }
    Update-HermexTui -Index 3 -State "active" -Detail "Extracting kit"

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

    Update-HermexTui -Index 3 -State "active" -Detail "Running bundled installer"
    Write-Host "Installing Hermex ..."
    # Run the bundled installer in memory. Stock Windows execution policy (Restricted)
    # blocks invoking a .ps1 file from disk ("UnauthorizedAccess"), while in-memory
    # scriptblocks - the same mechanism as `irm ... | iex` - run with no policy change.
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
    $outerTui = $script:HermexTui.Enabled
    $previousNoTui = $env:HERMEX_NO_TUI
    if ($outerTui) { $env:HERMEX_NO_TUI = "1" }
    try {
        & ([scriptblock]::Create($installerText)) -Autostart:$Autostart -Tray:$Tray
    } finally {
        if ($outerTui) {
            if ($null -eq $previousNoTui) {
                Remove-Item Env:HERMEX_NO_TUI -ErrorAction SilentlyContinue
            } else {
                $env:HERMEX_NO_TUI = $previousNoTui
            }
        }
    }

    $installedExe = Join-Path $env:LOCALAPPDATA "Programs\Hermex\hermex.exe"
    if (-not (Test-Path -LiteralPath $installedExe -PathType Leaf)) {
        throw "The Hermex installer finished but $installedExe was not found. Nothing was installed."
    }
    Update-HermexTui -Index 3 -State "done" -Detail ("Installed " + $installedExe)
    Update-HermexTui -Index 4 -State "active" -Detail "Checking installed binary --version"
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
            Write-Host "Signature: valid - $($sig.SignerCertificate.Subject)"
        } else {
            Write-Warning "hermex.exe is not Authenticode-signed ($($sig.Status)). Windows 11 Smart App Control on stock machines blocks unsigned apps; see docs/CODE-SIGNING.md."
        }
    } catch {
        Write-Warning "Could not read the Authenticode signature of ${installedExe}: $($_.Exception.Message)"
    }
    $installedVersion = (& $installedExe --version 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $installedVersion -notmatch '(?:Hermex|Hermes Agent) v') {
        throw "Self-verification failed: installed hermex.exe --version did not report a Hermex version: $installedVersion"
    }
    Update-HermexTui -Index 4 -State "done" -Detail ("Verified: " + (($installedVersion -split "`r?`n")[0]))
    Write-Host "Self-verified: $installedVersion"
    Write-Host ""
    Write-Host "Hermex is installed."
    Write-Host "  Open 'Hermex' from the Start Menu, or run:  hermex --version"
    Write-Host "  Install dir: $env:LOCALAPPDATA\Programs\Hermex"
    Write-Host "  Profile:     $env:USERPROFILE\.hermex   (your existing .hermes is untouched)"
    Complete-HermexTui $true "Hermex is installed" ("Next steps:`n  - Open 'Hermex' from the Start Menu, or run: hermex --version`n  - Install dir: " + (Join-Path $env:LOCALAPPDATA "Programs\Hermex") + "`n  - Profile: " + (Join-Path $env:USERPROFILE ".hermex") + " (your existing .hermes is untouched)")
} catch {
    if ($script:HermexTui.Enabled) {
        try { Complete-HermexTui $false $_.Exception.Message "Nothing was installed. Review the error and rerun the official installer." } catch {}
    }
    throw
} finally {
    if ($script:HermexResetPsModulePath) { $env:PSModulePath = $script:HermexPreviousPsModulePath }
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
