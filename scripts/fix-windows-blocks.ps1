#requires -Version 5.1
<#
Scoped Windows block fix for Hermex/OMP on DESKTOP-LC1H94G.

Diagnosis (recorded in WINDOWS-BLOCK-FIX.md):
- CodeIntegrity Operational events 3033/3077/3118 show Smart App Control
  (VerifiedAndReputablePolicyState=1, policy {0283AC0F-FFF1-49AE-ADA1-8A933130CAD6})
  blocking unsigned locally built binaries under the Hermex/OMP target directories
  and earlier Hermex installers/scripts.
- This script only adds Defender exclusions for the three requested workspace
  paths, clears Mark-of-the-Web (Zone.Identifier) from blocked Hermex/OMP binaries
  and scripts in those paths, and records before/after evidence. It does NOT
  disable Defender, Smart App Control, WDAC, or any security policy.
#>
[CmdletBinding()]
param(
    [string]$LogPath = 'C:\Users\Pargon\Desktop\Hermex-OMP\windows-block-fix.log'
)

$ErrorActionPreference = 'Continue'
Start-Transcript -Path $LogPath -Append | Out-Null

$isAdmin = ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
Write-Output "=== Hermex/OMP scoped Windows block fix $(Get-Date -Format o) ==="
Write-Output "Elevated: $isAdmin"
if (-not $isAdmin) {
    Write-Output "ERROR: not running elevated; UAC elevation is required."
    Stop-Transcript | Out-Null
    exit 2
}

$paths = @(
    'C:\Users\Pargon\Desktop\Hermex-OMP\target',
    'C:\Users\Pargon\Desktop\Hermex-OMP\desktop\tauri\target',
    'C:\Users\Pargon\.omp'
)

Write-Output ''
Write-Output '--- Before: Defender exclusions ---'
try {
    $before = Get-MpPreference
    Write-Output ("ExclusionPath: " + ($before.ExclusionPath -join '; '))
} catch {
    Write-Output ("Get-MpPreference before failed: " + $_.Exception.Message)
}

Write-Output ''
Write-Output '--- Adding scoped Defender exclusions ---'
foreach ($path in $paths) {
    if (Test-Path -LiteralPath $path) {
        try {
            Add-MpPreference -ExclusionPath $path -ErrorAction Stop
            Write-Output "Added exclusion: $path"
        } catch {
            Write-Output ("Failed adding exclusion $path : " + $_.Exception.Message)
        }
    } else {
        Write-Output "Path missing; creating and excluding: $path"
        try {
            New-Item -ItemType Directory -Path $path -Force | Out-Null
            Add-MpPreference -ExclusionPath $path -ErrorAction Stop
            Write-Output "Added exclusion: $path"
        } catch {
            Write-Output ("Failed creating/excluding $path : " + $_.Exception.Message)
        }
    }
}

Write-Output ''
Write-Output '--- Blocked Hermex/OMP paths from CodeIntegrity events (3033/3077) ---'
$blocked = New-Object System.Collections.Generic.HashSet[string] ([StringComparer]::OrdinalIgnoreCase)
try {
    $events = Get-WinEvent -LogName 'Microsoft-Windows-CodeIntegrity/Operational' -MaxEvents 800 -ErrorAction Stop |
        Where-Object { $_.Id -in 3033, 3077 }
    foreach ($ev in $events) {
        $msg = $ev.Message
        if ($msg -match '\\Device\\HarddiskVolume\d+\\Users\\Pargon\\Desktop\\Hermex-OMP\\[^ "]+' ) {
            $raw = $Matches[0]
            $converted = 'C:\' + ($raw -replace '^\\Device\\HarddiskVolume\d+\\', '')
            [void]$blocked.Add($converted)
        }
        if ($msg -match '\\Device\\HarddiskVolume\d+\\Users\\Pargon\\.omp\\[^ "]+') {
            $raw = $Matches[0]
            $converted = 'C:\' + ($raw -replace '^\\Device\\HarddiskVolume\d+\\', '')
            [void]$blocked.Add($converted)
        }
    }
} catch {
    Write-Output ("Event query failed: " + $_.Exception.Message)
}
Write-Output ("Distinct blocked paths found: " + $blocked.Count)
foreach ($file in ($blocked | Sort-Object)) {
    Write-Output "  $file"
}

Write-Output ''
Write-Output '--- Clearing Mark-of-the-Web (Unblock-File) on blocked Hermex/OMP binaries/scripts ---'
$unblocked = 0
foreach ($file in $blocked) {
    if (Test-Path -LiteralPath $file -PathType Leaf) {
        try {
            Unblock-File -LiteralPath $file -ErrorAction Stop
            $unblocked++
            Write-Output "Unblocked: $file"
        } catch {
            Write-Output ("Unblock failed $file : " + $_.Exception.Message)
        }
    }
}

# Also clear Zone.Identifier from Hermex/OMP scripts/binaries inside the scoped roots.
foreach ($root in $paths) {
    if (-not (Test-Path -LiteralPath $root -PathType Container)) { continue }
    try {
        Get-ChildItem -LiteralPath $root -Recurse -File -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in '.exe', '.dll', '.ps1', '.cmd', '.bat', '.js', '.mjs' } |
            ForEach-Object {
                $streams = Get-Item -LiteralPath $_.FullName -Stream Zone.Identifier -ErrorAction SilentlyContinue
                if ($streams) {
                    try {
                        Unblock-File -LiteralPath $_.FullName -ErrorAction Stop
                        $unblocked++
                        Write-Output ("Unblocked (Zone.Identifier): " + $_.FullName)
                    } catch {
                        Write-Output ("Unblock failed " + $_.FullName + " : " + $_.Exception.Message)
                    }
                }
            }
    } catch {
        Write-Output ("Scan failed for $root : " + $_.Exception.Message)
    }
}
Write-Output "Total Unblock-File operations: $unblocked"

Write-Output ''
Write-Output '--- After: Defender status and exclusions ---'
try {
    $status = Get-MpComputerStatus
    $status | Select-Object AMServiceEnabled, AntivirusEnabled, RealTimeProtectionEnabled, IsTamperProtected |
        Format-List | Out-String | Write-Output
    $after = Get-MpPreference
    Write-Output ("ExclusionPath: " + ($after.ExclusionPath -join '; '))
} catch {
    Write-Output ("Get-MpPreference after failed: " + $_.Exception.Message)
}

Write-Output ''
Write-Output '--- After: Smart App Control / DeviceGuard state (unchanged; not disabled) ---'
try {
    Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\CI\Policy' |
        Select-Object VerifiedAndReputablePolicyState, SAC_PreviousState, SAC_EnforcementReason |
        Format-List | Out-String | Write-Output
} catch {
    Write-Output ("CI policy registry read failed: " + $_.Exception.Message)
}

Write-Output ''
Write-Output '--- After: latest CodeIntegrity events (last 5) ---'
try {
    Get-WinEvent -LogName 'Microsoft-Windows-CodeIntegrity/Operational' -MaxEvents 5 -ErrorAction Stop |
        ForEach-Object { Write-Output ($_.TimeCreated.ToString('s') + " | " + $_.Id + " | " + ($_.Message -replace "`r?`n", ' ')) }
} catch {
    Write-Output ("Event query after failed: " + $_.Exception.Message)
}

Write-Output "=== done ==="
Stop-Transcript | Out-Null
exit 0
