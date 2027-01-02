@echo off
setlocal DisableDelayedExpansion
set "APPDATA=%~dp0perfil\Roaming"
set "LOCALAPPDATA=%~dp0perfil\Local"
for /d %%D in ("%~dp0Shadowless-*") do set "INSTALL=%%~fD"
if "%~1"=="" (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0Collect-Diagnostics.ps1" -InstallDir "%INSTALL%"
) else (
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0Collect-Diagnostics.ps1" -InstallDir "%INSTALL%" -Clip "%~1"
)
pause
