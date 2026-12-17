@echo off
setlocal
rem Start the Hermex dashboard hidden in the background; the dashboard command opens the browser.
rem Port: set HERMEX_DASHBOARD_PORT (or HERMES_DASHBOARD_PORT) before running, default 9120.

set "HERMEX_EXE=%~dp0hermex.exe"
if not exist "%HERMEX_EXE%" set "HERMEX_EXE=%LOCALAPPDATA%\Programs\Hermex\hermex.exe"
if not exist "%HERMEX_EXE%" (
    echo Hermex: hermex.exe not found beside this script, in %%LOCALAPPDATA%%\Programs\Hermex, or on PATH.
    exit /b 1
)

if "%HERMEX_HOME%"=="" set "HERMEX_HOME=%USERPROFILE%\.hermex"
set "HERMEX_PORT=%HERMEX_DASHBOARD_PORT%"
if "%HERMEX_PORT%"=="" set "HERMEX_PORT=%HERMES_DASHBOARD_PORT%"
if "%HERMEX_PORT%"=="" set "HERMEX_PORT=9120"

powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath $env:HERMEX_EXE -ArgumentList 'dashboard','--port',$env:HERMEX_PORT -WindowStyle Hidden -WorkingDirectory (Split-Path -Parent $env:HERMEX_EXE)"
if errorlevel 1 (
    echo Hermex: failed to start the dashboard.
    exit /b 1
)
endlocal
