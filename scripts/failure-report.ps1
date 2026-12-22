<#
.SYNOPSIS
  Checks and reports the failure runs of the nightly load run.

.DESCRIPTION
  Reads the results that deploy/loadtest/nightly.sh wrote with FAILURE set,
  one per failure, named <failure>.json. Writes a Markdown table (the job
  summary in GitHub Actions) and fails if, after any of the failures:

  - an alert the coordinator accepted in full did not reach every device;
  - a device was still disconnected, or not caught up, at the end;
  - a device took longer than -MaxRecoverySecs to come back and catch up;
  - alerts could not be sent for longer than -MaxRecoverySecs, or still
    cannot be sent at the end.

  Alerts refused while something was down are counted and allowed: the caller
  was told, and would send them again.

.EXAMPLE
  .\scripts\failure-report.ps1 -Path failures -Failures worker, redis, nats
#>
[CmdletBinding()]
param(
    # The folder with the results.
    [Parameter(Mandatory = $true)]
    [string]$Path,
    # The failures that were to be run. One without a result is a failure too.
    [Parameter(Mandatory = $true)]
    [string[]]$Failures,
    # Markdown summary to append to (for example $env:GITHUB_STEP_SUMMARY).
    [string]$Summary,
    [double]$MaxRecoverySecs = 60,
    [double]$MinDeliveryRatio = 1
)

$ErrorActionPreference = 'Stop'

$what = @{
    'worker'    = 'One of two workers killed'
    'redis'     = 'Redis killed'
    'nats'      = 'NATS killed'
    'nats-data' = 'NATS lost with its stored alerts'
}
$inv = [System.Globalization.CultureInfo]::InvariantCulture
function Num([double]$value, [string]$format = 'N1') { $value.ToString($format, $inv) }

$lines = @(
    '## Failures under load', '',
    '| Failure | Connections lost | Back after, p50 / max (s) | Caught up after, p50 / max (s) | Alerts refused | No sending for (s) | Deliveries | Result |',
    '|---|---:|---:|---:|---:|---:|---:|---|'
)
$problems = @()
foreach ($failure in $Failures) {
    $name = if ($what[$failure]) { $what[$failure] } else { $failure }
    $file = Join-Path $Path "$failure.json"
    $r = $null
    if (Test-Path $file) {
        try { $r = Get-Content -Raw $file | ConvertFrom-Json } catch { $r = $null }
    }
    if (-not $r -or -not $r.recovery) {
        $problems += "${name}: the run gave no result"
        $lines += "| $name | | | | | | | **no result** |"
        continue
    }
    $rec = $r.recovery
    $found = @()
    if ([int]$r.devices_failed -gt 0) { $found += "$($r.devices_failed) device(s) failed to connect before the failure" }
    if ([int]$r.alerts_measured -eq 0) { $found += 'no alert was accepted' }
    if ([double]$r.delivery_ratio -lt $MinDeliveryRatio) {
        $missing = [long]$r.expected_deliveries - [long]$r.unique_deliveries
        $found += "$missing deliveries missing, of $($r.alerts_incomplete) accepted alert(s)"
    }
    if ([int]$rec.devices_down_at_end -gt 0) { $found += "$($rec.devices_down_at_end) device(s) still down at the end" }
    $slowest = [double]$rec.recovery_ms.max / 1000
    if ($slowest -gt $MaxRecoverySecs) { $found += "a device took $(Num $slowest) s to catch up (limit $(Num $MaxRecoverySecs 'N0') s)" }
    if ($rec.sending_down_at_end) { $found += 'alerts still cannot be sent at the end' }
    elseif ([double]$rec.send_outage_secs -gt $MaxRecoverySecs) {
        $found += "alerts could not be sent for $(Num $rec.send_outage_secs) s (limit $(Num $MaxRecoverySecs 'N0') s)"
    }
    # A worker that is killed must cost connections; otherwise nothing failed.
    if ($failure -eq 'worker' -and [int]$rec.connections_lost -eq 0) { $found += 'no connection was lost, so nothing was tested' }

    $verdict = if ($found.Count -eq 0) { 'passed' } else { '**failed**' }
    $lines += ('| {0} | {1} | {2} / {3} | {4} / {5} | {6} | {7} | {8} of {9} | {10} |' -f $name, $rec.connections_lost,
        (Num ($rec.reconnect_ms.p50 / 1000)), (Num ($rec.reconnect_ms.max / 1000)),
        (Num ($rec.recovery_ms.p50 / 1000)), (Num ($rec.recovery_ms.max / 1000)),
        $r.alerts_failed, (Num $rec.send_outage_secs), $r.unique_deliveries, $r.expected_deliveries, $verdict)
    foreach ($f in $found) { $problems += "${name}: $f" }
}
$lines += ''
$lines += 'Except when a worker is killed, a few connections are also dropped on purpose. The times cover those too; they are not counted as lost. Refused alerts are not expected on the devices.'
$lines += ''
if ($problems.Count -eq 0) {
    $lines += '**Passed:** every accepted alert reached every device, and every device came back.'
} else {
    $lines += '**Failed:**'
    $problems | ForEach-Object { $lines += "- $_" }
}

$text = ($lines -join "`n") + "`n"
Write-Host $text
if ($Summary) { Add-Content -Path $Summary -Value $text -Encoding utf8 }
if ($problems.Count -gt 0) {
    $problems | ForEach-Object { Write-Host "FAILED: $_" -ForegroundColor Red }
    exit 1
}
exit 0
