<#
.SYNOPSIS
  Summarises several saved benchmark results: median, minimum, maximum, mean
  and standard deviation of each measure across the runs.

.DESCRIPTION
  Reads result files written by .\scripts\bench.ps1 (directly, or through
  .\scripts\bench-repeat.ps1), prints a table and writes summary.json and
  summary.md. The Markdown file holds a table that can be pasted into
  docs/benchmarks.md as it is.

  Every run measures its own latency percentiles. Percentiles cannot be
  merged across runs, so the summary reports how each run's p50, p90, p99
  and so on vary from run to run. That spread is what tells a stable result
  from noise.

  The script warns when the runs were made with different settings, on
  different commits or on different machines, because such a summary mixes
  measurements that are not comparable.

.EXAMPLE
  .\scripts\bench-summary.ps1 -Path bench-results\series-20261208-101500
  .\scripts\bench-summary.ps1 -Path bench-results\a.json, bench-results\b.json -OutDir bench-results\manual
#>
[CmdletBinding()]
param(
    # Result files, or folders whose *.json files (except summary.json) are read.
    [Parameter(Mandatory = $true)]
    [string[]]$Path,
    # Where summary.json and summary.md go. Default: the folder given in -Path
    # when it is a single folder; otherwise nothing is written.
    [string]$OutDir
)

$ErrorActionPreference = 'Stop'
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Fail($text) { Write-Host "FAILED: $text" -ForegroundColor Red; exit 1 }

# ---- collect the files -------------------------------------------------------
$files = @()
foreach ($p in $Path) {
    if (-not (Test-Path $p)) { Fail "$p does not exist" }
    $item = Get-Item $p
    if ($item.PSIsContainer) {
        $files += Get-ChildItem -Path $item.FullName -Filter '*.json' |
            Where-Object { $_.Name -ne 'summary.json' } |
            Sort-Object Name
        if (-not $OutDir -and $Path.Count -eq 1) { $OutDir = $item.FullName }
    } else {
        $files += $item
    }
}
if ($files.Count -lt 2) { Fail ("found {0} result file(s); a summary needs at least 2" -f $files.Count) }

$runs = @()
foreach ($f in $files) {
    $data = Get-Content -Raw -Path $f.FullName | ConvertFrom-Json
    if (-not $data.result -or -not $data.result.delivery_latency_ms) {
        Write-Host ("skipping {0}: not a bench.ps1 result" -f $f.Name) -ForegroundColor Yellow
        continue
    }
    $runs += [pscustomobject]@{ File = $f.Name; Data = $data }
}
if ($runs.Count -lt 2) { Fail ("only {0} usable result(s); a summary needs at least 2" -f $runs.Count) }

# ---- are the runs comparable? -----------------------------------------------
$warnings = @()
function Distinct($values) { @($values | Where-Object { $null -ne $_ } | Sort-Object -Unique) }

$paramSets = @(Distinct ($runs | ForEach-Object {
        if ($_.Data.params) { ($_.Data.params | ConvertTo-Json -Compress) } else {
            # Results saved before bench.ps1 recorded its settings: use what loadgen reports.
            $r = $_.Data.result
            "devices=$($r.devices_requested);alerts=$($r.alerts_measured);interval=$($r.interval_ms)"
        }
    }))
if ($paramSets.Count -gt 1) { $warnings += "the runs used different settings: $($paramSets -join ' | ')" }

$commits = @(Distinct ($runs | ForEach-Object { $_.Data.commit }))
if ($commits.Count -gt 1) { $warnings += "the runs measured different commits: $($commits -join ', ')" }
if (@($runs | Where-Object { $_.Data.dirty -eq $true }).Count -gt 0) {
    $warnings += "at least one run measured a working tree with uncommitted changes"
}
if (@($runs | Where-Object { -not $_.Data.commit }).Count -gt 0) {
    $warnings += "at least one run does not record its commit"
}

$cpus = @(Distinct ($runs | ForEach-Object { $_.Data.machine.cpu }))
if ($cpus.Count -gt 1) { $warnings += "the runs come from different machines: $($cpus -join ' | ')" }

# ---- statistics --------------------------------------------------------------
function Get-Stats([double[]]$values) {
    $sorted = @($values | Sort-Object)
    $n = $sorted.Count
    $mean = ($sorted | Measure-Object -Average).Average
    if ($n % 2 -eq 1) {
        $median = $sorted[[int](($n - 1) / 2)]
    } else {
        $median = ($sorted[$n / 2 - 1] + $sorted[$n / 2]) / 2
    }
    $sumSq = 0.0
    foreach ($v in $sorted) { $sumSq += ($v - $mean) * ($v - $mean) }
    # Sample standard deviation (n - 1): the runs are a sample of all possible runs.
    $std = if ($n -gt 1) { [math]::Sqrt($sumSq / ($n - 1)) } else { 0.0 }
    [ordered]@{
        n      = $n
        median = $median
        mean   = $mean
        stddev = $std
        min    = $sorted[0]
        max    = $sorted[$n - 1]
    }
}

# Measure name, unit, how to read it from one run.
$measures = @(
    @{ Key = 'delivery_p50_ms';   Label = 'Delivery p50';        Unit = 'ms'; Get = { param($r) $r.delivery_latency_ms.p50 } },
    @{ Key = 'delivery_p90_ms';   Label = 'Delivery p90';        Unit = 'ms'; Get = { param($r) $r.delivery_latency_ms.p90 } },
    @{ Key = 'delivery_p99_ms';   Label = 'Delivery p99';        Unit = 'ms'; Get = { param($r) $r.delivery_latency_ms.p99 } },
    @{ Key = 'delivery_p99_9_ms'; Label = 'Delivery p99.9';      Unit = 'ms'; Get = { param($r) $r.delivery_latency_ms.p99_9 } },
    @{ Key = 'delivery_max_ms';   Label = 'Delivery max';        Unit = 'ms'; Get = { param($r) $r.delivery_latency_ms.max } },
    @{ Key = 'post_p50_ms';       Label = 'POST /alerts p50';    Unit = 'ms'; Get = { param($r) $r.post_alerts_ms.p50 } },
    @{ Key = 'post_p90_ms';       Label = 'POST /alerts p90';    Unit = 'ms'; Get = { param($r) $r.post_alerts_ms.p90 } },
    @{ Key = 'post_max_ms';       Label = 'POST /alerts max';    Unit = 'ms'; Get = { param($r) $r.post_alerts_ms.max } },
    @{ Key = 'delivery_ratio';    Label = 'Delivery ratio';      Unit = '';   Get = { param($r) $r.delivery_ratio } },
    @{ Key = 'duplicates';        Label = 'Duplicate deliveries'; Unit = '';  Get = { param($r) $r.duplicate_deliveries } },
    @{ Key = 'devices_failed';    Label = 'Devices failed to connect'; Unit = ''; Get = { param($r) $r.devices_failed } },
    @{ Key = 'deliveries_per_sec'; Label = 'Deliveries per second (offered)'; Unit = ''; Get = { param($r) $r.deliveries_per_sec } }
)

$stats = [ordered]@{}
foreach ($m in $measures) {
    $values = [double[]]@($runs | ForEach-Object { & $m.Get $_.Data.result })
    $stats[$m.Key] = Get-Stats $values
}

function Fmt([double]$v, [string]$key) {
    if ($key -eq 'delivery_ratio') { return $v.ToString('0.0000', $inv) }
    if ($key -eq 'duplicates' -or $key -eq 'devices_failed' -or $key -eq 'deliveries_per_sec') { return $v.ToString('0', $inv) }
    return $v.ToString('0.0', $inv)
}

# ---- print -------------------------------------------------------------------
$first = $runs[0].Data
Write-Host ("=== Summary of {0} runs ===" -f $runs.Count) -ForegroundColor Green
if ($first.params) {
    Write-Host ("settings: {0} devices, {1} alerts every {2} ms, radius {3} m" -f $first.params.devices, $first.params.alerts, $first.params.interval_ms, $first.params.radius_meters)
}
if ($commits.Count -eq 1) { Write-Host ("commit:   {0}" -f $commits[0]) }
if ($first.machine) { Write-Host ("machine:  {0}, {1} cores, {2} GB" -f $first.machine.cpu, $first.machine.cores, $first.machine.ram_gb) }
Write-Host ""

$rows = foreach ($m in $measures) {
    $s = $stats[$m.Key]
    [pscustomobject]@{
        Measure = if ($m.Unit) { "$($m.Label) ($($m.Unit))" } else { $m.Label }
        Median  = Fmt $s.median $m.Key
        Min     = Fmt $s.min $m.Key
        Max     = Fmt $s.max $m.Key
        StdDev  = Fmt $s.stddev $m.Key
    }
}
$rows | Format-Table -AutoSize | Out-String -Width 200 | Write-Host

Write-Host "per run (delivery p50 / p99 / max ms):"
foreach ($run in $runs) {
    $d = $run.Data.result.delivery_latency_ms
    Write-Host ("  {0}: {1} / {2} / {3}" -f $run.File, (Fmt $d.p50 'x'), (Fmt $d.p99 'x'), (Fmt $d.max 'x'))
}

foreach ($w in $warnings) { Write-Host "WARNING: $w" -ForegroundColor Yellow }

# ---- save --------------------------------------------------------------------
if ($OutDir) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $utf8 = New-Object System.Text.UTF8Encoding($false)

    $doc = [ordered]@{
        created_at = (Get-Date).ToString('o')
        runs       = @($runs | ForEach-Object { $_.File })
        commit     = if ($commits.Count -eq 1) { $commits[0] } else { $commits }
        params     = $first.params
        machine    = $first.machine
        warnings   = $warnings
        stats      = $stats
    }
    $jsonFile = Join-Path $OutDir 'summary.json'
    [System.IO.File]::WriteAllText($jsonFile, ($doc | ConvertTo-Json -Depth 6), $utf8)

    $md = New-Object System.Text.StringBuilder
    [void]$md.AppendLine(("{0} runs" -f $runs.Count) + $(if ($first.params) { ", {0} devices, {1} measured alerts every {2} ms" -f $first.params.devices, $first.params.alerts, $first.params.interval_ms } else { "" }) + $(if ($commits.Count -eq 1) { ", commit ``$($commits[0])``" } else { "" }) + ".")
    [void]$md.AppendLine("")
    [void]$md.AppendLine("| Measure | Median | Min | Max | Std dev |")
    [void]$md.AppendLine("|---|---|---|---|---|")
    foreach ($row in $rows) {
        [void]$md.AppendLine(("| {0} | {1} | {2} | {3} | {4} |" -f $row.Measure, $row.Median, $row.Min, $row.Max, $row.StdDev))
    }
    if ($warnings.Count -gt 0) {
        [void]$md.AppendLine("")
        foreach ($w in $warnings) { [void]$md.AppendLine("> Warning: $w") }
    }
    $mdFile = Join-Path $OutDir 'summary.md'
    [System.IO.File]::WriteAllText($mdFile, $md.ToString(), $utf8)

    Write-Host ""
    Write-Host "saved $jsonFile"
    Write-Host "saved $mdFile"
}
exit 0
