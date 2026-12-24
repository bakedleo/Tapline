@echo off
rem Removes the Rust test version of Tapline and starts the installed one again.
title Tapline
fltmc >nul 2>&1
if errorlevel 1 (
    powershell -NoProfile -Command "Start-Process -FilePath $env:ComSpec -Verb RunAs -ArgumentList ('/c \"\"' + '%~f0' + '\"\"')"
    exit /b
)
set "to=%ProgramFiles%\TaplineRust"
echo Removing the test version ...
taskkill /f /im TaplineRust.exe >nul 2>&1
net stop TaplineRust >nul 2>&1
if exist "%to%\TaplineService.exe" "%to%\TaplineService.exe" --uninstall
netsh advfirewall firewall delete rule name="Tapline Rust test" >nul 2>&1
timeout /t 2 /nobreak >nul
del /q "%to%\TaplineService.exe" "%to%\TaplineRust.exe" "%to%\vcruntime140.dll" "%to%\vcruntime140_1.dll" "%to%\msvcp140.dll" >nul 2>&1
rmdir "%to%" >nul 2>&1

sc query Tapline >nul 2>&1
if errorlevel 1 (
    echo The normal Tapline isn't installed on this PC.
) else (
    echo Starting the normal Tapline ...
    net start Tapline
    if exist "%ProgramFiles%\Tapline\Tapline.exe" explorer.exe "%ProgramFiles%\Tapline\Tapline.exe"
)
echo.
echo Done. The settings and logs of the test are still in "%ProgramData%\TaplineRust".
pause
