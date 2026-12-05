# §9.1 daemon 50k steady-state RSS — Windows native, measurement-only rerun.
#
# Why this script exists (not a rewrite of history):
#   The first run (2026-12-05 10:28-10:35, recorded in rss-50k-windows.json with
#   status="failed") adopted the 50k synthetic corpus and rebuilt the design-schema
#   generation, but the CLI client's fixed 300 s IPC read timeout expired while the
#   daemon kept working; the daemon completed the rebuild in the background and the
#   steady-state samples of that run are valid. `run-rss-windows.ps1` only has a
#   full-flow mode, so this script performs the missing clean measurement phase on
#   the *existing* indexed 50k data dir, without re-adopting or rebuilding.
#   It preserves the whole previous run (status, adoption step, CLI timeout, prior
#   binary/index/RSS metadata) under "history.previousRun" and backs the old JSON
#   up before writing the new one.
#
# What this run proves: a fresh daemon process on the already-built 50k index
# reaches steady state and answers 20 searches; the steady RSS numbers are real
# process samples. It does NOT re-prove adoption (that happened in the previous
# round) and the peak RSS here excludes the in-process rebuild.
#
# Usage:
#   pwsh -File preflight/p0-bench/measure-rss-windows.ps1 [-Docs 50000] [-DataDir <path>] [-Port 0]
param(
    [int]$Docs = 50000,
    [string]$DataDir = "",
    [int]$Port = 0,
    [string]$OutFile = "rss-50k-windows.json",
    [string]$HistoryFile = "rss-50k-windows.json"
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$Exe = Join-Path $RepoRoot "target\release\grain.exe"
$OutDir = Join-Path $RepoRoot "preflight\results\p0\bench"
$LogDir = Join-Path $OutDir "logs"
$TempDir = Join-Path $RepoRoot ".buildtmp"
if (-not $DataDir) { $DataDir = Join-Path $TempDir "rss-50k-windows" }

$env:PATH = "C:\Users\xian\.cargo\bin;E:\msys64\ucrt64\bin;$env:PATH"
$env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"
$env:RUSTUP_AUTO_INSTALL = "0"
$env:TEMP = $TempDir
$env:TMP = $TempDir

New-Item -ItemType Directory -Force -Path $OutDir, $LogDir, $TempDir | Out-Null
if (-not (Test-Path $Exe)) { throw "release binary missing: $Exe (run cargo build -p grain --release)" }
if (-not (Test-Path (Join-Path $DataDir "notes"))) { throw "data dir has no notes/: $DataDir (run the full run-rss-windows.ps1 once)" }

$ResultPath = Join-Path $OutDir $OutFile
$HistoryPath = Join-Path $OutDir $HistoryFile
$RunLog = Join-Path $LogDir ([System.IO.Path]::GetFileNameWithoutExtension($OutFile) + "-measure.log")
$script:Steps = @()
$script:StartedAll = Get-Date

function Log([string]$Message) {
    $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message
    Write-Host $line
    Add-Content -Path $RunLog -Value $line -Encoding UTF8
}

function Get-FreePort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $chosen = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    $listener.Stop()
    return $chosen
}

function Invoke-Step([string]$Name, [scriptblock]$Body) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $result = & $Body
    $sw.Stop()
    $step = [ordered]@{
        name      = $Name
        elapsedMs = [int]$sw.ElapsedMilliseconds
        ok        = if ($result -is [hashtable] -and $result.ContainsKey("ok")) { [bool]$result.ok } else { $true }
    }
    if ($result -is [hashtable]) { foreach ($key in $result.Keys) { if ($key -ne "ok") { $step[$key] = $result[$key] } } }
    $script:Steps += $step
    return $result
}

function Get-DirBytes([string]$Path) {
    if (-not (Test-Path $Path)) { return 0 }
    $total = [uint64]0
    foreach ($file in Get-ChildItem -LiteralPath $Path -Recurse -File -ErrorAction SilentlyContinue) {
        $total += [uint64]$file.Length
    }
    return $total
}

function Read-DaemonRecord([string]$DataDir) {
    $path = Join-Path $DataDir ".grain\daemon.json"
    if (-not (Test-Path $path)) { return $null }
    return Get-Content -LiteralPath $path -Raw | ConvertFrom-Json
}

function Get-DaemonPid([string]$DataDir) {
    $record = Read-DaemonRecord $DataDir
    if ($null -eq $record -or $null -eq $record.pid) { return $null }
    return [int]$record.pid
}

function Get-IndexStatus([string]$DataDir) {
    $raw = & $Exe --data-dir $DataDir index status --json 2>$null
    if ($LASTEXITCODE -ne 0 -or -not $raw) { return $null }
    try { return ($raw | Out-String | ConvertFrom-Json) } catch { return $null }
}

function Get-RssSample([string]$Phase) {
    $daemonPid = Get-DaemonPid $DataDir
    if ($null -eq $daemonPid) { throw "daemon pid unavailable (daemon.json missing pid)" }
    $proc = Get-Process -Id $daemonPid -ErrorAction Stop
    [pscustomobject][ordered]@{
        phase                = $Phase
        at                   = (Get-Date).ToString("o")
        workingSetBytes      = [int64]$proc.WorkingSet64
        workingSetMb         = [math]::Round($proc.WorkingSet64 / 1MB, 2)
        privateBytes         = [int64]$proc.PrivateMemorySize64
        privateMb            = [math]::Round($proc.PrivateMemorySize64 / 1MB, 2)
        peakWorkingSetBytes  = [int64]$proc.PeakWorkingSet64
        peakWorkingSetMb     = [math]::Round($proc.PeakWorkingSet64 / 1MB, 2)
        peakPrivateBytes     = [int64]$proc.PeakPagedMemorySize64
    }
}

function Measure-Steady([string]$Phase) {
    Start-Sleep -Seconds 2
    $samples = @()
    for ($i = 1; $i -le 3; $i++) {
        $samples += Get-RssSample "$Phase/sample$i"
        if ($i -lt 3) { Start-Sleep -Seconds 1 }
    }
    $workingSets = @($samples | ForEach-Object { $_.workingSetMb } | Sort-Object)
    $privates = @($samples | ForEach-Object { $_.privateMb } | Sort-Object)
    [pscustomobject][ordered]@{
        phase              = $Phase
        samples            = $samples
        workingSetMedianMb = $workingSets[[int][math]::Floor($workingSets.Count / 2)]
        workingSetMaxMb    = ($workingSets | Measure-Object -Maximum).Maximum
        privateMedianMb    = $privates[[int][math]::Floor($privates.Count / 2)]
        privateMaxMb       = ($privates | Measure-Object -Maximum).Maximum
    }
}

if (-not (Test-Path $RunLog)) { New-Item -ItemType File -Path $RunLog | Out-Null }

# --- 0. preserve the previous full-flow run (never rewritten) ------------------
# History is read from HistoryFile (the full-flow result), which may differ from
# OutFile (this measurement result). The history file is copied aside, not changed.
$previous = $null
$previousBackup = Join-Path $LogDir ([System.IO.Path]::GetFileNameWithoutExtension($HistoryFile) + ".previous-run.json")
if (Test-Path $HistoryPath) {
    $previous = Get-Content -LiteralPath $HistoryPath -Raw | ConvertFrom-Json
    Copy-Item -LiteralPath $HistoryPath -Destination $previousBackup -Force
    Log "previous run ($HistoryFile) backed up to $previousBackup (status=$($previous.status), generatedAt=$($previous.generatedAt))"
} else {
    Log "previous run history file not found: $HistoryPath"
}
$previousAdoption = @()
$previousRebuild = $null
if ($null -ne $previous) {
    foreach ($step in @($previous.steps)) {
        if ($step.name -match "rebuild|reconcile|index ready") { $previousAdoption += $step }
        if ($null -eq $previousRebuild -and $step.name -match "rebuild") { $previousRebuild = $step }
    }
}
# Describe the previous round's adoption truthfully (do not assume it timed out):
$previousRebuildOk = if ($null -ne $previousRebuild) { [bool]$previousRebuild.ok } else { $null }
$previousCliExit = if ($null -ne $previousRebuild) { $previousRebuild.cliExitCode } else { $null }
$previousIsMeasurement = if ($null -ne $previous) { $null -ne $previous.PSObject.Properties["measurementRound"] } else { $false }
if ($null -eq $previous) {
    $previousAdoptionNote = "no previous result JSON found; this round is still a measurement-only run"
} elseif ($previousRebuildOk -and "$previousCliExit" -eq "0") {
    $previousAdoptionNote = "adoption + rebuild --accept-external were performed by the previous round (generatedAt=$($previous.generatedAt)) and the CLI long call completed by itself with exit code 0 (no 300 s global read timeout in the fixed client); this round only measures steady state"
} elseif ($null -ne $previousRebuild -and -not $previousRebuildOk) {
    $previousAdoptionNote = "adoption + rebuild --accept-external were performed by the previous round (generatedAt=$($previous.generatedAt)); that round's CLI hit the then-fixed 300 s IPC read timeout while the daemon completed the rebuild in the background; this round only measures steady state"
} else {
    $previousAdoptionNote = "adoption/rebuild history taken from the previous result JSON (generatedAt=$($previous.generatedAt)); this round only measures steady state"
}
$previousIpcNote = if ($null -eq $previousRebuild) {
    "no rebuild step in the previous result JSON"
} elseif ($previousRebuildOk -and "$previousCliExit" -eq "0") {
    "The previous round's rebuild --accept-external CLI completed by itself with exit code 0 after $($previousRebuild.cliWallMs) ms (the fixed client has no global read timeout); this round's measurement reuses that index."
} else {
    "The previous round's rebuild --accept-external CLI outcome was ok=$($previousRebuildOk)/cliExit=$previousCliExit; crates/grain-core/src/ipc_client.rs was fixed to remove the global 300 s read timeout and this round's binary includes that fix (see binaryTimestamp)."
}

# Stop any daemon already bound to this temp data dir (idempotent).
& $Exe --data-dir $DataDir daemon stop *> $null
Start-Sleep -Milliseconds 500

# --- 1. corpus on disk (unchanged, no regenerate) -----------------------------
$noteFiles = @(Get-ChildItem -Path (Join-Path $DataDir "notes") -Recurse -Filter "*.md" -File -ErrorAction SilentlyContinue)
$corpusBytes = [uint64](($noteFiles | Measure-Object -Property Length -Sum).Sum)
if ($noteFiles.Count -ne $Docs) { throw "corpus has $($noteFiles.Count) notes, expected $Docs (this script does not generate/re-adopt)" }
Log "corpus: $($noteFiles.Count) notes, $corpusBytes bytes (reused, not regenerated)"

# --- 2. settings: fresh idle port, keep long-task start timeout ---------------
$grainDir = Join-Path $DataDir ".grain"
$settingsPath = Join-Path $grainDir "settings.json"
if ($Port -eq 0) { $Port = Get-FreePort }
$settings = [ordered]@{ v = 1; values = [ordered]@{ "daemon.port" = $Port; "daemon.startTimeoutSeconds" = 300 } }
$settings | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $settingsPath -Encoding UTF8
Log "data dir: $DataDir"
Log "settings: $settingsPath (daemon.port=$Port, startTimeoutSeconds=300)"

# --- 3. start daemon on the existing indexed data dir ------------------------
Log "starting daemon on existing 50k index..."
$startSw = [System.Diagnostics.Stopwatch]::StartNew()
$startOut = & $Exe --data-dir $DataDir daemon start 2>&1 | Out-String
$startSw.Stop()
$startOk = $LASTEXITCODE -eq 0
$script:Steps += [ordered]@{ name = "daemon start (existing indexed data dir)"; command = "grain --data-dir <tmp> daemon start"; elapsedMs = [int]$startSw.ElapsedMilliseconds; ok = $startOk; output = $startOut.Trim() }
Log "daemon start exit=$LASTEXITCODE elapsed=$([int]$startSw.ElapsedMilliseconds)ms: $($startOut.Trim() -replace "`r?`n", " / ")"
if (-not $startOk) { throw "daemon start failed: $startOut" }

$daemonRecord = Read-DaemonRecord $DataDir
$daemonPid = Get-DaemonPid $DataDir
if ($null -eq $daemonPid) { throw "daemon pid missing after start" }
Log "daemon pid=$daemonPid port=$($daemonRecord.port) state=$($daemonRecord.state)"
$health = Invoke-RestMethod -Uri ("http://127.0.0.1:{0}/health" -f $daemonRecord.port) -TimeoutSec 10
Log "health: ready=$($health.ready) indexReady=$($health.indexReady) state=$($health.state)"

# --- 4. verify the pre-built index is active (no adoption/rebuild this round) -
$verifySw = [System.Diagnostics.Stopwatch]::StartNew()
$status = $null
$deadline = (Get-Date).AddSeconds(300)
while ((Get-Date) -lt $deadline) {
    $status = Get-IndexStatus $DataDir
    if ($null -ne $status -and $status.indexReady -and $status.rowCount -eq $Docs -and $status.unindexedCount -eq 0) { break }
    Start-Sleep -Milliseconds 500
}
$verifySw.Stop()
$indexPrebuilt = $null -ne $status -and $status.indexReady -and $status.rowCount -eq $Docs -and $status.unindexedCount -eq 0
$script:Steps += [ordered]@{
    name = "verify pre-built 50k index active (no adoption/rebuild this round)"
    command = "grain --data-dir <tmp> index status --json"
    elapsedMs = [int]$verifySw.ElapsedMilliseconds; ok = $indexPrebuilt
    rows = if ($status) { $status.rowCount } else { $null }
    unindexedCount = if ($status) { $status.unindexedCount } else { $null }
    segments = if ($status) { $status.segments } else { $null }
    indexReady = if ($status) { $status.indexReady } else { $null }
    generation = $null
    note = $previousAdoptionNote
}
if (-not $indexPrebuilt) { throw "pre-built index is not active (rows=$($status.rowCount) indexReady=$($status.indexReady) unindexed=$($status.unindexedCount))" }
Log ("index active: rows={0} indexReady={1} unindexed={2} segments={3} state={4}" -f `
        $status.rowCount, $status.indexReady, $status.unindexedCount, $status.segments, $status.state)

# --- 5. steady RSS + 20 queries + steady RSS ---------------------------------
$preQuery = Measure-Steady "post-start-steady"
Log ("RSS post-start steady: workingSetMedian={0}MB privateMedian={1}MB" -f $preQuery.workingSetMedianMb, $preQuery.privateMedianMb)

$queries = @("连接", "数据库连接", "缓存穿透", "链路追踪", "throughput", "GetNamedSecurityInfo", "kb_store", "v1.2.3", "GORM连接池", "HTTP/2")
$queryResults = @()
Log "running 20 notes search queries (2 x 10)..."
for ($round = 1; $round -le 2; $round++) {
    foreach ($query in $queries) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $out = & $Exe --data-dir $DataDir notes search $query --limit 20 --json 2>$null | Out-String
        $sw.Stop()
        $code = $LASTEXITCODE
        $hits = $null
        if ($code -eq 0 -and $out.Trim()) {
            try { $hits = ($out | ConvertFrom-Json).totalHits } catch { $hits = $null }
        }
        $queryResults += [pscustomobject][ordered]@{
            round = $round; query = $query; exitCode = $code; totalHits = $hits
            wallMs = [math]::Round($sw.Elapsed.TotalMilliseconds, 2)
        }
        Log ("query round={0} '{1}' exit={2} hits={3} wall={4}ms" -f $round, $query, $code, $hits, [math]::Round($sw.Elapsed.TotalMilliseconds, 2))
    }
}
$queryWall = @($queryResults | ForEach-Object { $_.wallMs } | Sort-Object)
$queryStats = [ordered]@{
    count      = $queryResults.Count
    wallMinMs  = ($queryWall | Measure-Object -Minimum).Minimum
    wallP50Ms  = $queryWall[[int][math]::Floor($queryWall.Count / 2)]
    wallMaxMs  = ($queryWall | Measure-Object -Maximum).Maximum
    note       = "CLI wall time per query (process spawn + IPC + search); §9.1 p95 is a daemon-internal measure, so these numbers are NOT comparable to it."
}
$queriesOk = @($queryResults | Where-Object { $_.exitCode -ne 0 }).Count -eq 0
Log ("queries: {0} runs, allExit0={1}, wall min/p50/max = {2}/{3}/{4} ms" -f $queryStats.count, $queriesOk, $queryStats.wallMinMs, $queryStats.wallP50Ms, $queryStats.wallMaxMs)
$script:Steps += [ordered]@{ name = "20 notes search queries"; command = "grain --data-dir <tmp> notes search <q> --limit 20 --json"; elapsedMs = [int](($queryWall | Measure-Object -Sum).Sum); ok = $queriesOk }

$postQuery = Measure-Steady "post-query-steady"
Log ("RSS post-query steady: workingSetMedian={0}MB privateMedian={1}MB peakWorkingSet={2}MB" -f $postQuery.workingSetMedianMb, $postQuery.privateMedianMb, ($postQuery.samples[-1].peakWorkingSetMb))

# --- 6. index size metrics (filesystem, current generation) -------------------
$status = Get-IndexStatus $DataDir
$indexRoot = Join-Path $DataDir ".grain\index"
$authorityRoot = Join-Path $DataDir ".grain\authority"
$indexBytes = Get-DirBytes $indexRoot
$authorityBytes = Get-DirBytes $authorityRoot
$currentGeneration = $null
$currentPtr = Join-Path $indexRoot "current"
if (Test-Path $currentPtr) { $currentGeneration = (Get-Content -LiteralPath $currentPtr -Raw).Trim() }
$currentGenDir = if ($currentGeneration) { Join-Path $indexRoot $currentGeneration } else { $null }
$tantivyBytes = if ($currentGenDir) { Get-DirBytes (Join-Path $currentGenDir "tantivy") } else { 0 }
$sidecarBytes = [uint64]0
if ($currentGenDir) {
    $sidecarPath = Join-Path $currentGenDir "meta.db"
    if (Test-Path $sidecarPath) { $sidecarBytes = [uint64](Get-Item -LiteralPath $sidecarPath).Length }
}
$indexTotalBytes = [uint64]($tantivyBytes + $sidecarBytes)
$indexTotalRatio = if ($corpusBytes -gt 0) { [math]::Round($indexTotalBytes / $corpusBytes, 4) } else { 0 }

# --- 7. stop daemon -----------------------------------------------------------
$stopSw = [System.Diagnostics.Stopwatch]::StartNew()
$stopOut = & $Exe --data-dir $DataDir daemon stop 2>&1 | Out-String
$stopSw.Stop()
$stopExit = $LASTEXITCODE
$stopped = $false
for ($i = 0; $i -lt 50; $i++) {
    if ($null -eq (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue)) { $stopped = $true; break }
    Start-Sleep -Milliseconds 200
}
$script:Steps += [ordered]@{ name = "daemon stop"; command = "grain --data-dir <tmp> daemon stop"; elapsedMs = [int]$stopSw.ElapsedMilliseconds; ok = $stopped; exitCode = $stopExit; output = $stopOut.Trim() }
Log "daemon stop exit=$stopExit processExited=$stopped"

$totalMs = ((Get-Date) - $script:StartedAll).TotalMilliseconds
$passed = $indexPrebuilt -and $queriesOk -and $stopped -and ($null -ne $postQuery)

$result = [ordered]@{
    v                       = 1
    kind                    = "daemon-50k-rss"
    platform                = "windows"
    status                  = if ($passed) { "pass" } else { "failed" }
    statusSemantics         = "pass = steady-state RSS measurement round completed on the previously built 50k index (daemon start -> steady samples -> 20 queries -> steady samples -> stop). The adoption/rebuild of this data dir happened in the previous round and is kept under history.previousRun; it is not re-run here."
    measurementRound        = 2
    os                      = [System.Environment]::OSVersion.VersionString
    cpu                     = (Get-CimInstance Win32_Processor | Select-Object -First 1 -ExpandProperty Name)
    logicalCpus             = [Environment]::ProcessorCount
    rustc                   = (& rustc --version 2>&1 | Out-String).Trim()
    rustcNote               = "binary built with rustc 1.100.1-x86_64-pc-windows-gnu (release)"
    binary                  = $Exe
    binaryBytes             = (Get-Item $Exe).Length
    binaryTimestamp         = (Get-Item $Exe).LastWriteTime.ToString("o")
    dataDir                 = $DataDir
    generatedAt             = (Get-Date).ToString("o")
    totalWallMs             = [int]$totalMs
    corpus                  = [ordered]@{
        docs          = $Docs
        notesOnDisk   = $noteFiles.Count
        corpusBytes   = $corpusBytes
        bytesPerNote  = [math]::Round($corpusBytes / $Docs, 1)
        synthetic     = $true
        generator     = "preflight/p0-bench/gen-50k.ps1"
        shape         = "notes/<project>/<year>/<month>/note-NNNNN.md, ~600 B, CJK+ASCII frontmatter+body (deterministic LCG)"
    }
    settings                = [ordered]@{ path = $settingsPath; daemonPort = $Port; daemonStartTimeoutSeconds = 300; daemonPortNote = "47821 is held by wslrelay.exe on this host; an idle ephemeral port was chosen" }
    daemon                  = [ordered]@{ pid = $daemonPid; record = $daemonRecord; health = $health }
    rssMeasurement          = [ordered]@{
        method        = "Windows Get-Process -Id <pid>: WorkingSet64 / PrivateMemorySize64 / PeakWorkingSet64 (GetProcessMemoryInfo not exposed, same documented approximation as grain bench §9.3)"
        samplingCmd   = "Get-Process -Id <pid> | Select-Object WorkingSet64,PrivateMemorySize64,PeakWorkingSet64"
        steadyRule    = "ready + 2 s settle, then 3 samples 1 s apart; median reported (§9.1 steady-state definition)"
        postStart     = $preQuery
        postQuery     = $postQuery
        steadyWorkingSetMb = $postQuery.workingSetMedianMb
        steadyPrivateMb    = $postQuery.privateMedianMb
        peakWorkingSetMb   = ($postQuery.samples[-1].peakWorkingSetMb)
        peakPrivateMb      = ([math]::Round($postQuery.samples[-1].peakPrivateBytes / 1MB, 2))
        note          = "This round's PeakWorkingSet64 covers startup scan + 20 queries only (no in-process rebuild); the previous round's peak (105.27 MB) included the rebuild and is kept under history.previousRun. Steady samples are taken after 2 s settle."
    }
    index                   = [ordered]@{
        rows             = $status.rowCount
        segments         = $status.segments
        indexReady       = $status.indexReady
        state            = $status.state
        generation       = $currentGeneration
        tantivyBytes     = $tantivyBytes
        sidecarBytes     = $sidecarBytes
        indexTotalBytes  = $indexTotalBytes
        corpusBytes      = $corpusBytes
        indexTotalRatio  = $indexTotalRatio
        indexDirBytesAllGenerations = $indexBytes
        authorityDirBytes = $authorityBytes
        objectsBytes     = (Get-DirBytes (Join-Path $authorityRoot "objects"))
        note             = "indexTotalBytes = index/<current>/tantivy + index/<current>/meta.db (same split as grain bench sidecarBytes/indexTotalBytes, §9.1); filesystem-measured, no estimation"
    }
    queries                 = [ordered]@{ stats = $queryStats; results = $queryResults }
    steps                   = $script:Steps
    history                 = [ordered]@{
        note            = "The previous full-flow run is preserved verbatim (including its failed status) in logs/rss-50k-windows.previous-run.json; its adoption facts are summarized below. Nothing in this file overrides that record."
        previousRun     = [ordered]@{
            status            = if ($null -ne $previous) { $previous.status } else { $null }
            generatedAt       = if ($null -ne $previous) { $previous.generatedAt } else { $null }
            binaryTimestamp   = if ($null -ne $previous) { $previous.binaryTimestamp } else { $null }
            binaryBytes       = if ($null -ne $previous) { $previous.binaryBytes } else { $null }
            adoptionSteps     = $previousAdoption
            steadyWorkingSetMb= if ($null -ne $previous) { $previous.rssMeasurement.steadyWorkingSetMb } else { $null }
            peakWorkingSetMb  = if ($null -ne $previous) { $previous.rssMeasurement.peakWorkingSetMb } else { $null }
            index             = if ($null -ne $previous) { $previous.index } else { $null }
            backupFile        = "logs/rss-50k-windows.previous-run.json"
            ipcTimeoutNote    = $previousIpcNote
        }
    }
    limitations             = @(
        "Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).",
        "This is the measurement phase of a two-round run: the data dir was adopted/rebuilt by the previous round (whose CLI timed out at 300 s while the daemon completed in the background); adoption is not re-exercised here, and the previous record is preserved under history.previousRun.",
        "Single measurement round on this platform (not a 3-run median); RSS can vary with allocator state and page-cache warmth.",
        "PeakWorkingSet64 in this round excludes the in-process rebuild (no rebuild happened); the rebuild peak is only in history.previousRun.",
        "The binary is a release build built on this host at the recorded timestamp; the harness/CLI is not a shipped artifact.",
        "Query wall times include CLI process spawn + IPC and are not §9.1 daemon-internal p95."
    )
}
$tmpResult = "$ResultPath.tmp"
$result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $tmpResult -Encoding UTF8
Move-Item -LiteralPath $tmpResult -Destination $ResultPath -Force
$result.rssMeasurement.postQuery.samples | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $LogDir "rss-50k-windows-samples.json") -Encoding UTF8
Log "wrote $ResultPath"
Write-Host ""
Write-Host ("RESULT windows(measurement round): status={0} steadyWorkingSet={1}MB steadyPrivate={2}MB peakWorkingSet={3}MB docs={4} indexTotalRatio={5} rows={6}" -f `
        $result.status, $result.rssMeasurement.steadyWorkingSetMb, $result.rssMeasurement.steadyPrivateMb, $result.rssMeasurement.peakWorkingSetMb, $Docs, $indexTotalRatio, $status.rowCount)
if (-not $passed) { exit 1 }
