# Audit core (`p1-audit-core`) evidence collector for Windows 11 x64.
#
# Runs the documented gates plus the acceptance-22 audit e2e cases against the
# real `grain` binary, and writes `evidence.json` + raw logs under
# `preflight/results/p1-audit-core/windows/`. Generated files must not be edited
# by hand: rerun this script instead.
#
# Usage:
#   pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1
#   pwsh -NoProfile -File preflight/audit/run-windows-evidence.ps1 -SkipFullE2E
#
# Notes:
# - In this sandbox spawned test processes cannot write `%TEMP%`; the script
#   points TEMP/TMP at a workspace directory (harmless on a normal dev host).
# - `cargo clippy` in this sandbox would pick the MSVC rustc and corrupt the
#   shared target dir; the script uses the installed GNU toolchain with an
#   isolated `CARGO_TARGET_DIR` (the repo's pinned toolchain is 1.100.1).
param(
    [string]$OutDir = "preflight/results/p1-audit-core/windows",
    [switch]$SkipFullE2E
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
# Run every cargo command inside the repository root this script belongs to
# (important when the evidence collector is invoked from another checkout /
# snapshot directory).
Set-Location -LiteralPath $RepoRoot
$OutDirAbs = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $RepoRoot $OutDir }
$RawDir = Join-Path $OutDirAbs "raw"
New-Item -ItemType Directory -Force -Path $RawDir | Out-Null

$WorkspaceTemp = Join-Path $RepoRoot ".buildtmp\test-temp"
New-Item -ItemType Directory -Force -Path $WorkspaceTemp | Out-Null
$env:TEMP = $WorkspaceTemp
$env:TMP = $WorkspaceTemp

function Invoke-Logged {
    param(
        [string]$Name,
        [string]$LogFile,
        [string]$Exe,
        [string[]]$Arguments
    )
    $started = Get-Date
    & $Exe @Arguments *> $LogFile
    $exitCode = $LASTEXITCODE
    $durationMs = [math]::Round(((Get-Date) - $started).TotalMilliseconds, 1)
    [pscustomobject]@{
        name       = $Name
        command    = ("{0} {1}" -f $Exe, ($Arguments -join ' '))
        exitCode   = $exitCode
        durationMs = $durationMs
        log        = [System.IO.Path]::GetRelativePath($RepoRoot, $LogFile).Replace('\', '/')
    }
}

function Get-TestTotals {
    param([string]$LogFile)
    $text = Get-Content -Raw -LiteralPath $LogFile
    $passed = 0
    $failed = 0
    $suites = 0
    foreach ($match in [regex]::Matches($text, 'test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed')) {
        $suites += 1
        $passed += [int]$match.Groups[1].Value
        $failed += [int]$match.Groups[2].Value
    }
    [pscustomobject]@{ suites = $suites; passed = $passed; failed = $failed }
}

function Get-E2ECases {
    param([string]$LogFile)
    $cases = @()
    foreach ($line in Get-Content -LiteralPath $LogFile) {
        $match = [regex]::Match($line, 'E2E_CASE\t([^\t]+)\t(pass|fail)\t(\d+)\t(.*)$')
        if (-not $match.Success) { continue }
        $cases += [pscustomobject]@{
            name   = $match.Groups[1].Value
            status = $match.Groups[2].Value
            ms     = [int]$match.Groups[3].Value
            detail = $match.Groups[4].Value
        }
    }
    , $cases
}

Write-Host "[audit-evidence] repo=$RepoRoot"
Write-Host "[audit-evidence] out=$OutDirAbs"

# --- source provenance (the exact working-tree files this evidence covers) --
$sourceFiles = @(
    "crates/grain-core/src/audit/mod.rs",
    "crates/grain-core/src/audit/format.rs",
    "crates/grain-core/src/audit/segments.rs",
    "crates/grain-core/src/audit/chain.rs",
    "crates/grain-core/src/audit/rotator.rs",
    "crates/grain-core/src/audit/log.rs",
    "crates/grain-core/src/audit/tests.rs",
    "crates/grain-core/src/engine/audit.rs",
    "crates/grain-core/src/engine/mod.rs",
    "crates/grain-core/src/protocol.rs",
    "crates/grain-core/src/doctor.rs",
    "crates/grain-core/src/manual.rs",
    "crates/grain-server/src/daemon.rs",
    "crates/grain-server/src/ipc.rs",
    "crates/grain-cli/src/lib.rs",
    "crates/grain-cli/src/human.rs",
    "crates/grain-cli/src/commands/mod.rs",
    "crates/grain-cli/src/commands/audit.rs",
    "crates/grain/tests/e2e_acceptance.rs"
)
$sourceHashes = [ordered]@{}
foreach ($relative in $sourceFiles) {
    $absolute = Join-Path $RepoRoot $relative
    if (Test-Path -LiteralPath $absolute) {
        $sourceHashes[$relative] = (Get-FileHash -Algorithm SHA256 -LiteralPath $absolute).Hash.ToLowerInvariant()
    } else {
        $sourceHashes[$relative] = "missing"
    }
}
# --- host profile (REP) -----------------------------------------------------
$hostProfilePath = Join-Path $RawDir "host-profile.json"
$hostProfileLog = Join-Path $RawDir "host-profile.log"
$collector = Join-Path $RepoRoot "preflight\p0-bench\collect-host-profile.ps1"
if (Test-Path -LiteralPath $collector) {
    & pwsh -NoProfile -File $collector -OutFile $hostProfilePath -Json *> $hostProfileLog
    if ($LASTEXITCODE -ne 0) { throw "host profile collector failed (exit $LASTEXITCODE)" }
} else {
    throw "missing host profile collector: $collector"
}
$hostProfile = Get-Content -Raw -LiteralPath $hostProfilePath | ConvertFrom-Json

# --- git + binary identity --------------------------------------------------
$gitHead = (& git -C $RepoRoot rev-parse HEAD).Trim()
$gitStatus = @(& git -C $RepoRoot status --porcelain)
$gitDirty = $gitStatus.Count -gt 0
$gitStatus | Set-Content -Encoding UTF8 (Join-Path $RawDir "git-status.txt")

# --- gates ------------------------------------------------------------------
$gates = @()
$gates += Invoke-Logged "fmt" (Join-Path $RawDir "cargo-fmt.log") "cargo" @("fmt", "--all", "--check")
$gates += Invoke-Logged "vault_cli_e2e" (Join-Path $RawDir "vault-cli-e2e.log") "cargo" @("test", "-p", "grain", "--test", "vault_cli_e2e")
$gates += Invoke-Logged "workspace_lib" (Join-Path $RawDir "workspace-lib.log") "cargo" @("test", "--workspace", "--lib")
$gates += Invoke-Logged "audit_unit" (Join-Path $RawDir "audit-unit.log") "cargo" @("test", "-p", "grain-core", "--lib", "audit::")
$gates += Invoke-Logged "audit_e2e" (Join-Path $RawDir "audit-e2e.log") "cargo" @("test", "-p", "grain", "--test", "e2e_acceptance", "audit_", "--", "--test-threads=1", "--nocapture")

$gnuBin = "C:\Program Files\Rust stable GNU 1.100\bin"
$gnuClippy = Join-Path $gnuBin "cargo-clippy.exe"
if (Test-Path -LiteralPath $gnuClippy) {
    $env:RUSTC = Join-Path $gnuBin "rustc.exe"
    $env:CARGO_TARGET_DIR = Join-Path $RepoRoot ".buildtmp\target-clippy-workspace"
    $gates += Invoke-Logged "clippy" (Join-Path $RawDir "clippy.log") $gnuClippy @("clippy", "--workspace", "--all-targets", "--", "-D", "warnings")
    Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
    Remove-Item Env:RUSTC -ErrorAction SilentlyContinue
} else {
    $gates += Invoke-Logged "clippy" (Join-Path $RawDir "clippy.log") "cargo" @("clippy", "--workspace", "--all-targets", "--", "-D", "warnings")
}

if ($SkipFullE2E) {
    $gates += [pscustomobject]@{
        name       = "full_e2e"
        command    = "cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture"
        exitCode   = 0
        durationMs = 0
        log        = "skipped (-SkipFullE2E; evidence incomplete)"
    }
} else {
    $gates += Invoke-Logged "full_e2e" (Join-Path $RawDir "e2e-full.log") "cargo" @("test", "-p", "grain", "--test", "e2e_acceptance", "--", "--test-threads=1", "--nocapture")
}

$gateResults = @{}
foreach ($gate in $gates) { $gateResults[$gate.name] = $gate }

$binaryPath = Join-Path $RepoRoot "target\debug\grain.exe"
$binarySha256 = if (Test-Path -LiteralPath $binaryPath) { (Get-FileHash -Algorithm SHA256 -LiteralPath $binaryPath).Hash.ToLowerInvariant() } else { "missing" }

# --- parse audit evidence ---------------------------------------------------
$auditUnit = Get-TestTotals (Join-Path $RawDir "audit-unit.log")
$workspaceLib = Get-TestTotals (Join-Path $RawDir "workspace-lib.log")
$vaultCli = Get-TestTotals (Join-Path $RawDir "vault-cli-e2e.log")
$auditE2ECases = Get-E2ECases (Join-Path $RawDir "audit-e2e.log")
if (-not $SkipFullE2E) {
    $fullCases = Get-E2ECases (Join-Path $RawDir "e2e-full.log")
} else {
    $fullCases = @()
}

$p95Ms = $null
$p95Samples = $null
$auditText = Get-Content -Raw -LiteralPath (Join-Path $RawDir "audit-e2e.log")
$p95Match = [regex]::Match($auditText, 'samples=(\d+) p95Ms=([0-9.]+)')
if ($p95Match.Success) {
    $p95Samples = [int]$p95Match.Groups[1].Value
    $p95Ms = [double]$p95Match.Groups[2].Value
}

$requiredAuditCases = @(
    "audit_startup_repair",
    "audit_rotation_crash",
    "audit_hard_kill",
    "audit_missing_current",
    "audit_fail_closed",
    "audit_append_p95"
)
$caseNames = @($auditE2ECases | ForEach-Object { $_.name })
$missingCases = @($requiredAuditCases | Where-Object { $caseNames -notcontains $_ })
$failedAuditCases = @($auditE2ECases | Where-Object { $_.status -ne "pass" })
$failedFullCases = @($fullCases | Where-Object { $_.status -ne "pass" })
$failedGates = @($gates | Where-Object { $_.exitCode -ne 0 })

$acceptance22 = [ordered]@{
    half_line_repair_and_audit_repair = [ordered]@{
        status = if ($caseNames -contains "audit_startup_repair" -and ($failedAuditCases | Where-Object { $_.name -eq "audit_startup_repair" }).Count -eq 0) { "pass" } else { "fail" }
        evidence = "e2eCases[name=audit_startup_repair]"
    }
    rotation_crash_keeps_fsynced_rows = [ordered]@{
        status = if ($caseNames -contains "audit_rotation_crash" -and ($failedAuditCases | Where-Object { $_.name -eq "audit_rotation_crash" }).Count -eq 0) { "pass" } else { "fail" }
        stepsObserved = @($auditE2ECases | Where-Object { $_.name -eq "audit_rotation_crash" }).Count
        method = "debug-only rotation-boundary abort in a child process (no unwinding/Drop = kill -9 crash semantics)"
        evidence = "e2eCases[name=audit_rotation_crash]"
    }
    real_hard_kill_recoverable = [ordered]@{
        status = if ($caseNames -contains "audit_hard_kill" -and ($failedAuditCases | Where-Object { $_.name -eq "audit_hard_kill" }).Count -eq 0) { "pass" } else { "fail" }
        evidence = "e2eCases[name=audit_hard_kill]"
    }
    missing_current_carries_chain = [ordered]@{
        status = if ($caseNames -contains "audit_missing_current" -and ($failedAuditCases | Where-Object { $_.name -eq "audit_missing_current" }).Count -eq 0) { "pass" } else { "fail" }
        evidence = "e2eCases[name=audit_missing_current]"
    }
    audit_unwritable_fail_closed = [ordered]@{
        status = if ($caseNames -contains "audit_fail_closed" -and ($failedAuditCases | Where-Object { $_.name -eq "audit_fail_closed" }).Count -eq 0) { "pass" } else { "fail" }
        evidence = "e2eCases[name=audit_fail_closed]"
    }
    linux_directory_fsync_injection = [ordered]@{
        status = "not_applicable_on_windows"
        evidence = "Linux-only tests audit::tests::linux_*; run preflight/audit/run-linux-evidence.py"
    }
    audit_append_p95_informational = [ordered]@{
        status = if ($null -ne $p95Ms) { "measured" } else { "missing" }
        samples = $p95Samples
        p95Ms = $p95Ms
        method = "Engine::append_read_audit in-process, 40 samples, p95; excludes caller decryption; informational only (not a §9.1 budget)"
        evidence = "e2eCases[name=audit_append_p95]"
    }
}

$allPassed = (
    -not $SkipFullE2E -and
    $failedGates.Count -eq 0 -and
    $failedAuditCases.Count -eq 0 -and
    $missingCases.Count -eq 0 -and
    $auditUnit.failed -eq 0 -and
    $null -ne $p95Ms -and
    $fullCases.Count -gt 0 -and
    $failedFullCases.Count -eq 0
)

$evidence = [ordered]@{
    schemaVersion   = 1
    change          = "p1-audit-core"
    kind            = "windows-evidence"
    platform        = "windows"
    repId           = $hostProfile.repId
    generatedAt     = (Get-Date).ToString("o")
    git             = [ordered]@{ head = $gitHead; dirty = $gitDirty; statusEntries = $gitStatus.Count }
    binary          = [ordered]@{ path = "target/debug/grain.exe"; sha256 = $binarySha256 }
    sourceFiles     = $sourceHashes
    environmentNote = "spawned test processes cannot write %TEMP% in this sandbox; TEMP/TMP were mapped to .buildtmp/test-temp (normal dev hosts do not need this)"
    clippyNote      = "clippy used the installed GNU toolchain (C:\Program Files\Rust stable GNU 1.100) with an isolated CARGO_TARGET_DIR to avoid the sandbox MSVC/GNU shared-target mismatch"
    gates           = @($gates)
    tests           = [ordered]@{
        workspaceLib = $workspaceLib
        auditUnit    = $auditUnit
        vaultCliE2E  = $vaultCli
    }
    e2eCases        = @($auditE2ECases)
    fullE2ECases    = @($fullCases)
    auditP95        = [ordered]@{
        samples       = $p95Samples
        p95Ms         = $p95Ms
        method        = "Engine::append_read_audit in-process (40 samples, p95); excludes caller decryption"
        informational = $true
        notA9_1Budget = $true
        repId         = $hostProfile.repId
        binarySha256  = $binarySha256
    }
    linuxDirFsyncInjection = [ordered]@{
        status   = "not_applicable_on_windows"
        runEntry = "python3 preflight/audit/run-linux-evidence.py (Linux/ext4)"
    }
    acceptance22    = $acceptance22
    allPassed       = $allPassed
}
$evidencePath = Join-Path $OutDirAbs "evidence.json"
$evidence | ConvertTo-Json -Depth 12 | Set-Content -Encoding UTF8 -LiteralPath $evidencePath

Write-Host "[audit-evidence] gates:"
foreach ($gate in $gates) {
    Write-Host ("  - {0,-14} exit={1} {2:0}ms log={3}" -f $gate.name, $gate.exitCode, $gate.durationMs, $gate.log)
}
Write-Host ("[audit-evidence] audit unit: passed={0} failed={1}" -f $auditUnit.passed, $auditUnit.failed)
Write-Host ("[audit-evidence] audit e2e cases={0} failed={1} missingRequired={2}" -f $auditE2ECases.Count, $failedAuditCases.Count, ($missingCases -join ","))
if (-not $SkipFullE2E) {
    Write-Host ("[audit-evidence] full e2e cases={0} failed={1}" -f $fullCases.Count, $failedFullCases.Count)
}
Write-Host ("[audit-evidence] append p95: samples={0} p95Ms={1}" -f $p95Samples, $p95Ms)
Write-Host ("[audit-evidence] allPassed={0}" -f $allPassed)
Write-Host "[audit-evidence] evidence=$evidencePath"

if (-not $allPassed) { exit 1 }
