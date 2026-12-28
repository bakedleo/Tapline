#Requires -Version 7.0
<#
.SYNOPSIS
Puts releases (notes, installers, SHA256SUMS and its signature) from git.szehner.com on GitHub too.

.DESCRIPTION
The mirror of Forgejo brings the commits and the tags to GitHub, but not the releases. This script adds them. The
files stay byte for byte the same, so the signatures stay valid.

-SetToken asks for the address of the GitHub repository and for a token, and keeps them. The token is a fine-grained
one for this repository, with "Contents: Read and write". It is kept outside the repository, encrypted by Windows for
this user on this PC, and is never printed.

-Tag waits for the mirror, makes the release as a draft, uploads the files, compares their checksums, and only then
publishes it. It never replaces a file that is already on GitHub, and a second run picks up where a failed one
stopped. With -Show nothing changes on GitHub.

.EXAMPLE
github.ps1 -SetToken

.EXAMPLE
github.ps1 -Tag v1.0.0

.EXAMPLE
github.ps1 -Tag v1.0.0 -Show
Only shows what would happen.
#>
param(
    # Ask for the address of the GitHub repository and for the token, and keep them
    [Parameter(Mandatory, ParameterSetName = 'SetToken')][switch]$SetToken,
    # The releases to put on GitHub
    [Parameter(Mandatory, ParameterSetName = 'Tag')][ValidatePattern('^v\d+\.\d+\.\d+(-[\w.]+)?$')][string[]]$Tag,
    # Only show what would happen
    [Parameter(ParameterSetName = 'Tag')][switch]$Show,
    # Leave a new release as a draft, which only you see on GitHub
    [Parameter(ParameterSetName = 'Tag')][switch]$Draft,
    # How long to wait for the mirror to bring the tag
    [Parameter(ParameterSetName = 'Tag')][int]$WaitSeconds = 300,
    # Another address is for tests with a stand-in on this PC
    [ValidatePattern('^(https://api\.github\.com|http://127\.0\.0\.1:\d+)$')][string]$GitHubApi = 'https://api.github.com'
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 3
$ProgressPreference = 'SilentlyContinue'

$ForgejoApi = 'https://git.szehner.com/api/v1/repos/claude/tapline'
$preset = 'https://github.com/bakedleo/Tapline'
$kept = Join-Path $HOME '.tapline\github.json'

function Get-GitHubOptions([securestring]$Token) {
    @{
        Headers = @{ Accept = 'application/vnd.github+json'; 'X-GitHub-Api-Version' = '2026-03-10' }
        UserAgent = 'tapline-release'; Authentication = 'Bearer'; Token = $Token
        AllowUnencryptedAuthentication = $GitHubApi -ne 'https://api.github.com' # (the stand-in)
    }
}

function Invoke-GitHub([string]$Method, [string]$Uri, $Body) {
    $more = @{}
    if ($null -ne $Body) {
        $more.Body = [Text.Encoding]::UTF8.GetBytes((ConvertTo-Json $Body))
        $more.ContentType = 'application/json; charset=utf-8'
    }
    try { Invoke-RestMethod @github -Method $Method -Uri $Uri @more }
    catch {
        $code = if ($_.Exception.PSObject.Properties['Response'] -and $_.Exception.Response) { [int]$_.Exception.Response.StatusCode }
        if ($code -eq 401) { throw 'GitHub: the token is wrong or has expired. Set a new one with -SetToken.' }
        if ($code -eq 403) { throw "GitHub: the token may not do this ($Method $Uri)." }
        throw
    }
}

# Nothing for "404 Not Found"; every other error stops the script
function Get-GitHub([string]$Uri) {
    try { Invoke-GitHub GET $Uri }
    catch {
        if ($_.Exception.PSObject.Properties['Response'] -and $_.Exception.Response -and $_.Exception.Response.StatusCode -eq 404) { return }
        throw
    }
}

if ($SetToken) {
    $where = "$(Read-Host "Address of the GitHub repository (Enter for $preset)")".Trim()
    if (-not $where) { $where = $preset }
    if ($where -notmatch '^(?:https://github\.com/)?([\w.-]+/[\w.-]+?)(?:\.git)?/?$') { throw 'That is no address of a GitHub repository.' }
    $name = $Matches[1]
    $token = Read-Host "Token (it does not show while you paste it)" -AsSecureString
    if (-not $token -or -not $token.Length) { throw 'No token entered.' }
    $github = Get-GitHubOptions $token
    $found = Get-GitHub "$GitHubApi/repos/$name"
    if (-not $found) { throw "This token does not reach $name." }
    if (-not ($found.PSObject.Properties['permissions'] -and $found.permissions.push)) { throw "This token cannot write to $name." }
    New-Item -ItemType Directory -Force (Split-Path $kept) | Out-Null
    @{ repo = $found.full_name; token = ($token | ConvertFrom-SecureString) } | ConvertTo-Json | Set-Content $kept -Encoding utf8
    Write-Host "Saved. Releases go to https://github.com/$($found.full_name) from now on."
    return
}

if (-not (Test-Path $kept)) { throw "No GitHub token yet: run pwsh -File $PSCommandPath -SetToken" }
$set = Get-Content $kept -Raw | ConvertFrom-Json
$Repository = $set.repo
$github = Get-GitHubOptions ($set.token | ConvertTo-SecureString)
$repo = "$GitHubApi/repos/$Repository"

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
$releases = @(foreach ($name in $Tag) {
    $found = $forgejo | Where-Object tag_name -CEQ $name
    if (-not $found) { throw "Forgejo has no release $name." }
    $found
})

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
        $until = (Get-Date).AddSeconds($Show ? 0 : $WaitSeconds)
        while (-not ($ref = Get-GitHub "$repo/git/ref/tags/$name") -and (Get-Date) -lt $until) {
            Write-Host '  waiting for the mirror to bring the tag'
            Start-Sleep 15
        }
        $target = if ($ref) { $ref.object }
        while ($target -and $target.type -eq 'tag') { $target = (Invoke-GitHub GET "$repo/git/tags/$($target.sha)").object }
        if (-not $target) {
            if (-not $Show) { throw "The tag $name isn't on GitHub yet: the mirror has not run." }
            Write-Host "  tag: not on GitHub yet, the Forgejo mirror has to run first"
        }
        elseif ($target.sha -ne $commit) { throw "The tag $name is commit $($target.sha) on GitHub, but $commit on Forgejo." }

        $there = @($existing | Where-Object tag_name -CEQ $name)
        if ($there.Count -gt 1) { throw "GitHub has $($there.Count) releases for $name. Delete the wrong ones there first." }
        $there = if ($there) { $there[0] }
        $assets = if ($there) { @($there.assets) } else { @() }
        Write-Host "  release: $(if (-not $there) { 'new' } elseif ($there.draft) { 'a draft on GitHub' } else { 'already on GitHub' })"

        if ($Show) {
            foreach ($file in $release.assets) {
                $old = $assets | Where-Object name -CEQ $file.name
                $state = if ($old -and $old.state -eq 'uploaded') { 'there (compared when uploading)' } else { 'to upload' }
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
if ($Show) { Write-Host "`nNothing was changed. Leave -Show out to do it." }
