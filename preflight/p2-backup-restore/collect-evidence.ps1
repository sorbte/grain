#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Collects the p2-backup-restore (backup import/restore) acceptance evidence on
    Windows.

.DESCRIPTION
    Every number written by this script comes from a real run of the repository's
    own code (cargo tests / the built `grain` binary); nothing is hand-written.

    Evidence produced under the output directory:
      - `gates/<platform>-{fmt,clippy,tests}.log` + `gates/<platform>-summary.txt`:
        `cargo fmt --all --check`, the clippy gate and the documented per-target
        serial `cargo test --all-targets` equivalent (task 10.6). On Windows the
        standard `cargo clippy --all-targets` entry can fail before linting; the
        documented equivalent (`RUSTC_WORKSPACE_WRAPPER=<clippy-driver>
        RUSTFLAGS=-D warnings cargo check --workspace --all-targets`) is then
        attempted and both attempts stay in the log;
      - `e2e/<case>-<platform>.log`: the real-binary acceptance/fault e2e runs
        (acceptance 8/16/17/25, the `E_BUSY` surface, the kill -9 matrices for
        replace/merge/curate; tasks 9.2/10.1–10.5);
      - `e2e-acceptance-<platform>.json`: machine-parsed `E2E_CASE` lines plus the
        acceptance-item mapping (built from the actual run, never hand-edited);
      - `interop/<platform>-export.zip` + `<platform>-export.json`: the
        cross-platform package interop export half (task 10.6). When the
        counterpart platform's export zip is present the script also imports it,
        verifies notes/vault/secret and writes `<platform>-import.json`; otherwise
        the export JSON records `pending-counterpart` (marked ❌ in the docs);
      - `scale-50k-<platform>.json`: the informational 50k-level merge/replace
        duration observation (task 10.7; no budget).

    All text is sanitized: `<repo>`/`<path>`/`<home>`/`<grain-bin>` replace the
    machine-specific paths, so no local absolute path or user name is stored
    (AGENTS.md §3). Data directories are throw-away temporary trees under the
    private work root; the real user vault/notes/secrets are never touched.

.PARAMETER GrainBin
    Path to the built `grain` binary (defaults to `<repo>/target/debug/grain.exe`).

.PARAMETER OutDir
    Evidence output directory (defaults to `preflight/results/p2-backup-restore`).

.PARAMETER WorkRoot
    Writable temporary root for data directories (defaults to a fresh directory
    under the system temp path).

.PARAMETER InteropDir
    Directory shared with the other platform for the package interop files
    (defaults to `<OutDir>/interop`).

.PARAMETER SkipGates
    Skips the task 10.6 quality gates.

.PARAMETER SkipE2e
    Skips the acceptance/fault-injection e2e runs.

.PARAMETER SkipInterop
    Skips the cross-platform package interop export/import.

.PARAMETER SkipScale
    Skips the informational 50k observation (task 10.7).

.PARAMETER SkipAclAdjustment
    Skips making `-WorkRoot` owner-private.

.PARAMETER KeepWorkRoot
    Keeps the temporary work root for debugging.

.EXAMPLE
    pwsh -File preflight/p2-backup-restore/collect-evidence.ps1

.EXAMPLE
    pwsh -File preflight/p2-backup-restore/collect-evidence.ps1 -SkipGates -SkipScale
#>
[CmdletBinding()]
param(
    [string]$GrainBin,
    [string]$OutDir = 'preflight/results/p2-backup-restore',
    [string]$WorkRoot,
    [string]$InteropDir,
    [switch]$SkipGates,
    [switch]$SkipE2e,
    [switch]$SkipInterop,
    [switch]$SkipScale,
    [switch]$SkipAclAdjustment,
    [switch]$KeepWorkRoot
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$script:Platform = 'windows-x64'
$script:Counterpart = 'linux-x64'
$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
if (-not $GrainBin) {
    $GrainBin = Join-Path $script:RepoRoot 'target/debug/grain.exe'
}
$script:GrainBin = (Resolve-Path -LiteralPath $GrainBin -ErrorAction Stop).Path
if (-not [System.IO.Path]::IsPathRooted($OutDir)) {
    $OutDir = Join-Path $script:RepoRoot $OutDir
}
$script:OutRoot = [System.IO.Path]::GetFullPath($OutDir)
if (-not $InteropDir) {
    $InteropDir = Join-Path $script:OutRoot 'interop'
}
$script:InteropDir = [System.IO.Path]::GetFullPath($InteropDir)
foreach ($sub in @('gates', 'e2e', 'interop')) {
    New-Item -ItemType Directory -Force -Path (Join-Path $script:OutRoot $sub) | Out-Null
}
New-Item -ItemType Directory -Force -Path $script:InteropDir | Out-Null

if (-not $WorkRoot) {
    $WorkRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('grain-p2-backup-restore-' + [guid]::NewGuid().ToString('N'))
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
$env:TEMP = Join-Path $script:WorkRoot 'tmp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null

# Debug-only vault hooks so the script never touches the OS keyring or the
# user's machine-level agent directory.
$script:VaultEnv = @{
    GRAIN_TEST_VAULT_KEYRING  = 'memory'
    GRAIN_TEST_VAULT_AGENT_DIR = (Join-Path $script:WorkRoot 'vault-agents')
    GRAIN_TEST_VAULT_KDF      = 'low'
}
New-Item -ItemType Directory -Force -Path $script:VaultEnv['GRAIN_TEST_VAULT_AGENT_DIR'] | Out-Null
foreach ($key in $script:VaultEnv.Keys) { Set-Item -Path "Env:$key" -Value $script:VaultEnv[$key] }

# ---------------------------------------------------------------------------
# Sanitization + small helpers
# ---------------------------------------------------------------------------
$script:SanitizeValues = @(
    @{ Value = $script:GrainBin; Replacement = '<grain-bin>' },
    @{ Value = $script:RepoRoot; Replacement = '<repo>' },
    @{ Value = $script:WorkRoot; Replacement = '<path>' },
    @{ Value = $env:TEMP; Replacement = '<path>' },
    @{ Value = $env:USERPROFILE; Replacement = '<home>' },
    # Toolchain/system locations that can appear in cargo's build diagnostics;
    # sanitized so a stored log never pins this machine's install layout.
    @{ Value = (Join-Path $env:USERPROFILE '.rustup'); Replacement = '<home>\.rustup' },
    @{ Value = (Join-Path $env:USERPROFILE '.cargo'); Replacement = '<home>\.cargo' },
    @{ Value = 'C:\Program Files (x86)'; Replacement = '<program-files>' },
    @{ Value = 'C:\Program Files'; Replacement = '<program-files>' },
    @{ Value = 'C:\ProgramData'; Replacement = '<program-data>' },
    @{ Value = 'C:\Windows'; Replacement = '<windows>' }
) | Where-Object { $_.Value -and $_.Value.Length -gt 3 } | Sort-Object { $_.Value.Length } -Descending

function Protect-Text([string]$Text) {
    if ($null -eq $Text) { return '' }
    foreach ($pair in $script:SanitizeValues) {
        $Text = $Text.Replace($pair.Value.Replace('\', '\\'), $pair.Replacement)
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

# The CLI prints warnings (e.g. the plaintext reminder) on stderr; `Invoke-Grain`
# merges stderr into the captured output, so pick the JSON object line.
function ConvertFrom-JsonLine([string]$Text) {
    $lines = @($Text -split "`n" | Where-Object { $_.Trim().Length -gt 0 })
    for ($index = $lines.Count - 1; $index -ge 0; $index--) {
        $line = $lines[$index].Trim()
        if ($line.StartsWith('{')) { return $line | ConvertFrom-Json }
    }
    throw 'no JSON object found in command output'
}

function Get-FileSha256([string]$Path) {
    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Invoke-Grain {
    param([string]$DataDir, [string[]]$Arguments, [string]$StdinText)
    $saved = @{}
    foreach ($key in $script:VaultEnv.Keys) {
        $saved[$key] = [Environment]::GetEnvironmentVariable($key)
        Set-Item -Path "Env:$key" -Value $script:VaultEnv[$key]
    }
    try {
        if ($null -ne $StdinText) {
            $output = $StdinText | & $script:GrainBin --data-dir $DataDir @Arguments 2>&1 | Out-String
        } else {
            $output = & $script:GrainBin --data-dir $DataDir @Arguments 2>&1 | Out-String
        }
        $exit = $LASTEXITCODE
        return [pscustomobject]@{ ExitCode = $exit; Output = $output }
    } finally {
        foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key]) }
    }
}

# Retry only the documented startup/maintenance `E_BUSY` gate (bounded): the
# daemon may still hold its startup maintenance gate right after `daemon start`.
function Invoke-GrainRetryBusy {
    param([string]$DataDir, [string[]]$Arguments, [string]$StdinText = $null)
    $deadline = (Get-Date).AddSeconds(120)
    while ($true) {
        $result = Invoke-Grain $DataDir $Arguments $StdinText
        if ($result.ExitCode -eq 0 -or $result.Output -notmatch 'E_BUSY' -or (Get-Date) -gt $deadline) {
            return $result
        }
        Start-Sleep -Milliseconds 200
    }
}

# ---------------------------------------------------------------------------
# 0. Build the binary under test when a clean clone lacks it.
# ---------------------------------------------------------------------------
if (-not (Test-Path -LiteralPath $script:GrainBin)) {
    Write-Host "grain binary missing; running cargo build -p grain ..."
    $buildOutput = & cargo build -p grain 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { throw "cargo build -p grain failed: $buildOutput" }
}
# S-4 (verify): record the provenance of the binary under test so the run JSON is
# reproducible: the sha256 at collection start plus the toolchain/build command.
# The binary may be rebuilt by a later `cargo build` with different env/flags; the
# recorded pair (sha at start + sha at summary) makes that visible instead of
# claiming a single unexplained hash.
$script:GrainBinSha256AtStart = Get-FileSha256 $script:GrainBin
$script:CargoVersion = ((& cargo --version 2>&1) | Out-String).Trim()
$script:RustcVersion = ((& rustc --version 2>&1) | Out-String).Trim()

# ---------------------------------------------------------------------------
# 1. Quality gates (task 10.6)
# ---------------------------------------------------------------------------
if (-not $SkipGates) {
    foreach ($logName in @('fmt', 'clippy', 'tests')) {
        Remove-Item -LiteralPath (Join-Path $script:OutRoot "gates/$($script:Platform)-$logName.log") -Force -ErrorAction SilentlyContinue
    }
    $fmt = Invoke-CargoLogged "gates/$($script:Platform)-fmt.log" @('fmt', '--all', '--check')
    Add-GateRow 'cargo fmt --all --check' $fmt ''
    if ($fmt.ExitCode -ne 0) { Write-Warning 'cargo fmt --all --check failed' }

    $clippy = Invoke-CargoLogged "gates/$($script:Platform)-clippy.log" @('clippy', '--all-targets', '--', '-D', 'warnings')
    # Keep the standard entry's exit code for the summary: it is replaced by the
    # fallback result below, but the summary must not claim "standard exit 0".
    $clippyStandardExit = $clippy.ExitCode
    $clippyDetail = 'standard entry'
    if ($clippy.ExitCode -ne 0) {
        $driverCommand = Get-Command clippy-driver -ErrorAction SilentlyContinue | Select-Object -First 1
        $driver = if ($driverCommand) { $driverCommand.Source } else { $null }
        if (-not ($driver -and (Test-Path -LiteralPath $driver))) {
            throw "cargo clippy failed and clippy-driver is unavailable; see gates/$($script:Platform)-clippy.log"
        }
        $fallback = Invoke-CargoLogged "gates/$($script:Platform)-clippy.log" `
            @('check', '--workspace', '--all-targets') `
            @{ RUSTC_WORKSPACE_WRAPPER = $driver; RUSTFLAGS = '-D warnings' }
        $clippyDetail = "standard entry failed (exit $clippyStandardExit); documented equivalent " +
            "RUSTC_WORKSPACE_WRAPPER=clippy-driver RUSTFLAGS='-D warnings' cargo check --workspace --all-targets exit=$($fallback.ExitCode)"
        if ($fallback.ExitCode -ne 0) {
            throw "clippy equivalent failed: see gates/$($script:Platform)-clippy.log"
        }
        $clippy = $fallback
    }
    Add-GateRow 'clippy (-D warnings; equivalent if standard entry unavailable)' $clippy $clippyDetail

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
        "# p2-backup-restore gates ($($script:Platform))",
        "# 'cargo test --all-targets' was executed as the documented per-test-target serial sequence:",
        "#   grain-core lib / grain-server lib / grain-cli lib / cli_contract / vault_cli_e2e / e2e_acceptance",
        "# (parallel runs hit a pre-existing hang in this environment; see p2-backup-export/README.md).",
        "# Standard clippy entry on this REP: exit $clippyStandardExit recorded in clippy.log; gate detail: $clippyDetail",
        ''
    )
    foreach ($row in $script:GateRows) {
        $summaryLines += ("{0}`t{1}`texit={2}`t{3}" -f $row.name, $row.status, $row.exit, $row.detail)
    }
    if ($failedTargets.Count -gt 0) {
        $summaryLines += ''
        $summaryLines += ("FAILED: " + ($failedTargets -join ', '))
    }
    Write-EvidenceText "gates/$($script:Platform)-summary.txt" (($summaryLines -join "`n") + "`n")
    if ($failedTargets.Count -gt 0) { throw "test gates failed: $($failedTargets -join ', ')" }
}

# ---------------------------------------------------------------------------
# 2. Real-binary acceptance / E_BUSY / fault-injection e2e (tasks 9.2, 10.1–10.5)
# ---------------------------------------------------------------------------
$script:E2eCases = [System.Collections.Generic.List[object]]::new()
function Invoke-E2eCase([string]$Name, [string]$TestFilter) {
    $logRelative = "e2e/$Name-$($script:Platform).log"
    Remove-Item -LiteralPath (Join-Path $script:OutRoot $logRelative) -Force -ErrorAction SilentlyContinue
    $result = Invoke-CargoLogged $logRelative @(
        'test', '-p', 'grain', '--test', 'e2e_acceptance', '--', '--test-threads=1', '--nocapture', $TestFilter
    )
    $cases = @()
    foreach ($line in ($result.Output -split "`n")) {
        # `cargo test` prints the running test name before the captured stdout of
        # the test, so the marker may be preceded by `test <name> ... ` on the
        # same line; take the payload starting at the marker.
        $markerIndex = $line.IndexOf("E2E_CASE`t")
        if ($markerIndex -ge 0) {
            $payload = $line.Substring($markerIndex)
            $parts = $payload.Split("`t")
            if ($parts.Count -ge 4) {
                $case = [pscustomobject]@{
                    name   = $parts[1]
                    status = $parts[2]
                    ms     = [int]$parts[3]
                    detail = if ($parts.Count -ge 5) { $parts[4] } else { '' }
                }
                $cases += $case
                $script:E2eCases.Add($case)
            }
        }
    }
    $script:GateRows.Add([pscustomobject]@{
            name   = "e2e $Name"
            status = $(if ($result.ExitCode -eq 0 -and $cases.Count -gt 0) { 'pass' } else { 'fail' })
            exit   = $result.ExitCode
            detail = "cases=$($cases.Count) " + (($cases | ForEach-Object { "$($_.name)=$($_.status)" }) -join ' ')
        })
    if ($result.ExitCode -ne 0) { throw "e2e $Name failed: see $logRelative" }
    return $cases
}

$acceptanceMap = [ordered]@{}
if (-not $SkipE2e) {
    $acceptanceMap['8'] = @(Invoke-E2eCase 'acceptance8-ipc-merge' 'backup_import_acceptance8')
    $acceptanceMap['16'] = @(Invoke-E2eCase 'acceptance16-split-parts' 'backup_import_acceptance16')
    $acceptanceMap['25'] = @(Invoke-E2eCase 'acceptance25-disaster-recovery' 'backup_import_acceptance25')
    $acceptanceMap['17'] = @(
        (Invoke-E2eCase 'acceptance17-offline-curate-resume' 'backup_curate_two_phase'),
        (Invoke-E2eCase 'acceptance17-curate-between-phases' 'backup_curate_kill_9')
    )
    $acceptanceMap['e-busy'] = @(Invoke-E2eCase 'busy-surface' 'backup_import_busy_surface')
    $acceptanceMap['fault-injection'] = @(
        (Invoke-E2eCase 'kill9-replace-phase-matrix' 'backup_replace_kill_9_phase_matrix'),
        (Invoke-E2eCase 'kill9-merge-mid-import' 'backup_merge_kill_9')
    )
    $acceptanceMap['ipc-offline-lock'] = @(Invoke-E2eCase 'ipc-vs-offline-lock' 'backup_offline_requires_the_daemon_lock')
    # Verify round 1: C1 watcher-drift regressions on the daemon path (large
    # replace/merge/curate-resume) and the process-level CLI contract branches.
    $acceptanceMap['c1-watcher-drift'] = @(
        (Invoke-E2eCase 'daemon-replace-600-no-drift' 'backup_daemon_replace_600_notes_no_watcher_drift'),
        (Invoke-E2eCase 'daemon-merge-600-reads' 'backup_daemon_merge_600_reads_and_no_watcher_drift'),
        (Invoke-E2eCase 'daemon-curate-resume-100' 'backup_daemon_curate_resume_100_no_watcher_drift')
    )
    $acceptanceMap['cli-errors'] = @(Invoke-E2eCase 'cli-contract-branches' 'backup_import_cli_contract_branches')
    # Verify round 2 W-1: offline import converges a crashed restore site first,
    # so the following daemon start cannot silently roll it back.
    $acceptanceMap['offline-converge'] = @(Invoke-E2eCase 'offline-converges-crashed-site' 'backup_offline_converges_crashed_restore_site')
    # Verify round 3 W-2.1: recovery rollback restores the old vault; the same
    # running daemon must report/unlock it without a restart.
    $acceptanceMap['vault-rollback-session'] = @(Invoke-E2eCase 'vault-rollback-session' 'backup_vault_rollback_restores_vault_session')

    $mapped = [ordered]@{}
    foreach ($key in $acceptanceMap.Keys) {
        $cases = $acceptanceMap[$key]
        $mapped[$key] = [ordered]@{
            status = $(if (($cases | Where-Object { $_.status -ne 'pass' }).Count -eq 0) { 'pass' } else { 'fail' })
            cases  = @($cases)
        }
    }
    $evidence = [ordered]@{
        v           = 1
        platform    = $script:Platform
        generatedAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        informational = $false
        acceptance  = $mapped
        cases       = @($script:E2eCases)
    }
    Write-EvidenceText "e2e-acceptance-$($script:Platform).json" (($evidence | ConvertTo-Json -Depth 8) + "`n")
}

# ---------------------------------------------------------------------------
# 3. Cross-platform package interop (task 10.6)
# ---------------------------------------------------------------------------
# Scripted interop data directories get a unique loopback port so a stray or
# concurrently running daemon cannot steal the machine default port.
function Set-InteropPort([string]$Root) {
    New-Item -ItemType Directory -Force -Path (Join-Path $Root '.grain') | Out-Null
    $port = Get-Random -Minimum 20000 -Maximum 39999
    $settings = [ordered]@{ v = 1; values = [ordered]@{ 'daemon.port' = $port; 'daemon.startTimeoutSeconds' = 120 } }
    [System.IO.File]::WriteAllText(
        (Join-Path $Root '.grain/settings.json'),
        ($settings | ConvertTo-Json -Depth 4),
        [System.Text.UTF8Encoding]::new($false))
}

function Read-ZipManifest([string]$ZipPath) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $entry = $zip.Entries | Where-Object { $_.FullName -eq 'manifest.json' } | Select-Object -First 1
        if (-not $entry) { throw "package has no manifest.json: $ZipPath" }
        $reader = [System.IO.StreamReader]::new($entry.Open())
        try { return ($reader.ReadToEnd() | ConvertFrom-Json) } finally { $reader.Dispose() }
    } finally { $zip.Dispose() }
}

$script:InteropStatus = 'skipped'
if (-not $SkipInterop) {
    $password = 'Correct-Horse-Battery-Staple-9!'
    $secretTitle = 'Interop Secret'
    $secretValue = 'interop-s3cret-value-f8a1'
    $notePath = 'notes/grain/interop.md'
    $noteBytes = "---`ntitle: Interop Note`nproject: grain`nkeywords: [interop]`ncreated: 2026-12-01`nupdated: 2026-12-01`n---`n`ninterop body markerinteropx`n"
    $exportZip = Join-Path $script:InteropDir "$($script:Platform)-export.zip"
    if (Test-Path -LiteralPath $exportZip) {
        # The export half is already recorded (e.g. a later run that only
        # completes the import half after the counterpart platform exported its
        # package). Reuse it so the recorded sha256 stays consistent.
        Write-Host "reusing existing interop export: $exportZip"
    } else {
    $exportRoot = Join-Path $script:WorkRoot "interop-export-$($script:Platform)"
    $noteDir = Join-Path $exportRoot 'notes/grain'
    New-Item -ItemType Directory -Force -Path $noteDir | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $exportRoot $notePath), $noteBytes, [System.Text.UTF8Encoding]::new($false))
    Set-InteropPort $exportRoot
    $start = Invoke-Grain $exportRoot @('daemon', 'start')
    if ($start.ExitCode -ne 0) { throw "interop daemon start failed: $($start.Output)" }
    $rebuild = Invoke-GrainRetryBusy $exportRoot @('index', 'rebuild', '--accept-external')
    if ($rebuild.ExitCode -ne 0) { throw "interop index rebuild failed: $($rebuild.Output)" }
    $init = Invoke-GrainRetryBusy $exportRoot @('vault', 'init', '--password-stdin') $password
    if ($init.ExitCode -ne 0) { throw "interop vault init failed: $($init.Output)" }
    $unlock = Invoke-GrainRetryBusy $exportRoot @('vault', 'unlock', '--password-stdin') $password
    if ($unlock.ExitCode -ne 0) { throw "interop vault unlock failed: $($unlock.Output)" }
    $payload = "{`"v`":1,`"fields`":[{`"key`":`"username`",`"value`":`"alice`"},{`"key`":`"password`",`"value`":`"$secretValue`"}]}"
    $set = Invoke-GrainRetryBusy $exportRoot @('secret', 'set', $secretTitle, '--fields-stdin') $payload
    if ($set.ExitCode -ne 0) { throw "interop secret set failed: $($set.Output)" }
    $exportZip = Join-Path $script:InteropDir "$($script:Platform)-export.zip"
    Remove-Item -LiteralPath $exportZip -Force -ErrorAction SilentlyContinue
    $export = Invoke-GrainRetryBusy $exportRoot @('backup', 'export', '--out', $exportZip)
    if ($export.ExitCode -ne 0) { throw "interop export failed: $($export.Output)" }
    $null = Invoke-Grain $exportRoot @('daemon', 'stop')

    $manifest = Read-ZipManifest $exportZip
    $manifestFiles = @()
    foreach ($file in $manifest.files) {
        if ($file.path -eq $notePath -or $file.path -like 'secrets/*.md') {
            $manifestFiles += [ordered]@{ path = $file.path; sha256 = $file.sha256; bytes = $file.bytes }
        }
    }
    $exportEvidence = [ordered]@{
        v              = 1
        platform       = $script:Platform
        generatedAt    = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        package        = "$($script:Platform)-export.zip"
        packageSha256  = (Get-FileSha256 $exportZip)
        manifest       = [ordered]@{
            backupId = $manifest.backupId
            createdAt = $manifest.createdAt
            counts   = $manifest.counts
            files    = $manifestFiles
        }
        notePath       = $notePath
        noteBodyMarker = 'markerinteropx'
        secretTitle    = $secretTitle
    }
    Write-EvidenceText "interop/$($script:Platform)-export.json" (($exportEvidence | ConvertTo-Json -Depth 8) + "`n")
    }

    $counterpartZip = Join-Path $script:InteropDir "$($script:Counterpart)-export.zip"
    if (Test-Path -LiteralPath $counterpartZip) {
        $importRoot = Join-Path $script:WorkRoot "interop-import-$($script:Platform)"
        New-Item -ItemType Directory -Force -Path $importRoot | Out-Null
        Set-InteropPort $importRoot
        $localCopy = Join-Path $script:WorkRoot "$($script:Counterpart)-export.zip"
        Copy-Item -LiteralPath $counterpartZip -Destination $localCopy -Force
        $import = Invoke-GrainRetryBusy $importRoot @('backup', 'import', '--from', $localCopy)
        if ($import.ExitCode -ne 0) { throw "interop import failed: $($import.Output)" }
        $note = Invoke-GrainRetryBusy $importRoot @('notes', 'get', $notePath, '--json')
        if ($note.ExitCode -ne 0) { throw "interop notes get failed: $($note.Output)" }
        $noteJson = ConvertFrom-JsonLine $note.Output
        if (-not $noteJson.body.Contains('markerinteropx')) { throw 'interop imported note body mismatch' }
        $unlock = Invoke-GrainRetryBusy $importRoot @('vault', 'unlock', '--password-stdin') $password
        if ($unlock.ExitCode -ne 0) { throw "interop import unlock failed: $($unlock.Output)" }
        $secret = Invoke-GrainRetryBusy $importRoot @('secret', 'get', $secretTitle, '--json')
        if ($secret.ExitCode -ne 0) { throw "interop secret get failed: $($secret.Output)" }
        $secretJson = ConvertFrom-JsonLine $secret.Output
        if ($secretJson.entry.fields[1].value -ne $secretValue) { throw 'interop imported secret payload mismatch' }
        $importedSecretHashes = @()
        $secretsDir = Join-Path $importRoot 'secrets'
        foreach ($file in (Get-ChildItem -LiteralPath $secretsDir -Filter '*.md' -File -ErrorAction SilentlyContinue)) {
            $relative = 'secrets/' + $file.Name
            $importedSecretHashes += [ordered]@{ path = $relative; sha256 = (Get-FileSha256 $file.FullName) }
        }
        $null = Invoke-Grain $importRoot @('daemon', 'stop')
        $importEvidence = [ordered]@{
            v                 = 1
            platform          = $script:Platform
            generatedAt       = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
            counterpart       = "$($script:Counterpart)-export.zip"
            counterpartSha256 = (Get-FileSha256 $localCopy)
            result            = 'pass'
            importedNoteBody  = $noteJson.body
            secretVerified    = $true
            importedSecretFiles = $importedSecretHashes
        }
        Write-EvidenceText "interop/$($script:Platform)-import.json" (($importEvidence | ConvertTo-Json -Depth 8) + "`n")
        $script:InteropStatus = 'pass'
    } else {
        $pending = [ordered]@{
            v           = 1
            platform    = $script:Platform
            generatedAt = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
            result      = 'pending-counterpart'
            expected    = "$($script:Counterpart)-export.zip"
            note        = 'run collect-evidence on the other platform with the shared -InteropDir, then re-run this script to complete the interop import half'
        }
        Write-EvidenceText "interop/$($script:Platform)-import.json" (($pending | ConvertTo-Json -Depth 8) + "`n")
        $script:InteropStatus = 'pending-counterpart'
    }
}

# ---------------------------------------------------------------------------
# 4. Informational 50k merge/replace observation (task 10.7)
# ---------------------------------------------------------------------------
$script:ScaleStatus = 'skipped'
if (-not $SkipScale) {
    $logRelative = "scale-50k-$($script:Platform).log"
    Remove-Item -LiteralPath (Join-Path $script:OutRoot $logRelative) -Force -ErrorAction SilentlyContinue
    $result = Invoke-CargoLogged $logRelative @(
        'test', '-p', 'grain', '--test', 'e2e_acceptance', '--', '--ignored', '--nocapture', 'scale_50k_restore_observation'
    )
    $line = ($result.Output -split "`n" | Where-Object { $_ -like 'SCALE50K_RESTORE *' } | Select-Object -First 1)
    if ($result.ExitCode -ne 0 -or -not $line) {
        throw "50k observation failed: see $logRelative"
    }
    $scaleJson = $line.Substring('SCALE50K_RESTORE '.Length)
    Write-EvidenceText "scale-50k-$($script:Platform).json" ($scaleJson + "`n")
    $script:ScaleStatus = 'recorded'
}

# ---------------------------------------------------------------------------
# 5. Machine-readable run summary + console summary
# ---------------------------------------------------------------------------
$summary = [ordered]@{
    v              = 1
    change         = 'p2-backup-restore'
    platform       = $script:Platform
    generatedAt    = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    grainBinSha256 = (Get-FileSha256 $script:GrainBin)
    # S-4 provenance (see README): start-of-run hash + toolchain/build command.
    grainBinSha256AtStart = $script:GrainBinSha256AtStart
    grainBuildCommand     = 'cargo build -p grain'
    cargoVersion          = $script:CargoVersion
    rustcVersion          = $script:RustcVersion
    grainBinProjectPath   = '<repo>/target/debug/grain.exe'
    gates          = @($script:GateRows)
    interop        = $script:InteropStatus
    scale          = $script:ScaleStatus
}
$runPath = Join-Path $script:OutRoot "run-$($script:Platform).json"
# A later run that only redoes the interop half (-SkipGates -SkipE2e -SkipScale)
# keeps the gate and scale rows of the run that produced them instead of dropping
# real evidence.
$previousRun = $null
if (Test-Path -LiteralPath $runPath) {
    try { $previousRun = [System.IO.File]::ReadAllText($runPath) | ConvertFrom-Json } catch { $previousRun = $null }
}
if ($script:GateRows.Count -eq 0 -and $null -ne $previousRun -and $null -ne $previousRun.gates) {
    $summary.gates = @($previousRun.gates)
}
if ($script:ScaleStatus -eq 'skipped' -and $null -ne $previousRun -and $previousRun.scale) {
    $summary.scale = $previousRun.scale
}
# W-2.2 (verify): a skip-mode rerun (interop only) must not overwrite the
# provenance of the full run: no build/tests happened, so keep the previous
# start hash/toolchain rows next to the current binary hash.
if ($script:GateRows.Count -eq 0 -and $null -ne $previousRun -and $previousRun.grainBinSha256AtStart) {
    foreach ($field in @('grainBinSha256AtStart', 'grainBuildCommand', 'cargoVersion', 'rustcVersion', 'grainBinProjectPath')) {
        if ($null -ne $previousRun.$field) { $summary[$field] = $previousRun.$field }
    }
}
Write-EvidenceText "run-$($script:Platform).json" (($summary | ConvertTo-Json -Depth 8) + "`n")

Write-Host ''
Write-Host "p2-backup-restore evidence ($($script:Platform)) written to $($script:OutRoot)"
foreach ($row in $script:GateRows) {
    Write-Host ("  {0,-52} {1,-5} {2}" -f $row.name, $row.status, $row.detail)
}
Write-Host ("  interop: {0}; scale-50k: {1}" -f $script:InteropStatus, $script:ScaleStatus)

if (-not $KeepWorkRoot) {
    Remove-Item -LiteralPath $script:WorkRoot -Recurse -Force -ErrorAction SilentlyContinue
}
