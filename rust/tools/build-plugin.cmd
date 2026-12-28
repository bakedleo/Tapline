@rem Builds the OBS plugin (obs-plugin\tests\run.cmd tests it):
@rem   build-plugin.cmd OUTPUT-FOLDER LIBOBS-FOLDER VERSION
@rem OUTPUT-FOLDER gets the DLL and "tapline-airplay", the folder for tools\package.sh: OBS 33 takes the DLL at its top,
@rem OBS 30 to 32 the one in bin\64bit. VERSION as in src\tapline-airplay.rc and data\manifest.json.
@rem LIBOBS-FOLDER: "libobs" of the sources of OBS (tools\fetch-obs.ps1 gets them).
@call "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
@setlocal
@set here=%~dp0..\..\obs-plugin
@set out=%~f1
@set inc=/I"%here%\compat" /I"%~f2" /I"%here%\..\shared\include"
@set options=/nologo /c /O2 /MT /W3 /utf-8 /permissive- /Z7 /wd4201 /wd4244 /wd4267 /DNOMINMAX /D_WIN32_WINNT=0x0A00 /DUNICODE /D_UNICODE /DNDEBUG /D_CRT_SECURE_NO_WARNINGS
@if not exist "%out%" mkdir "%out%"
@cd /d "%out%" || exit /b 1
lib /nologo /machine:x64 /def:"%here%\obs.def" /out:obs.lib || exit /b 1
cl %options% /std:c11 %inc% /DTAPLINE_PLUGIN_VERSION=\"%3\" "%here%\src\plugin.c" "%here%\src\tapline-source.c" "%here%\src\tapline-common.c" || exit /b 1
cl %options% /std:c++20 /EHsc %inc% "%here%\src\tapline-overlay.cpp" "%here%\src\overlay-card.cpp" "%here%\src\tapline-video.cpp" || exit /b 1
rc /nologo /fo plugin.res "%here%\src\tapline-airplay.rc" || exit /b 1
link /nologo /dll /debug /pdbaltpath:%%_PDB%% /opt:ref /opt:icf /out:tapline-airplay.dll plugin.obj tapline-source.obj tapline-common.obj tapline-overlay.obj overlay-card.obj tapline-video.obj plugin.res obs.lib gdiplus.lib shlwapi.lib dxguid.lib user32.lib gdi32.lib ole32.lib || exit /b 1
@if exist tapline-airplay rmdir /s /q tapline-airplay
@xcopy /q /e /i "%here%\data" tapline-airplay\data >nul || exit /b 1
@mkdir tapline-airplay\bin\64bit || exit /b 1
@copy /y tapline-airplay.dll tapline-airplay\ >nul || exit /b 1
@copy /y tapline-airplay.dll tapline-airplay\bin\64bit\ >nul || exit /b 1
