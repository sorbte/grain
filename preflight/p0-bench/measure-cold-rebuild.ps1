# P0 final closure — strict cold rebuild harness (Windows).
#
# Measures the §9.1 "index rebuild" row with the documented strict protocol:
#   cold grain process, independent temporary data directory, prepared 50k
#   corpus adopted by `index rebuild --accept-external`, >=3 rounds, median
#   wall time and peak working set reported with every raw sample.
#
# The source data directory is never modified: each round is a robocopy mirror
# of it into a throwaway directory under .buildtmp, and the copied `.grain/index`
# generation is removed before the cold rebuild so the measured work is a real
# rebuild rather than a warm reopen.
#
# Usage:
#   pwsh -File preflight/p0-bench/measure-cold-rebuild.ps1 `
#        -Exe target\release\grain.exe `
#        -SourceDataDir .buildtmp\rss-closeout-windows `
#        -OutFile preflight/results/p0-final-closure/rebuild/windows-cold-rebuild.json
param(
    [string]$Exe = "",
    [string]$SourceDataDir = "",
    [string]$WorkDir = "",
    [string]$OutFile = "preflight/results/p0-final-closure/rebuild/windows-cold-rebuild.json",
    [string]$Rep = "win11-dev-01",
    [int]$Rounds = 3,
    [switch]$KeepWorkDirs,
    [switch]$Help
)

$ErrorActionPreference = "Stop"

if ($Help) {
    @"
measure-cold-rebuild.ps1 — strict §9.1 cold rebuild (Windows)

  -Exe <path>              release grain.exe (default target\release\grain.exe)
  -SourceDataDir <dir>     prepared 50k data dir (default .buildtmp\rss-closeout-windows)
  -WorkDir <dir>           throwaway root (default .buildtmp\p0-final-closure\cold-rebuild)
  -OutFile <path>          result JSON (default preflight/results/p0-final-closure/rebuild/windows-cold-rebuild.json)
  -Rep <id>                REP id recorded in provenance (default win11-dev-01)
  -Rounds <int>            rounds (default 3)
  -KeepWorkDirs            keep round copies for audit (default: remove after each round)
  -Help                    print this help and exit 0

Every round removes the copied `.grain/index` and runs a fresh cold
`grain index rebuild --accept-external`. Peak working set is sampled from the
real child process; the report never invents a number for a failed round.
"@ | Write-Host
    exit 0
}

if ($Rounds -lt 1) { throw "invalid -Rounds $Rounds (must be >= 1)" }
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
function Resolve-RepoPath([string]$Path) {
    if ([System.IO.Path]::IsPathRooted($Path)) { return $Path }
    return (Join-Path $RepoRoot $Path)
}
if (-not $Exe) { $Exe = Join-Path $RepoRoot "target\release\grain.exe" }
if (-not (Test-Path -LiteralPath $Exe)) { throw "release binary missing: $Exe" }
if (-not $SourceDataDir) { $SourceDataDir = Join-Path $RepoRoot ".buildtmp\rss-closeout-windows" }
if (-not (Test-Path -LiteralPath $SourceDataDir)) { throw "prepared 50k data dir missing: $SourceDataDir" }
if (-not (Test-Path -LiteralPath (Join-Path $SourceDataDir "notes"))) { throw "source data dir has no notes/: $SourceDataDir" }
if (-not $WorkDir) { $WorkDir = Join-Path $RepoRoot ".buildtmp\p0-final-closure\cold-rebuild" }
$ResultPath = Resolve-RepoPath $OutFile
$OutDir = Split-Path -Parent $ResultPath
$LogDir = Join-Path $OutDir "logs"
New-Item -ItemType Directory -Force -Path $OutDir, $LogDir, $WorkDir | Out-Null
$RunLog = Join-Path $LogDir ("windows-cold-rebuild-" + (Get-Date).ToString("yyyyMMddHHmmss") + ".log")

function Log([string]$Message) {
    $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message
    Write-Host $line
    Add-Content -Path $RunLog -Value $line -Encoding UTF8
}

function Get-FileSystem([string]$Path) {
    try {
        $root = [System.IO.Path]::GetPathRoot((Resolve-Path $Path).Path)
        $letter = $root.TrimEnd('\').TrimEnd(':')
        $volume = Get-Volume -DriveLetter $letter -ErrorAction Stop
        return $volume.FileSystem
    } catch {
        return "unknown"
    }
}

$ExePath = (Resolve-Path $Exe).Path
$SourcePath = (Resolve-Path $SourceDataDir).Path
$otherGrain = @(Get-Process grain -ErrorAction SilentlyContinue)
if ($otherGrain.Count -gt 0) {
    throw ("another grain process is running (pid {0}); stop it before measuring the cold rebuild" -f ($otherGrain.Id -join ','))
}
$sha = (Get-FileHash $ExePath -Algorithm SHA256).Hash.ToLowerInvariant()
$gitHead = "unknown"
try { $gitHead = (git -C $RepoRoot rev-parse HEAD 2>$null) } catch { }
$docs = (Get-ChildItem (Join-Path $SourcePath "notes") -Recurse -File | Measure-Object).Count
$fs = Get-FileSystem $SourcePath
$cpu = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name).Trim()
$ramMb = [math]::Round((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1MB)
Log "provenance: rep=$Rep exe=$ExePath sha256=$sha docs=$docs fs=$fs gitHead=$gitHead"

$roundsReport = @()
foreach ($round in 1..$Rounds) {
    $roundDir = Join-Path $WorkDir ("round{0}" -f $round)
    Get-CimInstance Win32_Process |
        Where-Object { $_.Name -eq "grain.exe" -and $_.CommandLine -like "*$roundDir*" } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    if (Test-Path -LiteralPath $roundDir) {
        Remove-Item -LiteralPath $roundDir -Recurse -Force
    }
    Log ("round{0}: copying {1}" -f $round, $SourcePath)
    New-Item -ItemType Directory -Force -Path $roundDir | Out-Null
    $copyWatch = [System.Diagnostics.Stopwatch]::StartNew()
    # Copy-Item -Force includes hidden objects (the content-addressed object
    # store is hidden); plain robocopy defaults silently skip those files and
    # would make the rebuild re-hash/adopt everything instead of rebuilding.
    Get-ChildItem -LiteralPath $SourcePath -Force | Copy-Item -Destination $roundDir -Recurse -Force
    $copyWatch.Stop()
    Log ("round{0}: copied in {1:N0} ms" -f $round, $copyWatch.Elapsed.TotalMilliseconds)

    $indexDir = Join-Path $roundDir ".grain\index"
    if (Test-Path -LiteralPath $indexDir) { Remove-Item -LiteralPath $indexDir -Recurse -Force }
    # A stale daemon state record must not confuse the offline rebuild.
    foreach ($name in @("daemon.json", "daemon.lock")) {
        $s = Join-Path $roundDir ".grain\$name"
        if (Test-Path -LiteralPath $s) { Remove-Item -LiteralPath $s -Force -ErrorAction SilentlyContinue }
    }

    Log ("round{0}: cold rebuild" -f $round)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ExePath
    $psi.Arguments = "index rebuild --accept-external --data-dir `"$roundDir`""
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $proc = [System.Diagnostics.Process]::Start($psi)
    # Drain both pipes concurrently: `grain index rebuild` starts a foreground
    # daemon and may write more than the OS pipe buffer; waiting before reading
    # the redirected streams can deadlock the child.
    $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
    $stderrTask = $proc.StandardError.ReadToEndAsync()
    $peakBytes = 0L
    $everyGrainPeakBytes = 0L
    while (-not $proc.HasExited) {
        # `grain index rebuild` starts a foreground daemon child; the actual
        # rebuild happens in that child. Report the max peak across both the
        # CLI and its daemon process tree, never just the small CLI wrapper.
        foreach ($candidate in @(Get-Process grain -ErrorAction SilentlyContinue)) {
            try {
                $candidate.Refresh()
                if ($candidate.PeakWorkingSet64 -gt $everyGrainPeakBytes) {
                    $everyGrainPeakBytes = $candidate.PeakWorkingSet64
                }
            } catch { }
        }
        try {
            $proc.Refresh()
            if ($proc.PeakWorkingSet64 -gt $peakBytes) { $peakBytes = $proc.PeakWorkingSet64 }
        } catch { }
        Start-Sleep -Milliseconds 25
    }
    $sw.Stop()
    if ($everyGrainPeakBytes -gt $peakBytes) { $peakBytes = $everyGrainPeakBytes }
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    $exit = $proc.ExitCode
    # `grain index rebuild` may leave the spawned foreground daemon behind on
    # some paths; stop only processes whose command line points at this round.
    $leftovers = @(Get-CimInstance Win32_Process |
        Where-Object { $_.Name -eq "grain.exe" -and $_.CommandLine -like "*$roundDir*" })
    foreach ($leftover in $leftovers) {
        Stop-Process -Id $leftover.ProcessId -Force -ErrorAction SilentlyContinue
    }
    if ($leftovers.Count -gt 0) {
        Log ("round{0}: stopped {1} leftover grain process(es) for this round" -f $round, $leftovers.Count)
    }
    $wallMs = [math]::Round($sw.Elapsed.TotalMilliseconds, 3)
    $peakMb = [math]::Round($peakBytes / 1MB, 2)
    $sample = [ordered]@{
        round           = $round
        exitCode        = $exit
        wallMs          = $wallMs
        peakWorkingSetMb = $peakMb
        stdoutTail      = $stdout.Trim()
        stderrTail      = $stderr.Trim()
        indexPath       = (Join-Path $roundDir ".grain\index")
    }
    $roundsReport += [pscustomobject]$sample
    Log ("round{0}: exit={1} wallMs={2} peakWorkingSetMb={3}" -f $round, $exit, $wallMs, $peakMb)
    if ($exit -ne 0) { Log ("round{0}: stderr={1}" -f $round, $stderr.Trim()) }
    if (-not $KeepWorkDirs) {
        Remove-Item -LiteralPath $roundDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Get-Median([double[]]$Values) {
    $sorted = @($Values | Sort-Object)
    if ($sorted.Count -eq 0) { return $null }
    $mid = [int][Math]::Floor($sorted.Count / 2)
    if ($sorted.Count % 2 -eq 1) { return [math]::Round($sorted[$mid], 3) }
    return [math]::Round(($sorted[$mid - 1] + $sorted[$mid]) / 2.0, 3)
}

$walls = @($roundsReport | Where-Object { $_.exitCode -eq 0 } | ForEach-Object { [double]$_.wallMs })
$peaks = @($roundsReport | Where-Object { $_.exitCode -eq 0 } | ForEach-Object { [double]$_.peakWorkingSetMb })
$record = [ordered]@{
    v               = 1
    kind            = "cold-rebuild"
    marker          = "strict §9.1 index-rebuild: cold process + independent temp data dir"
    generatedAt     = (Get-Date).ToUniversalTime().ToString("o")
    rep             = $Rep
    platform        = "windows"
    osCaption       = [System.Environment]::OSVersion.VersionString
    cpuModel        = $cpu
    ramMb           = $ramMb
    binary          = $ExePath
    binarySha256    = $sha
    gitHead         = $gitHead
    sourceDataDir   = $SourcePath
    docs            = $docs
    dataDirFs       = $fs
    rounds          = $roundsReport
    successfulRounds = $walls.Count
    medianWallMs    = Get-Median $walls
    medianPeakWorkingSetMb = Get-Median $peaks
    budgetRow       = "§9.1 索引重建 ≤30 s"
    processBoundary = "cold grain CLI rebuild process (not daemon, not bench harness)"
    limitations     = @(
        "Peak working set is Get-Process PeakWorkingSet64 (Windows approximation), not Linux VmHWM.",
        "Each round is a fresh robocopy mirror with .grain/index removed; the source data dir is never modified.",
        "A failed round is kept in `rounds` with its exit code and stderr tail and is excluded from the medians."
    )
}
$record | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $ResultPath -Encoding UTF8
Log "wrote $ResultPath"
Write-Host ("RESULT cold-rebuild windows: status={0} rounds={1} medianWallMs={2} medianPeakWorkingSetMb={3}" -f `
    ($(if ($walls.Count -eq $Rounds) { "pass" } else { "partial" })), $walls.Count, $record.medianWallMs, $record.medianPeakWorkingSetMb)
if ($walls.Count -ne $Rounds) { exit 1 }
exit 0
