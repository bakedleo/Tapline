# Writes dist\SHA256SUMS for the release files and signs it with Tapline's release key (dist\SHA256SUMS.minisig).
#   tools/sign-release.ps1 -Version 0.1.18
# The key: %USERPROFILE%\.tapline\release-key.dpapi, readable only by this Windows user on this PC (DPAPI).
# Its public half is built into the updater (modules/updater/src/Minisign.cpp) and in %USERPROFILE%\.tapline\release.pub.
# Back up the key with tools/sign-release.ps1 -ExportKey <file> (asks for a password); without it, users must
# install the next version by hand.
param([string]$Version, [string]$ExportKey)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Security
$repo = Resolve-Path (Join-Path $PSScriptRoot "..")
$dist = Join-Path $repo "dist"
$keyFile = Join-Path $HOME ".tapline\release-key.dpapi"
$key = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($keyFile), $null, "CurrentUser")

if ($ExportKey) {
    # a password-protected copy (AES-256, PBKDF2) for a backup
    $password = Read-Host "Password for the backup" -AsSecureString
    $plain = [Net.NetworkCredential]::new("", $password).Password
    $salt = [Security.Cryptography.RandomNumberGenerator]::GetBytes(16)
    $derive = [Security.Cryptography.Rfc2898DeriveBytes]::new($plain, $salt, 600000, "SHA256")
    $aes = [Security.Cryptography.Aes]::Create(); $aes.Key = $derive.GetBytes(32); $aes.GenerateIV()
    $cipher = $aes.CreateEncryptor().TransformFinalBlock($key, 0, $key.Length)
    [IO.File]::WriteAllBytes($ExportKey, $salt + $aes.IV + $cipher)
    Write-Host "key backup written to $ExportKey"
    return
}
if (-not $Version) { throw "-Version is needed" }
$files = @("Tapline-$Version-x64.msi", "tapline-airplay-obs-plugin-$Version.zip") | ForEach-Object { Join-Path $dist $_ } | Where-Object { Test-Path $_ }
if (-not ($files | Where-Object { $_ -like "*.msi" })) { throw "dist\Tapline-$Version-x64.msi is missing" }
$sums = Join-Path $dist "SHA256SUMS"
$lines = $files | ForEach-Object { "{0}  {1}" -f (Get-FileHash $_ -Algorithm SHA256).Hash.ToLower(), (Split-Path $_ -Leaf) }
[IO.File]::WriteAllText($sums, ($lines -join "`n") + "`n")

$psi = [Diagnostics.ProcessStartInfo]::new("node", "`"$(Join-Path $PSScriptRoot 'sign-release.mjs')`" `"$sums`" $Version")
$psi.RedirectStandardInput = $true; $psi.UseShellExecute = $false
$p = [Diagnostics.Process]::Start($psi)
$p.StandardInput.BaseStream.Write($key, 0, $key.Length); $p.StandardInput.Close(); $p.WaitForExit()
[Array]::Clear($key, 0, $key.Length)
if ($p.ExitCode) { throw "signing failed" }
