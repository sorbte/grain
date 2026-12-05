# §9.1 daemon 50k steady-state RSS evidence — Windows native.
#
# Reproducible order (also recorded in the output JSON "steps"):
#   1. clean temp data dir + settings.json with an idle daemon.port (47821 is held
#      by wslrelay on this host) and daemon.startTimeoutSeconds=300;
#   2. generate a deterministic 50k synthetic corpus (notes/**/note-NNNNN.md, ~600 B);
#   3. `grain daemon start` (background daemon, waits /health.ready);
#      recovery + startup reconcile scans the 50k unregistered files first;
#   4. `grain index rebuild --accept-external` adopts the files and builds the
#      design-schema generation (retried while the startup maintenance gate holds);
#   5. stable 2 s -> RSS samples; 20 `notes search` queries; stable 2 s -> RSS samples;
#   6. `grain daemon stop`.
#
# RSS: Get-Process WorkingSet64 / PrivateMemorySize64 / PeakWorkingSet64 (the same
# platform source `grain bench` documents for Windows, §9.3).
#
# Usage: pwsh -File preflight/p0-bench/run-rss-windows.ps1 [-Docs 50000] [-DataDir <path>]
param(
    [int]$Docs = 50000,
    [string]$DataDir = "",
    [int]$Port = 0,
    [switch]$SkipGenerate,
    [string]$OutFile = "rss-50k-windows.json"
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

New-Item -ItemType Directory -Force -Path $OutDir, $LogDir, $TempDir, $DataDir | Out-Null
if (-not (Test-Path $Exe)) { throw "release binary missing: $Exe (run cargo build -p grain --release)" }

$ResultPath = Join-Path $OutDir $OutFile
$RunLog = Join-Path $LogDir ([System.IO.Path]::GetFileNameWithoutExtension($OutFile) + ".log")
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

# --- 1. settings / clean start -------------------------------------------------
$grainDir = Join-Path $DataDir ".grain"
New-Item -ItemType Directory -Force -Path $grainDir | Out-Null
if ($Port -eq 0) { $Port = Get-FreePort }
$settingsPath = Join-Path $grainDir "settings.json"
$settings = [ordered]@{ v = 1; values = [ordered]@{ "daemon.port" = $Port; "daemon.startTimeoutSeconds" = 300 } }
$settings | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $settingsPath -Encoding UTF8
Log "data dir: $DataDir"
Log "settings: $settingsPath (daemon.port=$Port, startTimeoutSeconds=300)"

# Stop any daemon already bound to this temp data dir (idempotent) so the run is reproducible.
& $Exe --data-dir $DataDir daemon stop *> $null
Start-Sleep -Milliseconds 500

# --- 2. deterministic corpus --------------------------------------------------
if (-not $SkipGenerate) {
    $existing = @(Get-ChildItem -Path (Join-Path $DataDir "notes") -Recurse -Filter "note-*.md" -File -ErrorAction SilentlyContinue)
    if ($existing.Count -ne $Docs) {
        Log "generating $Docs notes (existing=$($existing.Count))..."
        & (Join-Path $PSScriptRoot "gen-50k.ps1") -DataDir $DataDir -Docs $Docs | Set-Content -Path (Join-Path $LogDir "gen-50k-windows.log") -Encoding UTF8
        if ($LASTEXITCODE -ne 0) { throw "corpus generation failed" }
    }
}
$noteFiles = @(Get-ChildItem -Path (Join-Path $DataDir "notes") -Recurse -Filter "*.md" -File -ErrorAction SilentlyContinue)
$corpusBytes = [uint64](($noteFiles | Measure-Object -Property Length -Sum).Sum)
Log "corpus: $($noteFiles.Count) notes, $corpusBytes bytes"
if ($noteFiles.Count -ne $Docs) { throw "corpus has $($noteFiles.Count) notes, expected $Docs" }

# --- 3. start daemon ----------------------------------------------------------
Log "starting daemon..."
$startSw = [System.Diagnostics.Stopwatch]::StartNew()
$startOut = & $Exe --data-dir $DataDir daemon start 2>&1 | Out-String
$startSw.Stop()
$startOk = $LASTEXITCODE -eq 0
$script:Steps += [ordered]@{ name = "daemon start"; command = "grain --data-dir <tmp> daemon start"; elapsedMs = [int]$startSw.ElapsedMilliseconds; ok = $startOk; output = $startOut.Trim() }
Log "daemon start exit=$LASTEXITCODE elapsed=$([int]$startSw.ElapsedMilliseconds)ms: $($startOut.Trim() -replace "`r?`n", " / ")"
if (-not $startOk) { throw "daemon start failed: $startOut" }

$daemonRecord = Read-DaemonRecord $DataDir
$daemonPid = Get-DaemonPid $DataDir
if ($null -eq $daemonPid) { throw "daemon pid missing after start" }
Log "daemon pid=$daemonPid port=$($daemonRecord.port) state=$($daemonRecord.state)"
$health = Invoke-RestMethod -Uri ("http://127.0.0.1:{0}/health" -f $daemonRecord.port) -TimeoutSec 10
Log "health: ready=$($health.ready) indexReady=$($health.indexReady) state=$($health.state)"

# --- 4. wait for startup reconcile, then rebuild --accept-external ------------
# `daemon start` returns when /health.ready flips, but startup reconciliation (which
# scans the 50k unregistered files) runs right after. Wait until the daemon has
# published the full health (unindexedCount == Docs), with a bounded fallback.
$reconcileSw = [System.Diagnostics.Stopwatch]::StartNew()
$reconcile = $null
$deadline = (Get-Date).AddSeconds(180)
while ((Get-Date) -lt $deadline) {
    $candidate = Get-IndexStatus $DataDir
    if ($null -ne $candidate) {
        $reconcile = $candidate
        if ($candidate.unindexedCount -eq $Docs) { break }
    }
    Start-Sleep -Milliseconds 500
}
$reconcileSw.Stop()
Log ("startup reconcile status: initialized={0} unindexed={1} indexReady={2} state={3} elapsed={4}ms" -f `
        $reconcile.initialized, $reconcile.unindexedCount, $reconcile.indexReady, $reconcile.state, [int]$reconcileSw.ElapsedMilliseconds)
$script:Steps += [ordered]@{ name = "wait for startup reconcile (unindexedCount=docs)"; command = "grain --data-dir <tmp> index status --json"; elapsedMs = [int]$reconcileSw.ElapsedMilliseconds; ok = ($null -ne $reconcile); unindexedCount = $reconcile.unindexedCount }
if ($null -eq $reconcile) { throw "index status never became readable" }

# The CLI IPC client has a fixed 300 s read timeout (§ ipc_client
# DEFAULT_READ_TIMEOUT) while adopting 50k unregistered files takes longer, so the
# rebuild is launched as a background process and completion is observed through
# `index status` (the daemon keeps running the admitted rebuild even after the CLI
# call times out). This is recorded honestly in the result JSON.
$rebuildLog = Join-Path $LogDir "rebuild-accept-external-windows.log"
$rebuildErrLog = Join-Path $LogDir "rebuild-accept-external-windows.stderr.log"
Remove-Item -Force $rebuildLog, $rebuildErrLog -ErrorAction SilentlyContinue
$rebuildSw = [System.Diagnostics.Stopwatch]::StartNew()
$rebuildProc = $null
$rebuildCliExit = $null
$rebuildCliWallMs = $null
$rebuildCompletionMs = $null
$rebuildOk = $false
$attemptCap = 10
$startedOnce = $false
$status = $null
$deadline = (Get-Date).AddSeconds(900)
while ((Get-Date) -lt $deadline) {
    $status = Get-IndexStatus $DataDir
    if ($null -ne $status -and $status.indexReady -and $status.rowCount -eq $Docs -and $status.unindexedCount -eq 0) {
        $rebuildCompletionMs = [int]$rebuildSw.ElapsedMilliseconds
        $rebuildOk = $true
        break
    }
    if ($null -ne $rebuildProc -and $rebuildProc.HasExited) {
        # Record how the CLI ended. A 300 s read timeout is expected for the 50k
        # adoption; the daemon keeps running the admitted rebuild afterwards.
        $rebuildCliExit = $rebuildProc.ExitCode
        $rebuildCliWallMs = [int]$rebuildSw.ElapsedMilliseconds
        $tail = (Get-Content -LiteralPath $rebuildLog -Raw -ErrorAction SilentlyContinue) + (Get-Content -LiteralPath $rebuildErrLog -Raw -ErrorAction SilentlyContinue)
        $rebuildProc = $null
        if ($tail -match "E_CONFLICT") { Log "rebuild reported E_CONFLICT; stopping"; break }
        if ($rebuildCliWallMs -ge 290000) {
            Log "rebuild CLI hit its 300 s IPC read timeout; waiting for the daemon-side rebuild to complete"
            $startedOnce = $true
            # Daemon is still working: do not start another rebuild.
            $script:WaitingForDaemon = $true
        }
    }
    if ($null -eq $rebuildProc -and -not $script:WaitingForDaemon -and -not $rebuildOk) {
        if ($startedOnce -and $rebuildAttempts -ge $attemptCap) { Start-Sleep -Seconds 2; continue }
        $rebuildAttempts++
        $startedOnce = $true
        $rebuildSw.Restart()
        $rebuildProc = Start-Process -FilePath $Exe `
            -ArgumentList @("--data-dir", $DataDir, "index", "rebuild", "--accept-external") `
            -RedirectStandardOutput $rebuildLog -RedirectStandardError $rebuildErrLog `
            -NoNewWindow -PassThru
        Log "rebuild attempt $rebuildAttempts started (pid $($rebuildProc.Id))"
    }
    Start-Sleep -Milliseconds 1000
}
$rebuildSw.Stop()
# Collect the CLI outcome if it exits soon after the daemon completes.
if ($null -ne $rebuildProc -and -not $rebuildProc.HasExited) {
    if (-not $rebuildProc.WaitForExit(60000)) { Log "rebuild CLI still running after daemon completion (kept as observed)" }
}
if ($null -ne $rebuildProc -and $rebuildProc.HasExited) {
    $rebuildCliExit = $rebuildProc.ExitCode
    $rebuildCliWallMs = [int]$rebuildSw.ElapsedMilliseconds
}
$rebuildOut = (Get-Content -LiteralPath $rebuildLog -Raw -ErrorAction SilentlyContinue) + "`n" + (Get-Content -LiteralPath $rebuildErrLog -Raw -ErrorAction SilentlyContinue)
$rebuildDurationMs = $null
if ($rebuildOut -match "durationMs=(\d+)") { $rebuildDurationMs = [int]$Matches[1] }
if ($rebuildOut -match "rows=(\d+)") { $rebuildRows = [int]$Matches[1] } else { $rebuildRows = $null }
$acceptedMatch = [regex]::Match($rebuildOut, "已接受外部修改 (\d+) 项")
$acceptedCount = if ($acceptedMatch.Success) { [int]$acceptedMatch.Groups[1].Value } else { $null }
$rebuildIpcNote = if ($rebuildOk -and "$rebuildCliExit" -eq "0" -and ($rebuildCliWallMs -lt 300000)) {
    "CLI long call completed by itself: exit code 0 after $rebuildCliWallMs ms (the fixed client has no global read timeout, §7.4); daemon-side completion was also observed via index status."
} elseif ($rebuildOk -and "$rebuildCliExit" -eq "0") {
    "CLI long call completed by itself: exit code 0 after $rebuildCliWallMs ms (longer than 300 s, i.e. the old fixed read timeout would have killed it; §7.4 no global request timeout)."
} elseif ($rebuildOk) {
    "Daemon-side rebuild converged; CLI outcome recorded as-is: ok=$rebuildOk exit=$rebuildCliExit wall=$rebuildCliWallMs ms."
} else {
    "Rebuild did not converge; CLI outcome: exit=$rebuildCliExit wall=$rebuildCliWallMs ms."
}
$script:Steps += [ordered]@{
    name = "index rebuild --accept-external (background CLI + daemon-completion poll)"
    command = "grain --data-dir <tmp> index rebuild --accept-external"
    elapsedMs = [int]$rebuildSw.ElapsedMilliseconds; ok = $rebuildOk; attempts = $rebuildAttempts
    cliExitCode = $rebuildCliExit; cliWallMs = $rebuildCliWallMs; daemonCompletionMs = $rebuildCompletionMs
    serverDurationMs = $rebuildDurationMs; rows = $rebuildRows; acceptedCount = $acceptedCount
    log = "logs/rebuild-accept-external-windows.log"
    note = $rebuildIpcNote
}
Log "rebuild ok=$rebuildOk attempts=$rebuildAttempts cliExit=$rebuildCliExit cliWall=$rebuildCliWallMs ms daemonCompletion=$rebuildCompletionMs ms accepted=$acceptedCount rows=$rebuildRows serverDurationMs=$rebuildDurationMs"

# Final status snapshot after the rebuilt generation is active.
$status = Get-IndexStatus $DataDir
Log ("index after rebuild: rows={0} indexReady={1} unindexed={2} segments={3} state={4}" -f `
        $status.rowCount, $status.indexReady, $status.unindexedCount, $status.segments, $status.state)
$script:Steps += [ordered]@{ name = "index ready after rebuild (rows=docs)"; command = "grain --data-dir <tmp> index status --json"; ok = ($null -ne $status -and $status.indexReady -and $status.rowCount -eq $Docs) }
if (-not $rebuildOk) { throw "index rebuild did not converge to $Docs docs (rows=$($status.rowCount))" }

# --- 5. steady RSS + queries + steady RSS ------------------------------------
$preQuery = Measure-Steady "post-rebuild-steady"
Log ("RSS post-rebuild steady: workingSetMedian={0}MB privateMedian={1}MB" -f $preQuery.workingSetMedianMb, $preQuery.privateMedianMb)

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
Log ("queries: {0} runs, wall min/p50/max = {1}/{2}/{3} ms" -f $queryStats.count, $queryStats.wallMinMs, $queryStats.wallP50Ms, $queryStats.wallMaxMs)
$script:Steps += [ordered]@{ name = "20 notes search queries"; command = "grain --data-dir <tmp> notes search <q> --limit 20 --json"; elapsedMs = [int](($queryWall | Measure-Object -Sum).Sum); ok = ($queryResults | Where-Object { $_.exitCode -ne 0 } | Measure-Object).Count -eq 0 }

$postQuery = Measure-Steady "post-query-steady"
Log ("RSS post-query steady: workingSetMedian={0}MB privateMedian={1}MB peakWorkingSet={2}MB" -f $postQuery.workingSetMedianMb, $postQuery.privateMedianMb, ($postQuery.samples[-1].peakWorkingSetMb))

# --- 6. size / index metrics --------------------------------------------------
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

$totalSw = [System.Diagnostics.Stopwatch]::StartNew()
$totalSw = ((Get-Date) - $script:StartedAll).TotalMilliseconds

$result = [ordered]@{
    v                       = 1
    kind                    = "daemon-50k-rss"
    platform                = "windows"
    status                  = if ($rebuildOk -and $status.indexReady) { "ok" } else { "failed" }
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
    totalWallMs             = [int]$totalSw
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
        postRebuild   = $preQuery
        postQuery     = $postQuery
        steadyWorkingSetMb = $postQuery.workingSetMedianMb
        steadyPrivateMb    = $postQuery.privateMedianMb
        peakWorkingSetMb   = ($postQuery.samples[-1].peakWorkingSetMb)
        note          = "PeakWorkingSet64 includes the in-process index rebuild (Tantivy rebuild writer arena, §9.2) and is not the steady-state budget; the steady samples are taken after rebuild + queries settled."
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
    limitations             = @(
        "Synthetic 50k corpus (uniform ~600 B notes, small vocabulary, no deletes/updates/tombstones, no 8 MiB bodies): absolute latency is optimistic vs. real notes (§9.4 caveat R10).",
        "Single run per platform (not a 3-run median); RSS can vary with allocator state and page-cache warmth.",
        "The binary is a release build built on this host at the recorded timestamp; the harness/CLI is not a shipped artifact.",
        "Query wall times include CLI process spawn + IPC and are not §9.1 daemon-internal p95.",
        "PeakWorkingSet64 covers the whole process lifetime, including the in-process rebuild (§9.2 rebuild writer 200 MB only during rebuild).",
        ("Adoption wall time is an adoption-path cost, not the §9.1 index rebuild target (which the in-process bench measures on an already-authoritative corpus). " + $rebuildIpcNote)
    )
}
$result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $ResultPath -Encoding UTF8
$result.rssMeasurement.postQuery.samples | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $LogDir "rss-50k-windows-samples.json") -Encoding UTF8
Log "wrote $ResultPath"
Write-Host ""
Write-Host ("RESULT windows: steadyWorkingSet={0}MB steadyPrivate={1}MB peakWorkingSet={2}MB docs={3} indexTotalRatio={4} rows={5}" -f `
        $result.rssMeasurement.steadyWorkingSetMb, $result.rssMeasurement.steadyPrivateMb, $result.rssMeasurement.peakWorkingSetMb, $Docs, $indexTotalRatio, $status.rowCount)
if ($result.status -ne "ok") { exit 1 }
