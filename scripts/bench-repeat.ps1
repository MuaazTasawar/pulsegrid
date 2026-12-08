<#
.SYNOPSIS
  Runs the two-worker benchmark several times with the same settings and
  summarises the spread between runs.

.DESCRIPTION
  One benchmark run cannot tell a real result from a lucky or unlucky one.
  This script runs .\scripts\bench.ps1 -Runs times in a row, saves every run
  under bench-results\series-<timestamp>\run-NN.json and then calls
  .\scripts\bench-summary.ps1, which reports the median, minimum, maximum and
  standard deviation of each latency percentile across the runs and writes
  summary.json and summary.md into the same folder.

  Between runs the coordinator and both workers are restarted (Postgres,
  Redis and NATS keep running), so every run starts from fresh processes and
  runs are independent of each other. -NoRestart keeps them running instead,
  which measures a warm system. Either way the devices of earlier runs stay
  registered in Postgres; see docs/benchmarks.md.

  The same caveats as bench.ps1 apply: the numbers are valid for THIS machine
  only, because loadgen, Docker, the databases and the desktop share its CPUs.
  Close other heavy programs while it runs.

.EXAMPLE
  .\scripts\bench-repeat.ps1
  .\scripts\bench-repeat.ps1 -Runs 10 -Devices 1000 -IntervalMs 300
  .\scripts\bench-repeat.ps1 -UseRunningStack -NoRestart
#>
[CmdletBinding()]
param(
    [ValidateRange(2, 100)]
    [int]$Runs = 5,
    # Pause between runs, so the previous run's work has drained.
    [ValidateRange(0, 600)]
    [int]$CooldownSecs = 10,
    [int]$Devices = 500,
    [int]$Alerts = 30,
    [int]$WarmupAlerts = 3,
    [int]$IntervalMs = 500,
    [double]$SpreadMeters = 3000,
    [double]$RadiusMeters = 5000,
    [double]$Lat = 24.7852,
    [double]$Lon = 67.0011,
    [string]$Coordinator = "http://localhost:8090",
    [switch]$UseRunningStack,
    [switch]$NoBuild,
    [switch]$NoRestart,
    [switch]$KeepUp
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Step($text) { Write-Host "-> $text" -ForegroundColor Cyan }
function Fail($text) { Write-Host "FAILED: $text" -ForegroundColor Red; exit 1 }

$compose = @('-f', 'docker-compose.yml', '-f', 'docker-compose.scale.yml')
$appServices = @('api-coordinator', 'worker-a', 'worker-b')
$bench = Join-Path $PSScriptRoot 'bench.ps1'
$summary = Join-Path $PSScriptRoot 'bench-summary.ps1'

$seriesDir = Join-Path $root ("bench-results\series-{0}" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
New-Item -ItemType Directory -Force -Path $seriesDir | Out-Null

Step "building loadgen (release) once for all runs"
& cargo build --release -p loadgen
if ($LASTEXITCODE -ne 0) { Fail "cargo build failed" }

$common = @{
    Devices        = $Devices
    Alerts         = $Alerts
    WarmupAlerts   = $WarmupAlerts
    IntervalMs     = $IntervalMs
    SpreadMeters   = $SpreadMeters
    RadiusMeters   = $RadiusMeters
    Lat            = $Lat
    Lon            = $Lon
    Coordinator    = $Coordinator
    KeepUp         = $true
    NoLoadgenBuild = $true
}

$failed = @()
for ($i = 1; $i -le $Runs; $i++) {
    $runArgs = $common.Clone()
    $runArgs.OutFile = Join-Path $seriesDir ("run-{0:D2}.json" -f $i)

    if ($i -eq 1) {
        # The first run starts the stack unless it is already up.
        if ($UseRunningStack) { $runArgs.UseRunningStack = $true }
        if ($NoBuild) { $runArgs.NoBuild = $true }
    } else {
        $runArgs.UseRunningStack = $true
        if ($CooldownSecs -gt 0) {
            Step "cooling down for $CooldownSecs s"
            Start-Sleep -Seconds $CooldownSecs
        }
        if (-not $NoRestart) {
            Step "restarting the coordinator and workers for an independent run"
            & docker compose @compose restart @appServices
            if ($LASTEXITCODE -ne 0) { Fail "docker compose restart failed" }
        }
    }

    Write-Host ""
    Write-Host ("=== Run {0} of {1} ===" -f $i, $Runs) -ForegroundColor Green
    & $bench @runArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Host ("run {0} failed (exit code {1}); continuing" -f $i, $LASTEXITCODE) -ForegroundColor Yellow
        $failed += $i
    }
}

if (-not $UseRunningStack -and -not $KeepUp) {
    Step "stopping the coordinator and workers (postgres, redis, nats stay up)"
    & docker compose @compose stop @appServices
}

$saved = @(Get-ChildItem -Path $seriesDir -Filter 'run-*.json')
if ($saved.Count -lt 2) {
    Fail ("only {0} run(s) produced a result; a summary needs at least 2. Results are in {1}" -f $saved.Count, $seriesDir)
}

Write-Host ""
& $summary -Path $seriesDir
if ($LASTEXITCODE -ne 0) { Fail "bench-summary.ps1 failed" }

if ($failed.Count -gt 0) {
    Write-Host ("runs that failed: {0}. They are left out of the summary if they saved no result." -f ($failed -join ', ')) -ForegroundColor Yellow
    exit 1
}
exit 0
