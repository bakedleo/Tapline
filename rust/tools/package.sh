#!/bin/bash
# Makes the zip of the test version from the optimized programs (Git Bash):
#   cargo build --release && tools/package.sh
set -e
cd "$(dirname "$0")/.."
name=Tapline-Rust-test
out=target/$name
rm -rf "$out" "$out.zip"
mkdir -p "$out"
cp target/release/TaplineService.exe target/release/TaplineRust.exe "$out/"
cp test-package/*.* "$out/"
cp ../LICENSE "$out/LICENSE.txt"
# the Visual C++ runtime, next to the programs
crt=$(ls -d "/c/Program Files (x86)/Microsoft Visual Studio/2022/"*/VC/Redist/MSVC/*/x64/*.CRT | tail -n 1)
cp "$crt/vcruntime140.dll" "$crt/vcruntime140_1.dll" "$crt/msvcp140.dll" "$out/"
powershell -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$out")' -DestinationPath '$(cygpath -w "$out.zip")'"
ls -la "$out" "$out.zip"
