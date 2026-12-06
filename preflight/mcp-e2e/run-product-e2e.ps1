# Grain P0 closeout task 4.7: run the `preflight/mcp-e2e` stateless HTTP
# assertions against a REAL product daemon.
#
# What this script does (all steps recorded in the harness JSON):
#   1. builds `grain` (release) and `grain-mcp-e2e` (release, standalone
#      workspace) unless -SkipBuild is given;
#   2. creates a throwaway data directory under `.buildtmp/` with a temporary
#      `.grain/settings.json` pointing at an idle loopback port (47821 is held
#      by wslrelay on this host, so a free port is always chosen);
#   3. starts the real daemon (`grain --data-dir <tmp> daemon start`), waits for
#      `/health.ready` and `/health.indexReady`;
#   4. runs `grain-mcp-e2e --target-url http://127.0.0.1:<port>/mcp
#      --token-file <tmp>/.grain/token --out-dir <out>`; the tool writes
#      `mcp-product.json` + `MCP_PRODUCT_SUMMARY.md` into the evidence dir;
#   5. always stops the daemon, verifies the process exited and removes the
#      temporary data directory (unless -KeepDataDir);
#   6. writes `mcp-product-harness.json` with environment/binary/step evidence.
#
# Exit code 0 only when the build, daemon startup and every product e2e case
# passed and the daemon was stopped cleanly. A failed/skipped environment is
# recorded honestly (status=failed) - nothing is fabricated.
#
# Usage:
#   pwsh -File preflight/mcp-e2e/run-product-e2e.ps1
#   pwsh -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild -KeepDataDir
param(
    [string]$OutDir = "",
    [string]$GrainExe = "",
    [switch]$SkipBuild,
    [switch]$KeepDataDir
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if (-not $OutDir) { $OutDir = Join-Path $RepoRoot "preflight\results\p0-closeout\e2e" }
if (-not $GrainExe) { $GrainExe = Join-Path $RepoRoot "target\release\grain.exe" }
$E2eExe = Join-Path $RepoRoot "target\mcp-e2e\release\grain-mcp-e2e.exe"
$BuildTmp = Join-Path $RepoRoot ".buildtmp"
$startedAll = Get-Date
$steps = @()
$script:daemonStarted = $false
$script:dataDir = $null
$script:port = 0
$script:tokenPath = $null
$script:e2eExit = $null
$script:productJson = $null

# Toolchain environment (Windows GNU host, same pin as preflight/p0-bench).
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    $candidate = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $candidate) { $cargo = Get-Item $candidate }
}
if (-not $cargo) { throw "cargo not found (install Rust 1.100.1 or add %USERPROFILE%\.cargo\bin to PATH)" }
# Get-Command returns an ApplicationInfo (Source = path); Get-Item returns a
# FileInfo (FullName = path). Normalize to the executable path in both cases.
$cargoExe = if ($cargo -is [System.Management.Automation.ApplicationInfo]) { $cargo.Source } else { $cargo.FullName }
$env:PATH = "$(Split-Path $cargoExe -Parent);$env:PATH"
$mingw = "E:\msys64\ucrt64\bin"
$mingwPresent = $false
if (Test-Path -LiteralPath "E:\") {
    $mingwPresent = Test-Path -LiteralPath (Join-Path $mingw "x86_64-w64-mingw32-gcc.exe")
}
if ($mingwPresent) {
    $env:PATH = "$mingw;$env:PATH"
    if (-not $env:RUSTUP_TOOLCHAIN) { $env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu" }
}
if (-not $env:RUSTUP_AUTO_INSTALL) { $env:RUSTUP_AUTO_INSTALL = "0" }
$env:TEMP = $BuildTmp
$env:TMP = $BuildTmp
# Build directories are managed per step below: the `grain` build uses the repo
# default `target/release`, while the standalone mcp-e2e workspace builds into
# `target/mcp-e2e` (gitignored) so both binaries stay inside the repo.
$originalTargetDir = $env:CARGO_TARGET_DIR
$mcpE2eTargetDir = Join-Path $RepoRoot "target\mcp-e2e"

New-Item -ItemType Directory -Force -Path $OutDir, $BuildTmp | Out-Null
$logPath = Join-Path $OutDir "mcp-product-harness.log"
if (Test-Path $logPath) { Remove-Item -LiteralPath $logPath -Force }

function Log([string]$Message) {
    $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message
    Write-Host $line
    Add-Content -Path $logPath -Value $line -Encoding UTF8
}

function Get-FreePort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $chosen = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    $listener.Stop()
    return $chosen
}

function Get-FileInfo([string]$Path) {
    if (-not (Test-Path $Path)) { return $null }
    $item = Get-Item -LiteralPath $Path
    $sha = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    return [ordered]@{
        path    = $item.FullName
        bytes   = [int64]$item.Length
        mtime   = $item.LastWriteTime.ToString("o")
        sha256  = $sha
    }
}

# Run one step, record exit code / elapsed / output tail. Throws only when a
# step is declared required and fails.
function Invoke-Step {
    param(
        [string]$Name,
        [scriptblock]$Body,
        [switch]$Required
    )
    Log "=== $Name ==="
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $script:lastOutput = @()
    & $Body
    $exit = if ($null -eq $LASTEXITCODE) { 0 } else { $LASTEXITCODE }
    $sw.Stop()
    $ok = ($exit -eq 0)
    $step = [ordered]@{
        name      = $Name
        ok        = $ok
        exitCode  = $exit
        elapsedMs = [int]$sw.ElapsedMilliseconds
    }
    $script:steps += $step
    Log ("{0}: exit={1} ok={2} elapsed={3}ms" -f $Name, $exit, $ok, [int]$sw.ElapsedMilliseconds)
    if (-not $ok -and $Required) { throw "step failed: $Name (exit $exit)" }
    return $step
}

function Write-HarnessResult([bool]$passed, [string]$failureReason) {
    $productSummary = $null
    $productJsonPath = Join-Path $OutDir "mcp-product.json"
    if (Test-Path $productJsonPath) {
        try { $script:productJson = Get-Content -LiteralPath $productJsonPath -Raw | ConvertFrom-Json } catch { $script:productJson = $null }
        if ($script:productJson) { $productSummary = $script:productJson.summary }
    }
    $record = [ordered]@{
        v                = 1
        kind             = "mcp-product-e2e-harness"
        task             = "p0-closeout task 4.7: preflight/mcp-e2e product-daemon mode against a real daemon /mcp"
        status           = if ($passed) { "pass" } else { "failed" }
        statusSemantics  = "pass = build + temporary real daemon start (/health.ready and indexReady) + `grain-mcp-e2e --target-url` exit 0 with failed=0 + clean daemon stop. Product cases themselves are in mcp-product.json (written by the tool, not edited here)."
        failureReason    = $failureReason
        generatedAt      = (Get-Date).ToString("o")
        totalWallMs      = [int]((Get-Date) - $startedAll).TotalMilliseconds
        host             = [ordered]@{
            os           = [System.Environment]::OSVersion.VersionString
            psVersion    = $PSVersionTable.PSVersion.ToString()
            arch         = if ([Environment]::Is64BitOperatingSystem) { "x64" } else { "x86" }
            logicalCpus  = [Environment]::ProcessorCount
            rustc        = (& rustc --version 2>&1 | Out-String).Trim()
            cargo        = (& $cargoExe --version 2>&1 | Out-String).Trim()
            repoRoot     = $RepoRoot
            gitHead      = (& git -C $RepoRoot rev-parse HEAD 2>$null | Out-String).Trim()
            gitDirtyFiles = (@(& git -C $RepoRoot status --porcelain 2>$null) | Measure-Object).Count
        }
        buildMode        = if ($SkipBuild) { "skipped (-SkipBuild): existing binaries reused" } else { "cargo build release (locked for grain)" }
        binaries         = [ordered]@{
            grain   = Get-FileInfo $GrainExe
            mcpE2e  = Get-FileInfo $E2eExe
        }
        dataDir          = [ordered]@{
            path     = $script:dataDir
            retained = [bool]$KeepDataDir
            settings = if ($script:dataDir) { Join-Path $script:dataDir ".grain\settings.json" } else { $null }
        }
        daemon           = [ordered]@{
            port     = $script:port
            started  = $script:daemonStarted
            tokenFile = [ordered]@{
                path   = $script:tokenPath
                exists = if ($script:tokenPath) { Test-Path $script:tokenPath } else { $false }
            }
        }
        e2e              = [ordered]@{
            exe        = $E2eExe
            exitCode   = $script:e2eExit
            evidence   = [ordered]@{
                json    = $productJsonPath
                summary = Join-Path $OutDir "MCP_PRODUCT_SUMMARY.md"
                log     = $logPath
            }
            productSummary = $productSummary
        }
        steps            = $script:steps
        limitations      = @(
            "Runs on the local Windows host only (`mcp-product-harness.json` is platform-specific; Linux evidence is `run-local-matrix.sh` + the native-Linux entry).",
            "The daemon is started with a throwaway data directory and an idle loopback port: no user vault/notes data is touched.",
            "This harness asserts the HTTP transport of the product daemon; the product stdio proxy is covered separately by crates/grain/tests/e2e_acceptance.rs::stdio_proxy_mirrors_http_and_exits_zero.",
            "The token value is never written to evidence: only the token file path and shape are recorded by the e2e tool."
        )
    }
    $resultPath = Join-Path $OutDir "mcp-product-harness.json"
    $record | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $resultPath -Encoding UTF8
    Log "wrote $resultPath"
    return $record
}

Log "repo: $RepoRoot"
Log "out:  $OutDir"
$failed = $false
$failureReason = $null
try {
    if (-not $SkipBuild) {
        Invoke-Step -Name "cargo build -p grain --release --locked" -Required {
            Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue
            Push-Location $RepoRoot
            try { & $cargoExe build -p grain --release --locked 2>&1 | Tee-Object -Variable buildOut | Out-Host } finally { Pop-Location }
        } | Out-Null
        Invoke-Step -Name "cargo build --release --manifest-path preflight/mcp-e2e/Cargo.toml" -Required {
            $env:CARGO_TARGET_DIR = $mcpE2eTargetDir
            Push-Location $RepoRoot
            try { & $cargoExe build --release --manifest-path preflight/mcp-e2e/Cargo.toml 2>&1 | Tee-Object -Variable e2eBuildOut | Out-Host } finally {
                Pop-Location
                if ($null -eq $originalTargetDir) { Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue } else { $env:CARGO_TARGET_DIR = $originalTargetDir }
            }
        } | Out-Null
    } else {
        Log "build skipped (-SkipBuild); reusing $GrainExe and $E2eExe"
    }

    if (-not (Test-Path $GrainExe)) { throw "grain release binary missing: $GrainExe" }
    if (-not (Test-Path $E2eExe)) { throw "grain-mcp-e2e release binary missing: $E2eExe (build it or drop -SkipBuild)" }
    Log "grain: $GrainExe"
    Log "e2e:   $E2eExe"

    # --- temporary real daemon on an idle loopback port ---------------------
    $script:dataDir = Join-Path $BuildTmp ("mcp-product-e2e-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    $grainDir = Join-Path $script:dataDir ".grain"
    New-Item -ItemType Directory -Force -Path $grainDir | Out-Null
    $script:port = Get-FreePort
    $settings = [ordered]@{
        v      = 1
        values = [ordered]@{
            "daemon.port"                = $script:port
            "daemon.startTimeoutSeconds" = 120
        }
    }
    $settingsPath = Join-Path $grainDir "settings.json"
    $settings | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $settingsPath -Encoding UTF8
    Log "temporary data dir: $script:dataDir (daemon.port=$($script:port))"

    $startSw = [System.Diagnostics.Stopwatch]::StartNew()
    $startOutput = & $GrainExe --data-dir $script:dataDir daemon start 2>&1 | Out-String
    $startSw.Stop()
    $startExit = $LASTEXITCODE
    $script:steps += [ordered]@{
        name      = "grain --data-dir <tmp> daemon start"
        ok        = ($startExit -eq 0)
        exitCode  = $startExit
        elapsedMs = [int]$startSw.ElapsedMilliseconds
        output    = $startOutput.Trim()
    }
    Log "daemon start exit=$startExit elapsed=$([int]$startSw.ElapsedMilliseconds)ms"
    if ($startExit -ne 0) { throw "daemon start failed (exit $startExit): $($startOutput.Trim())" }
    $script:daemonStarted = $true

    $daemonRecordPath = Join-Path $grainDir "daemon.json"
    $daemonPid = $null
    if (Test-Path $daemonRecordPath) {
        $daemonRecord = Get-Content -LiteralPath $daemonRecordPath -Raw | ConvertFrom-Json
        if ($daemonRecord.pid) { $daemonPid = [int]$daemonRecord.pid }
    }
    Log "daemon pid=$daemonPid"

    # Wait for ready AND indexReady (writes may return E_BUSY until reconcile done).
    $deadline = (Get-Date).AddSeconds(120)
    $health = $null
    while ((Get-Date) -lt $deadline) {
        try {
            $health = Invoke-RestMethod -Uri ("http://127.0.0.1:{0}/health" -f $script:port) -TimeoutSec 5
            if ($health.ready -and $health.indexReady) { break }
        } catch { $health = $null }
        Start-Sleep -Milliseconds 100
    }
    if (-not ($health -and $health.ready -and $health.indexReady)) {
        throw "daemon /health.ready/indexReady not reached within 120s (health=$($health | ConvertTo-Json -Compress))"
    }
    $script:steps += [ordered]@{
        name     = "wait /health.ready and /health.indexReady"
        ok       = $true
        elapsedMs = 0
        health   = $health
    }
    Log ("daemon ready: protocolVersion={0} state={1}" -f $health.protocolVersion, $health.state)

    # --- token file (value is never copied into evidence) ------------------
    $script:tokenPath = Join-Path $grainDir "token"
    if (-not (Test-Path $script:tokenPath)) { throw "daemon token file missing: $($script:tokenPath)" }
    $tokenRaw = (Get-Content -LiteralPath $script:tokenPath -Raw).Trim()
    $tokenShapeOk = ($tokenRaw.Length -eq 64) -and ($tokenRaw -match '^[0-9a-fA-F]{64}$')
    $script:steps += [ordered]@{
        name       = "token file shape"
        ok         = $tokenShapeOk
        length     = $tokenRaw.Length
        is64hex    = $tokenShapeOk
    }
    if (-not $tokenShapeOk) { throw "token file does not have the documented 64-hex shape" }

    # --- product e2e -------------------------------------------------------
    $targetUrl = "http://127.0.0.1:$($script:port)/mcp"
    $e2eSw = [System.Diagnostics.Stopwatch]::StartNew()
    $e2eOutput = & $E2eExe --target-url $targetUrl --token-file $script:tokenPath --out-dir $OutDir 2>&1 | Out-String
    $e2eSw.Stop()
    $script:e2eExit = $LASTEXITCODE
    Write-Host $e2eOutput
    Add-Content -Path $logPath -Value $e2eOutput -Encoding UTF8
    $script:steps += [ordered]@{
        name      = "grain-mcp-e2e --target-url <daemon /mcp> --token-file <tmp> --out-dir <out>"
        ok        = ($script:e2eExit -eq 0)
        exitCode  = $script:e2eExit
        elapsedMs = [int]$e2eSw.ElapsedMilliseconds
        targetUrl = $targetUrl
    }
    Log "product e2e exit=$($script:e2eExit) elapsed=$([int]$e2eSw.ElapsedMilliseconds)ms"
    if ($script:e2eExit -ne 0) { throw "product e2e failed (exit $($script:e2eExit)); see $OutDir\mcp-product.json" }

    $productPath = Join-Path $OutDir "mcp-product.json"
    if (-not (Test-Path $productPath)) { throw "product e2e did not write $productPath" }
    $productJson = Get-Content -LiteralPath $productPath -Raw | ConvertFrom-Json
    if (-not $productJson.summary.pass) {
        throw "product e2e reported failure: failed=$($productJson.summary.failed) skipped=$($productJson.summary.skipped)"
    }
    $skipped = [int]$productJson.summary.skipped
    $productPassed = ($productJson.summary.failed -eq 0)
    $passed = $productPassed
    if ($skipped -gt 0) { Log "WARNING: $skipped product case(s) skipped" }
    Log ("product e2e summary: total={0} pass={1} fail={2} skip={3}" -f $productJson.summary.total, $productJson.summary.passed, $productJson.summary.failed, $productJson.summary.skipped)
}
catch {
    $failed = $true
    $failureReason = $_.Exception.Message
    Log "FAILED: $failureReason"
}
finally {
    # Always try to stop the daemon started by this script.
    if ($script:daemonStarted -and $script:dataDir) {
        try {
            $stopOutput = & $GrainExe --data-dir $script:dataDir daemon stop 2>&1 | Out-String
            Log "daemon stop: $($stopOutput.Trim())"
        } catch { Log "daemon stop attempt failed: $($_.Exception.Message)" }
        # Verify the recorded pid really exited.
        try {
            $recordPath = Join-Path $script:dataDir ".grain\daemon.json"
            if (Test-Path $recordPath) {
                $record = Get-Content -LiteralPath $recordPath -Raw | ConvertFrom-Json
                if ($record.pid) {
                    $pidValue = [int]$record.pid
                    $exited = $false
                    for ($i = 0; $i -lt 50; $i++) {
                        if (-not (Get-Process -Id $pidValue -ErrorAction SilentlyContinue)) { $exited = $true; break }
                        Start-Sleep -Milliseconds 200
                    }
                    if (-not $exited) {
                        $failed = $true
                        if (-not $failureReason) { $failureReason = "daemon process $pidValue still alive after stop" }
                        Log "WARNING: daemon pid $pidValue still alive after stop"
                    }
                    $script:steps += [ordered]@{ name = "daemon process exited after stop"; ok = $exited; pid = $pidValue }
                }
            }
        } catch { Log "post-stop process check failed: $($_.Exception.Message)" }
    }
    if ($script:dataDir -and -not $KeepDataDir) {
        Remove-Item -Recurse -Force $script:dataDir -ErrorAction SilentlyContinue
        Log "removed temporary data dir $script:dataDir"
    } elseif ($script:dataDir) {
        Log "kept temporary data dir $script:dataDir (-KeepDataDir)"
    }
}

$passed = (-not $failed) -and ($script:e2eExit -eq 0)
$record = Write-HarnessResult -passed $passed -failureReason $failureReason
Write-Host ""
Write-Host ("RESULT mcp-product-e2e: status={0} e2eExit={1} port={2} evidence={3}" -f $record.status, $script:e2eExit, $script:port, (Join-Path $OutDir "mcp-product.json"))
if (-not $passed) { exit 1 }
exit 0
