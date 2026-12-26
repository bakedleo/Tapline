@rem usage: build.cmd OUTPUT-FOLDER LIBOBS-FOLDER PLUGIN-DLL
call "%ProgramFiles(x86)%\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" >nul
set here=%~dp0
set inc=/I"%here%..\..\..\tests\obs-harness" /I"%here%..\..\..\tests\obs-harness\compat" /I"%here%..\..\..\obs-plugin\compat" /I%2
cd /d %1
cl /nologo /c /O2 /MD /std:c11 /D_CRT_SECURE_NO_WARNINGS %inc% "%here%obs.c" || exit /b 1
cl /nologo /c /O2 /MD /EHsc /std:c++20 %inc% "%here%gfx.cpp" || exit /b 1
link /nologo /dll /out:obs.dll obs.obj gfx.obj user32.lib d3d11.lib || exit /b 1
cl /nologo /O2 /MD /EHsc /std:c++20 %inc% "%here%main.cpp" /Fe:obs-live.exe obs.lib || exit /b 1
cl /nologo /O2 /MD /EHsc /std:c++20 /D_CRT_SECURE_NO_WARNINGS %inc% "%here%video.cpp" /Fe:obs-live-video.exe obs.lib winmm.lib || exit /b 1
copy /y %3 . >nul
