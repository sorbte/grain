# Windows local gate evidence for the `p1-secrets-agent` change.
#
# Produces machine-readable evidence from REAL local runs:
#   preflight/results/p1-secrets-agent/windows/gates.json
#   preflight/results/p1-secrets-agent/windows/e2e-<case>.log
#
# Every step records the exact command and its real exit code; nothing is
# hand-edited. The debug-only vault hooks (in-memory keyring / temp agent dir /
# low KDF) are set per test case inside the e2e harness itself.
#
# Usage:
#   pwsh -File preflight/results/p1-secrets-agent/run-windows-gates.ps1
param(
    [string]$OutDir = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..\..")).Path
if (-not $OutDir) {
    $OutDir = Join-Path $RepoRoot "preflight\results\p1-secrets-agent\windows"
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$env:TEMP = Join-Path $RepoRoot ".buildtmp\test-temp"
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null
# clippy in this repo is only warning-free on the GNU host toolchain.
$env:RUSTUP_TOOLCHAIN = "1.100.1-x86_64-pc-windows-gnu"

$startedAt = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
$steps = @()

function Invoke-Gate {
    param(
        [string]$Id,
        [string]$Command,
        [scriptblock]$Body,
        [string]$LogName
    )
    $stepStarted = Get-Date
    $logPath = Join-Path $OutDir $LogName
    $output = & $Body 2>&1 | ForEach-Object { "$_" }
    $exit = $LASTEXITCODE
    $output | Out-File -FilePath $logPath -Encoding utf8
    $summaryLines = $output | Select-String -Pattern 'test result:|Finished|Change .* is valid|error|warning:' |
        ForEach-Object { $_.Line.Trim() } | Select-Object -Last 6
    $script:steps += [ordered]@{
        id = $Id
        command = $Command
        exitCode = $exit
        seconds = [math]::Round(((Get-Date) - $stepStarted).TotalSeconds, 1)
        log = "preflight/results/p1-secrets-agent/windows/$LogName"
        summary = @($summaryLines)
    }
    Write-Host ("[{0}] exit={1}" -f $Id, $exit)
    return $exit
}

$rustc = (& rustc --version 2>&1 | Select-Object -First 1)
$cargo = (& cargo --version 2>&1 | Select-Object -First 1)

Invoke-Gate -Id "fmt" -Command "cargo fmt --all --check" -LogName "fmt.log" -Body {
    cargo fmt --all --check
} | Out-Null

Invoke-Gate -Id "clippy" -Command "cargo clippy --workspace --all-targets -- -D warnings" -LogName "clippy.log" -Body {
    cargo clippy --workspace --all-targets -- -D warnings
} | Out-Null

Invoke-Gate -Id "test-core-cli" -Command "cargo test -p grain-core -p grain-cli" -LogName "test-core-cli.log" -Body {
    cargo test -p grain-core -p grain-cli
} | Out-Null

Invoke-Gate -Id "test-server-serial" -Command "cargo test -p grain-server --lib -- --test-threads=1" -LogName "test-server.log" -Body {
    cargo test -p grain-server --lib -- --test-threads=1
} | Out-Null

# Real-daemon secrets e2e acceptance (each case starts its own temporary
# daemon/vault; run serially because daemons/ports are machine-wide resources).
$e2eCases = @(
    "mcp_http_secret_agent_gate",
    "stdio_secret_authorization",
    "cli_secret_flow",
    "acceptance7_secrets_chain",
    "audit_fail_closed_secrets"
)
$e2eResults = @()
foreach ($case in $e2eCases) {
    $logPath = Join-Path $OutDir "e2e-$case.log"
    $output = & cargo test -p grain --test e2e_acceptance -- --test-threads=1 --nocapture $case 2>&1 | ForEach-Object { "$_" }
    $exit = $LASTEXITCODE
    $output | Out-File -FilePath $logPath -Encoding utf8
    $line = $output | Select-String -Pattern 'E2E_CASE' | Select-Object -First 1
    $fields = if ($line) { $line.Line -split "`t" } else { @() }
    $e2eResults += [ordered]@{
        name = $case
        exitCode = $exit
        status = if ($fields.Count -ge 3) { $fields[2] } else { "missing-line" }
        ms = if ($fields.Count -ge 4) { [int]$fields[3] } else { $null }
        detail = if ($fields.Count -ge 5) { $fields[4] } else { "" }
        log = "preflight/results/p1-secrets-agent/windows/e2e-$case.log"
    }
    Write-Host ("[e2e:{0}] exit={1}" -f $case, $exit)
}

Invoke-Gate -Id "openspec-validate" -Command "openspec validate p1-secrets-agent --strict" -LogName "openspec-validate.log" -Body {
    openspec validate p1-secrets-agent --strict
} | Out-Null

$failed = @($steps | Where-Object { $_.exitCode -ne 0 })
$e2eFailed = @($e2eResults | Where-Object { $_.exitCode -ne 0 -or $_.status -ne "pass" })
$evidence = [ordered]@{
    change = "p1-secrets-agent"
    generatedAt = $startedAt
    platform = [ordered]@{
        os = "Windows 11 x64"
        hostname = $env:COMPUTERNAME
        rustc = $rustc
        cargo = $cargo
        toolchain = $env:RUSTUP_TOOLCHAIN
    }
    gates = $steps
    e2e = [ordered]@{
        passed = @($e2eResults | Where-Object { $_.status -eq "pass" }).Count
        total = $e2eResults.Count
        cases = $e2eResults
    }
    result = if ($failed.Count -eq 0 -and $e2eFailed.Count -eq 0) { "pass" } else { "fail" }
}
$evidence | ConvertTo-Json -Depth 8 | Out-File -FilePath (Join-Path $OutDir "gates.json") -Encoding utf8
Write-Host ("RESULT windows gates: {0} ({1}/{2} e2e pass)" -f $evidence.result, $evidence.e2e.passed, $evidence.e2e.total)
if ($evidence.result -ne "pass") { exit 1 }
