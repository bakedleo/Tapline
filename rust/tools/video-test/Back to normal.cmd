@echo off
rem Only needed if the test window was closed instead of ended with Enter.
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0test.ps1" -Restore
