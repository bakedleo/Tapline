@echo off
rem Starts test.ps1, which asks for administrator rights.
if not exist "%~dp0test.ps1" goto unpack
if not exist "%~dp0TaplineVideoTest.exe" goto unpack
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0test.ps1"
exit /b
:unpack
echo Please extract the whole zip into a folder first, then start this again from there.
pause
