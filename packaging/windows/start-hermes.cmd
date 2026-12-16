@echo off
setlocal
rem Start the Hermes Agent gateway hidden in the background and open the dashboard.
rem Port: set HERMES_DASHBOARD_PORT before running, or edit the default below.

set "HERMES_EXE=%~dp0hermes-agent-rs.exe"
if not exist "%HERMES_EXE%" set "HERMES_EXE=%LOCALAPPDATA%\Programs\Hermes\hermes-agent-rs.exe"
if not exist "%HERMES_EXE%" (
    echo Hermes Agent: hermes-agent-rs.exe not found beside this script, in %%LOCALAPPDATA%%\Programs\Hermes, or on PATH.
    exit /b 1
)

set "HERMES_PORT=%HERMES_DASHBOARD_PORT%"
if "%HERMES_PORT%"=="" set "HERMES_PORT=9120"

powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath $env:HERMES_EXE -ArgumentList 'gateway','run' -WindowStyle Hidden -WorkingDirectory (Split-Path -Parent $env:HERMES_EXE)"
if errorlevel 1 (
    echo Hermes Agent: failed to start the gateway.
    exit /b 1
)

start "" "http://127.0.0.1:%HERMES_PORT%"
endlocal
