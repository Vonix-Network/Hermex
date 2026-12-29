<#
.SYNOPSIS
Stage and pack Hermex Desktop + CLI as a full-trust MSIX package.

.DESCRIPTION
Copies hermex.exe (renamed from the built hermes-agent-rs.exe), hermex-desktop.exe
(the Tauri v2 desktop UI), the Windows helper scripts and the bundled skills tree
into dist\msix\, validates packaging\windows\AppxManifest.xml,
generates solid-color PNG logo assets with System.Drawing, patches the manifest
Identity Version to match packaging\VERSION, locates MakeAppx.exe (Windows SDK
or -MakeAppxPath), and packs dist\Hermex.msix. With -Sign, signs the package
with signtool.exe using the supplied certificate.

.PARAMETER Source
Path to hermes-agent-rs.exe (or hermex.exe). Defaults to the packaging
directory or the standard cross-build locations.

.PARAMETER DesktopSource
Path to hermex-desktop.exe (Tauri desktop shell). Defaults to the packaging
directory or the standard desktop build locations.

.PARAMETER Output
Path of the output .msix. Defaults to dist\Hermex.msix.

.PARAMETER MakeAppxPath
Explicit path to MakeAppx.exe (otherwise searched in PATH and the Windows
10/11 SDK install roots).

.PARAMETER Sign
Sign the produced MSIX with signtool.exe.

.PARAMETER CertPath
PFX certificate used with -Sign.

.PARAMETER CertPassword
Password for the PFX certificate.

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\build-msix.ps1 -Source .\hermes-agent-rs.exe -DesktopSource .\hermex-desktop.exe

.EXAMPLE
powershell -ExecutionPolicy Bypass -File .\packaging\windows\build-msix.ps1 -Sign -CertPath .\vonix.pfx -CertPassword $env:CERT_PASSWORD
#>
[CmdletBinding()]
param(
    [string]$Source = "",
    [string]$DesktopSource = "",
    [string]$Output = "",
    [string]$MakeAppxPath = "",
    [switch]$Sign,
    [string]$CertPath = "",
    [string]$CertPassword = ""
)

$ErrorActionPreference = "Stop"

$ExeName = "hermex.exe"
$BuiltExeName = "hermes-agent-rs.exe"
$DesktopExeName = "hermex-desktop.exe"
$ManifestTemplate = Join-Path $PSScriptRoot "AppxManifest.xml"
$Root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if ([string]::IsNullOrWhiteSpace($Output)) {
    $Output = Join-Path $Root "dist\Hermex.msix"
}
$StageDir = Join-Path $Root "dist\msix"
$AssetsDir = Join-Path $StageDir "Assets"

if (-not (Test-Path -LiteralPath $ManifestTemplate)) {
    Write-Error "MSIX manifest not found: $ManifestTemplate"
    exit 1
}
try {
    [xml]$manifest = Get-Content -LiteralPath $ManifestTemplate -Raw
} catch {
    Write-Error "Invalid AppxManifest.xml: $($_.Exception.Message)"
    exit 1
}

if ([string]::IsNullOrWhiteSpace($Source)) {
    $candidates = @(
        (Join-Path $PSScriptRoot $ExeName),
        (Join-Path $PSScriptRoot $BuiltExeName),
        (Join-Path $Root "dist\windows\hermex-windows-x64\$ExeName"),
        (Join-Path $Root "target\x86_64-pc-windows-gnu\release\$BuiltExeName"),
        (Join-Path $env:LOCALAPPDATA "cache\hermes-agent-rs\target-win\x86_64-pc-windows-gnu\release\$BuiltExeName")
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) { $Source = $candidate; break }
    }
}
if ([string]::IsNullOrWhiteSpace($Source) -or -not (Test-Path -LiteralPath $Source)) {
    Write-Error "$BuiltExeName not found. Pass -Source <path> (build it with scripts\windows-build.sh or cargo build --release --target x86_64-pc-windows-gnu; it is staged as $ExeName)."
    exit 1
}

if ([string]::IsNullOrWhiteSpace($DesktopSource)) {
    $desktopCandidates = @(
        (Join-Path $PSScriptRoot $DesktopExeName),
        (Join-Path $Root "dist\windows\hermex-windows-x64\$DesktopExeName"),
        (Join-Path $Root "desktop\tauri\target\release\$DesktopExeName")
    )
    foreach ($candidate in $desktopCandidates) {
        if (Test-Path -LiteralPath $candidate) { $DesktopSource = $candidate; break }
    }
}
if ([string]::IsNullOrWhiteSpace($DesktopSource) -or -not (Test-Path -LiteralPath $DesktopSource)) {
    Write-Error "$DesktopExeName not found. Pass -DesktopSource <path> (build the Tauri shell with desktop.yml or `tauri build --no-bundle`)."
    exit 1
}

$versionFile = Join-Path $Root "packaging\VERSION"
if (Test-Path -LiteralPath $versionFile) {
    $rawVersion = (Get-Content -LiteralPath $versionFile -Raw).Trim()
    $parts = @($rawVersion.Split("."))
    while ($parts.Count -lt 4) { $parts += "0" }
    $msixVersion = ($parts[0..3] -join ".")
    $manifest.Package.Identity.Version = $msixVersion
} else {
    Write-Warning "packaging\VERSION not found; keeping manifest version $($manifest.Package.Identity.Version)"
}
if (Test-Path -LiteralPath $StageDir) { Remove-Item -LiteralPath $StageDir -Recurse -Force }
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null
if (Test-Path -LiteralPath $AssetsDir) { Remove-Item -LiteralPath $AssetsDir -Recurse -Force }
New-Item -ItemType Directory -Path $AssetsDir -Force | Out-Null

$manifestPath = Join-Path $StageDir "AppxManifest.xml"
$manifest.Save($manifestPath)

Copy-Item -LiteralPath $Source -Destination (Join-Path $StageDir $ExeName) -Force
Copy-Item -LiteralPath $DesktopSource -Destination (Join-Path $StageDir $DesktopExeName) -Force
 foreach ($extra in @("install.ps1", "uninstall.ps1", "hermex-tray.ps1", "start-hermex.cmd", "conpty-helper.ps1", "README.md", "MicrosoftEdgeWebView2Setup.exe")) {
     $path = Join-Path $PSScriptRoot $extra
     if (Test-Path -LiteralPath $path) {
         Copy-Item -LiteralPath $path -Destination (Join-Path $StageDir $extra) -Force
     }
 }
 foreach ($notice in @("LICENSE", "THIRD-PARTY-NOTICES.md")) {
     $path = Join-Path $Root $notice
     if (Test-Path -LiteralPath $path) {
         Copy-Item -LiteralPath $path -Destination (Join-Path $StageDir $notice) -Force
     }
 }

$bundledSkills = @(
    (Join-Path $PSScriptRoot "skills"),
    (Join-Path $Root "skills")
) | Where-Object { Test-Path -LiteralPath $_ -PathType Container } | Select-Object -First 1
if ($bundledSkills) {
    Copy-Item -LiteralPath $bundledSkills -Destination (Join-Path $StageDir "skills") -Recurse -Force
} else {
    Write-Warning "Bundled skills directory not found; MSIX package will not include skills."
}

Add-Type -AssemblyName System.Drawing
function New-SolidPng([string]$Path, [int]$Width, [int]$Height, [System.Drawing.Color]$Color) {
    $bitmap = New-Object System.Drawing.Bitmap $Width, $Height
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.Clear($Color)
    $graphics.Dispose()
    $bitmap.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
}
$brand = [System.Drawing.Color]::FromArgb(255, 30, 64, 175)
New-SolidPng (Join-Path $AssetsDir "StoreLogo.png") 50 50 $brand
New-SolidPng (Join-Path $AssetsDir "Square44x44Logo.png") 44 44 $brand
New-SolidPng (Join-Path $AssetsDir "Square150x150Logo.png") 150 150 $brand
New-SolidPng (Join-Path $AssetsDir "Square310x310Logo.png") 310 310 $brand
New-SolidPng (Join-Path $AssetsDir "Wide310x150Logo.png") 310 150 $brand

function Find-MakeAppx {
    if (-not [string]::IsNullOrWhiteSpace($MakeAppxPath)) {
        if (Test-Path -LiteralPath $MakeAppxPath) { return $MakeAppxPath }
        Write-Error "MakeAppx.exe not found at -MakeAppxPath '$MakeAppxPath'."
        exit 2
    }
    $cmd = Get-Command MakeAppx.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $kitsRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
    if (Test-Path -LiteralPath $kitsRoot) {
        $found = Get-ChildItem -LiteralPath $kitsRoot -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending |
            ForEach-Object { Join-Path $_.FullName "x64\MakeAppx.exe" } |
            Where-Object { Test-Path -LiteralPath $_ } |
            Select-Object -First 1
        if ($found) { return $found }
    }
    return $null
}

$makeAppx = Find-MakeAppx
if (-not $makeAppx) {
    [Console]::Error.WriteLine("build-msix: MakeAppx.exe not found.")
    [Console]::Error.WriteLine("Install the Windows 10/11 SDK (or the 'MSIX Packaging Tools' component) and re-run,")
    [Console]::Error.WriteLine("or pass -MakeAppxPath <full path to MakeAppx.exe>.")
    exit 2
}

$outDir = Split-Path -Parent $Output
if ($outDir -and -not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}

& $makeAppx pack /d $StageDir /p $Output /o
if ($LASTEXITCODE -ne 0) {
    Write-Error "MakeAppx.exe failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
}
Write-Host "build-msix: packed $Output"

if ($Sign) {
    if ([string]::IsNullOrWhiteSpace($CertPath) -or -not (Test-Path -LiteralPath $CertPath)) {
        Write-Error "-Sign requires -CertPath pointing to an existing PFX certificate."
        exit 1
    }
    $signTool = (Get-Command signtool.exe -ErrorAction SilentlyContinue)
    if (-not $signTool) {
        $kitsRoot = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
        if (Test-Path -LiteralPath $kitsRoot) {
            $stPath = Get-ChildItem -LiteralPath $kitsRoot -Directory -ErrorAction SilentlyContinue |
                Sort-Object Name -Descending |
                ForEach-Object { Join-Path $_.FullName "x64\signtool.exe" } |
                Where-Object { Test-Path -LiteralPath $_ } |
                Select-Object -First 1
            if ($stPath) { $signTool = [pscustomobject]@{ Source = $stPath } }
        }
    }
    if (-not $signTool) {
        Write-Error "signtool.exe not found; install the Windows SDK or sign manually."
        exit 2
    }
    $signArgs = @("sign", "/fd", "SHA256", "/f", $CertPath)
    if (-not [string]::IsNullOrEmpty($CertPassword)) {
        $signArgs += @("/p", $CertPassword)
    }
    $signArgs += $Output
    & $signTool.Source @signArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Error "signtool.exe failed with exit code $LASTEXITCODE"
        exit $LASTEXITCODE
    }
    Write-Host "build-msix: signed $Output"
}
