# The Tapline video test: stops the installed Tapline service for the time of the test, lets the test program
# through the firewall in private networks, and takes both back at the end.
#   -Restore    only takes them back (after a closed window or a restart)
#   -DryRun     tells what it would change instead of changing it; the test program itself runs
#   -Seconds N  ends by itself after this time
param([switch]$Restore, [switch]$DryRun, [int]$Seconds = 0)
$ErrorActionPreference = 'Stop'

$service = 'Tapline'
$rule = 'Tapline video test'
$program = Join-Path $PSScriptRoot 'TaplineVideoTest.exe'
$marker = Join-Path $PSScriptRoot 'service-was-stopped.txt'
$logs = Join-Path $PSScriptRoot 'log'
$netsh = Join-Path $env:SystemRoot 'System32\netsh.exe'

function Wait-Enter { if (-not $DryRun) { [void](Read-Host 'Press Enter to close this window') } }

$user = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $DryRun -and -not $user.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    if ($Restore) { $arguments += ' -Restore' }
    if ($Seconds -gt 0) { $arguments += " -Seconds $Seconds" }
    try {
        Start-Process -FilePath (Get-Process -Id $PID).Path -Verb RunAs -ArgumentList $arguments
    } catch {
        Write-Host 'Without administrator rights the test cannot run. Nothing was changed.'
        Wait-Enter
    }
    exit
}

# Makes a change, or tells about it in a dry run.
function Invoke-Change([string]$What, [scriptblock]$Change) {
    if ($DryRun) { Write-Host "(dry run) $What" } else { Write-Host $What; & $Change }
}

function Wait-Service([string]$Status) {
    (Get-Service -Name $service).WaitForStatus($Status, [TimeSpan]::FromSeconds(30))
}

# Everything is tried, whatever fails: $script:restored tells whether all of it worked. After Ctrl+C PowerShell
# stops pipelines and what is written to the output: there are none in here.
function Undo-Changes {
    $script:restored = $true
    if ($Restore) {
        try {
            # (only the one from this folder)
            foreach ($process in @(Get-Process -Name TaplineVideoTest -ErrorAction SilentlyContinue)) {
                if ($process.Path -eq $program) {
                    Invoke-Change 'Ending the test program.' { Stop-Process -InputObject $process -Force }
                }
            }
        } catch { Write-Host "The test program could not be ended: $_"; $script:restored = $false }
    }
    try {
        Invoke-Change 'Removing the firewall rule of the test.' {
            # (netsh fails if there is none, too: what counts is that it's gone)
            $null = & $netsh advfirewall firewall delete rule "name=$rule"
            $null = & $netsh advfirewall firewall show rule "name=$rule"
            if ($LASTEXITCODE -eq 0) { throw 'the rule is still there' }
        }
    } catch { Write-Host "The firewall rule could not be removed: $_"; $script:restored = $false }
    try {
        if (Test-Path -LiteralPath $marker) {
            Invoke-Change 'Starting the Tapline service again.' {
                Start-Service -Name $service
                Wait-Service Running
                Remove-Item -LiteralPath $marker
            }
        }
    } catch { Write-Host "The Tapline service could not be started: $_"; $script:restored = $false }
}

$tested = $false
$failed = $false
try {
    if (-not $Restore) {
        if (-not (Test-Path -LiteralPath $program)) { throw 'TaplineVideoTest.exe is missing. Please extract the whole zip.' }
        Invoke-Change 'Allowing the test program to run (it came from a download).' { Unblock-File -LiteralPath $program }
        $installed = Get-Service -Name $service -ErrorAction SilentlyContinue
        if ($installed -and $installed.Status -ne 'Stopped') {
            Invoke-Change 'Stopping the Tapline service for the time of the test.' {
                # (first, so that it's started again whatever happens)
                Set-Content -LiteralPath $marker -Value 'The test has stopped the Tapline service. "Back to normal.cmd" starts it again.'
                Stop-Service -Name $service -Force
                Wait-Service Stopped
            }
        }
        Invoke-Change 'Letting the test program through the firewall in private networks.' {
            $null = & $netsh advfirewall firewall delete rule "name=$rule"
            $null = & $netsh advfirewall firewall add rule "name=$rule" dir=in action=allow profile=private "program=$program"
            if ($LASTEXITCODE -ne 0) { throw 'The firewall rule could not be added.' }
        }
        $arguments = @('--video-test', $PSScriptRoot)
        if ($Seconds -gt 0) { $arguments += "$Seconds" }
        $tested = $true
        & $program @arguments
        if ($LASTEXITCODE -ne 0) { throw "The test program ended with an error ($LASTEXITCODE)." }
    }
} catch {
    Write-Host "ERROR: $_" -ForegroundColor Red
    $failed = $true
} finally {
    # (also after Ctrl+C)
    Write-Host ''
    Undo-Changes
    if ($restored) {
        Write-Host 'Your installed Tapline is as it was before the test.'
    } else {
        Write-Host 'That did not work completely. Restarting Windows starts Tapline again, too.' -ForegroundColor Red
    }
    if (-not $DryRun -and $tested -and (Test-Path -LiteralPath $logs)) { Start-Process explorer.exe "`"$logs`"" }
}
Wait-Enter
if ($failed -or -not $restored) { exit 1 }
