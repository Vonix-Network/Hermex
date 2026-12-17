if (-not $env:HERMEX_HOME) { $env:HERMEX_HOME = Join-Path $env:USERPROFILE ".hermex" }
#Requires -Version 5.1
<#
.SYNOPSIS
Dependency-free Windows tray menu for Hermex (Hermes Agent Rust candidate).

.DESCRIPTION
Shows a notification-area icon with a context menu:
  Open Dashboard  - opens the dashboard URL (with session token) in the default browser
  Start Dashboard - starts hermex.exe dashboard as a hidden child
  Stop Dashboard  - terminates the child started by this tray instance
  Edit Config     - opens %USERPROFILE%\.hermex\config.yaml in Notepad
  Exit            - stops the tray (the gateway child is left running)

.PARAMETER Port
Dashboard port (default 9120, or HERMEX_DASHBOARD_PORT when set).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\hermex-tray.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\hermex-tray.ps1 -Port 9120
#>
[CmdletBinding()]
param(
    [int]$Port = 0
)

$ErrorActionPreference = "Stop"

if ($Port -le 0) {
    if (-not [string]::IsNullOrWhiteSpace($env:HERMEX_DASHBOARD_PORT)) {
        $parsed = 0
        if ([int]::TryParse($env:HERMEX_DASHBOARD_PORT, [ref]$parsed) -and $parsed -gt 0) {
            $Port = $parsed
        }
    }
    if ($Port -le 0) { $Port = 9120 }
}

try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
} catch {
    [Console]::Error.WriteLine("hermex-tray: Windows Forms is unavailable ($($_.Exception.Message)); this tray requires Windows PowerShell 5.1 on Windows 10/11.")
    exit 1
}

$Tray = $null
$NotifyIcon = $null
$Menu = $null
$Timer = $null
$script:GatewayProcess = $null

function Resolve-HermexExe {
    $candidates = @(
        (Join-Path $PSScriptRoot "hermex.exe"),
        (Join-Path $env:LOCALAPPDATA "Programs\Hermex\hermex.exe")
    )
    $cmd = Get-Command "hermex.exe" -ErrorAction SilentlyContinue
    if ($cmd) { $candidates += $cmd.Source }
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return $candidate
        }
    }
    return $null
}

function Get-GatewayRunning {
    if ($null -eq $script:GatewayProcess) { return $false }
    try {
        if ($script:GatewayProcess.HasExited) {
            $script:GatewayProcess.Dispose()
            $script:GatewayProcess = $null
            return $false
        }
        return $true
    } catch {
        $script:GatewayProcess = $null
        return $false
    }
}

function Update-TrayState {
    try {
        $running = Get-GatewayRunning
        if ($running) {
            $NotifyIcon.Text = "Hermex - dashboard running"
        } else {
            $NotifyIcon.Text = "Hermex - dashboard stopped"
        }
        $startItem.Enabled = -not $running
        $stopItem.Enabled = $running
        if ($null -ne $Tray) {
            $Tray.Invalidate()
        }
    } catch {
        # A disposed notification icon during shutdown must not crash the poll loop.
    }
}

function Start-Dashboard {
    if (Get-GatewayRunning) { return }
    $exe = Resolve-HermexExe
    if (-not $exe) {
        [System.Windows.Forms.MessageBox]::Show(
            "hermex.exe was not found beside this script, in %LOCALAPPDATA%\Programs\Hermex, or on PATH.",
            "Hermex",
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Warning
        ) | Out-Null
        return
    }
    try {
        $info = New-Object System.Diagnostics.ProcessStartInfo
        $info.FileName = $exe
        $info.Arguments = "dashboard --port $Port --no-open"
        $info.WorkingDirectory = Split-Path -Parent $exe
        $info.UseShellExecute = $false
        $info.CreateNoWindow = $true
        $script:GatewayProcess = [System.Diagnostics.Process]::Start($info)
    } catch {
        [System.Windows.Forms.MessageBox]::Show(
            "Could not start the dashboard: $($_.Exception.Message)",
            "Hermex",
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Error
        ) | Out-Null
        $script:GatewayProcess = $null
    }
    Update-TrayState
}

function Stop-Dashboard {
    if (-not (Get-GatewayRunning)) { return }
    try {
        $script:GatewayProcess.Kill()
        [void]$script:GatewayProcess.WaitForExit(3000)
    } catch {
        # Process may have exited between the check and Kill().
    } finally {
        if ($null -ne $script:GatewayProcess) {
            $script:GatewayProcess.Dispose()
            $script:GatewayProcess = $null
        }
    }
    Update-TrayState
}

function Open-Dashboard {
    $urlFile = Join-Path (Join-Path $env:USERPROFILE ".hermex") "dashboard.url"
    if (Test-Path -LiteralPath $urlFile) {
        $url = (Get-Content -LiteralPath $urlFile -TotalCount 1).Trim()
        if ($url) { Start-Process $url; return }
    }
    Start-Process "http://127.0.0.1:$Port/dashboard"
}

function Edit-Config {
    $profileDir = Join-Path $env:USERPROFILE ".hermex"
    if (-not (Test-Path -LiteralPath $profileDir -PathType Container)) {
        New-Item -ItemType Directory -Force -Path $profileDir | Out-Null
    }
    Start-Process "notepad.exe" -ArgumentList (Join-Path $profileDir "config.yaml")
}

try {
    $Tray = New-Object System.Windows.Forms.ApplicationContext

    $Menu = New-Object System.Windows.Forms.ContextMenuStrip

    $openItem = New-Object System.Windows.Forms.ToolStripMenuItem
    $openItem.Text = "Open Dashboard"
    $openItem.Add_Click({ Open-Dashboard })
    [void]$Menu.Items.Add($openItem)

    $startItem = New-Object System.Windows.Forms.ToolStripMenuItem
    $startItem.Text = "Start Dashboard"
    $startItem.Add_Click({ Start-Dashboard })
    [void]$Menu.Items.Add($startItem)

    $stopItem = New-Object System.Windows.Forms.ToolStripMenuItem
    $stopItem.Text = "Stop Dashboard"
    $stopItem.Add_Click({ Stop-Dashboard })
    [void]$Menu.Items.Add($stopItem)

    [void]$Menu.Items.Add((New-Object System.Windows.Forms.ToolStripSeparator))

    $configItem = New-Object System.Windows.Forms.ToolStripMenuItem
    $configItem.Text = "Edit Config"
    $configItem.Add_Click({ Edit-Config })
    [void]$Menu.Items.Add($configItem)

    [void]$Menu.Items.Add((New-Object System.Windows.Forms.ToolStripSeparator))

    $exitItem = New-Object System.Windows.Forms.ToolStripMenuItem
    $exitItem.Text = "Exit"
    $exitItem.Add_Click({
        try {
            if ($null -ne $Timer) { $Timer.Stop() }
            if ($null -ne $NotifyIcon) {
                $NotifyIcon.Visible = $false
                $NotifyIcon.Dispose()
            }
        } finally {
            [System.Windows.Forms.Application]::Exit()
        }
    })
    [void]$Menu.Items.Add($exitItem)

    $NotifyIcon = New-Object System.Windows.Forms.NotifyIcon
    $NotifyIcon.Icon = [System.Drawing.SystemIcons]::Application
    $NotifyIcon.Text = "Hermex"
    $NotifyIcon.Visible = $true
    $NotifyIcon.ContextMenuStrip = $Menu
    $NotifyIcon.DoubleClick += { Open-Dashboard }

    $Timer = New-Object System.Windows.Forms.Timer
    $Timer.Interval = 2000
    $Timer.Add_Tick({ Update-TrayState })
    $Timer.Start()

    Update-TrayState
    [System.Windows.Forms.Application]::Run($Tray)
} catch {
    [Console]::Error.WriteLine("hermex-tray: failed to start the tray UI: $($_.Exception.Message)")
    if ($null -ne $NotifyIcon) {
        try {
            $NotifyIcon.Visible = $false
            $NotifyIcon.Dispose()
        } catch { }
    }
    exit 1
} finally {
    if ($null -ne $Timer) { $Timer.Dispose() }
    if ($null -ne $Menu) { $Menu.Dispose() }
    if ($null -ne $NotifyIcon) {
        try {
            $NotifyIcon.Visible = $false
            $NotifyIcon.Dispose()
        } catch { }
    }
}
