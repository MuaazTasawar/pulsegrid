<#
.SYNOPSIS
  Runs one delivery benchmark across several load machines (loadgen agents)
  and saves the merged result.

.DESCRIPTION
  Each load machine runs `loadgen agent` (see docs/benchmarks.md, "Across
  several machines"). This script runs `loadgen conduct` against them: every
  agent registers and connects -Devices devices, they all start together,
  each sends -Alerts measured alerts, and the merged result (latency
  histograms added together, deliveries counted across machines) is printed
  and saved under bench-results\ in the same format as bench.ps1, so
  bench-summary.ps1 reads it too.

  The token is read from LOADGEN_TOKEN unless -Token is given; it must match
  the agents' token.

.EXAMPLE
  $env:LOADGEN_TOKEN = '...'
  .\scripts\bench-cluster.ps1 -Agents http://10.0.0.11:9600, http://10.0.0.12:9600 -Devices 5000 -Alerts 30 -IntervalMs 1000
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string[]]$Agents,
    # Devices per agent.
    [int]$Devices = 5000,
    # Measured alerts per agent.
    [int]$Alerts = 30,
    [int]$WarmupAlerts = 3,
    # Pause between alerts, per agent: the total alert rate is agents / interval.
    [int]$IntervalMs = 1000,
    [double]$SpreadMeters = 3000,
    [double]$RadiusMeters = 5000,
    [double]$Lat = 24.7852,
    [double]$Lon = 67.0011,
    # Devices each agent sets up at once.
    [int]$SetupConcurrency = 128,
    [int]$ReplayWaitSecs = 300,
    [int]$DrainSecs = 10,
    [int]$PrepareTimeoutSecs = 1800,
    [string]$Token,
    # A short description of the hosts, saved with the result.
    [string]$Machines = '',
    [string]$OutFile,
    [switch]$NoLoadgenBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Step($text) { Write-Host "-> $text" -ForegroundColor Cyan }
function Fail($text) { Write-Host "FAILED: $text" -ForegroundColor Red; exit 1 }

if ($Token) { $env:LOADGEN_TOKEN = $Token }
if (-not $env:LOADGEN_TOKEN) { Fail "set LOADGEN_TOKEN (or pass -Token) to the agents' token" }

if (-not $NoLoadgenBuild) {
    Step "building loadgen (release)"
    & cargo build --release -p loadgen
    if ($LASTEXITCODE -ne 0) { Fail "cargo build failed" }
}
$exe = Join-Path $root 'target\release\loadgen.exe'
if (-not (Test-Path $exe)) { $exe = Join-Path $root 'target/release/loadgen' }

$agentArgs = @()
foreach ($a in $Agents) { $agentArgs += @('--agent', $a) }
$inv = [System.Globalization.CultureInfo]::InvariantCulture

Step ("conducting {0} agents x {1} devices = {2} devices, {3} measured alerts each every {4} ms" -f $Agents.Count, $Devices, ($Agents.Count * $Devices), $Alerts, $IntervalMs)
$lines = & $exe conduct @agentArgs `
    --devices $Devices --alerts $Alerts --warmup-alerts $WarmupAlerts --interval-ms $IntervalMs `
    --spread-meters $SpreadMeters.ToString($inv) --radius-meters $RadiusMeters.ToString($inv) `
    --lat $Lat.ToString($inv) --lon $Lon.ToString($inv) `
    --setup-concurrency $SetupConcurrency --replay-wait-secs $ReplayWaitSecs --drain-secs $DrainSecs `
    --prepare-timeout-secs $PrepareTimeoutSecs --json
$loadgenExit = $LASTEXITCODE
$text = @($lines) | Where-Object { $_ -like '{*' } | Select-Object -Last 1
if (-not $text) { Fail "loadgen printed no result (exit code $loadgenExit)" }
$result = $text | ConvertFrom-Json

$delivery = $result.delivery_latency_ms
Write-Host ""
Write-Host ("devices:     {0} connected, {1} failed, on {2} machines" -f $result.devices_connected, $result.devices_failed, @($result.machines).Count)
$result.devices_per_worker.PSObject.Properties | ForEach-Object { Write-Host ("             {0}: {1}" -f $_.Name, $_.Value) }
Write-Host ("deliveries:  {0} of {1} ({2:P2}), duplicates {3}" -f $result.unique_deliveries, $result.expected_deliveries, $result.delivery_ratio, $result.duplicate_deliveries)
Write-Host ("rate:        {0:N0} deliveries/s over {1:N1} s" -f $result.deliveries_per_sec, $result.window_secs)
Write-Host ("delivery:    p50 {0:N1}  p90 {1:N1}  p99 {2:N1}  p99.9 {3:N1}  max {4:N1} ms ({5} samples)" -f $delivery.p50, $delivery.p90, $delivery.p99, $delivery.p99_9, $delivery.max, $delivery.samples)
foreach ($m in @($result.machines)) {
    Write-Host ("  {0}: {1} devices, p99 {2:N1} ms" -f $m.name, $m.devices_connected, $m.delivery_latency_ms.p99)
}

if ($OutFile) {
    $file = $OutFile
    if (-not [System.IO.Path]::IsPathRooted($file)) { $file = Join-Path $root $file }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $file) | Out-Null
} else {
    $outDir = Join-Path $root 'bench-results'
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $file = Join-Path $outDir ("cluster-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
}

$commit = $null
$dirty = $null
try {
    $commit = (& git rev-parse --short HEAD 2>$null)
    if ($LASTEXITCODE -eq 0 -and $commit) {
        $dirty = [bool](& git status --porcelain --untracked-files=no 2>$null)
    } else { $commit = $null }
} catch { $commit = $null }

$saved = [ordered]@{
    taken_at = (Get-Date).ToString('o')
    commit   = $commit
    dirty    = $dirty
    params   = [ordered]@{
        devices           = $Devices * $Agents.Count
        devices_per_agent = $Devices
        agents            = $Agents.Count
        alerts            = $Alerts
        warmup_alerts     = $WarmupAlerts
        interval_ms       = $IntervalMs
        spread_meters     = $SpreadMeters
        radius_meters     = $RadiusMeters
        lat               = $Lat
        lon               = $Lon
    }
    machine  = [ordered]@{
        kind = 'cluster'
        note = $Machines
    }
    result   = $result
}
$json = $saved | ConvertTo-Json -Depth 8
[System.IO.File]::WriteAllText($file, $json, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "saved $file"

if ($loadgenExit -ne 0) { Fail "loadgen exited with code $loadgenExit" }
exit 0
