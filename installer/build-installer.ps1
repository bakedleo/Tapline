# Builds dist\Tapline-<version>-x64.msi: native build, app publish, staging, WiX.
#   installer/build-installer.ps1 [-SkipNative]
# Needs: tools/build.ps1 prerequisites, and the WiX 5 tool: dotnet tool install --global wix --version 5.0.2
#        plus: wix extension add -g WixToolset.Firewall.wixext/5.0.2 WixToolset.Util.wixext/5.0.2 WixToolset.UI.wixext/5.0.2
param([switch]$SkipNative, [string]$Version = "0.1.1")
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
# dotnet publish leaves out the app's own XAML resources (Tapline.pri and the compiled .xbf pages) for an
# unpackaged WinUI app; without them the app crashes at start (0xc000027b in Microsoft.UI.Xaml.dll).
# Copy them from the build output the publish just made.
$built = Join-Path $repo "app\Tapline.App\bin\x64\Release\net11.0-windows10.0.22621.0\win-x64"
Copy-Item (Join-Path $built "Tapline.pri") $stage -Force
Get-ChildItem $built -Filter *.xbf -Recurse | ForEach-Object {
    $rel = $_.FullName.Substring($built.Length + 1)
    $dest = Join-Path $stage $rel
    New-Item -ItemType Directory -Force (Split-Path $dest) | Out-Null
    Copy-Item $_.FullName $dest -Force
}
# smoke test: the staged app must still be running a few seconds after start
$probe = Start-Process (Join-Path $stage "Tapline.exe") -ArgumentList "--tray" -PassThru
Start-Sleep 6
if ($probe.HasExited) { throw "staged Tapline.exe exited at start (code $($probe.ExitCode))" }
Stop-Process -Id $probe.Id -Force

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
