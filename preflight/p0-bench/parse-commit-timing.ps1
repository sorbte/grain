# P0 final closure — parse daemon-internal `index.commit.timing` events (Windows).
#
# `index.commit.timing {"commitMs":<f64>,"docs":<int>}` is emitted by the daemon
# after a successful Tantivy commit + reader reload (design D3). This parser
# turns the raw daemon.log lines into the commit-p95 evidence consumed by the
# final closure report; it never invents a sample and reports an insufficient
# sample count instead of a p95.
#
# Usage:
#   pwsh -File preflight/p0-bench/parse-commit-timing.ps1 `
#        -Log .buildtmp\rss-residual-windows\.grain\daemon.log `
#        -Binary target\release\grain.exe `
#        -OutFile preflight/results/p0-final-closure/commit-p95/windows-commit-p95.json
param(
    [Parameter(Mandatory = $true)][string]$Log,
    [Parameter(Mandatory = $true)][string]$OutFile,
    [string]$Binary = "target\release\grain.exe",
    [string]$Rep = "win11-dev-01",
    [int]$MinimumSamples = 20
)
$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
function Resolve-RepoPath([string]$Path) {
    if ([System.IO.Path]::IsPathRooted($Path)) { return $Path }
    return (Join-Path $RepoRoot $Path)
}
$logPath = Resolve-RepoPath $Log
$outPath = Resolve-RepoPath $OutFile
if (-not (Test-Path -LiteralPath $logPath)) { throw "daemon log missing: $logPath" }
if (-not (Test-Path -LiteralPath (Resolve-RepoPath $Binary))) { throw "binary missing: $Binary" }

$events = @()
$badLines = 0
foreach ($line in (Get-Content -LiteralPath $logPath -Encoding UTF8 -ErrorAction SilentlyContinue)) {
    $marker = "index.commit.timing "
    $index = $line.IndexOf($marker, [System.StringComparison]::Ordinal)
    if ($index -lt 0) { continue }
    $payload = $line.Substring($index + $marker.Length).Trim()
    try {
        $value = $payload | ConvertFrom-Json
        $commitMs = [double]$value.commitMs
        if ($commitMs -lt 0) { throw "negative commitMs" }
        $events += [pscustomobject]@{ commitMs = $commitMs; docs = [int]$value.docs }
    } catch {
        $badLines++
    }
}
$samples = @($events | ForEach-Object { [double]$_.commitMs } | Sort-Object)
function Get-Percentile([double[]]$Values, [double]$P) {
    if ($Values.Count -eq 0) { return $null }
    $rank = [int][math]::Floor(($Values.Count - 1) * $P)
    return [math]::Round($Values[$rank], 6)
}
$sha = (Get-FileHash (Resolve-RepoPath $Binary) -Algorithm SHA256).Hash.ToLowerInvariant()
$status = if ($samples.Count -ge $MinimumSamples -and $badLines -eq 0) { "measured" } else { "insufficient samples" }
$record = [ordered]@{
    v               = 1
    kind            = "commit-p95"
    generatedAt     = (Get-Date).ToUniversalTime().ToString("o")
    rep             = $Rep
    platform        = "windows"
    binary          = (Resolve-RepoPath $Binary)
    binarySha256    = $sha
    sourceLog       = $logPath
    event           = "index.commit.timing"
    processBoundary = "daemon-internal Tantivy commit + reader reload (not an MCP/CLI client round-trip)"
    status          = $status
    sampleCount     = $samples.Count
    parseErrors     = $badLines
    minimumSamples  = $MinimumSamples
    samplesMs       = @($samples)
    minMs           = if ($samples.Count) { [math]::Round($samples[0], 6) } else { $null }
    p50Ms           = Get-Percentile $samples 0.50
    p95Ms           = Get-Percentile $samples 0.95
    maxMs           = if ($samples.Count) { [math]::Round($samples[-1], 6) } else { $null }
    meanMs          = if ($samples.Count) { [math]::Round((($samples | Measure-Object -Average).Average), 6) } else { $null }
    docsPerEvent    = @($events | ForEach-Object { $_.docs })
    budget          = "none in §9.1; the search-index spec requires the internal measurement, not a client proxy"
    limitations     = @(
        "Samples come from the daemon's structured log line; a malformed line is counted in parseErrors and makes status 'insufficient samples'.",
        "The daemon log is cleared by the measurement harness before each round; only the current round's events are parsed.",
        "The event contains commitMs and docs only: no paths, body text or tokens are logged."
    )
}
$outDir = Split-Path -Parent $outPath
if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
$record | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $outPath -Encoding UTF8
Write-Host ("RESULT commit-p95 windows: status={0} samples={1} p50={2} ms p95={3} ms" -f $status, $samples.Count, $record.p50Ms, $record.p95Ms)
if ($status -ne "measured") { exit 1 }
exit 0
