<#
.SYNOPSIS
  Checks and reports the result of the nightly load run.

.DESCRIPTION
  Reads the merged result that `loadgen conduct --json` wrote (see
  deploy/loadtest/nightly.sh) and does four things:

  - saves it with the run's settings and commit, in the format bench.ps1 and
    bench-cluster.ps1 use, so bench-summary.ps1 reads nightly results too;
  - writes a Markdown summary (the job summary in GitHub Actions);
  - compares it with the previous night's result, when one is given;
  - fails if a threshold is not met: every device connected, every alert
    sent, at least -MinDeliveryRatio of the expected deliveries, and a p99
    delivery latency of at most -MaxP99Ms.

.EXAMPLE
  pwsh scripts/nightly-report.ps1 -Result result.json -Out nightly.json -Summary summary.md -Agents 3 -DevicesPerAgent 1000 -Alerts 40 -IntervalMs 500
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Result,
    [Parameter(Mandatory = $true)]
    [string]$Out,
    # Markdown summary to append to (for example $env:GITHUB_STEP_SUMMARY).
    [string]$Summary,
    # The previous night's saved result (the -Out file of that run), if any.
    [string]$Previous,
    [int]$Agents = 3,
    [int]$DevicesPerAgent = 1000,
    [int]$Alerts = 40,
    [int]$WarmupAlerts = 2,
    [int]$IntervalMs = 500,
    # Where the devices are: the defaults of deploy/loadtest/nightly.sh.
    [double]$SpreadMeters = 3000,
    [double]$RadiusMeters = 5000,
    [double]$Lat = 24.7852,
    [double]$Lon = 67.0011,
    [double]$MinDeliveryRatio = 0.999,
    [double]$MaxP99Ms = 3000,
    [string]$Commit = $env:GITHUB_SHA
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path $Result)) { Write-Host "FAILED: no result at $Result" -ForegroundColor Red; exit 1 }
$r = Get-Content -Raw $Result | ConvertFrom-Json

$saved = [ordered]@{
    taken_at = (Get-Date).ToUniversalTime().ToString('o')
    commit   = if ($Commit) { $Commit.Substring(0, [Math]::Min(7, $Commit.Length)) } else { $null }
    dirty    = $false
    params   = [ordered]@{
        devices           = $DevicesPerAgent * $Agents
        devices_per_agent = $DevicesPerAgent
        agents            = $Agents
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
        note = "nightly load run: kind on a GitHub-hosted runner, $Agents agents on 3 nodes"
    }
    thresholds = [ordered]@{
        min_delivery_ratio = $MinDeliveryRatio
        max_p99_ms         = $MaxP99Ms
    }
    result   = $r
}
$outDir = Split-Path -Parent $Out
if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
$outBase = if ($outDir) { $outDir } else { '.' }
[System.IO.File]::WriteAllText(
    (Join-Path (Resolve-Path -LiteralPath $outBase) (Split-Path -Leaf $Out)),
    ($saved | ConvertTo-Json -Depth 10),
    (New-Object System.Text.UTF8Encoding($false)))

# ---- thresholds
$latency = $r.delivery_latency_ms
$failures = @()
if ([int]$r.devices_failed -gt 0) { $failures += "$($r.devices_failed) device(s) failed to connect" }
if ([int]$r.alerts_failed -gt 0) { $failures += "$($r.alerts_failed) alert(s) failed to send" }
if ([double]$r.delivery_ratio -lt $MinDeliveryRatio) {
    $failures += ("delivery ratio {0:P3} is below {1:P3}" -f [double]$r.delivery_ratio, $MinDeliveryRatio)
}
if ([double]$latency.p99 -gt $MaxP99Ms) {
    $failures += ("p99 delivery latency {0:N1} ms is above {1:N0} ms" -f [double]$latency.p99, $MaxP99Ms)
}

# ---- comparison with the previous night
$prev = $null
if ($Previous -and (Test-Path $Previous)) {
    try { $prev = (Get-Content -Raw $Previous | ConvertFrom-Json) } catch { $prev = $null }
}
function Change($now, $before, [switch]$LowerIsBetter) {
    if ($null -eq $before -or [double]$before -eq 0) { return '' }
    $pct = ([double]$now - [double]$before) / [double]$before * 100
    $arrow = if ([Math]::Abs($pct) -lt 1) { '' } elseif (($pct -gt 0) -xor $LowerIsBetter) { ' (better)' } else { ' (worse)' }
    return ('{0:+0.0;-0.0;0.0}%{1}' -f $pct, $arrow)
}

$lines = @()
$lines += "## Nightly load run"
$lines += ""
$lines += ("{0} agents x {1} devices, {2} measured alerts each every {3} ms, commit ``{4}``" -f `
    $Agents, $DevicesPerAgent, $Alerts, $IntervalMs, $saved.commit)
$lines += ""
$lines += "| | This run | Previous | Change |"
$lines += "|---|---:|---:|---:|"
$p = if ($prev) { $prev.result } else { $null }
# Formats a value of the previous run, or nothing when there is none.
function Prev([scriptblock]$format) { if ($p) { & $format } else { '' } }
$rows = @(
    @('Devices connected', $r.devices_connected, $p.devices_connected, $false),
    @('Setup steps retried', $r.setup_retries, (Prev { $p.setup_retries }), $null),
    @('Deliveries', ("{0} of {1}" -f $r.unique_deliveries, $r.expected_deliveries), (Prev { "{0} of {1}" -f $p.unique_deliveries, $p.expected_deliveries }), $null),
    @('Delivery ratio', ("{0:P3}" -f [double]$r.delivery_ratio), (Prev { "{0:P3}" -f [double]$p.delivery_ratio }), $null),
    @('Deliveries per second', ("{0:N0}" -f [double]$r.deliveries_per_sec), (Prev { "{0:N0}" -f [double]$p.deliveries_per_sec }), @($r.deliveries_per_sec, $p.deliveries_per_sec, $false)),
    @('Latency p50 (ms)', ("{0:N1}" -f [double]$latency.p50), (Prev { "{0:N1}" -f [double]$p.delivery_latency_ms.p50 }), @($latency.p50, $p.delivery_latency_ms.p50, $true)),
    @('Latency p99 (ms)', ("{0:N1}" -f [double]$latency.p99), (Prev { "{0:N1}" -f [double]$p.delivery_latency_ms.p99 }), @($latency.p99, $p.delivery_latency_ms.p99, $true)),
    @('Latency max (ms)', ("{0:N1}" -f [double]$latency.max), (Prev { "{0:N1}" -f [double]$p.delivery_latency_ms.max }), @($latency.max, $p.delivery_latency_ms.max, $true))
)
foreach ($row in $rows) {
    $change = ''
    if ($p -and $row[3] -is [array]) {
        $change = Change $row[3][0] $row[3][1] -LowerIsBetter:([bool]$row[3][2])
    }
    $lines += "| $($row[0]) | $($row[1]) | $($row[2]) | $change |"
}
if ($r.devices_per_worker) {
    $perWorker = @($r.devices_per_worker.PSObject.Properties | ForEach-Object { "``$($_.Name)`` $($_.Value)" })
    if ($perWorker.Count -gt 0) {
        $lines += ""
        $lines += "Devices per worker: " + ($perWorker -join ', ')
    }
}
if ($r.machines) {
    $lines += ""
    $lines += "| Agent | Devices | Alerts | p99 (ms) | Errors |"
    $lines += "|---|---:|---:|---:|---|"
    foreach ($m in $r.machines) {
        $errors = if ($m.errors) { ($m.errors | Select-Object -First 3) -join '; ' } else { '' }
        $lines += ("| {0} | {1} | {2} | {3:N1} | {4} |" -f $m.name, $m.devices_connected, $m.alerts_measured, [double]$m.delivery_latency_ms.p99, $errors)
    }
}
$lines += ""
if ($failures.Count -eq 0) {
    $lines += ("**Passed** (delivery ratio at least {0:P3}, p99 at most {1:N0} ms)." -f $MinDeliveryRatio, $MaxP99Ms)
} else {
    $lines += "**Failed:**"
    $failures | ForEach-Object { $lines += "- $_" }
}
if (-not $prev) { $lines += ""; $lines += "_No previous result to compare with._" }

$text = ($lines -join "`n") + "`n"
Write-Host $text
if ($Summary) { Add-Content -Path $Summary -Value $text -Encoding utf8 }

if ($failures.Count -gt 0) {
    $failures | ForEach-Object { Write-Host "FAILED: $_" -ForegroundColor Red }
    exit 1
}
exit 0
