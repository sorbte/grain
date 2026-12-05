# P0 closeout task 2.4 — Windows synthetic 50k `grain bench` x 3 reps (release).
#
# Writes raw per-rep JSON to preflight/results/p0-closeout/bench/windows-50000-rep<k>.json
# plus an environment/provenance JSON and a runs summary. Each rep is a separate
# process with its own temporary data dir; the synthetic corpus is generated inside
# the bench process (no user data is read). The median/§9.1 comparison is produced
# by `summarize-closeout.py`, never by editing these raw files.
#
# Usage:
#   pwsh -File preflight/p0-bench/run-bench-closeout-windows.ps1 [-Docs 50000] [-Reps 3] [-Exe <path>]
param(
    [int]$Docs = 50000,
    [int]$Reps = 3,
    [string]$Exe = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if (-not $Exe) { $Exe = Join-Path $RepoRoot "target\release\grain.exe" }
$OutDir = Join-Path $RepoRoot "preflight\results\p0-closeout\bench"
$TempDir = Join-Path $RepoRoot ".buildtmp"
$LogDir = Join-Path $OutDir "logs"

$env:PATH = "C:\Users\xian\.cargo\bin;E:\msys64\ucrt64\bin;$env:PATH"
$env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"
$env:RUSTUP_AUTO_INSTALL = "0"
$env:TEMP = $TempDir
$env:TMP = $TempDir

New-Item -ItemType Directory -Force -Path $OutDir, $TempDir, $LogDir | Out-Null

if (-not (Test-Path $Exe)) { throw "release binary missing: $Exe (run cargo build -p grain --release)" }

# `grain bench` validates --corpus before measuring; the synthetic mode is the
# closeout 2.4 measurement (real corpus is 2.5 and stays unverified without one).
$binary = Get-Item $Exe
$provenance = [ordered]@{
    schema          = "grain-p0-closeout-bench-env-v1"
    platform        = "windows"
    processBoundary = "bench"
    corpusKind      = "synthetic"
    binary          = $Exe
    binaryBytes     = $binary.Length
    binaryTimestamp = $binary.LastWriteTime.ToString("o")
    rustc           = (& rustc --version 2>&1 | Select-Object -First 1)
    cargo           = (& cargo --version 2>&1 | Select-Object -First 1)
    cpu             = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)
    logicalCpus     = [Environment]::ProcessorCount
    os              = [System.Environment]::OSVersion.VersionString
    tempDir         = $TempDir
    startedAt       = (Get-Date).ToString("o")
    notes           = "release profile; one separate bench process per rep; deterministic synthetic corpus (seed set by the binary); TEMP inside repository .buildtmp (NTFS). `grain bench` rssMb/rssMethod describe the bench process only and MUST NOT be compared with the daemon §9.1 budget."
}
$provenance | ConvertTo-Json -Depth 6 | Set-Content -Path (Join-Path $OutDir "windows-env.json") -Encoding UTF8

$rows = @()
for ($rep = 1; $rep -le $Reps; $rep++) {
    $jsonPath = Join-Path $OutDir ("windows-{0}-rep{1}.json" -f $Docs, $rep)
    $logPath = Join-Path $LogDir ("windows-{0}-rep{1}.log" -f $Docs, $rep)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    & $Exe bench --docs $Docs --out $jsonPath --json *> $logPath
    $code = $LASTEXITCODE
    $sw.Stop()
    if ($code -ne 0) { throw "grain bench docs=$Docs rep=$rep failed exit=$code (see $logPath)" }
    $report = Get-Content $jsonPath -Raw | ConvertFrom-Json
    $rows += [pscustomobject][ordered]@{
        docs            = $Docs
        rep             = $rep
        wallSec         = [math]::Round($sw.Elapsed.TotalSeconds, 2)
        corpusSource    = $report.corpusSource.kind
        processBoundary = $report.processBoundary
        insertMs        = $report.insertMs
        queryP50Ms      = $report.queryP50Ms
        queryP95Ms      = $report.queryP95Ms
        corpusBytes     = $report.corpusBytes
        indexBytes      = $report.indexBytes
        sidecarBytes    = $report.sidecarBytes
        indexTotalBytes = $report.indexTotalBytes
        indexTotalRatio = $report.indexTotalRatio
        segments        = $report.segments
        rssMb           = $report.rssMb
        objectBytes     = $report.objectBytes
        samples         = @($report.samples).Count
        file            = "preflight/results/p0-closeout/bench/windows-$Docs-rep$rep.json"
    }
    Write-Host ("windows docs={0} rep={1}: insert={2}ms p50={3}ms p95={4}ms ratio={5} rss={6}MB wall={7}s" -f `
            $Docs, $rep, $report.insertMs, $report.queryP50Ms, $report.queryP95Ms, $report.indexTotalRatio, $report.rssMb, [math]::Round($sw.Elapsed.TotalSeconds, 2))
}
$rows | Format-Table -AutoSize
$rows | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $OutDir "windows-runs.json") -Encoding UTF8
Write-Host "done: $($rows.Count) runs -> $OutDir"
