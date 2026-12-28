@rem Tests the OBS plugin in a stand-in for OBS (harness.cpp), without the service, which must not run meanwhile:
@rem   run.cmd OUTPUT-FOLDER LIBOBS-FOLDER PLUGIN-DLL
@rem LIBOBS-FOLDER as for rust\tools\build-plugin.cmd, which makes PLUGIN-DLL.
@call "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
@setlocal
@set here=%~dp0
@set plugin=%~f3
@set options=/nologo /O2 /MT /W3 /utf-8 /permissive- /wd4201 /wd4244 /wd4267 /DNOMINMAX /D_WIN32_WINNT=0x0A00 /DUNICODE /D_UNICODE /D_CRT_SECURE_NO_WARNINGS
@set inc=/I"%here%..\compat" /I"%here%..\src" /I"%here%..\..\shared\include" /I"%~f2"
@if not exist "%~f1" mkdir "%~f1"
@cd /d "%~f1" || exit /b 1
cl %options% /std:c11 %inc% /LD "%here%fakeobs.c" /Fe:obs.dll || exit /b 1
cl %options% /std:c++20 /EHsc %inc% "%here%harness.cpp" "%here%..\src\overlay-card.cpp" /Fe:harness.exe obs.lib gdiplus.lib shlwapi.lib user32.lib gdi32.lib ole32.lib || exit /b 1
copy /y "%plugin%" tapline-airplay.dll >nul || exit /b 1
.\harness.exe
