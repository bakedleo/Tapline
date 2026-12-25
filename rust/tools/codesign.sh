#!/bin/bash
# The signature that Windows shows as the publisher, "Zehner Software" (Git Bash):
#   tools/codesign.sh FILE...           signs .exe, .dll and .msi files in place
#   tools/codesign.sh --check FILE...   fails unless all of them are signed with that certificate
# The certificate is shared by several apps. Its key is outside the repository, for one Windows user on one PC;
# anywhere else the files stay unsigned, with a warning. Signing needs PowerShell 7 and the internet (the timestamp).
# Updates don't depend on it: they have their own signature, see sign-release.sh.
set -e
folder=$(cygpath -u "$USERPROFILE")/.zehner-signing
if [ "$1" = --check ]; then
    shift
    if [ $# = 0 ]; then
        echo "no files to check" >&2
        exit 1
    fi
    if [ ! -f "$folder/zehner-software.cer" ]; then
        echo "can't check the signatures: there is no certificate in $folder" >&2
        exit 1
    fi
    for file in "$@"; do
        SIGNED_FILE=$(cygpath -w "$(realpath "$file")") pwsh -NoProfile -Command '
$ErrorActionPreference = "Stop"
$cer = [Security.Cryptography.X509Certificates.X509CertificateLoader]::LoadCertificateFromFile("$HOME\.zehner-signing\zehner-software.cer")
$s = Get-AuthenticodeSignature -LiteralPath $env:SIGNED_FILE
# (UnknownError: this PC does not trust the certificate, which is fine)
$ok = $s.Status -in "Valid", "UnknownError" -and $s.SignerCertificate.Thumbprint -eq $cer.Thumbprint -and $s.TimeStamperCertificate
if (-not $ok) { [Console]::Error.WriteLine("not signed as Zehner Software: $env:SIGNED_FILE ($($s.Status))"); exit 1 }'
    done
    exit 0
fi
if [ ! -f "$folder/zehner-software.pfx.dpapi" ]; then
    echo "WARNING: NOT SIGNED, this PC doesn't have the certificate of Zehner Software: $*" >&2
    exit 0
fi
for file in "$@"; do
    pwsh -NoProfile -File "$(cygpath -w "$folder/codesign.ps1")" -Sign "$(cygpath -w "$(realpath "$file")")"
done
