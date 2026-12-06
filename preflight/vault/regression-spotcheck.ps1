# p1-vault-core task 7.2 — informational regression spot check.
#
# Runs the 50k design-schema bench with the release binary and samples the real
# daemon RSS at ready+2s on an existing prepared 50k data directory. This is an
# informational spot check, not a §9.1 budget re-baseline: vault startup only
# opens metadata and does not change the notes/index path.
param(
    [string]$RepoRoot = "",
    [string]$Out = "preflight/results/p1-vault-core/regression/windows-spotcheck.json",
    [string]$DataDir = ".buildtmp\rss-residual-windows"
)
$ErrorActionPreference = "Stop"
if (-not $RepoRoot) { $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path }
$OutPath = if ([System.IO.Path]::IsPathRooted($Out)) { $Out } else { Join-Path $RepoRoot $Out }
New-Item -ItemType Directory -Force (Split-Path $OutPath -Parent) | Out-Null
$exe = Join-Path $RepoRoot "target\release\grain.exe"
if (-not (Test-Path $exe)) { throw "release binary missing: $exe" }
$data = if ([System.IO.Path]::IsPathRooted($DataDir)) { $DataDir } else { Join-Path $RepoRoot $DataDir }
if (-not (Test-Path (Join-Path $data "notes"))) { throw "50k data dir missing: $data" }

$existing = @(Get-Process grain -ErrorAction SilentlyContinue)
if ($existing.Count -gt 0) { throw "another grain process is running; stop it before the spot check" }

# 1. 50k bench (release binary) — the same command as the §9.1 bench row.
$benchOut = Join-Path (Split-Path $OutPath -Parent) "raw\bench-50000.json"
New-Item -ItemType Directory -Force (Split-Path $benchOut -Parent) | Out-Null
$benchStart = Get-Date
& $exe bench --docs 50000 --out $benchOut --json 2>&1 | Out-Null
$benchExit = $LASTEXITCODE
$benchSeconds = [math]::Round(((Get-Date) - $benchStart).TotalSeconds, 3)
$bench = Get-Content -LiteralPath $benchOut -Raw | ConvertFrom-Json

# 2. Real daemon on the prepared 50k data dir; sample RSS at ready+2s.
$daemonStart = Get-Date
& $exe --data-dir $data daemon start 2>&1 | Out-Null
$startExit = $LASTEXITCODE
$deadline = (Get-Date).AddSeconds(120)
$health = $null
while ((Get-Date) -lt $deadline) {
    try {
        $health = Invoke-RestMethod -Uri 'http://127.0.0.1:65378/health' -TimeoutSec 2
        if ($health.ready) { break }
    } catch { }
    Start-Sleep -Milliseconds 250
}
$readySeconds = [math]::Round(((Get-Date) - $daemonStart).TotalSeconds, 3)
Start-Sleep -Seconds 2
$record = Get-Content -LiteralPath (Join-Path $data ".grain\daemon.json") -Raw | ConvertFrom-Json
$pidValue = [int]$record.pid
$proc = Get-Process -Id $pidValue -ErrorAction SilentlyContinue
$rssMb = if ($proc) { [math]::Round($proc.WorkingSet64 / 1MB, 2) } else { $null }
& $exe --data-dir $data daemon stop 2>&1 | Out-Null
$stopDeadline = (Get-Date).AddSeconds(15)
while ((Get-Date) -lt $stopDeadline) {
    if (-not (Get-Process -Id $pidValue -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 250
}
$leftover = Get-Process -Id $pidValue -ErrorAction SilentlyContinue
if ($leftover) { Stop-Process -Id $pidValue -Force -ErrorAction SilentlyContinue }

$result = [ordered]@{
    v = 1
    kind = "p1-vault-core-regression-spotcheck"
    generatedAt = (Get-Date).ToUniversalTime().ToString("o")
    rep = "win11-dev-01"
    platform = "windows"
    binary = $exe
    binarySha256 = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
    bench = [ordered]@{
        docs = $bench.docs
        exitCode = $benchExit
        seconds = $benchSeconds
        insertMs = $bench.insertMs
        queryP50Ms = $bench.queryP50Ms
        queryP95Ms = $bench.queryP95Ms
        indexTotalRatio = $bench.indexTotalRatio
        segments = $bench.segments
        processBoundary = $bench.processBoundary
        out = $benchOut
    }
    daemon = [ordered]@{
        dataDir = $data
        startExitCode = $startExit
        readySeconds = $readySeconds
        ready = if ($health) { $health.ready } else { $false }
        indexReady = if ($health) { $health.indexReady } else { $null }
        pid = $pidValue
        workingSetMbAtReadyPlus2s = $rssMb
        stopClean = (-not (Get-Process -Id $pidValue -ErrorAction SilentlyContinue))
        note = "sample is at ready+2s while startup reconciliation may still be running; informational only, not the §9.1 steady-state budget"
    }
    p0Reference = [ordered]@{
        daemonSteadyRssMb = 41.89
        source = "preflight/results/p0-final-closure/commit-p95/windows-daemon.json"
        note = "historical P0 steady-state reference; the spot check sample is not a new budget"
    }
    limitations = @(
        "Informational spot check only; does not change §9.1 expected/actual thresholds or baselines.",
        "The daemon sample is taken at ready+2s, while startup reconciliation may still be running; do not compare it 1:1 with the P0 steady-state budget.",
        "The prepared 50k data dir was reused (warm-start); this is the same protocol used by the P0 daemon harness."
    )
}
$result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $OutPath -Encoding utf8
Write-Host ("RESULT spotcheck: benchExit={0} insertMs={1} p95={2} daemonReady={3}s rss={4}MB" -f $benchExit, $bench.insertMs, $bench.queryP95Ms, $readySeconds, $rssMb)
if ($benchExit -ne 0 -or $startExit -ne 0) { exit 1 }
exit 0
