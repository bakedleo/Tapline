#!/bin/bash
# Makes the installer of the Rust version from the optimized programs (Git Bash):
#   cargo build --release && tools/package.sh OBS_PLUGIN_FOLDER
# OBS_PLUGIN_FOLDER: "tapline-airplay" of the released 0.1.26 (see installer/Tapline.wxs), e.g. unpacked with
#   msiexec /a Tapline-0.1.26-x64.msi /qn TARGETDIR=...   (PFiles64\Tapline\obs-plugin\tapline-airplay)
# Not for the releases page: the installed copies would take it as an update.
set -e
plugin=$(realpath "$1")
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
stage=target/stage
out=target/Tapline-Rust-test-$version-x64.msi
rm -rf "$stage" "$out"
mkdir -p "$stage/obs-plugin"
cp target/release/TaplineService.exe target/release/Tapline.exe "$stage/"
cp ../LICENSE "$stage/LICENSE.txt"
cp -r "$plugin" "$stage/obs-plugin/tapline-airplay"
# the Visual C++ runtime, next to the programs
crt=$(ls -d "/c/Program Files (x86)/Microsoft Visual Studio/2022/"*/VC/Redist/MSVC/*/x64/*.CRT | tail -n 1)
cp "$crt/vcruntime140.dll" "$crt/vcruntime140_1.dll" "$crt/msvcp140.dll" "$stage/"
wix build installer/Tapline.wxs -arch x64 -d "Version=$version" -d "StageDir=$(cygpath -w "$PWD/$stage")" \
    -d "IconFile=$(cygpath -w "$PWD/app/ui/assets/Tapline.ico")" -ext WixToolset.Firewall.wixext \
    -ext WixToolset.Util.wixext -ext WixToolset.UI.wixext -pdbtype none -o "$out"
ls -la "$out"
# (some browsers and chats refuse an .msi)
powershell.exe -NoProfile -Command "Compress-Archive -Force '$(cygpath -w "$PWD/$out")' '$(cygpath -w "$PWD/${out%.msi}.zip")'"
ls -la "${out%.msi}.zip"
