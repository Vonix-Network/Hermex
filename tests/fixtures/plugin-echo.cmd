@echo off
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$raw = [System.IO.File]::ReadAllText('%~f0'); $marker = '#' + '__HERMES_PS__'; $at = $raw.IndexOf($marker); if ($at -lt 0) { exit 90 }; & ([scriptblock]::Create($raw.Substring($at + $marker.Length)))"
exit /b %ERRORLEVEL%
#__HERMES_PS__
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding($false)

function Append-Utf8([string]$path, [string]$text) {
  if ([string]::IsNullOrEmpty($path)) { return }
  try { [System.IO.File]::AppendAllText($path, $text, $utf8) } catch { }
}

function Write-Utf8([string]$path, [string]$text) {
  if ([string]::IsNullOrEmpty($path)) { return }
  try { [System.IO.File]::WriteAllText($path, $text, $utf8) } catch { }
}

function Send-Reply([string]$json) {
  [Console]::Out.WriteLine($json)
  [Console]::Out.Flush()
}

function Exit-With([int]$code) {
  [Console]::Out.Flush()
  [Console]::Error.Flush()
  [Environment]::Exit($code)
}

# Controls (all optional, supplied through the host environment allowlist):
#   FIXTURE_PLUGIN_NAME   reported name (default plugin-echo)
#   FIXTURE_PLUGIN_VERSION reported version (default 0.1.0)
#   FIXTURE_PROTOCOL      reported protocol (default 1)
#   FIXTURE_CRASH_ON      method that exits 7 with a stderr line
#   FIXTURE_LOG           file that receives one method name per request
#   FIXTURE_PID_FILE      file that receives the child PID
#   FIXTURE_ENV_FILE      file that receives the child environment
#   FIXTURE_CWD_FILE      file that receives the child working directory
$name = $env:FIXTURE_PLUGIN_NAME
if ([string]::IsNullOrEmpty($name)) { $name = 'plugin-echo' }
$version = $env:FIXTURE_PLUGIN_VERSION
if ([string]::IsNullOrEmpty($version)) { $version = '0.1.0' }
$protocol = $env:FIXTURE_PROTOCOL
if ([string]::IsNullOrEmpty($protocol)) { $protocol = '1' }
$crashOn = $env:FIXTURE_CRASH_ON

if ($env:FIXTURE_ENV_FILE) {
  try {
    $pairs = [System.Environment]::GetEnvironmentVariables().GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }
    [System.IO.File]::WriteAllLines($env:FIXTURE_ENV_FILE, [string[]]$pairs, $utf8)
  } catch { }
}
if ($env:FIXTURE_PID_FILE) {
  Write-Utf8 $env:FIXTURE_PID_FILE ("$PID`n")
}
if ($env:FIXTURE_CWD_FILE) {
  try {
    Write-Utf8 $env:FIXTURE_CWD_FILE ([System.IO.Directory]::GetCurrentDirectory() + "`n")
  } catch { }
}

while ($null -ne ($line = [Console]::In.ReadLine())) {
  if ($line -eq '') { continue }
  $idMatch = [regex]::Match($line, '"id"\s*:\s*(\d+)')
  $methodMatch = [regex]::Match($line, '"method"\s*:\s*"([^"]+)"')
  if (-not $methodMatch.Success) { continue }
  $method = $methodMatch.Groups[1].Value
  $id = $null
  if ($idMatch.Success) { $id = $idMatch.Groups[1].Value }
  if ($null -eq $id) { $id = 'null' }
  Append-Utf8 $env:FIXTURE_LOG ($method + "`n")
  if ($crashOn -and $method -ceq $crashOn) {
    [Console]::Error.WriteLine("fixture: intentional crash on $method")
    Exit-With 7
  }
  switch -CaseSensitive ($method) {
    'initialize' {
      $capsMatch = [regex]::Match($line, '"capabilities"\s*:\s*\[([^\]]*)\]')
      $caps = ''
      if ($capsMatch.Success) { $caps = $capsMatch.Groups[1].Value }
      $reply = '{"jsonrpc":"2.0","id":' + $id + ',"result":{"protocol":' + $protocol + ',"name":"' + $name + '","version":"' + $version + '","capabilities":[' + $caps + ']}}'
      Send-Reply $reply
    }
    'tools/list' {
      $reply = '{"jsonrpc":"2.0","id":' + $id + ',"result":{"tools":[{"name":"echo","description":"Echo the provided text.","input_schema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]}}'
      Send-Reply $reply
    }
    'tools/call' {
      $textMatch = [regex]::Match($line, '"text"\s*:\s*"([^"]*)"')
      $text = ''
      if ($textMatch.Success) { $text = $textMatch.Groups[1].Value }
      $reply = '{"jsonrpc":"2.0","id":' + $id + ',"result":{"content":[{"type":"text","text":"' + $text + '"}],"is_error":false}}'
      Send-Reply $reply
    }
    'shutdown' {
      $reply = '{"jsonrpc":"2.0","id":' + $id + ',"result":null}'
      Send-Reply $reply
      Exit-With 0
    }
    'hang' {
      $null = [Console]::In.ReadLine()
      Exit-With 0
    }
    default {
      $reply = '{"jsonrpc":"2.0","id":' + $id + ',"error":{"code":-32601,"message":"unknown method: ' + $method + '"}}'
      Send-Reply $reply
    }
  }
}
