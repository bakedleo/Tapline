# Builds dist\Tapline-<version>-x64.msi: native build, app publish, staging, WiX.
#   installer/build-installer.ps1 [-SkipNative]
# Needs: tools/build.ps1 prerequisites, and the WiX 5 tool: dotnet tool install --global wix --version 5.0.2
#        plus: wix extension add -g WixToolset.Firewall.wixext/5.0.2 WixToolset.Util.wixext/5.0.2 WixToolset.UI.wixext/5.0.2
param([switch]$SkipNative, [string]$Version = "0.1.0")
$ErrorActionPreference = "Stop"
$repo = Resolve-Path (Join-Path $PSScriptRoot "..")
$dist = Join-Path $repo "dist"
$stage = Join-Path $dist "stage"
$native = Join-Path $repo "out\build\x64-release"

if (-not $SkipNative) { & (Join-Path $repo "tools\build.ps1") }

if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force $stage | Out-Null

dotnet publish (Join-Path $repo "app\Tapline.App\Tapline.App.csproj") -c Release -r win-x64 -p:Platform=x64 -o $stage
if ($LASTEXITCODE) { throw "app publish failed" }
Get-ChildItem $stage -Filter *.pdb -Recurse | Remove-Item

Copy-Item (Join-Path $native "service\TaplineService.exe") $stage
$plugin = Join-Path $stage "obs-plugin\tapline-airplay"
New-Item -ItemType Directory -Force (Join-Path $plugin "bin\64bit") | Out-Null
Copy-Item (Join-Path $native "obs-plugin\tapline-airplay.dll") (Join-Path $plugin "bin\64bit")
Copy-Item (Join-Path $repo "obs-plugin\data") $plugin -Recurse

# a zip of the plugin alone, for portable OBS users
$zip = Join-Path $dist "tapline-airplay-obs-plugin-$Version.zip"
if (Test-Path $zip) { Remove-Item $zip }
Compress-Archive -Path $plugin -DestinationPath $zip

$msi = Join-Path $dist "Tapline-$Version-x64.msi"
wix build (Join-Path $PSScriptRoot "Tapline.wxs") -arch x64 -d "Version=$Version" -d "StageDir=$stage" `
    -ext WixToolset.Firewall.wixext -ext WixToolset.Util.wixext -ext WixToolset.UI.wixext -o $msi
if ($LASTEXITCODE) { throw "wix build failed" }
Write-Host "built $msi and $zip"
