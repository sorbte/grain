#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Collects the p2-backup-export (backup export) acceptance evidence on Windows.

.DESCRIPTION
    Every number written by this script comes from a real run of the repository's
    own code (cargo tests / the built `grain` binary); nothing is hand-written.

    Evidence produced under the output directory:
      - `e2e/backup-export-<platform>.log` + `e2e-verify-<platform>.json`:
        the 8.1 single-package export → independent strict verifier e2e case
        (measured line from the real `cargo test ... --nocapture` run);
      - `e2e-single-split-<platform>.json`: the 8.2 split-package / `--yes`
        overwrite / stale-volume / disk-full e2e case;
      - `determinism/<platform>-sha256.txt`: the 8.4 cross-platform determinism
        spike input (fixed corpus + fixed metadata → package sha256);
      - `gates/<platform>-fmt.log`, `gates/<platform>-clippy.log`,
        `gates/<platform>-tests.log`, `gates/<platform>-summary.txt`: the 8.3
        quality gates. On Windows the standard `cargo clippy --all-targets` entry
        may fail before linting because this machine has no MSVC `link.exe`; the
        script then falls back to the repository-documented equivalent
        (`RUSTC_WORKSPACE_WRAPPER=<clippy-driver> RUSTFLAGS=-D warnings cargo
        check --workspace --all-targets`) and records both attempts honestly.
        `cargo test --all-targets` is executed as the documented per-test-target
        serial sequence (parallel runs hit a pre-existing hang in this
        environment) and the summary states that explicitly;
      - `scale-50k-<platform>.json`: the 8.5 informational 50k-note observation.

    All text is sanitized: the repository/work/user paths are replaced with
    `<repo>` / `<path>` / `<home>`, so no machine-specific path is
    stored in the repository (AGENTS.md §3). Data directories are throw-away
    temporary trees; the real user vault/notes/secrets are never touched.

.PARAMETER GrainBin
    Path to the built `grain` binary (defaults to `<repo>/target/debug/grain.exe`).

.PARAMETER OutDir
    Evidence output directory (defaults to `preflight/results/p2-backup-export`).

.PARAMETER WorkRoot
    Writable temporary root for data directories (defaults to a fresh directory
    under the system temp path). The 50k corpus lives here and is deleted unless
    `-KeepWorkRoot` is given.

.PARAMETER SkipGates
    Skips the 8.3 quality gates.

.PARAMETER SkipE2e
    Skips the 8.1/8.2 export e2e run.

.PARAMETER SkipDeterminism
    Skips the 8.4 determinism spike run.

.PARAMETER SkipMemory
    Skips the 50 MiB-object streaming-memory evidence run (task 4.2/S2).

.PARAMETER SkipScale
    Skips the 8.5 50k-note observation.

.PARAMETER ScaleDataDir
    Optional prepared ~50k-note data directory to copy for the 8.5 observation
    (e.g. the P0 preflight 50k corpus). When omitted the script generates a
    50k-note corpus and registers it with `index rebuild --accept-external`; on a
    REP where per-file OS scanning dominates that registration can take hours,
    which is unrelated to the export path being observed. The evidence JSON
    records which corpus was used and how it was prepared.

.PARAMETER SkipAclAdjustment
    Skips making `-WorkRoot` owner-private (only for environments where ACL
    adjustment is unavailable).

.PARAMETER KeepWorkRoot
    Keeps the temporary work root (the 50k corpus) for debugging.

.EXAMPLE
    pwsh -File preflight/p2-backup-export/collect-evidence.ps1

.EXAMPLE
    pwsh -File preflight/p2-backup-export/collect-evidence.ps1 -SkipGates -SkipScale
#>
[CmdletBinding()]
param(
    [string]$GrainBin,
    [string]$OutDir = 'preflight/results/p2-backup-export',
    [string]$WorkRoot,
    [switch]$SkipGates,
    [switch]$SkipE2e,
    [switch]$SkipDeterminism,
    [switch]$SkipMemory,
    [switch]$SkipScale,
    [string]$ScaleDataDir,
    [switch]$SkipAclAdjustment,
    [switch]$KeepWorkRoot
)

$ErrorActionPreference = 'Stop'
# Native-command output is UTF-8; a fresh pwsh process on a non-UTF-8 console
# code page would store mojibake in the evidence.
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$script:Platform = 'windows-x64'
$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$exeName = 'grain.exe'
if (-not $GrainBin) {
    $GrainBin = Join-Path $script:RepoRoot "target/debug/$exeName"
}
$script:GrainBin = (Resolve-Path -LiteralPath $GrainBin -ErrorAction Stop).Path
if (-not [System.IO.Path]::IsPathRooted($OutDir)) {
    $OutDir = Join-Path $script:RepoRoot $OutDir
}
$script:OutRoot = [System.IO.Path]::GetFullPath($OutDir)
foreach ($sub in @('e2e', 'determinism', 'gates', 'memory')) {
    New-Item -ItemType Directory -Force -Path (Join-Path $script:OutRoot $sub) | Out-Null
}

if (-not $WorkRoot) {
    $WorkRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('grain-p2-backup-export-' + [guid]::NewGuid().ToString('N'))
}
$script:WorkRoot = [System.IO.Path]::GetFullPath($WorkRoot)
New-Item -ItemType Directory -Force -Path $script:WorkRoot | Out-Null
if (-not $SkipAclAdjustment) {
    try {
        & icacls $script:WorkRoot /inheritance:r `
            /grant:r "$($env:USERNAME):(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" *> $null
    } catch {
        Write-Warning "icacls on WorkRoot failed (continuing): $($_.Exception.Message)"
    }
}

# Tests spawn daemons that inherit TEMP; keep it inside the private work root.
$env:TEMP = Join-Path $script:WorkRoot 'tmp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null

# ---------------------------------------------------------------------------
# Sanitization + small helpers
# ---------------------------------------------------------------------------
$script:SanitizeValues = @(
    @{ Value = $script:GrainBin; Replacement = '<grain-bin>' },
    @{ Value = $script:RepoRoot; Replacement = '<repo>' },
    @{ Value = $script:WorkRoot; Replacement = '<path>' },
    @{ Value = $env:TEMP; Replacement = '<path>' },
    @{ Value = $env:USERPROFILE; Replacement = '<home>' }
) | Where-Object { $_.Value -and $_.Value.Length -gt 3 } | Sort-Object { $_.Value.Length } -Descending

function Protect-Text([string]$Text) {
    if ($null -eq $Text) { return '' }
    foreach ($pair in $script:SanitizeValues) {
        $escaped = $pair.Value.Replace('\', '\\')
        $Text = $Text.Replace($escaped, $pair.Replacement)
        $Text = $Text.Replace($pair.Value.Replace('\', '/'), $pair.Replacement)
        $Text = $Text.Replace($pair.Value, $pair.Replacement)
    }
    return $Text
}

function Write-EvidenceText([string]$Relative, [string]$Text) {
    $path = Join-Path $script:OutRoot $Relative
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $path) | Out-Null
    [System.IO.File]::WriteAllText($path, (Protect-Text $Text), [System.Text.UTF8Encoding]::new($false))
}

function Append-EvidenceText([string]$Relative, [string]$Text) {
    $path = Join-Path $script:OutRoot $Relative
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $path) | Out-Null
    [System.IO.File]::AppendAllText($path, (Protect-Text $Text), [System.Text.UTF8Encoding]::new($false))
}

$script:GateRows = [System.Collections.Generic.List[object]]::new()

# Minimal JSON-RPC client for the documented loopback-TCP IPC fallback. Used only
# by the 8.5 observation to read the structured `data.context.reason` of the
# expected E_INVALID: CLI human output intentionally does not print the reason.
function Invoke-IpcCall {
    param([string]$DataDir, [string]$Method, [hashtable]$Params)
    $record = [System.IO.File]::ReadAllText((Join-Path $DataDir '.grain/ipc.json')) | ConvertFrom-Json
    $token = [System.IO.File]::ReadAllText((Join-Path $DataDir '.grain/token')).Trim()
    $client = [System.Net.Sockets.TcpClient]::new()
    try {
        $client.Connect('127.0.0.1', [int]$record.port)
        $stream = $client.GetStream()
        $writer = [System.IO.StreamWriter]::new($stream, [System.Text.UTF8Encoding]::new($false))
        $reader = [System.IO.StreamReader]::new($stream, [System.Text.UTF8Encoding]::new($false))
        $writer.WriteLine((@{ jsonrpc = '2.0'; id = 1; method = 'ipc.authenticate'; params = @{ token = $token } } | ConvertTo-Json -Compress -Depth 6))
        $writer.Flush()
        $null = $reader.ReadLine()
        $writer.WriteLine((@{ jsonrpc = '2.0'; id = 2; method = $Method; params = $Params } | ConvertTo-Json -Compress -Depth 8))
        $writer.Flush()
        $line = $reader.ReadLine()
        return ($line | ConvertFrom-Json)
    } finally {
        $client.Close()
    }
}

function Invoke-CargoLogged {
    param(
        [string]$LogRelative,
        [string[]]$CargoArguments,
        [hashtable]$EnvOverrides = @{}
    )
    $display = 'cargo ' + ($CargoArguments -join ' ')
    $saved = @{}
    foreach ($key in $EnvOverrides.Keys) {
        $saved[$key] = [Environment]::GetEnvironmentVariable($key)
        [Environment]::SetEnvironmentVariable($key, [string]$EnvOverrides[$key])
    }
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $output = & cargo @CargoArguments 2>&1 | Out-String
    $exit = $LASTEXITCODE
    $stopwatch.Stop()
    foreach ($key in $saved.Keys) {
        [Environment]::SetEnvironmentVariable($key, $saved[$key])
    }
    $header = "`n# command: $display`n# exit: $exit  elapsedMs: $($stopwatch.ElapsedMilliseconds)`n# environment: " +
        (($EnvOverrides.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join ' ') + "`n"
    Append-EvidenceText $LogRelative ($header + $output)
    return [pscustomobject]@{
        Command   = $display
        ExitCode  = $exit
        Output    = $output
        ElapsedMs = $stopwatch.ElapsedMilliseconds
    }
}

function Add-GateRow([string]$Name, $Result, [string]$Detail) {
    $script:GateRows.Add([pscustomobject]@{
            name   = $Name
            status = $(if ($Result.ExitCode -eq 0) { 'pass' } else { 'fail' })
            exit   = $Result.ExitCode
            detail = $Detail
        })
}

function Get-TestCounts([string]$Output) {
    $match = [regex]::Match($Output, 'test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored')
    if ($match.Success) {
        return "passed=$($match.Groups[2].Value) failed=$($match.Groups[3].Value) ignored=$($match.Groups[4].Value)"
    }
    return 'no test-result line'
}

# ---------------------------------------------------------------------------
# 0. Build the binary under test when a clean clone lacks it (S6), so the whole
#    evidence run works with a single command.
# ---------------------------------------------------------------------------
if (-not (Test-Path -LiteralPath $script:GrainBin)) {
    Write-Host "grain binary missing ($script:GrainBin); building `cargo build -p grain` ..."
    $buildOutput = & cargo build -p grain 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build -p grain failed: $buildOutput"
    }
    if (-not (Test-Path -LiteralPath $script:GrainBin)) {
        throw "grain binary still missing after cargo build: $script:GrainBin"
    }
}

# ---------------------------------------------------------------------------
# 8.3 gates
# ---------------------------------------------------------------------------
if (-not $SkipGates) {
    # Each run owns its gate logs: start from a clean slate so the summary and
    # raw logs always describe the same run.
    foreach ($logName in @('fmt', 'clippy', 'tests')) {
        Remove-Item -LiteralPath (Join-Path $script:OutRoot "gates/$($script:Platform)-$logName.log") -Force -ErrorAction SilentlyContinue
    }
    $fmt = Invoke-CargoLogged "gates/$($script:Platform)-fmt.log" @('fmt', '--all', '--check')
    Add-GateRow 'cargo fmt --all --check' $fmt ''
    if ($fmt.ExitCode -ne 0) { Write-Warning "cargo fmt --all --check failed" }

    # Preferred standard clippy entry. On a machine without MSVC cl.exe this can
    # fail before linting; the documented equivalent is attempted below and both
    # attempts stay in the log.
    $clippy = Invoke-CargoLogged "gates/$($script:Platform)-clippy.log" @('clippy', '--all-targets', '--', '-D', 'warnings')
    $clippyDetail = 'standard entry'
    if ($clippy.ExitCode -ne 0) {
        $driverCommand = Get-Command clippy-driver -ErrorAction SilentlyContinue | Select-Object -First 1
        $driver = if ($driverCommand) { $driverCommand.Source } else { $null }
        if ($driver -and (Test-Path -LiteralPath $driver)) {
            $fallback = Invoke-CargoLogged "gates/$($script:Platform)-clippy.log" `
                @('check', '--workspace', '--all-targets') `
                @{ RUSTC_WORKSPACE_WRAPPER = $driver; RUSTFLAGS = '-D warnings' }
            $clippyDetail = "standard entry failed (exit $($clippy.ExitCode)); documented equivalent " +
                "RUSTC_WORKSPACE_WRAPPER=clippy-driver RUSTFLAGS='-D warnings' cargo check --workspace --all-targets exit=$($fallback.ExitCode)"
            if ($fallback.ExitCode -ne 0) {
                throw "clippy equivalent failed: see gates/$($script:Platform)-clippy.log"
            }
            # The gate itself is the equivalent run; the standard-entry failure stays
            # recorded in the log/detail but does not fail the gate on this REP.
            $clippy = $fallback
        } else {
            throw "cargo clippy failed and clippy-driver is unavailable; see gates/$($script:Platform)-clippy.log"
        }
    }
    Add-GateRow 'clippy (-D warnings; equivalent if standard entry unavailable)' $clippy $clippyDetail

    # `cargo test --all-targets` equivalent: documented per-target serial sequence
    # (parallel test runs hit a pre-existing hang in this environment). Building
    # the binary first keeps the process-level cli_contract checks from skipping.
    $build = Invoke-CargoLogged "gates/$($script:Platform)-tests.log" @('build', '-p', 'grain')
    Add-GateRow 'cargo build -p grain (binary for process-level tests)' $build ''
    $testTargets = @(
        @{ Name = 'grain-core lib'; Args = @('test', '-p', 'grain-core', '--lib', '--', '--test-threads=1') },
        @{ Name = 'grain-server lib'; Args = @('test', '-p', 'grain-server', '--lib', '--', '--test-threads=1') },
        @{ Name = 'grain-cli lib'; Args = @('test', '-p', 'grain-cli', '--lib', '--', '--test-threads=1') },
        @{ Name = 'cli_contract'; Args = @('test', '-p', 'grain-cli', '--test', 'cli_contract', '--', '--test-threads=1') },
        @{ Name = 'vault_cli_e2e'; Args = @('test', '-p', 'grain', '--test', 'vault_cli_e2e', '--', '--test-threads=1') },
        @{ Name = 'e2e_acceptance'; Args = @('test', '-p', 'grain', '--test', 'e2e_acceptance', '--', '--test-threads=1') }
    )
    $failedTargets = @()
    foreach ($target in $testTargets) {
        $result = Invoke-CargoLogged "gates/$($script:Platform)-tests.log" $target.Args
        Add-GateRow $target.Name $result (Get-TestCounts $result.Output)
        if ($result.ExitCode -ne 0) { $failedTargets += $target.Name }
    }
    $summaryLines = @(
        "# p2-backup-export 8.3 gates ($($script:Platform))",
        "# 'cargo test --all-targets' was executed as the documented per-test-target serial sequence:",
        "#   the parallel runner hits a pre-existing hang in this environment. The sequence covers all",
        "#   test targets of the workspace (grain-core, grain-server, grain-cli lib + cli_contract,",
        "#   grain vault_cli_e2e + e2e_acceptance).",
        ''
    ) + ($script:GateRows | ForEach-Object { '{0,-54} {1,-4} exit={2} {3}' -f $_.name, $_.status, $_.exit, $_.detail })
    Write-EvidenceText "gates/$($script:Platform)-summary.txt" (($summaryLines -join "`n") + "`n")
    if ($failedTargets.Count -gt 0) {
        throw "gate test targets failed: $($failedTargets -join ', ')"
    }
    Write-Host "gates: all passed ($($script:GateRows.Count) rows)"
}

# ---------------------------------------------------------------------------
# 8.4 determinism spike (identical fixed corpus + metadata on both platforms)
# ---------------------------------------------------------------------------
if (-not $SkipDeterminism) {
    Remove-Item -LiteralPath (Join-Path $script:OutRoot "determinism/$($script:Platform)-spike.log") -Force -ErrorAction SilentlyContinue
    $spike = Invoke-CargoLogged "determinism/$($script:Platform)-spike.log" @(
        'test', '-p', 'grain-core', '--lib',
        'backup::tests::deterministic_spike_same_bytes_and_metadata',
        '--', '--nocapture'
    )
    if ($spike.ExitCode -ne 0) { throw 'determinism spike test failed' }
    $lines = @(($spike.Output -split "`r?`n") |
        ForEach-Object {
            $index = $_.IndexOf('GRAIN_BACKUP_SPIKE')
            if ($index -ge 0) { $_.Substring($index) }
        } | Where-Object { $_ })
    if ($lines.Count -eq 0) { throw 'determinism spike printed no GRAIN_BACKUP_SPIKE line' }
    $text = @(
        "# p2-backup-export 8.4 cross-platform determinism spike ($($script:Platform))",
        "# command: cargo test -p grain-core --lib backup::tests::deterministic_spike_same_bytes_and_metadata -- --nocapture",
        "# exit: 0",
        '# fixed corpus: 2 notes + 1 secret + secrets/.vault/meta.json + wraps/wrap1.json;',
        '# fixed backupId/createdAt (2026-01-02T03:04:06.000Z) and authority written_at.',
        '# conclusion: the package sha256 below must equal the other platform line for byte equality.',
        ''
    ) + $lines
    Write-EvidenceText "determinism/$($script:Platform)-sha256.txt" (($text -join "`n") + "`n")
    Write-Host "determinism: $($lines[0])"
}

# ---------------------------------------------------------------------------
# 4.2 streaming-memory evidence (task 8 evidence / S2): the 50 MiB-object export
# runs in a fresh child process so the peak working set is not polluted by other
# tests; the measured before/after values are recorded verbatim.
# ---------------------------------------------------------------------------
if (-not $SkipMemory) {
    $memory = Invoke-CargoLogged "memory/large-object-$($script:Platform).log" @(
        'test', '-p', 'grain-core', '--lib',
        'backup::tests::large_object_export_keeps_memory_bounded',
        '--', '--nocapture'
    )
    if ($memory.ExitCode -ne 0) { throw '50 MiB object memory-bounded test failed' }
    $line = @(($memory.Output -split "`r?`n") |
        ForEach-Object {
            $index = $_.IndexOf('GRAIN_BACKUP_MEMORY')
            if ($index -ge 0) { $_.Substring($index) }
        } | Where-Object { $_ }) | Select-Object -First 1
    if (-not $line) { throw 'memory test printed no GRAIN_BACKUP_MEMORY line' }
    $values = @{}
    foreach ($token in $line -split '\s+') {
        if ($token -match '^(peakBefore|peakAfter|objectBytes|delta)=(\d+)$') {
            $values[$matches[1]] = [int64]$matches[2]
        }
    }
    foreach ($key in @('peakBefore', 'peakAfter', 'objectBytes', 'delta')) {
        if (-not $values.ContainsKey($key)) { throw "GRAIN_BACKUP_MEMORY line lacks ${key}: $line" }
    }
    $memoryDoc = [ordered]@{
        task          = 'evidence-4.2'
        platform      = $script:Platform
        description   = '50 MiB single-object export streaming memory bound (child-process peak working set)'
        command       = 'cargo test -p grain-core --lib backup::tests::large_object_export_keeps_memory_bounded -- --nocapture'
        peakBeforeB   = $values['peakBefore']
        peakAfterB    = $values['peakAfter']
        objectBytes   = $values['objectBytes']
        deltaB        = $values['delta']
        assertion     = 'after - before < 24 MiB (streaming, whole object never buffered)'
        rawLog        = "memory/large-object-$($script:Platform).log"
    }
    Write-EvidenceText "memory/large-object-$($script:Platform).json" (($memoryDoc | ConvertTo-Json -Depth 6) + "`n")
    Write-Host "memory: peakBefore=$($values['peakBefore']) peakAfter=$($values['peakAfter']) delta=$($values['delta'])"
}

# ---------------------------------------------------------------------------
# 8.1 / 8.2 export e2e (real CLI → daemon → independent strict verifier)
# ---------------------------------------------------------------------------
if (-not $SkipE2e) {
    Remove-Item -LiteralPath (Join-Path $script:OutRoot "e2e/backup-export-$($script:Platform).log") -Force -ErrorAction SilentlyContinue
    $e2e = Invoke-CargoLogged "e2e/backup-export-$($script:Platform).log" @(
        'test', '-p', 'grain', '--test', 'e2e_acceptance', 'backup_export',
        '--', '--test-threads=1', '--nocapture'
    )
    if ($e2e.ExitCode -ne 0) { throw 'backup export e2e failed (see e2e/backup-export.log)' }
    $cases = @()
    foreach ($line in ($e2e.Output -split "`r?`n")) {
        $index = $line.IndexOf("E2E_CASE`t")
        if ($index -lt 0) { continue }
        $parts = $line.Substring($index).Split("`t")
        $cases += [pscustomobject]@{
            name       = $parts[1]
            status     = $parts[2]
            durationMs = $parts[3]
            detail     = $parts[4]
        }
    }
    $single = $cases | Where-Object { $_.name -eq 'backup_export_single_package_strict_verifier' }
    $split = $cases | Where-Object { $_.name -eq 'backup_export_split_overwrite_and_disk_full' }
    if (-not $single -or $single.status -ne 'pass') { throw 'single-package strict-verifier e2e case missing/failed' }
    if (-not $split -or $split.status -ne 'pass') { throw 'split-package e2e case missing/failed' }
    $common = @{
        platform = $script:Platform
        command  = 'cargo test -p grain --test e2e_acceptance backup_export -- --test-threads=1 --nocapture'
        rawLog   = "e2e/backup-export-$($script:Platform).log"
    }
    $verifyDoc = [ordered]@{
        task       = '8.1'
        case       = $single.name
        status     = $single.status
        durationMs = [int]$single.durationMs
        detail     = $single.detail
        verifier   = 'independent: zip crate + sha256/bytes recomputed from the data directory; no grain_core::backup export helpers are used'
    } + $common
    $splitDoc = [ordered]@{
        task       = '8.2'
        case       = $split.name
        status     = $split.status
        durationMs = [int]$split.durationMs
        detail     = $split.detail
        coverage   = 'split volumes (small --part-max-bytes) / authority only in part 1 / manifest last / --yes overwrite + stale volume cleanup / unrelated file retained / no --yes E_CONFLICT unchanged / size_limit zero writes / disk_full zero writes'
    } + $common
    Write-EvidenceText "e2e-verify-$($script:Platform).json" (($verifyDoc | ConvertTo-Json -Depth 8) + "`n")
    Write-EvidenceText "e2e-single-split-$($script:Platform).json" (($splitDoc | ConvertTo-Json -Depth 8) + "`n")
    Write-Host "e2e: single pass ($($single.durationMs)ms), split pass ($($split.durationMs)ms)"
}

# ---------------------------------------------------------------------------
# 8.5 informational 50k-note observation
#
# §6.8 caps content files at 20000, so a 50k-note whole-vault export is expected
# to fail fast with E_INVALID/size_limit and zero writes. That rejection itself is
# the valuable observation; it is NOT a §9.1 performance budget.
# ---------------------------------------------------------------------------
if (-not $SkipScale) {
    $scaleDir = Join-Path $script:WorkRoot 'scale-50k'
    $corpusSource = 'script-generated synthetic markdown'
    $corpusPreparation = 'generated by this script (50k tiny notes + index rebuild --accept-external)'
    $fileCreationMs = -1
    if ($ScaleDataDir) {
        # Reuse a prepared 50k data directory (e.g. the P0 preflight corpus).
        # Regenerating 50k notes through `index rebuild --accept-external` is
        # dominated by per-file OS scanning on some Windows REPs (a fresh 50k
        # corpus was observed to need hours here), which says nothing about the
        # export path under test. The evidence JSON records this provenance.
        if (-not (Test-Path -LiteralPath $ScaleDataDir)) {
            throw "ScaleDataDir not found: $ScaleDataDir"
        }
        Write-Host 'scale-50k: copying the prepared 50k data directory ...'
        if (Test-Path -LiteralPath $scaleDir) {
            Remove-Item -LiteralPath $scaleDir -Recurse -Force
        }
        & robocopy $ScaleDataDir $scaleDir /E /MT:16 /NFL /NDL /NJH /NJS /NP /R:1 /W:1 | Out-Null
        if ($LASTEXITCODE -ge 8) { throw "robocopy prepared corpus failed: exit $LASTEXITCODE" }
        try {
            & icacls $scaleDir /inheritance:r `
                /grant:r "$($env:USERNAME):(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" *> $null
        } catch {
            Write-Warning "icacls on copied 50k corpus failed (continuing): $($_.Exception.Message)"
        }
        # Drop runtime residue of the source run so the copied tree starts clean.
        foreach ($residue in @('daemon.json', 'daemon.lock', 'token', 'ipc.json', 'daemon.log', 'daemon.log.1', 'daemon.stdio.log')) {
            Remove-Item -LiteralPath (Join-Path $scaleDir ".grain/$residue") -Force -ErrorAction SilentlyContinue
        }
        $corpusSource = 'reused prepared 50k data directory (preflight P0 corpus; copied, runtime residue removed)'
        $corpusPreparation = 'copied prepared corpus (no rebuild run; see corpus.source). Regeneration through index rebuild was skipped because per-file OS scanning dominates on this REP and is unrelated to the export measurement'
        $notesCount = @(Get-ChildItem (Join-Path $scaleDir 'notes') -Recurse -File -Filter '*.md' -ErrorAction SilentlyContinue).Count
        if ($notesCount -eq 0) { throw "prepared corpus has no notes: $ScaleDataDir" }
    } else {
        New-Item -ItemType Directory -Force -Path (Join-Path $scaleDir 'notes/scale50k') | Out-Null
        $notesDir = Join-Path $scaleDir 'notes/scale50k'
        $create = [System.Diagnostics.Stopwatch]::StartNew()
        $utf8 = [System.Text.UTF8Encoding]::new($false)
        for ($i = 0; $i -lt 50000; $i++) {
            $name = 'note-{0:d5}.md' -f $i
            $body = "# note $i`n`nscale corpus body $i`n"
            [System.IO.File]::WriteAllText((Join-Path $notesDir $name), $body, $utf8)
        }
        $create.Stop()
        $fileCreationMs = $create.ElapsedMilliseconds
        $notesCount = 50000
    }

    # Fresh settings: free port + a long start timeout (50k startup reconcile).
    New-Item -ItemType Directory -Force -Path (Join-Path $scaleDir '.grain') | Out-Null
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $scalePort = [int]$listener.LocalEndpoint.Port
    $listener.Stop()
    [System.IO.File]::WriteAllText(
        (Join-Path $scaleDir '.grain/settings.json'),
        ('{"v":1,"values":{"daemon.port":' + $scalePort + ',"daemon.startTimeoutSeconds":600}}'),
        [System.Text.UTF8Encoding]::new($false)
    )

    $startTimer = [System.Diagnostics.Stopwatch]::StartNew()
    $start = & $script:GrainBin --data-dir $scaleDir daemon start 2>&1 | Out-String
    $startExit = $LASTEXITCODE
    $startTimer.Stop()
    if ($startExit -ne 0) { throw "50k daemon start failed: $start" }
    $record = [System.IO.File]::ReadAllText((Join-Path $scaleDir '.grain/daemon.json')) | ConvertFrom-Json
    $daemonPid = [int]$record.pid

    # `/health.ready` is true before startup reconciliation finishes; writes
    # (including the export snapshot) are `E_BUSY` until `indexReady=true`. Wait
    # for the reconciliation to finish before measuring the export.
    $readyTimer = [System.Diagnostics.Stopwatch]::StartNew()
    $deadline = [DateTime]::UtcNow.AddSeconds(900)
    $statusOutput = ''
    $registeredRows = 0
    while ($true) {
        $statusOutput = & $script:GrainBin --data-dir $scaleDir index status --json 2>&1 | Out-String
        if ($LASTEXITCODE -eq 0) {
            try {
                $statusJson = $statusOutput | ConvertFrom-Json
                if ($statusJson.indexReady) {
                    $registeredRows = [int]$statusJson.rowCount
                    break
                }
            } catch {
                # transient output while the daemon finishes recovery; retry
            }
        }
        if ([DateTime]::UtcNow -ge $deadline) {
            throw "50k daemon did not finish startup reconciliation (indexReady) within 900s: $statusOutput"
        }
        Start-Sleep -Milliseconds 250
    }
    $readyTimer.Stop()
    if ($registeredRows -le 20000) {
        throw "50k observation needs >20000 registered content files, got $registeredRows; supply a registered prepared corpus"
    }
    $rssBefore = (Get-Process -Id $daemonPid -ErrorAction Stop).WorkingSet64
    $rebuildDoc = [ordered]@{ skipped = $true; reason = 'prepared corpus already registered; rebuild not run (see corpus.source)' }
    $rebuildExit = 0
    $rebuildMs = -1
    if (-not $ScaleDataDir) {
        $rebuildTimer = [System.Diagnostics.Stopwatch]::StartNew()
        $rebuild = & $script:GrainBin --data-dir $scaleDir index rebuild --accept-external 2>&1 | Out-String
        $rebuildExit = $LASTEXITCODE
        $rebuildTimer.Stop()
        $rebuildMs = $rebuildTimer.ElapsedMilliseconds
        if ($rebuildExit -ne 0) { throw "50k index rebuild failed: $rebuild" }
        $rebuildDoc = [ordered]@{ exitCode = $rebuildExit; durationMs = $rebuildMs; stdout = $rebuild.Trim() }
    }
    $rssAfterRebuild = (Get-Process -Id $daemonPid -ErrorAction Stop).WorkingSet64

    $exportOut = Join-Path $script:WorkRoot 'scale-50k-export.zip'
    # A tiny window remains after `indexReady=true` while the daemon still holds
    # the writer maintenance gate; snapshot requests then correctly return
    # E_BUSY. Retry those (counting them) so the observation measures the export
    # path, not the startup gate release race.
    $busyRetries = 0
    $busyWaitMs = 0
    while ($true) {
        $exportTimer = [System.Diagnostics.Stopwatch]::StartNew()
        $exportOutput = & $script:GrainBin --data-dir $scaleDir backup export --out $exportOut 2>&1 | Out-String
        $exportExit = $LASTEXITCODE
        $exportTimer.Stop()
        $errorCode = if ($exportOutput -match '\[(E_[A-Z_]+)\]') { $matches[1] } else { $null }
        if ($exportExit -eq 3 -and $errorCode -eq 'E_BUSY' -and $busyRetries -lt 240) {
            $busyRetries += 1
            $busyWaitMs += 250
            Start-Sleep -Milliseconds 250
            continue
        }
        break
    }
    $rssAfterExport = (Get-Process -Id $daemonPid -ErrorAction Stop).WorkingSet64
    $outputCreated = Test-Path -LiteralPath $exportOut
    $tempResidue = @(Get-ChildItem -LiteralPath $script:WorkRoot -Filter '*.tmp-*' -Force -ErrorAction SilentlyContinue).Count
    # CLI human output never prints `data.context.reason`; ask the same IPC method
    # for the structured error shape (still zero writes: the planned package is
    # over the §6.8 file-count limit before any write).
    $ipcProjection = Invoke-IpcCall -DataDir $scaleDir -Method 'backup.export' -Params @{ out = $exportOut }
    $ipcErrorCode = $null
    $ipcReason = $null
    if ($ipcProjection.error) {
        $ipcErrorCode = $ipcProjection.error.data.code
        $ipcReason = $ipcProjection.error.data.data.context.reason
    }
    & $script:GrainBin --data-dir $scaleDir daemon stop 2>&1 | Out-Null

    $expected = ($exportExit -eq 2) -and ($errorCode -eq 'E_INVALID') -and
        ($ipcErrorCode -eq 'E_INVALID') -and ($ipcReason -eq 'size_limit') -and (-not $outputCreated)
    $scaleDoc = [ordered]@{
        task           = '8.5'
        platform       = $script:Platform
        informational  = $true
        budget         = 'none (§9.1 budgets are NOT applied; rejection at the §6.8 file-count limit is the expected result)'
        corpus         = [ordered]@{
            notes                 = $notesCount
            registeredRows        = $registeredRows
            source                = $corpusSource
            preparation           = $corpusPreparation
            fileCreationMs        = $fileCreationMs
        }
        daemonStartMs  = $startTimer.ElapsedMilliseconds
        indexReadyPollMs = $readyTimer.ElapsedMilliseconds
        rebuild        = $rebuildDoc
        export         = [ordered]@{
            command            = 'grain --data-dir <path> backup export --out <path>'
            exitCode           = $exportExit
            durationMs         = $exportTimer.ElapsedMilliseconds
            errorCode          = $errorCode
            ipcErrorCode       = $ipcErrorCode
            contextReason      = $ipcReason
            errorReasonSource  = 'IPC backup.export structured error (CLI human output does not print data.context.reason)'
            outputCreated      = $outputCreated
            tempFileResidue    = $tempResidue
            expected           = 'E_INVALID with context.reason=size_limit and zero writes (§6.8 file count ≤20000)'
            matchedExpectation = $expected
            busyRetries        = $busyRetries
            busyWaitMs         = $busyWaitMs
            stderr             = $exportOutput.Trim()
        }
        daemonRssBytes = [ordered]@{
            beforeExport = $rssBefore
            afterRebuild = $rssAfterRebuild
            afterExport  = $rssAfterExport
            note         = 'Windows WorkingSet64 of the isolated daemon process (temporary data directory); the CLI process only sends the IPC request, so the CLI RSS is not the export working set'
        }
        scopeNote      = 'whole-vault export of 50k notes cannot succeed by design; no limit was relaxed. A ≤20000-file successful export is covered by the e2e suite.'
    }
    Write-EvidenceText "scale-50k-$($script:Platform).json" (($scaleDoc | ConvertTo-Json -Depth 10) + "`n")
    if (-not $expected) { throw "50k observation did not match the expected E_INVALID/size_limit zero-write result: $exportOutput" }
    Write-Host "scale-50k: notes=$notesCount registered=$registeredRows export exit=$exportExit duration=$($exportTimer.ElapsedMilliseconds)ms size_limit zero-write confirmed"
}

if (-not $KeepWorkRoot) {
    Remove-Item -LiteralPath $script:WorkRoot -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host "p2-backup-export evidence written to $script:OutRoot"
