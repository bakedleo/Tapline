#!/bin/bash
# Makes the portable video test (Git Bash): tools/package-video-test.sh
# Not for the releases page: it's an experiment, and the installed copies would take it as an update.
set -e
cd "$(dirname "$0")/.."
if [ -n "$(git status --porcelain)" ]; then
    echo "there are uncommitted changes" >&2
    exit 1
fi
TAPLINE_COMMIT=$(git rev-parse --short HEAD)
export TAPLINE_COMMIT
name=Tapline-video-test-2
stage=target/video-test-stage
cargo build --release -j 4 -p tapline-service --features screen-window
rm -rf "$stage" "target/$name.zip"
mkdir -p "$stage"
cp target/release/TaplineService.exe "$stage/TaplineVideoTest.exe"
for file in "Start test.cmd" "Back to normal.cmd" "Read me.txt" test.ps1; do
    sed 's/\r*$/\r/' "tools/video-test/$file" > "$stage/$file"
done
sed 's/\r*$/\r/' ../LICENSE > "$stage/LICENSE.txt"
# (it runs on every PC as it is, see .cargo/config.toml)
if grep -qiaE "vcruntime140|msvcp140" "$stage/TaplineVideoTest.exe"; then
    echo "the program needs the Visual C++ runtime as files" >&2
    exit 1
fi
powershell.exe -NoProfile -Command "Compress-Archive -Force -Path '$(cygpath -w "$PWD/$stage")\\*' -DestinationPath '$(cygpath -w "$PWD/target/$name.zip")'"
sha256sum "target/$name.zip"
