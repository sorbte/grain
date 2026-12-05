# Run `grain bench` on Windows: docs = 2000/10000/50000 x 3 reps, release binary.
#
# Each rep is a separate process (independent temp data dir created inside $TEMP).
# Raw per-rep JSON goes to preflight/results/p0/bench/windows-<docs>-rep<k>.json and
# the console output to windows-<docs>-rep<k>.log. Never touches user data.
#
# Usage: pwsh -File preflight/p0-bench/run-bench-windows.ps1 [-Docs "2000,10000,50000"] [-Reps 3]
param(
    [int[]]$Docs = @(2000, 10000, 50000),
    [int]$Reps = 3
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$Exe = Join-Path $RepoRoot "target\release\grain.exe"
$OutDir = Join-Path $RepoRoot "preflight\results\p0\bench"
$TempDir = Join-Path $RepoRoot ".buildtmp"
$LogDir = Join-Path $OutDir "logs"

$env:PATH = "C:\Users\xian\.cargo\bin;E:\msys64\ucrt64\bin;$env:PATH"
$env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"
$env:RUSTUP_AUTO_INSTALL = "0"
$env:TEMP = $TempDir
$env:TMP = $TempDir

New-Item -ItemType Directory -Force -Path $OutDir, $TempDir, $LogDir | Out-Null

if (-not (Test-Path $Exe)) { throw "release binary missing: $Exe (run cargo build -p grain --release)" }

$binary = Get-Item $Exe
$provenance = [ordered]@{
    platform        = "windows"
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
    notes           = "release profile; separate process per rep; synthetic deterministic corpus; TEMP inside repository .buildtmp (NTFS)"
}
$provenance | ConvertTo-Json | Set-Content -Path (Join-Path $OutDir "windows-env.json") -Encoding UTF8

$rows = @()
foreach ($n in $Docs) {
    for ($rep = 1; $rep -le $Reps; $rep++) {
        $jsonPath = Join-Path $OutDir ("windows-{0}-rep{1}.json" -f $n, $rep)
        $logPath = Join-Path $LogDir ("windows-{0}-rep{1}.log" -f $n, $rep)
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        & $Exe bench --docs $n --out $jsonPath --json *> $logPath
        $code = $LASTEXITCODE
        $sw.Stop()
        $elapsed = $sw.Elapsed.TotalSeconds
        if ($code -ne 0) { throw "grain bench docs=$n rep=$rep failed exit=$code (see $logPath)" }
        $report = Get-Content $jsonPath -Raw | ConvertFrom-Json
        $rows += [pscustomobject]@{
            docs = $n; rep = $rep; wallSec = [math]::Round($elapsed, 2)
            insertMs = $report.insertMs; p50 = $report.queryP50Ms; p95 = $report.queryP95Ms
            corpusBytes = $report.corpusBytes; indexBytes = $report.indexBytes
            sidecarBytes = $report.sidecarBytes; indexTotalBytes = $report.indexTotalBytes
            indexTotalRatio = $report.indexTotalRatio; segments = $report.segments
            rssMb = $report.rssMb; objectBytes = $report.objectBytes
        }
        Write-Host ("windows docs={0} rep={1}: insert={2}ms p50={3}ms p95={4}ms ratio={5} rss={6}MB wall={7}s" -f `
                $n, $rep, $report.insertMs, $report.queryP50Ms, $report.queryP95Ms, $report.indexTotalRatio, $report.rssMb, [math]::Round($elapsed, 2))
    }
}
$rows | Format-Table -AutoSize
$rows | ConvertTo-Json | Set-Content -Path (Join-Path $OutDir "windows-runs.json") -Encoding UTF8
Write-Host "done: $($rows.Count) runs"
