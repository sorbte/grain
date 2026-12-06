# Grain P0 closeout tasks 5.1/5.5: local CI matrix — Windows native.
#
# Runs the closeout gates in one reproducible pass and writes machine-readable
# evidence to `preflight/results/p0-closeout/ci/windows.json` (per-stage logs
# under `.../ci/logs/`). The same stage commands are what the GitHub Actions
# `windows-native` job in `.github/workflows/ci.yml` invokes, so local and CI
# evidence have the same shape.
#
# Stages (in order):
#   smoke              preflight/ci/windows-smoke.ps1 (toolchain only)
#   fmt                cargo fmt --all --check
#   fmt-mcp-e2e        cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check
#   clippy             cargo clippy --workspace --all-targets -- -D warnings
#   clippy-mcp-e2e     cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings
#   test               cargo test --workspace --all-targets
#   e2e                cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture
#   build-release      cargo build -p grain --release --locked
#   bench              target/release/grain.exe bench --docs 2000 --out ... --json
#   mcp-product-e2e    preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild (real daemon /mcp)
#
# Notes:
# - Data directories for tests are temporary (`.buildtmp/` and the test crates'
#   own temp dirs); 47821 is occupied on this host so daemons use idle ports.
# - A failed stage does not stop later independent stages: the JSON records every
#   attempted stage so one failure cannot hide others. Dependent stages
#   (bench / mcp-product-e2e) are skipped when `build-release` failed.
# - `-Only fmt,clippy` runs a subset for quick iteration; evidence status is then
#   `partial` (not `pass`) and the JSON lists the skipped stages honestly.
#
# Usage:
#   pwsh -File preflight/ci/run-local-matrix.ps1
#   pwsh -File preflight/ci/run-local-matrix.ps1 -Only fmt,clippy
#   pwsh -File preflight/ci/run-local-matrix.ps1 -SkipBench -SkipProductMcp
param(
    [string]$OutFile = "",
    [string[]]$Only = @(),
    [switch]$SkipBench,
    [switch]$SkipE2E,
    [switch]$SkipProductMcp,
    [switch]$SkipSmoke
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if (-not $OutFile) { $OutFile = Join-Path $RepoRoot "preflight\results\p0-closeout\ci\windows.json" }
$OutFile = [System.IO.Path]::GetFullPath($OutFile)
$CiDir = Split-Path -Parent $OutFile
$LogDir = Join-Path $CiDir "logs"
# Evidence stays next to the matrix JSON: the historical default resolves to
# `preflight/results/p0-closeout/e2e`, and a change-specific `-OutFile` such as
# `preflight/results/p0-residual-hardening/ci/windows.json` resolves to that
# change's `e2e/` directory (no stale cross-change evidence is overwritten).
$E2eDir = Join-Path (Split-Path -Parent $CiDir) "e2e"
$BuildTmp = Join-Path $RepoRoot ".buildtmp"
$startedAll = Get-Date
$script:stages = @()

# Subset selection (`-Only fmt,clippy` or `-Only @('fmt','clippy')`).
$onlyList = @($Only | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
$skipSwitches = @()
if ($SkipSmoke) { $skipSwitches += "SkipSmoke" }
if ($SkipE2E) { $skipSwitches += "SkipE2E" }
if ($SkipBench) { $skipSwitches += "SkipBench" }
if ($SkipProductMcp) { $skipSwitches += "SkipProductMcp" }

# Toolchain environment: same pin as preflight/p0-bench on this host
# (rust-toolchain.toml pins 1.100.1; the local host uses the GNU toolchain).
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) {
    $candidate = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
    if (Test-Path $candidate) { $cargo = Get-Item $candidate }
}
if (-not $cargo) { throw "cargo not found (install Rust 1.100.1 or add %USERPROFILE%\.cargo\bin to PATH)" }
# Get-Command returns an ApplicationInfo (Source = path); Get-Item returns a
# FileInfo (FullName = path). Normalize to the executable path in both cases.
$cargoExe = if ($cargo -is [System.Management.Automation.ApplicationInfo]) { $cargo.Source } else { $cargo.FullName }
$cargoBin = Split-Path $cargoExe -Parent
$mingw = "E:\msys64\ucrt64\bin"
$mingwPresent = $false
if (Test-Path -LiteralPath "E:\") {
    $mingwPresent = Test-Path -LiteralPath (Join-Path $mingw "x86_64-w64-mingw32-gcc.exe")
}
$env:PATH = "$cargoBin;$env:PATH"
if ($mingwPresent) { $env:PATH = "$mingw;$env:PATH" }
# The local dev host uses the pinned GNU toolchain (mingw present). On a
# GitHub Windows runner mingw is absent, so keep the runner's default MSVC
# toolchain instead of forcing an uninstalled gnu toolchain.
if ($mingwPresent -and -not $env:RUSTUP_TOOLCHAIN) {
    $env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"
}
if (-not $env:RUSTUP_AUTO_INSTALL) { $env:RUSTUP_AUTO_INSTALL = "0" }
$env:TEMP = $BuildTmp
$env:TMP = $BuildTmp
$originalTargetDir = $env:CARGO_TARGET_DIR
$mcpE2eTargetDir = Join-Path $RepoRoot "target\mcp-e2e"
$grainExe = Join-Path $RepoRoot "target\release\grain.exe"
$benchOut = Join-Path $CiDir "bench-windows-2000.json"
$pwshExe = (Get-Process -Id $PID).Path

New-Item -ItemType Directory -Force -Path $CiDir, $LogDir, $BuildTmp | Out-Null
$runLog = Join-Path $LogDir "matrix-windows-run.log"
if (Test-Path $runLog) { Remove-Item -LiteralPath $runLog -Force }

function Log([string]$Message) {
    $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message
    Write-Host $line
    Add-Content -Path $runLog -Value $line -Encoding UTF8
}

function Should-Run([string]$Name) {
    if ($onlyList.Count -eq 0) { return $true }
    return $onlyList -contains $Name
}

function Get-RelativePath([string]$Path) {
    if (-not $Path) { return $null }
    return ($Path.Substring($RepoRoot.Length).TrimStart('\', '/') -replace '\\', '/')
}

# Execute one stage, persist its full output to a log file, and record a compact
# stage record (failed stages keep the last 80 output lines inline).
function Invoke-Stage {
    param(
        [string]$Name,
        [string]$Command,
        [scriptblock]$Body,
        [string]$SkipReason = "",
        [switch]$Required
    )
    if ($SkipReason) {
        Log "SKIP $Name ($SkipReason)"
        $script:stages += [ordered]@{
            name     = $Name
            command  = $Command
            ok       = $false
            skipped  = $true
            reason   = $SkipReason
            exitCode = $null
        }
        return $null
    }
    if (-not (Should-Run $Name)) {
        $script:stages += [ordered]@{
            name     = $Name
            command  = $Command
            ok       = $false
            skipped  = $true
            reason   = "not selected by -Only"
            exitCode = $null
        }
        return $null
    }

    Log "=== $Name ==="
    Log "command: $Command"
    $logPath = Join-Path $LogDir ("{0}-windows.log" -f $Name)
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $output = @()
    $exitCode = 0
    try {
        $output = & $Body 2>&1
        $exitCode = if ($null -eq $LASTEXITCODE) { 0 } else { [int]$LASTEXITCODE }
    } catch {
        $output = @($output) + @("stage threw: $($_.Exception.Message)")
        $exitCode = 1
    }
    $sw.Stop()
    $text = ($output | Out-String)
    Set-Content -LiteralPath $logPath -Value $text -Encoding UTF8
    $ok = ($exitCode -eq 0)
    $stage = [ordered]@{
        name      = $Name
        command   = $Command
        ok        = $ok
        skipped   = $false
        exitCode  = $exitCode
        elapsedMs = [int]$sw.ElapsedMilliseconds
        log       = Get-RelativePath $logPath
    }
    if (-not $ok) {
        $lines = @($text -split "`r?`n")
        if ($lines.Count -gt 0) {
            $tailCount = [Math]::Min(80, $lines.Count)
            $stage["outputTail"] = @($lines[($lines.Count - $tailCount)..($lines.Count - 1)])
        }
    }
    $script:stages += $stage
    Log ("{0}: exit={1} ok={2} elapsed={3}ms log={4}" -f $Name, $exitCode, $ok, [int]$sw.ElapsedMilliseconds, (Get-RelativePath $logPath))
    if ($ok) {
        # Keep the console readable: print the last few lines of successful stages.
        $lines = @($text -split "`r?`n" | Where-Object { $_.Trim() })
        $tailCount = [Math]::Min(4, $lines.Count)
        for ($i = $lines.Count - $tailCount; $i -lt $lines.Count; $i++) { Write-Host ("    " + $lines[$i]) }
    } else {
        Write-Host ("    FAILED exit={0}; see {1}" -f $exitCode, (Get-RelativePath $logPath))
    }
    if (-not $ok -and $Required) { throw "required stage failed: $Name (exit $exitCode)" }
    return
}

function Get-Stage([string]$Name) {
    return $script:stages | Where-Object { $_.name -eq $Name } | Select-Object -First 1
}

if (-not (Test-Path (Join-Path $RepoRoot "Cargo.toml"))) { throw "Cargo.toml not found under $RepoRoot" }
Log "repo: $RepoRoot"
Log "evidence: $OutFile"
Log "only: $(if ($onlyList.Count -eq 0) { '<all>' } else { ($onlyList -join ',') })"

# --- 1. toolchain smoke ------------------------------------------------------
Invoke-Stage -Name "smoke" -Command "pwsh -NoProfile -File preflight/ci/windows-smoke.ps1" -SkipReason $(if ($SkipSmoke) { "SkipSmoke" } else { "" }) -Body {
    & $pwshExe -NoProfile -File (Join-Path $RepoRoot "preflight\ci\windows-smoke.ps1")
}

# --- 2. formatting -----------------------------------------------------------
Invoke-Stage -Name "fmt" -Command "cargo fmt --all --check" -Body {
    Push-Location $RepoRoot
    try { & $cargoExe fmt --all --check } finally { Pop-Location }
}
Invoke-Stage -Name "fmt-mcp-e2e" -Command "cargo fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check" -Body {
    Push-Location $RepoRoot
    try { & $cargoExe fmt --manifest-path preflight/mcp-e2e/Cargo.toml -- --check } finally { Pop-Location }
}

# --- 3. clippy ---------------------------------------------------------------
Invoke-Stage -Name "clippy" -Command "cargo clippy --workspace --all-targets -- -D warnings" -Body {
    Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Push-Location $RepoRoot
    try { & $cargoExe clippy --workspace --all-targets -- -D warnings } finally { Pop-Location }
}
Invoke-Stage -Name "clippy-mcp-e2e" -Command "cargo clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings" -Body {
    $env:CARGO_TARGET_DIR = $mcpE2eTargetDir
    Push-Location $RepoRoot
    try { & $cargoExe clippy --manifest-path preflight/mcp-e2e/Cargo.toml --all-targets -- -D warnings } finally {
        Pop-Location
        if ($null -eq $originalTargetDir) { Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue } else { $env:CARGO_TARGET_DIR = $originalTargetDir }
    }
}

# --- 4. workspace tests ------------------------------------------------------
Invoke-Stage -Name "test" -Command "cargo test --workspace --all-targets" -Body {
    Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Push-Location $RepoRoot
    try { & $cargoExe test --workspace --all-targets } finally { Pop-Location }
}

# --- 5. product e2e (serial: daemons and temp data dirs) ---------------------
Invoke-Stage -Name "e2e" -Command "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture" -SkipReason $(if ($SkipE2E) { "SkipE2E" } else { "" }) -Body {
    Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Push-Location $RepoRoot
    try { & $cargoExe test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture } finally { Pop-Location }
}

# --- 6. release build (needed by bench and mcp-product-e2e) ------------------
Invoke-Stage -Name "build-release" -Command "cargo build -p grain --release --locked" -Body {
    Remove-Item Env:\CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Push-Location $RepoRoot
    try { & $cargoExe build -p grain --release --locked } finally { Pop-Location }
}

$releaseBuild = Get-Stage "build-release"
$releaseBuildFailed = $null -ne $releaseBuild -and -not $releaseBuild.skipped -and -not $releaseBuild.ok

# --- 7. bench (2000 docs; local matrix scale) --------------------------------
$benchRel = [System.IO.Path]::GetRelativePath($RepoRoot, $benchOut).Replace('\', '/')
$e2eRel = [System.IO.Path]::GetRelativePath($RepoRoot, $E2eDir).Replace('\', '/')
if ($releaseBuildFailed) {
    Invoke-Stage -Name "bench" -Command "target/release/grain.exe bench --docs 2000 --out $benchRel --json" -SkipReason "build-release failed" -Body { }
} else {
    Invoke-Stage -Name "bench" -Command "target/release/grain.exe bench --docs 2000 --out $benchRel --json" -SkipReason $(if ($SkipBench) { "SkipBench" } else { "" }) -Body {
        & $grainExe bench --docs 2000 --out $benchOut --json
    }
}

# --- 8. product daemon MCP e2e (real /mcp on a temporary daemon) -------------
if ($releaseBuildFailed) {
    Invoke-Stage -Name "mcp-product-e2e" -Command "pwsh -NoProfile -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild -OutDir $e2eRel" -SkipReason "build-release failed" -Body { }
} else {
    Invoke-Stage -Name "mcp-product-e2e" -Command "pwsh -NoProfile -File preflight/mcp-e2e/run-product-e2e.ps1 -SkipBuild -OutDir $e2eRel" -SkipReason $(if ($SkipProductMcp) { "SkipProductMcp" } else { "" }) -Body {
        & $pwshExe -NoProfile -File (Join-Path $RepoRoot "preflight\mcp-e2e\run-product-e2e.ps1") -SkipBuild -OutDir $E2eDir
    }
}

# --- summary / evidence ------------------------------------------------------
$executed = @($script:stages | Where-Object { -not $_.skipped })
$skipped = @($script:stages | Where-Object { $_.skipped })
$failed = @($executed | Where-Object { -not $_.ok })
$passed = @($executed | Where-Object { $_.ok })
$status = if ($failed.Count -gt 0) { "failed" } elseif ($skipped.Count -eq 0) { "pass" } else { "partial" }
$exitCode = if ($failed.Count -gt 0) { 1 } else { 0 }

$gitHead = (& git -C $RepoRoot rev-parse HEAD 2>$null | Out-String).Trim()
$gitDirty = @(& git -C $RepoRoot status --porcelain 2>$null)

$rustcVersion = (& rustc --version 2>&1 | Out-String).Trim()
$cargoVersion = (& $cargoExe --version 2>&1 | Out-String).Trim()
$hostLine = (& rustc -vV 2>&1 | Select-String '^host:' | Out-String).Trim()

$productHarness = Join-Path $E2eDir "mcp-product-harness.json"
$productEvidence = Join-Path $E2eDir "mcp-product.json"

$record = [ordered]@{
    v                = 1
    kind             = "local-ci-matrix"
    platform         = "windows"
    task             = "p0-closeout tasks 5.1/5.5 - local CI matrix (Windows native) with machine-readable evidence"
    status           = $status
    statusSemantics  = "pass = every stage executed and passed; partial = some stages were skipped via switches/-Only (honest partial evidence); failed = at least one executed stage failed. No failed stage is reported as pass."
    generatedAt      = (Get-Date).ToString("o")
    totalWallMs      = [int]((Get-Date) - $startedAll).TotalMilliseconds
    repoRoot         = $RepoRoot
    gitHead          = $gitHead
    gitDirtyFiles    = $gitDirty.Count
    host             = [ordered]@{
        os            = [System.Environment]::OSVersion.VersionString
        psVersion     = $PSVersionTable.PSVersion.ToString()
        logicalCpus   = [Environment]::ProcessorCount
        tempDir       = $env:TEMP
        mingwPresent  = $mingwPresent
    }
    toolchain        = [ordered]@{
        rustc = $rustcVersion
        cargo = $cargoVersion
        host  = $hostLine
    }
    settings         = [ordered]@{
        only          = $onlyList
        skipSwitches  = $skipSwitches
        benchDocs     = 2000
        benchOut      = Get-RelativePath $benchOut
        runsAllStages = ($onlyList.Count -eq 0 -and $skipSwitches.Count -eq 0)
    }
    stages           = $script:stages
    summary          = [ordered]@{
        pass     = ($status -eq "pass")
        total    = $script:stages.Count
        executed = $executed.Count
        passed   = $passed.Count
        failed   = $failed.Count
        skipped  = $skipped.Count
        exitCode = $exitCode
    }
    evidence         = [ordered]@{
        runLog              = Get-RelativePath $runLog
        logDir              = Get-RelativePath $LogDir
        benchJson           = Get-RelativePath $benchOut
        mcpProductJson      = Get-RelativePath $productEvidence
        mcpProductHarness   = Get-RelativePath $productHarness
    }
    ciCommands       = [ordered]@{
        note                = "The stage `command` fields above are the closeout gate commands; `.github/workflows/ci.yml` runs the same scripts (preflight/ci/run-local-matrix.ps1 on windows-2025, preflight/ci/run-local-matrix.sh on ubuntu-22.04) so local and CI evidence have the same stage names."
        localEntry          = "pwsh -File preflight/ci/run-local-matrix.ps1"
        windowsSmoke        = "pwsh -File preflight/ci/windows-smoke.ps1"
        linuxEntry          = "bash preflight/ci/run-local-matrix.sh"
        linuxSmoke          = "bash preflight/ci/linux-smoke.sh"
    }
    limitations      = @(
        "Windows-native only; Linux ext4 gates are recorded by preflight/ci/run-local-matrix.sh into ci/linux.json.",
        "The local host uses the Rust GNU toolchain (1.100.1-x86_64-pc-windows-gnu) and E:\msys64 mingw; CI windows-2025 may use the platform default (MSVC) host. Stage commands are identical; only the toolchain host in this JSON describes the local run.",
        "bench is run at docs=2000 (local matrix scale, same command shape as CI); the 50k closeout bench/RSS numbers are recorded separately by preflight/p0-bench under results/p0-closeout/{bench,rss}.",
        "Repository may be dirty while other closeout agents are editing: gitDirtyFiles/gitHead record the exact tree state of this run. Re-run when the tree is final for the acceptance gate.",
        "e2e_acceptance and workspace tests use temporary data directories and idle ports only; no user vault/notes data is touched."
    )
}

$tmp = "$OutFile.tmp"
$record | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $tmp -Encoding UTF8
Move-Item -LiteralPath $tmp -Destination $OutFile -Force
Log "wrote $OutFile"

Write-Host ""
Write-Host ("RESULT local-matrix windows: status={0} executed={1} passed={2} failed={3} skipped={4} wall={5}ms" -f `
        $status, $executed.Count, $passed.Count, $failed.Count, $skipped.Count, $record.totalWallMs)
if ($failed.Count -gt 0) {
    Write-Host "FAILED STAGES:"
    foreach ($stage in $failed) { Write-Host ("  - {0} (exit {1}) log={2}" -f $stage.name, $stage.exitCode, $stage.log) }
}
if ($skipped.Count -gt 0) {
    Write-Host "SKIPPED STAGES:"
    foreach ($stage in $skipped) { Write-Host ("  - {0}: {1}" -f $stage.name, $stage.reason) }
}
if ($record.summary.exitCode -ne 0) { exit 1 }
exit 0
