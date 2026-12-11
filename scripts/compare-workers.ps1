<#
.SYNOPSIS
Compares pipeline worker counts on a cold shader/pipeline cache and writes a CSV.

.DESCRIPTION
For each worker count, runs the given command -Runs times, each with a new empty
SOPRANO_CACHE_DIR (cold cache) and SOPRANO_PIPELINE_WORKERS set. Records wall time,
the highest private memory and working set sampled while it ran, the exit code and the
number of device-removal lines in its log. It never starts the game by itself: you give
the command, and the CSV says what kind of measurement it was (-Kind).

Measures the cost of making pipelines. It does not measure frames per second: a faster
cold compile says nothing about in-game frame rate.

.EXAMPLE
# Runtime-only: translate and make pipelines for a folder of shaders.
pwsh scripts\compare-workers.ps1 -Exe .\soprano.exe -Workers 8,12,16 -Runs 3 -Kind runtime-only `
  -CommandArgs 'prepare-shaders "F:\Games\Title" --pipelines' -OutDir .\bench-workers

.NOTES
SOPRANO_PIPELINE_WORKERS sets the workers of `soprano run`. `prepare-shaders` sizes its own
threads with --jobs, so pass --jobs {workers} in -CommandArgs for that command; the {workers}
placeholder is replaced by the current count.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$CommandArgs,
    # A comma list, e.g. '8,12,16'. A string, because `-File` from another shell does not make arrays.
    [string]$Workers = '8,12,16',
    [ValidateRange(3, 50)][int]$Runs = 3,
    [Parameter(Mandatory)][ValidateSet('synthetic', 'runtime-only', 'game')][string]$Kind,
    [string]$OutDir = '.\bench-workers',
    [int]$SampleMs = 250,
    [int]$TimeoutMin = 120
)
$ErrorActionPreference = 'Stop'
$inv = [Globalization.CultureInfo]::InvariantCulture
$workerList = @($Workers -split '[,;\s]+' | Where-Object { $_ } | ForEach-Object { [int]$_ })
if ($workerList.Count -eq 0 -or ($workerList | Where-Object { $_ -lt 1 })) { throw "-Workers needs positive integers, got '$Workers'" }

function Get-Median([double[]]$values) {
    $sorted = @($values | Sort-Object)
    if ($sorted.Count -eq 0) { return $null }
    $mid = [int][math]::Floor($sorted.Count / 2)
    if ($sorted.Count % 2) { $sorted[$mid] } else { ($sorted[$mid - 1] + $sorted[$mid]) / 2 }
}

function Invoke-OneRun([string]$exe, [string]$arguments, [int]$workers, [string]$runDir, [int]$sampleMs, [int]$timeoutMin) {
    New-Item -ItemType Directory -Force -Path $runDir, "$runDir\cache" | Out-Null
    $log = Join-Path $runDir 'run.log'
    $env:SOPRANO_CACHE_DIR = Join-Path $runDir 'cache'
    $env:SOPRANO_PIPELINE_WORKERS = [string]$workers
    $started = Get-Date
    $proc = Start-Process -FilePath $exe -ArgumentList $arguments.Replace('{workers}', [string]$workers) `
        -RedirectStandardError $log -RedirectStandardOutput "$runDir\stdout.log" -PassThru -WindowStyle Hidden
    $null = $proc.Handle   # keeps the handle open so ExitCode is readable after exit
    $peakPrivate = 0L; $peakWorking = 0L
    $deadline = $started.AddMinutes($timeoutMin)
    while (-not $proc.HasExited) {
        try {
            $proc.Refresh()
            $peakPrivate = [math]::Max($peakPrivate, $proc.PrivateMemorySize64)
            $peakWorking = [math]::Max($peakWorking, $proc.WorkingSet64)
        } catch { }
        if ((Get-Date) -gt $deadline) { $proc.Kill(); break }
        Start-Sleep -Milliseconds $sampleMs
    }
    $proc.WaitForExit()
    $seconds = ((Get-Date) - $started).TotalSeconds
    $removals = 0
    if (Test-Path $log) {
        $removals = @(Select-String -Path $log -Pattern 'device removed|device removal' -SimpleMatch:$false).Count
    }
    [pscustomobject]@{
        seconds        = [math]::Round($seconds, 2)
        peak_private_mb = [math]::Round($peakPrivate / 1MB)
        peak_working_mb = [math]::Round($peakWorking / 1MB)
        exit_code      = $proc.ExitCode
        device_removals = $removals
    }
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$rows = foreach ($w in $workerList) {
    foreach ($run in 1..$Runs) {
        Write-Host "workers=$w run=$run/$Runs (cold cache)"
        $r = Invoke-OneRun $Exe $CommandArgs $w (Join-Path $OutDir "w$w-run$run") $SampleMs $TimeoutMin
        [pscustomobject]@{
            kind = $Kind; cache = 'cold'; workers = $w; run = $run
            seconds = $r.seconds.ToString('0.00', $inv); peak_private_mb = $r.peak_private_mb; peak_working_mb = $r.peak_working_mb
            exit_code = $r.exit_code; device_removals = $r.device_removals
        }
    }
}
$csv = Join-Path $OutDir 'results.csv'
$rows | Export-Csv -NoTypeInformation -Path $csv
Write-Host "`nPer worker count (median of $Runs runs; every run is in $csv):"
$rows | Group-Object workers | ForEach-Object {
    $g = $_.Group
    [pscustomobject]@{
        workers         = [int]$_.Name
        median_seconds  = (Get-Median ($g.seconds | ForEach-Object { [double]::Parse($_, $inv) })).ToString('0.00', $inv)
        worst_seconds   = ($g.seconds | ForEach-Object { [double]::Parse($_, $inv) } | Measure-Object -Maximum).Maximum.ToString('0.00', $inv)
        peak_private_mb = ($g.peak_private_mb | Measure-Object -Maximum).Maximum
        failed_runs     = @($g | Where-Object { $_.exit_code -ne 0 -or $_.device_removals -gt 0 }).Count
    }
} | Format-Table -AutoSize
Write-Host "Kind: $Kind. Cold-cache pipeline-making time only; this is not a frame-rate result."
