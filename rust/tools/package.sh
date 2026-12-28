#!/bin/bash
# Makes the installer of the Rust version (Git Bash):
#   tools/package.sh OBS_PLUGIN_FOLDER [updates [msi]]
# Needs Inno Setup 6, and for a release WiX 5 (`wix`, with its extensions Firewall, UI and Util). OBS_PLUGIN_FOLDER: "tapline-airplay" with a DLL of
#   tools/build-plugin.cmd (the source "Tapline Video" needs it), or that of the released 0.1.27, e.g. unpacked with
#   msiexec /a Tapline-0.1.27-x64.msi /qn TARGETDIR=...   (PFiles64\Tapline\obs-plugin\tapline-airplay)
# Without "updates" it is a test build: not for the releases page, the installed copies would take it as an update.
# With "msi" it also makes the MSI that brings 0.1.x here (installer/Bridge.wxs). 0.3.1 has one, so the others don't
# need it. After "updates" comes tools/sign-release.sh, but not for a version to try out ("0.4.0-beta.1"), see README.md.
# Tapline's programs and the installers are signed as "Zehner Software", if this PC can do that (tools/codesign.sh).
set -e
plugin=$(realpath "$1")
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
stage=target/stage
out=Tapline-Rust-test-$version-x64-setup
features=()
defines=()
if [ "$2" = updates ]; then
    out=Tapline-$version-x64-setup
    features=(--features tapline-service/updates,tapline-app/updates)
    defines=(//DUpdates)
fi
# The programs hold the paths of source files, for messages about errors: without the folders of this PC, which
# have the name of its user. (The variable takes the place of the flags in .cargo/config.toml; its parts are
# separated by the character 1F, and the last path that fits counts.)
home=$(cygpath -w "$HOME")
flags=(-C target-feature=+crt-static "--remap-path-prefix=$home=home" "--remap-path-prefix=$(cygpath -w "$(realpath ..)")=tapline"
    "--remap-path-prefix=$(cygpath -w "${CARGO_HOME:-$HOME/.cargo}")=cargo")
CARGO_ENCODED_RUSTFLAGS=$(IFS=$'\x1f'; echo "${flags[*]}") cargo build --release -j 7 "${features[@]}"
rm -rf "$stage" "target/$out.exe" "target/$out.zip" "target/Tapline-$version-x64.msi"
mkdir -p "$stage/obs-plugin"
cp target/release/TaplineService.exe target/release/Tapline.exe "$stage/"
cp ../LICENSE "$stage/LICENSE.txt"
cp screen/LICENSE-Porchlight.txt "$stage/"
# the notices of everything that is in the programs; the app opens them from its page "About"
node tools/licenses.mjs "$(cygpath -w "$PWD/$stage")"
cp -r "$plugin" "$stage/obs-plugin/tapline-airplay"
# (the programs run on every PC as they are, see .cargo/config.toml)
if grep -qiaE "vcruntime140|msvcp140" "$stage"/*.exe; then
    echo "the programs need the Visual C++ runtime as files" >&2
    exit 1
fi
for file in "$stage"/*.exe; do
    if tr -d '\0' < "$file" | grep -qiaF -e "$home" -e "${home//\\//}"; then
        echo "$file holds paths of this PC's user" >&2
        exit 1
    fi
done
# before they go into the installers; only Tapline's own files
find "$stage" -type f \( -iname 'tapline*.exe' -o -iname 'tapline*.dll' \) -print0 | xargs -0 tools/codesign.sh
iscc="$LOCALAPPDATA/Programs/Inno Setup 6/ISCC.exe"
[ -f "$iscc" ] || iscc="/c/Program Files (x86)/Inno Setup 6/ISCC.exe"
"$iscc" //Qp "${defines[@]}" "//DAppVer=$version" "//DStageDir=$(cygpath -w "$PWD/$stage")" \
    "//DOutDir=$(cygpath -w "$PWD/target")" "//DOutName=$out" "$(cygpath -w "$PWD/installer/Tapline.iss")"
tools/codesign.sh "target/$out.exe"
if [ "$2" = updates ] && [ "$3" = msi ]; then
    wix build installer/Bridge.wxs -arch x64 -d "Version=$version" -d "StageDir=$(cygpath -w "$PWD/$stage")" \
        -d "IconFile=$(cygpath -w "$PWD/app/ui/assets/Tapline.ico")" -ext WixToolset.Firewall.wixext \
        -ext WixToolset.Util.wixext -ext WixToolset.UI.wixext -pdbtype none -o "target/Tapline-$version-x64.msi"
    tools/codesign.sh "target/Tapline-$version-x64.msi"
fi
# (some browsers and chats refuse a program)
powershell.exe -NoProfile -Command "Compress-Archive -Force '$(cygpath -w "$PWD/target/$out.exe")' '$(cygpath -w "$PWD/target/$out.zip")'"
ls -la "target/$out.exe" "target/$out.zip"
