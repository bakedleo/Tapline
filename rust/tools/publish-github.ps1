#Requires -Version 7.0
<#
.SYNOPSIS
Copies releases (notes, installers, SHA256SUMS and its signature) from Forgejo to GitHub.

.DESCRIPTION
Forgejo's mirror brings the code and the tags to GitHub, but not the releases. This script adds them. The files stay
byte for byte the same, so the signatures stay valid.

Without -Upload it only shows what it would do. With -Upload it makes each release as a draft, uploads the files,
compares their checksums, and only then publishes it. It never replaces a file that is already on GitHub, and a
second run picks up where a failed one stopped.

The tag has to be on GitHub already (the mirror does that) and has to be the same commit as on Forgejo.

The token needs "Contents: Read and write" for the GitHub repository. It is taken from the environment variable
GITHUB_TOKEN, else from the file that -SaveToken wrote, else the script asks for it. It is never shown.

.EXAMPLE
./publish-github.ps1 OWNER/tapline
Shows what would happen for the newest full release.

.EXAMPLE
./publish-github.ps1 OWNER/tapline -Upload

.EXAMPLE
./publish-github.ps1 OWNER/tapline -Tag v0.3.1, v0.4.0 -Upload
#>
[CmdletBinding(DefaultParameterSetName = 'Newest')]
param(
    # The repository on GitHub, as OWNER/NAME
    [Parameter(Mandatory, Position = 0)][ValidatePattern('^[\w.-]+/[\w.-]+$')][string]$Repository,
    # These releases instead of the newest full one
    [Parameter(Mandatory, ParameterSetName = 'Tags')][string[]]$Tag,
    # Every release, betas and old test builds included
    [Parameter(Mandatory, ParameterSetName = 'All')][switch]$All,
    # Really do it
    [switch]$Upload,
    # Leave new releases as drafts, which only you see on GitHub
    [switch]$Draft,
    # Ask for the token and keep it for the next time, readable only for this Windows user on this PC
    [switch]$SaveToken,
    [string]$ForgejoApi = 'https://git.szehner.com/api/v1/repos/claude/tapline',
    [string]$GitHubApi = 'https://api.github.com'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
$ProgressPreference = 'SilentlyContinue'

$tokenFile = Join-Path $HOME '.tapline\github-token.xml'
$token = $null
if ($SaveToken) {
    $token = Read-Host 'GitHub token' -AsSecureString
    if (-not $token.Length) { throw 'No token given.' }
    New-Item -ItemType Directory -Force (Split-Path $tokenFile) | Out-Null
    $token | Export-Clixml $tokenFile # encrypted by Windows (DPAPI)
}
elseif ($env:GITHUB_TOKEN) { $token = ConvertTo-SecureString $env:GITHUB_TOKEN -AsPlainText -Force }
elseif (Test-Path $tokenFile) { $token = Import-Clixml $tokenFile }
elseif ($Upload) {
    $token = Read-Host 'GitHub token' -AsSecureString
    if (-not $token.Length) { throw 'No token given.' }
}

$github = @{ Headers = @{ Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2026-03-10' } }
if ($token) {
    $github.Authentication = 'Bearer'
    $github.Token = $token
    # only for a test server on this PC
    if ($GitHubApi -match '^http://127\.0\.0\.1:\d+$') { $github.AllowUnencryptedAuthentication = $true }
}
$repo = "$GitHubApi/repos/$Repository"

function Invoke-GitHub([string]$Method, [string]$Uri, $Body) {
    $more = @{}
    if ($null -ne $Body) {
        $more.Body = [Text.Encoding]::UTF8.GetBytes((ConvertTo-Json $Body))
        $more.ContentType = 'application/json; charset=utf-8'
    }
    Invoke-RestMethod @github -Method $Method -Uri $Uri @more
}

# Nothing for "404 Not Found"; every other error stops the script
function Get-GitHub([string]$Uri) {
    try { Invoke-GitHub GET $Uri }
    catch {
        if ($_.Exception.PSObject.Properties['Response'] -and $_.Exception.Response.StatusCode -eq 404) { return }
        throw
    }
}

function Get-Pages([string]$Uri, [int]$Size, [string]$SizeName, [hashtable]$Options) {
    for ($page = 1; ; $page++) {
        $items = @(Invoke-RestMethod @Options -Uri "${Uri}?$SizeName=$Size&page=$page" | ForEach-Object { $_ })
        $items
        if ($items.Count -lt $Size) { return }
    }
}

function Get-Sha256([string]$Path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant() }

# Checksum of a file on GitHub: the one GitHub gives, else that of the downloaded file
function Get-AssetSha256($Asset, [string]$Folder) {
    if ($Asset.PSObject.Properties['digest'] -and "$($Asset.digest)" -match '^sha256:([0-9a-fA-F]{64})$') {
        return $Matches[1].ToLowerInvariant()
    }
    $copy = Join-Path $Folder 'from-github.tmp'
    $options = $github.Clone()
    $options.Headers = $github.Headers.Clone()
    $options.Headers.Accept = 'application/octet-stream'
    Invoke-WebRequest @options -Uri "$repo/releases/assets/$($Asset.id)" -OutFile $copy
    Get-Sha256 $copy
    Remove-Item -LiteralPath $copy
}

# Forgejo: which releases
$forgejo = @(Get-Pages "$ForgejoApi/releases" 50 'limit' @{} | Where-Object { -not $_.draft })
$newest = $forgejo | Where-Object { -not $_.prerelease } | Select-Object -First 1
$releases = @(switch ($PSCmdlet.ParameterSetName) {
    'All' { $forgejo[($forgejo.Count - 1)..0] } # oldest first
    'Tags' {
        foreach ($name in $Tag) {
            $found = $forgejo | Where-Object tag_name -CEQ $name
            if (-not $found) { throw "Forgejo has no release $name." }
            $found
        }
    }
    default { $newest }
})
if (-not $releases) { throw 'Forgejo has no full release yet. Name one with -Tag.' }

# GitHub: what is there
if (-not (Get-GitHub $repo)) {
    throw "GitHub doesn't show $Repository. Check the name, and that the token may use this repository."
}
$existing = @(Get-Pages "$repo/releases" 100 'per_page' $github)

$work = Join-Path ([IO.Path]::GetTempPath()) "tapline-github-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory $work | Out-Null
try {
    foreach ($release in $releases) {
        $name = $release.tag_name
        Write-Host "`n$name ($($release.name))"

        # GitHub would make a missing tag itself, on whatever main is now
        $commit = (Invoke-RestMethod "$ForgejoApi/tags/$name").commit.sha
        $ref = Get-GitHub "$repo/git/ref/tags/$name"
        $target = if ($ref) { $ref.object }
        while ($target -and $target.type -eq 'tag') { $target = (Invoke-GitHub GET "$repo/git/tags/$($target.sha)").object }
        if (-not $target) {
            if ($Upload) { throw "The tag $name isn't on GitHub yet. Let the Forgejo mirror run first." }
            Write-Host "  tag: not on GitHub yet, the Forgejo mirror has to run first"
        }
        elseif ($target.sha -ne $commit) { throw "The tag $name is commit $($target.sha) on GitHub, but $commit on Forgejo." }

        $there = @($existing | Where-Object tag_name -CEQ $name)
        if ($there.Count -gt 1) { throw "GitHub has $($there.Count) releases for $name. Delete the wrong ones there first." }
        $there = if ($there) { $there[0] }
        $assets = if ($there) { @($there.assets) } else { @() }
        Write-Host "  release: $(if (-not $there) { 'new' } elseif ($there.draft) { 'a draft on GitHub' } else { 'already on GitHub' })"

        if (-not $Upload) {
            foreach ($file in $release.assets) {
                $old = $assets | Where-Object name -CEQ $file.name
                $state = if ($old -and $old.state -eq 'uploaded') { 'there (compared with -Upload)' } else { 'to upload' }
                Write-Host ('  {0}: {1}, {2:N1} MB' -f $file.name, $state, ($file.size / 1MB))
            }
            continue
        }

        # Everything from Forgejo first, checked, before GitHub changes
        $folder = Join-Path $work $name
        New-Item -ItemType Directory $folder | Out-Null
        $hashes = @{}
        foreach ($file in $release.assets) {
            if ($file.name -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$') { throw "GitHub would rename the file $($file.name)." }
            $path = Join-Path $folder $file.name
            Invoke-WebRequest -Uri $file.browser_download_url -OutFile $path
            if ((Get-Item -LiteralPath $path).Length -ne $file.size) { throw "$($file.name) didn't arrive complete from Forgejo." }
            $hashes[$file.name] = Get-Sha256 $path
        }
        if ($hashes.ContainsKey('SHA256SUMS')) {
            foreach ($line in Get-Content -LiteralPath (Join-Path $folder 'SHA256SUMS')) {
                if (-not $line.Trim()) { continue }
                if ($line -notmatch '^([0-9a-fA-F]{64}) [ *](.+)$') { throw "SHA256SUMS of $name has a line that isn't a checksum: $line" }
                if ($hashes[$Matches[2]] -ne $Matches[1]) { throw "$($Matches[2]) on Forgejo doesn't match SHA256SUMS." }
            }
            Write-Host '  files from Forgejo match SHA256SUMS'
        }
        else { Write-Host '  no SHA256SUMS in this release, so only the sizes were checked on Forgejo' }

        # The same name with other content is never replaced
        $missing = @()
        foreach ($file in $release.assets) {
            $old = $assets | Where-Object name -CEQ $file.name
            if ($old -and $old.state -eq 'uploaded') {
                if ((Get-AssetSha256 $old $folder) -ne $hashes[$file.name]) {
                    throw "$($file.name) on GitHub is a different file. Nothing was replaced; look at it there first."
                }
                Write-Host "  $($file.name): already there, the same"
            }
            else {
                # an upload that broke off leaves an empty entry, which blocks the name
                if ($old) { Invoke-GitHub DELETE "$repo/releases/assets/$($old.id)" | Out-Null }
                $missing += $file
            }
        }

        if (-not $there) {
            $there = Invoke-GitHub POST "$repo/releases" @{
                tag_name = $name; name = $release.name; body = $release.body; prerelease = $release.prerelease; draft = $true
            }
        }
        $uploadUrl = $there.upload_url -replace '\{.*\}$'
        foreach ($file in $missing) {
            $new = Invoke-RestMethod @github -Method POST -Uri "${uploadUrl}?name=$($file.name)" `
                -ContentType 'application/octet-stream' -InFile (Join-Path $folder $file.name)
            if ($new.name -cne $file.name) { throw "GitHub renamed $($file.name) to $($new.name)." }
            if ((Get-AssetSha256 $new $folder) -ne $hashes[$file.name]) { throw "$($file.name) didn't arrive on GitHub unchanged." }
            Write-Host "  $($file.name): uploaded, checksum matches"
        }

        if ($there.draft -and -not $Draft) {
            $there = Invoke-GitHub PATCH "$repo/releases/$($there.id)" @{
                draft = $false; make_latest = if ($newest -and $name -ceq $newest.tag_name) { 'true' } else { 'false' }
            }
        }
        Write-Host "  $(if ($there.draft) { 'draft' } else { 'published' }): $($there.html_url)"
        Remove-Item -Recurse -LiteralPath $folder
    }
}
finally { Remove-Item -Recurse -Force -LiteralPath $work }
if (-not $Upload) { Write-Host "`nNothing was changed. Add -Upload to do it." }
