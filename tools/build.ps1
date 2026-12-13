# Builds the native parts (engine, core, service, OBS plugin, tests) with the VS 2022 Build Tools.
#   tools/build.ps1 [-Preset x64-release] [-Test]
# Needs: VS 2022 Build Tools (C++), vcpkg (VCPKG_ROOT, default ..\vcpkg next to the repo).
param([string]$Preset = "x64-release", [switch]$Test)
$ErrorActionPreference = "Stop"
$repo = Resolve-Path (Join-Path $PSScriptRoot "..")
if (-not $env:TAPLINE_VCPKG_INSTALLED) { $env:TAPLINE_VCPKG_INSTALLED = Join-Path (Split-Path $repo) "vcpkg_installed" }

if (-not $env:VCINSTALLDIR) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = if (Test-Path $vswhere) { & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath } else {
        @("Community","Professional","Enterprise","BuildTools") | ForEach-Object { "${env:ProgramFiles(x86)}\Microsoft Visual Studio\2022\$_"; "${env:ProgramFiles}\Microsoft Visual Studio\2022\$_" } | Where-Object { Test-Path (Join-Path $_ "Common7\Tools\Launch-VsDevShell.ps1") } | Select-Object -First 1 }
    & (Join-Path $vs "Common7\Tools\Launch-VsDevShell.ps1") -Arch amd64 -HostArch amd64 -SkipAutomaticLocation | Out-Null
}
# the VS dev shell points VCPKG_ROOT at its own copy: use TAPLINE_VCPKG_ROOT or ..\vcpkg
if ($env:TAPLINE_VCPKG_ROOT) { $env:VCPKG_ROOT = $env:TAPLINE_VCPKG_ROOT }
elseif (Test-Path (Join-Path $repo "..\vcpkg\vcpkg.exe")) { $env:VCPKG_ROOT = (Resolve-Path (Join-Path $repo "..\vcpkg")).Path }
& (Join-Path $PSScriptRoot "fetch-obs.ps1")
Push-Location $repo
try {
    cmake --preset $Preset
    if ($LASTEXITCODE) { throw "configure failed" }
    cmake --build --preset $Preset
    if ($LASTEXITCODE) { throw "build failed" }
    if ($Test) {
        ctest --test-dir "out/build/$Preset" --output-on-failure
        if ($LASTEXITCODE) { throw "tests failed" }
    }
} finally { Pop-Location }
