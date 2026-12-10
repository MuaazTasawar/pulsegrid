<#
.SYNOPSIS
  Runs the delivery benchmark: two CPU-limited workers in Docker, one
  coordinator, and the loadgen binary on this machine.

.DESCRIPTION
  Starts docker-compose.scale.yml (coordinator + worker-a + worker-b on
  disjoint shard prefixes), waits until everything is ready, runs loadgen in
  release mode, prints the result and saves it as JSON under bench-results\.

  Stop natively running coordinator/worker processes first (ports 8090, 8081
  and the shard leases would clash). Numbers are only valid for THIS machine:
  loadgen, Docker, the databases and your desktop all share its CPUs.

.EXAMPLE
  .\scripts\bench.ps1
  .\scripts\bench.ps1 -Devices 1000 -Alerts 50 -IntervalMs 300
  .\scripts\bench.ps1 -UseRunningStack        # stack already up, just run loadgen

  One run says little about variance. For repeated runs with a spread
  (median, min, max, standard deviation) use .\scripts\bench-repeat.ps1.
#>
[CmdletBinding()]
param(
    [int]$Devices = 500,
    [int]$Alerts = 30,
    [int]$WarmupAlerts = 3,
    [int]$IntervalMs = 500,
    [double]$SpreadMeters = 3000,
    [double]$RadiusMeters = 5000,
    # The default centre sits on the border between shard tkrt (worker A) and
    # tkrs (worker B), so about half of the devices go to each worker.
    [double]$Lat = 24.7852,
    [double]$Lon = 67.0011,
    [string]$Coordinator = "http://localhost:8090",
    [switch]$UseRunningStack,
    [switch]$NoBuild,
    [switch]$KeepUp,
    # Where to save the result. Default: bench-results\bench-<timestamp>.json
    [string]$OutFile,
    # Skip `cargo build` of loadgen (bench-repeat.ps1 builds it once).
    [switch]$NoLoadgenBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

function Step($text) { Write-Host "-> $text" -ForegroundColor Cyan }
function Fail($text) { Write-Host "FAILED: $text" -ForegroundColor Red; exit 1 }

function Wait-Ready($url, $seconds) {
    $deadline = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $r = Invoke-WebRequest -UseBasicParsing -Uri $url -TimeoutSec 3
            if ($r.StatusCode -eq 200) { return }
        } catch { }
        Start-Sleep -Seconds 2
    }
    Fail "$url did not become ready within $seconds s"
}

$compose = @('-f', 'docker-compose.yml', '-f', 'docker-compose.scale.yml')
$stackServices = @('postgres', 'redis', 'nats', 'api-coordinator', 'worker-a', 'worker-b')

# The containers read their secrets from .env.docker (not .env), so the load
# generator must use the operator key from that same file, otherwise every
# alert is rejected with 401. The first key is used if several are configured.
$dockerEnv = Join-Path $root '.env.docker'
if (-not (Test-Path $dockerEnv)) { Fail ".env.docker not found. Run .\scripts\gen-secrets.ps1 -Docker first (the containers read their secrets from it)." }
$keyLine = Get-Content $dockerEnv | Where-Object { $_ -match '^\s*OPERATOR_API_KEYS\s*=' } | Select-Object -First 1
if (-not $keyLine) { Fail "OPERATOR_API_KEYS is not set in .env.docker. Run .\scripts\gen-secrets.ps1 -Docker." }
# Viewer keys cannot send alerts, so the first key with another role is used.
$operatorKey = ($keyLine -replace '^\s*OPERATOR_API_KEYS\s*=\s*', '') -split ',' | ForEach-Object { $_.Trim().Trim('"').Trim("'") } | Where-Object { $_ -and $_ -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,63};[^:]*role\s*=\s*viewer\b[^:]*:' } | Select-Object -First 1
$operatorKey = "$operatorKey" -replace '^[A-Za-z0-9][A-Za-z0-9._-]{0,63}(;[^:]*)?:(?=.)', ''  # entries may be name[;role=...][;expires=...]:key; only the key is sent
if (-not $operatorKey) { Fail "OPERATOR_API_KEYS in .env.docker is empty." }

if (-not $UseRunningStack) {
    Step "starting the scale stack (coordinator + 2 workers, CPU-limited)"
    $up = $compose + @('up', '-d')
    if (-not $NoBuild) { $up += '--build' }
    $up += $stackServices
    & docker compose @up
    if ($LASTEXITCODE -ne 0) { Fail "docker compose up failed (if the image build failed, the Dockerfile is the cause)" }
}

Step "waiting for the coordinator and both workers"
Wait-Ready "$Coordinator/ready" 180
Wait-Ready "http://localhost:8081/ready" 180
Wait-Ready "http://localhost:8082/ready" 180

if (-not $NoLoadgenBuild) {
    Step "building loadgen (release)"
    & cargo build --release -p loadgen
    if ($LASTEXITCODE -ne 0) { Fail "cargo build failed" }
}

Step "running loadgen: $Devices devices, $Alerts measured alerts every $IntervalMs ms"
$lines = & (Join-Path $root 'target\release\loadgen.exe') `
    --coordinator $Coordinator `
    --operator-key $operatorKey `
    --devices $Devices `
    --alerts $Alerts `
    --warmup-alerts $WarmupAlerts `
    --interval-ms $IntervalMs `
    --lat $Lat `
    --lon $Lon `
    --spread-meters $SpreadMeters `
    --radius-meters $RadiusMeters `
    --json
$loadgenExit = $LASTEXITCODE
$text = ($lines -join "`n").Trim()
if (-not $text) { Fail "loadgen printed no result (exit code $loadgenExit)" }
$result = $text | ConvertFrom-Json

$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$ramGb = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1GB, 1)
$machine = [ordered]@{
    cpu              = $cpu.Name.Trim()
    cores            = $cpu.NumberOfCores
    logical_threads  = $cpu.NumberOfLogicalProcessors
    ram_gb           = $ramGb
    note             = 'loadgen, Docker, databases and the desktop share these CPUs; workers are limited to 1 CPU each'
}

$delivery = $result.delivery_latency_ms
$post = $result.post_alerts_ms
Write-Host ""
Write-Host "=== Result ===" -ForegroundColor Green
Write-Host ("devices:     {0} connected, {1} failed" -f $result.devices_connected, $result.devices_failed)
$result.devices_per_worker.PSObject.Properties | ForEach-Object { Write-Host ("             {0}: {1}" -f $_.Name, $_.Value) }
Write-Host ("deliveries:  {0} of {1} ({2:P2}), duplicates {3}" -f $result.unique_deliveries, $result.expected_deliveries, $result.delivery_ratio, $result.duplicate_deliveries)
Write-Host ("rate:        {0:N0} deliveries/s over {1:N1} s (offered load, not a ceiling)" -f $result.deliveries_per_sec, $result.window_secs)
Write-Host ("delivery ms: p50 {0:N2}  p90 {1:N2}  p99 {2:N2}  p99.9 {3:N2}  max {4:N2}" -f $delivery.p50, $delivery.p90, $delivery.p99, $delivery.p99_9, $delivery.max)
Write-Host ("POST ms:     p50 {0:N2}  p90 {1:N2}  p99 {2:N2}" -f $post.p50, $post.p90, $post.p99)

if ($OutFile) {
    $file = $OutFile
    if (-not [System.IO.Path]::IsPathRooted($file)) { $file = Join-Path $root $file }
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $file) | Out-Null
} else {
    $outDir = Join-Path $root 'bench-results'
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $file = Join-Path $outDir ("bench-{0}.json" -f (Get-Date -Format 'yyyyMMdd-HHmmss'))
}

# Which code was measured: the commit, and whether the tree had local changes.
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
        devices       = $Devices
        alerts        = $Alerts
        warmup_alerts = $WarmupAlerts
        interval_ms   = $IntervalMs
        spread_meters = $SpreadMeters
        radius_meters = $RadiusMeters
        lat           = $Lat
        lon           = $Lon
    }
    machine  = $machine
    result   = $result
}
$json = $saved | ConvertTo-Json -Depth 8
[System.IO.File]::WriteAllText($file, $json, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "saved $file"

if (-not $UseRunningStack -and -not $KeepUp) {
    Step "stopping the coordinator and workers (postgres, redis, nats stay up)"
    & docker compose @compose stop api-coordinator worker-a worker-b
}

if ($loadgenExit -ne 0) { Fail "loadgen exited with code $loadgenExit" }
exit 0