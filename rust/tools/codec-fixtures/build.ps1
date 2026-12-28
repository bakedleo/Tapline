# Regenerates engine/tests/data with FFmpeg from vcpkg:
#   vcpkg install ffmpeg[core,avcodec,swresample]:x64-windows-static
# VcpkgInstalled: the folder "installed" of vcpkg.
param([Parameter(Mandatory)][string]$VcpkgInstalled, [string]$Out = "$PSScriptRoot\..\..\engine\tests\data")
$ErrorActionPreference = 'Stop'
$tmp = Join-Path ([IO.Path]::GetTempPath()) 'tapline-codec-fixtures'
New-Item -ItemType Directory -Force $tmp, $Out | Out-Null
$root = Join-Path $VcpkgInstalled 'x64-windows-static'
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -products * -property installationPath
$libs = 'avcodec.lib swresample.lib avutil.lib bcrypt.lib user32.lib ole32.lib oleaut32.lib strmiids.lib mfuuid.lib mfplat.lib secur32.lib ws2_32.lib advapi32.lib'
$cmd = "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" >nul && cl /nologo /std:c++17 /O2 /EHsc /MT /I`"$root\include`" `"$PSScriptRoot\make_fixtures.cpp`" /Fo`"$tmp\\`" /Fe`"$tmp\make_fixtures.exe`" /link /LIBPATH:`"$root\lib`" $libs"
$bat = Join-Path $tmp 'build.cmd'
Set-Content $bat "@echo off`r`n$cmd" -Encoding ascii
& cmd /c $bat
if ($LASTEXITCODE) { throw 'build failed' }
& "$tmp\make_fixtures.exe" (Resolve-Path $Out).Path
if ($LASTEXITCODE) { throw 'making the files failed' }
