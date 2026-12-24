@echo off
rem Starts the Rust test version of Tapline instead of the installed one. The installed one stays as it
rem is: after a restart of the PC (or with "Go back to the normal Tapline") it runs again.
title Tapline (Rust test version)
fltmc >nul 2>&1
if errorlevel 1 (
    powershell -NoProfile -Command "Start-Process -FilePath $env:ComSpec -Verb RunAs -ArgumentList ('/c \"\"' + '%~f0' + '\"\"')"
    exit /b
)
set "from=%~dp0"
set "to=%ProgramFiles%\TaplineRust"
if not exist "%from%TaplineService.exe" (
    echo Please unpack the whole zip file first, then start this file from the unpacked folder.
    pause
    exit /b 1
)

echo Stopping the normal Tapline ...
taskkill /f /im Tapline.exe >nul 2>&1
net stop Tapline >nul 2>&1
sc query Tapline 2>nul | find "RUNNING" >nul
if not errorlevel 1 (
    echo The normal Tapline service doesn't stop, so the test can't start.
    pause
    exit /b 1
)

echo Installing the test version in "%to%" ...
taskkill /f /im TaplineRust.exe >nul 2>&1
net stop TaplineRust >nul 2>&1
if exist "%to%\TaplineService.exe" "%to%\TaplineService.exe" --uninstall >nul 2>&1
timeout /t 2 /nobreak >nul
if not exist "%to%" mkdir "%to%"
copy /y "%from%TaplineService.exe" "%to%" >nul || goto failed
copy /y "%from%TaplineRust.exe" "%to%" >nul || goto failed
copy /y "%from%*.dll" "%to%" >nul || goto failed
"%to%\TaplineService.exe" --install || goto failed
rem by hand only: after a restart of the PC the normal Tapline is back
sc config TaplineRust start= demand >nul || goto failed
netsh advfirewall firewall delete rule name="Tapline Rust test" >nul 2>&1
netsh advfirewall firewall add rule name="Tapline Rust test" dir=in action=allow profile=private program="%to%\TaplineService.exe" >nul || goto failed
net start TaplineRust || goto failed
rem (through the Explorer: the app doesn't run as administrator)
explorer.exe "%to%\TaplineRust.exe"
echo.
echo The test version runs now. This window can be closed.
timeout /t 8 >nul
exit /b 0

:failed
echo.
echo That didn't work (the message above says why). Going back to the normal Tapline ...
call "%from%Go back to the normal Tapline.cmd"
exit /b 1
