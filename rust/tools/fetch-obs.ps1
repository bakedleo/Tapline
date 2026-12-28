# Fetches the libobs headers the OBS plugin builds against (a sparse, shallow clone of obs-studio)
# into third_party/obs-studio. Run once; the folder is not committed.
param([string]$Tag = "33.0.3")
$ErrorActionPreference = "Stop"
$dest = Join-Path $PSScriptRoot "..\..\third_party\obs-studio"
if (Test-Path (Join-Path $dest "libobs\obs-module.h")) { Write-Host "libobs headers already in $dest"; exit 0 }
git clone --depth 1 --branch $Tag --filter=blob:none --sparse https://github.com/obsproject/obs-studio.git $dest
git -C $dest sparse-checkout set libobs
