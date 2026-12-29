<#
.SYNOPSIS
Install Hermex (single hermex.exe: CLI chat + desktop UI) for the current Windows user.

.DESCRIPTION
Unified per-user install: copies ONE hermex.exe (CLI chat + embedded Tauri desktop UI;
`hermex` opens chat, `hermex desktop` opens the desktop window) plus the Windows helper
scripts and bundled skills tree into %LOCALAPPDATA%\Programs\Hermex, adds that directory
to the user PATH, creates %USERPROFILE%\.hermex with a best-effort current-user-only
ACL, and creates Start Menu/Desktop shortcuts. Any legacy hermex-desktop.exe is removed
so there is a single binary to update atomically.

Hermex Desktop requires the Microsoft Edge WebView2 Runtime. The installer detects it
and, when missing, runs a bundled MicrosoftEdgeWebView2Setup.exe (place it beside
install.ps1) silently; otherwise it warns with the install requirement.

No background service, tray icon or autostart is installed by default. With -Autostart a
per-user Scheduled Task (HermexGateway) starts `gateway run` at logon; with -Tray a
Startup shortcut runs the tray app at logon. Both are explicit opt-in flags.

.PARAMETER Source
Path to hermex.exe (or the built hermes-agent-rs.exe). Defaults to the standard
install/staging/cross-build locations.

.PARAMETER DesktopSource
Deprecated and ignored: Hermex ships as one hermex.exe. Accepted for old install scripts.

.PARAMETER Autostart
Register the per-user Scheduled Task HermexGateway to run
`hermex.exe gateway run` at logon (opt-in; off by default).

.PARAMETER Tray
Create a Startup-folder shortcut for the tray app (hermex-tray.ps1) (opt-in; off by
default).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Source .\hermes-agent-rs.exe -DesktopSource .\hermex-desktop.exe -Autostart

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -Tray
#>
[CmdletBinding()]
param(
    [string]$Source = "",
    [string]$DesktopSource = "",
    [switch]$Autostart,
    [switch]$Tray,
    [switch]$NoPath,
    [switch]$NoShortcuts
)

$ErrorActionPreference = "Stop"

# Windows PowerShell 5.1 launched from PowerShell 7 inherits a PSModulePath pointing at
# PowerShell 7 modules. Restore the built-in 5.1 module paths so Get-FileHash,
# Expand-Archive and Get-AuthenticodeSignature load the compatible modules.
if ($PSVersionTable.PSVersion.Major -le 5) {
    $hermexSystemModules = Join-Path $env:SystemRoot "System32\WindowsPowerShell\v1.0\Modules"
    $hermexProgramModules = if ($env:ProgramFiles) { Join-Path $env:ProgramFiles "WindowsPowerShell\Modules" } else { $hermexSystemModules }
    $env:PSModulePath = "$hermexProgramModules;$hermexSystemModules"
}

# Branded console UI with a live step list and progress bars. Interactive terminals get the
# redrawn TUI; redirected/CI/NO_COLOR runs fall back to the installer's existing plain output.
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

trap {
    $invocation = $_.InvocationInfo
    $failedScript = if ($invocation -and -not [string]::IsNullOrWhiteSpace($invocation.ScriptName)) { [System.IO.Path]::GetFileName($invocation.ScriptName) } else { "install.ps1" }
    $failedLine = if ($invocation -and $invocation.ScriptLineNumber) { $invocation.ScriptLineNumber } else { 0 }
    if ($script:HermexTui.Enabled) {
        try { Complete-HermexTui $false $_.Exception.Message "Nothing was installed. Review the error above and re-run the installer." } catch {}
    }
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
$ExeName = "hermex.exe"
$BuiltExeName = "hermes-agent-rs.exe"
$TargetExe = Join-Path $InstallDir $ExeName
$DesktopTargetExe = $TargetExe
$TrayScript = Join-Path $InstallDir "hermex-tray.ps1"
$StartCmd = Join-Path $InstallDir "start-hermex.cmd"
$ProfileDir = Join-Path $env:USERPROFILE ".hermex"
$StartupDir = Get-ShellKnownFolderPath "Startup"
$ShortcutPath = Join-Path $StartupDir "Hermex.lnk"
$TrayStartupShortcut = Join-Path $StartupDir "HermexTray.lnk"
$ProgramsDir = Get-ShellKnownFolderPath "Programs"
$StartMenuDir = Join-Path $ProgramsDir "Hermex"
$TaskName = "HermexGateway"
Initialize-HermexTui -Title "Installer" -Subtitle "Hermex for Windows | per-user install" -StepLabels @(
    "Validate package",
    "Install hermex.exe",
    "Install helpers and bundled skills",
    "Configure PATH, profile and shortcuts",
    "Self-verify installation"
)
Update-HermexTui -Index 0 -State "active" -Detail "Locating hermex.exe"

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
    throw "$ExeName not found. Build it with scripts/windows-build.sh for x86_64-pc-windows-gnu, or pass -Source <path> (the single hermex.exe carries both CLI chat and the desktop UI; hermes-agent-rs.exe is accepted and installed as $ExeName)."
}

$Source = (Resolve-Path -LiteralPath $Source).Path
$sourceSigStatus = "Unknown"
try {
    $sourceSig = Get-AuthenticodeSignature -LiteralPath $Source
    $sourceSigStatus = [string]$sourceSig.Status
    if ($sourceSigStatus -ne "Valid" -and $sourceSigStatus -ne "NotSigned") {
        throw "Authenticode status $sourceSigStatus"
    }
} catch {
    throw "Source binary signature verification failed for ${Source}: $($_.Exception.Message). Nothing was installed."
}
Update-HermexTui -Index 0 -State "done" -Detail ("Source verified: " + $Source + " | signature " + $sourceSigStatus)

Update-HermexTui -Index 1 -State "active" -Detail "Copying hermex.exe"
Show-HermexTuiProgress -Index 1 -Percent 20 -Detail "preparing install directory"
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
if (Test-Path -LiteralPath $TargetExe -PathType Leaf) {
    Copy-Item -LiteralPath $TargetExe -Destination ($TargetExe + ".prev") -Force
    Write-Host "Kept previous $ExeName at $TargetExe.prev"
}
Show-HermexTuiProgress -Index 1 -Percent 55 -Detail "copying single hermex.exe"
if ($Source.TrimEnd('\').ToLowerInvariant() -ne $TargetExe.TrimEnd('\').ToLowerInvariant()) {
    Copy-Item -LiteralPath $Source -Destination $TargetExe -Force
}
Show-HermexTuiProgress -Index 1 -Percent 90 -Detail "checking runtime loader"
Write-Host "Installed $TargetExe"
# GNU/MinGW Tauri builds link WebView2Loader.dll dynamically; MSVC builds do not. Copy the loader
# next to hermex.exe when the build produced one so desktop works from the installed location.
$loaderCandidates = @(
    (Join-Path (Split-Path -Parent $Source) "WebView2Loader.dll"),
    (Join-Path $PSScriptRoot "WebView2Loader.dll")
)
foreach ($loader in $loaderCandidates) {
    if (Test-Path -LiteralPath $loader -PathType Leaf) {
        $loaderTarget = Join-Path $InstallDir "WebView2Loader.dll"
        if ($loader.TrimEnd('\').ToLowerInvariant() -ne $loaderTarget.TrimEnd('\').ToLowerInvariant()) {
            Copy-Item -LiteralPath $loader -Destination $loaderTarget -Force
        }
        Write-Host "Installed WebView2Loader.dll beside $ExeName"
        break
    }
}
# Single-binary migration: remove the legacy separate desktop executable if an older kit left it.
foreach ($legacy in @((Join-Path $InstallDir "hermex-desktop.exe"), (Join-Path $InstallDir "hermex-desktop.exe.prev"))) {
    if (Test-Path -LiteralPath $legacy -PathType Leaf) {
        try {
            Remove-Item -LiteralPath $legacy -Force
            Write-Host "Removed legacy $legacy (single hermex.exe now hosts the desktop UI)"
        } catch {
            Write-Warning "Could not remove legacy ${legacy}: $($_.Exception.Message)"
        }
    }
}

Update-HermexTui -Index 1 -State "done" -Detail ("Installed " + $TargetExe)
Update-HermexTui -Index 2 -State "active" -Detail "Installing helper scripts and skills"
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

# Optional helper/docs shipped by the release kit (the local cross-build stage may omit them).
foreach ($name in @("conpty-helper.ps1", "README.md", "LICENSE", "THIRD-PARTY-NOTICES.md")) {
    $from = Join-Path $PSScriptRoot $name
    $to = Join-Path $InstallDir $name
    if (-not (Test-Path -LiteralPath $from -PathType Leaf)) {
        $from = Join-Path (Join-Path $PSScriptRoot "..\..") $name
    }
    if (Test-Path -LiteralPath $from -PathType Leaf) {
        if ($from.TrimEnd('\').ToLowerInvariant() -ne $to.TrimEnd('\').ToLowerInvariant()) {
            Copy-Item -LiteralPath $from -Destination $to -Force
        }
        Write-Host "Installed $to"
    }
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

Update-HermexTui -Index 2 -State "done" -Detail "Helpers and bundled skills installed"
Update-HermexTui -Index 3 -State "active" -Detail "Configuring PATH, profile and shortcuts"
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

# Tell Explorer / new terminals that the user environment changed, so a Start-menu
# PowerShell or cmd picks up the PATH entry without a sign-out. Writing the registry
# directly (to keep REG_EXPAND_SZ) does not broadcast WM_SETTINGCHANGE by itself.
function Send-EnvironmentBroadcast {
    try {
        if (-not ("Hermex.Win32.NativeMethods" -as [type])) {
            Add-Type -Namespace Hermex.Win32 -Name NativeMethods -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, IntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out IntPtr lpdwResult);
'@ -ErrorAction Stop
        }
        $result = [IntPtr]::Zero
        [void][Hermex.Win32.NativeMethods]::SendMessageTimeout([IntPtr]0xffff, 0x001A, [IntPtr]::Zero, "Environment", 2, 5000, [ref]$result)
    } catch { }
}

if (-not $NoPath) {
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
    Send-EnvironmentBroadcast
    Write-Host "Added $InstallDir to the user PATH (open a new shell to pick it up)."
}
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
        Write-Warning "Could not restrict ACLs on ${ProfileDir}: $($_.Exception.Message)"
    }
} else {
    Write-Warning "icacls.exe is unavailable; could not restrict ACLs on $ProfileDir."
}

function Test-WebView2Installed {
    $keys = @(
        "HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        "HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}",
        "HKCU:\SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}"
    )
    foreach ($key in $keys) {
        try {
            $item = Get-ItemProperty -Path $key -ErrorAction SilentlyContinue
            if ($item -and -not [string]::IsNullOrWhiteSpace([string]$item.pv)) {
                return $true
            }
        } catch {}
    }
    return $false
}

if (-not (Test-WebView2Installed)) {
    $webviewBootstrap = Join-Path $PSScriptRoot "MicrosoftEdgeWebView2Setup.exe"
    if (Test-Path -LiteralPath $webviewBootstrap -PathType Leaf) {
        Write-Host "WebView2 runtime not detected; installing from bundled $webviewBootstrap"
        & $webviewBootstrap /silent /install | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "WebView2 bootstrapper exited with code $LASTEXITCODE; Hermex Desktop needs the Evergreen WebView2 Runtime."
        }
    } else {
        Write-Warning "Microsoft Edge WebView2 Runtime was not detected. Hermex Desktop requires it; install the Evergreen runtime, or place MicrosoftEdgeWebView2Setup.exe beside install.ps1 and re-run."
    }
}

# Start Menu shortcuts: Hermex Desktop is the default launcher; classic CLI/dashboard and
# tray remain separate shortcuts. Nothing starts at logon unless -Autostart/-Tray is passed.
if (-not $NoShortcuts) {
New-Item -ItemType Directory -Force -Path $StartMenuDir | Out-Null
$wsh = New-Object -ComObject WScript.Shell

$launchShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex.lnk"))
$launchShortcut.TargetPath = $DesktopTargetExe
$launchShortcut.Arguments = "desktop"
$launchShortcut.WorkingDirectory = $InstallDir
$launchShortcut.WindowStyle = 1
$launchShortcut.Description = "Hermex Desktop"
$launchShortcut.Save()

$chatShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex Chat.lnk"))
$chatShortcut.TargetPath = $TargetExe
$chatShortcut.WorkingDirectory = $InstallDir
$chatShortcut.WindowStyle = 1
$chatShortcut.Description = "Open Hermex Chat"
$chatShortcut.Save()

$cliShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex CLI.lnk"))
$cliShortcut.TargetPath = $TargetExe
$cliShortcut.WorkingDirectory = $InstallDir
$cliShortcut.WindowStyle = 1
$cliShortcut.Description = "Open Hermex Chat (legacy CLI shortcut name)"
$cliShortcut.Save()

$dashboardShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex Dashboard.lnk"))
$dashboardShortcut.TargetPath = $StartCmd
$dashboardShortcut.WorkingDirectory = $InstallDir
$dashboardShortcut.WindowStyle = 7
$dashboardShortcut.Description = "Start Hermex gateway and open the classic browser dashboard"
$dashboardShortcut.Save()

$trayShortcut = $wsh.CreateShortcut((Join-Path $StartMenuDir "Hermex Tray.lnk"))
$trayShortcut.TargetPath = "powershell.exe"
$trayShortcut.Arguments = "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$TrayScript`""
$trayShortcut.WorkingDirectory = $InstallDir
$trayShortcut.WindowStyle = 7
$trayShortcut.Description = "Hermex tray menu"
$trayShortcut.Save()
Write-Host "Created Start Menu shortcuts in $StartMenuDir (Hermex Desktop default; Hermex Chat; Hermex CLI; Hermex Dashboard; Hermex Tray)"

# Desktop shortcut for the Hermex Desktop app (per-user Desktop; skipped where the shell has no Desktop known folder).
$DesktopDir = try { [Environment]::GetFolderPath("Desktop") } catch { "" }
if (-not [string]::IsNullOrWhiteSpace($DesktopDir) -and (Test-Path -LiteralPath $DesktopDir -PathType Container)) {
    $desktopShortcut = $wsh.CreateShortcut((Join-Path $DesktopDir "Hermex.lnk"))
    $desktopShortcut.TargetPath = $DesktopTargetExe
    $desktopShortcut.Arguments = "desktop"
    $desktopShortcut.WorkingDirectory = $InstallDir
    $desktopShortcut.WindowStyle = 1
    $desktopShortcut.Description = "Hermex Desktop"
    $desktopShortcut.Save()
    Write-Host "Created Desktop shortcut $(Join-Path $DesktopDir 'Hermex.lnk')"
}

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
}

Update-HermexTui -Index 3 -State "done" -Detail "PATH, profile ACL and shortcuts configured"
Update-HermexTui -Index 4 -State "active" -Detail "Running installed hermex.exe --version"
Show-HermexTuiProgress -Index 4 -Percent 45 -Detail "checking installed binary"
$installedVersion = ""
try {
    $installedVersion = (& $TargetExe --version 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $installedVersion -notmatch '(?:Hermex|Hermes Agent) v') {
        throw "installed binary --version did not report a Hermex version (exit $LASTEXITCODE): $installedVersion"
    }
} catch {
    throw "Self-verification failed: $($_.Exception.Message)"
}

# Best effort: clear Mark-of-the-Web on files copied from a browser-downloaded kit
# (no-op when there is no Zone.Identifier stream; does not affect Smart App Control,
# which keys off the Authenticode signature, not MOTW).
Get-ChildItem -LiteralPath $InstallDir -File -ErrorAction SilentlyContinue | ForEach-Object {
    try { Unblock-File -LiteralPath $_.FullName -ErrorAction SilentlyContinue } catch { }
}

try {
    $sig = Get-AuthenticodeSignature -LiteralPath $TargetExe
    if ($sig.Status -eq "Valid" -and $sig.SignerCertificate) {
        Write-Host "Signature: valid - $($sig.SignerCertificate.Subject)"
    } elseif ($sig.Status -eq "NotSigned") {
        Write-Warning "hermex.exe is not Authenticode-signed ($($sig.Status)). Windows 11 Smart App Control on stock machines blocks unsigned apps; see docs/CODE-SIGNING.md."
    } else {
        throw "Authenticode signature verification failed for $TargetExe ($($sig.Status))"
    }
} catch {
    throw "Could not verify the Authenticode signature of ${TargetExe}: $($_.Exception.Message)"
}

Update-HermexTui -Index 4 -State "done" -Detail ("Verified: " + (($installedVersion -split "`r?`n")[0]))
Write-Host "Self-verified: $installedVersion"
Write-Host "Run '$TargetExe --version' to verify. Profile home: $ProfileDir"
Write-Host "Start Hermex Desktop from the Start Menu ('Hermex'), open Hermex Chat ('Hermex Chat' / 'Hermex CLI'), or open the browser dashboard ('Hermex Dashboard')."
if (-not $script:HermexTui.Enabled) { Write-Host "Hermex is installed." }
Complete-HermexTui $true "Hermex is installed" ("Next steps:`n  - Open 'Hermex' from the Start Menu, or run: hermex --version`n  - Install dir: " + $InstallDir + "`n  - Profile: " + $ProfileDir + " (your existing .hermes is untouched)")
