@echo off
setlocal
rem Start the Hermex gateway hidden in the background and open the dashboard.
rem Port: set HERMES_DASHBOARD_PORT before running, or edit the default below.

set "HERMEX_EXE=%~dp0hermex.exe"
if not exist "%HERMEX_EXE%" set "HERMEX_EXE=%LOCALAPPDATA%\Programs\Hermex\hermex.exe"
if not exist "%HERMEX_EXE%" (
    echo Hermex: hermex.exe not found beside this script, in %%LOCALAPPDATA%%\Programs\Hermex, or on PATH.
    exit /b 1
)

if "%HERMEX_HOME%"=="" set "HERMEX_HOME=%USERPROFILE%\.hermex"

set "HERMEX_PORT=%HERMES_DASHBOARD_PORT%"
if "%HERMEX_PORT%"=="" set "HERMEX_PORT=9120"

powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath $env:HERMEX_EXE -ArgumentList 'gateway','run' -WindowStyle Hidden -WorkingDirectory (Split-Path -Parent $env:HERMEX_EXE)"
if errorlevel 1 (
    echo Hermex: failed to start the gateway.
    exit /b 1
)

start "" "http://127.0.0.1:%HERMEX_PORT%"
endlocal
