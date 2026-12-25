#!/bin/bash
# Writes target/release-<version>/ with the installers, SHA256SUMS and its signature (Git Bash), after
#   tools/package.sh OBS_PLUGIN_FOLDER updates
# The key: %USERPROFILE%\.tapline\release-key.dpapi, which only this Windows user on this PC can read. It goes from
# PowerShell straight into sign-release.mjs, and is never written or shown.
set -e
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [[ $version == *-* ]]; then
    echo "$version is a version to try out: signed for updates, the installed copies could take it" >&2
    exit 1
fi
names=("Tapline-$version-x64-setup.exe")
[ -f "target/Tapline-$version-x64.msi" ] && names+=("Tapline-$version-x64.msi")
dir=target/release-$version
# a release doesn't go out without the signature of Windows, neither the installers nor what is in them
find target/stage -type f \( -iname 'tapline*.exe' -o -iname 'tapline*.dll' \) -print0 | xargs -0 tools/codesign.sh --check
tools/codesign.sh --check "${names[@]/#/target/}"
rm -rf "$dir"
mkdir -p "$dir"
for name in "${names[@]}"; do
    cp "target/$name" "$dir/"
    (cd "$dir" && printf '%s  %s\n' "$(sha256sum "$name" | cut -d' ' -f1)" "$name" >> SHA256SUMS)
done
export SIGN_ARGS="\"$(cygpath -w "$PWD/../tools/sign-release.mjs")\" \"$(cygpath -w "$PWD/$dir/SHA256SUMS")\" $version"
powershell.exe -NoProfile -Command '
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Security
$file = Join-Path $HOME ".tapline\release-key.dpapi"
$key = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($file), $null, "CurrentUser")
$start = New-Object Diagnostics.ProcessStartInfo("node", $env:SIGN_ARGS)
$start.RedirectStandardInput = $true; $start.UseShellExecute = $false
$node = [Diagnostics.Process]::Start($start)
$node.StandardInput.BaseStream.Write($key, 0, $key.Length); $node.StandardInput.Close(); $node.WaitForExit()
[Array]::Clear($key, 0, $key.Length)
exit $node.ExitCode'
ls -la "$dir"
