# Makes a password-protected backup of Tapline's release key (AES-256, PBKDF2):
#   pwsh tools/export-release-key.ps1 FILE
# The key signs the releases (sign-release.sh). It is in %USERPROFILE%\.tapline\release-key.dpapi, readable only by this
# Windows user on this PC; its public half is in service/src/updates/signature.rs. Without it, users must
# install the next version by hand.
param([Parameter(Mandatory)][string]$File)
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Security
$keyFile = Join-Path $HOME ".tapline\release-key.dpapi"
$key = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($keyFile), $null, "CurrentUser")
$password = Read-Host "Password for the backup" -AsSecureString
$plain = [Net.NetworkCredential]::new("", $password).Password
$salt = [Security.Cryptography.RandomNumberGenerator]::GetBytes(16)
$derive = [Security.Cryptography.Rfc2898DeriveBytes]::new($plain, $salt, 600000, "SHA256")
$aes = [Security.Cryptography.Aes]::Create(); $aes.Key = $derive.GetBytes(32); $aes.GenerateIV()
$cipher = $aes.CreateEncryptor().TransformFinalBlock($key, 0, $key.Length)
[IO.File]::WriteAllBytes($File, $salt + $aes.IV + $cipher)
[Array]::Clear($key, 0, $key.Length)
Write-Host "key backup written to $File"
