#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Measures the release binary size impact of the backup-export change (S3).

.DESCRIPTION
    Builds the release `grain` binary twice on the same machine/profile:
      1. baseline = the committed HEAD tree (`git archive HEAD`, i.e. the tree
         before this change was applied) in an isolated work tree;
      2. current  = this working tree (backup export + IPC/CLI tests).
    Both are built with the workspace `[profile.release]` (thin LTO,
    codegen-units=1, strip=symbols) and the measured artifact is the single
    `grain(.exe)` binary. The JSON evidence records byte sizes, sha256, delta and
    percentage, plus the exact commands and the measurement caveats.

    This is an informational dependency/volume check (`AGENTS.md` §5); it is not
    a performance budget.

.PARAMETER OutDir
    Evidence output directory (defaults to `preflight/results/p2-backup-export`).

.PARAMETER WorkRoot
    Build/work directory (defaults to `.buildtmp/p2be-release-size`); it is
    removed at the end unless `-KeepWorkRoot` is given.

.EXAMPLE
    pwsh -File preflight/p2-backup-export/measure-release-size.ps1
#>
[CmdletBinding()]
param(
    [string]$OutDir = 'preflight/results/p2-backup-export',
    [string]$WorkRoot = '.buildtmp/p2be-release-size',
    [switch]$KeepWorkRoot
)

$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
if (-not [System.IO.Path]::IsPathRooted($OutDir)) { $OutDir = Join-Path $script:RepoRoot $OutDir }
$script:OutRoot = [System.IO.Path]::GetFullPath($OutDir)
$script:Work = [System.IO.Path]::GetFullPath((Join-Path $script:RepoRoot $WorkRoot))
New-Item -ItemType Directory -Force -Path $script:OutRoot | Out-Null
Remove-Item -LiteralPath $script:Work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $script:Work | Out-Null
# The system TEMP is not writable for native build scripts on this REP; keep all
# compiler temporary files inside the private work root.
$script:BuildTemp = Join-Path $script:Work 'tmp'
New-Item -ItemType Directory -Force -Path $script:BuildTemp | Out-Null
$script:SavedTemp = $env:TEMP
$script:SavedTmp = $env:TMP
$env:TEMP = $script:BuildTemp
$env:TMP = $script:BuildTemp

$exeName = 'grain.exe'
$profile = 'release'

function Protect-Text([string]$Text) {
    if ($null -eq $Text) { return '' }
    foreach ($pair in @(
            @{ Value = $script:RepoRoot; Replacement = '<repo>' },
            @{ Value = $script:Work; Replacement = '<path>' },
            @{ Value = $env:USERPROFILE; Replacement = '<home>' },
            @{ Value = $env:USERNAME; Replacement = '<user>' }
        ) | Where-Object { $_.Value -and $_.Value.Length -gt 3 } | Sort-Object { $_.Value.Length } -Descending) {
        $Text = $Text.Replace($pair.Value.Replace('\', '\\'), $pair.Replacement)
        $Text = $Text.Replace($pair.Value.Replace('\', '/'), $pair.Replacement)
        $Text = $Text.Replace($pair.Value, $pair.Replacement)
    }
    return $Text
}

function Get-Artifact([string]$Path, [string]$Label) {
    if (-not (Test-Path -LiteralPath $Path)) { throw "$Label binary missing: $Path" }
    $item = Get-Item -LiteralPath $Path
    $hash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    return [ordered]@{ path = $Label; bytes = $item.Length; sha256 = $hash }
}

# ---------------------------------------------------------------------------
# 1) baseline: committed HEAD tree (before this change)
# ---------------------------------------------------------------------------
$head = (& git -C $script:RepoRoot rev-parse HEAD).Trim()
$baseSrc = Join-Path $script:Work 'baseline-src'
$baseTarget = Join-Path $script:Work 'baseline-target'
$tarball = Join-Path $script:Work 'baseline.tar'
New-Item -ItemType Directory -Force -Path $baseSrc | Out-Null
& git -C $script:RepoRoot archive --format=tar -o $tarball HEAD
if ($LASTEXITCODE -ne 0) { throw 'git archive HEAD failed' }
& tar -xf $tarball -C $baseSrc
if ($LASTEXITCODE -ne 0) { throw 'tar extraction of HEAD tree failed' }

Write-Host "building baseline (HEAD $head) release binary ..."
$baselineStarted = [System.Diagnostics.Stopwatch]::StartNew()
$baseEnv = @{ CARGO_TARGET_DIR = $baseTarget }
$savedTarget = $env:CARGO_TARGET_DIR
$env:CARGO_TARGET_DIR = $baseTarget
$baseOutput = & cargo build --release -p grain --manifest-path (Join-Path $baseSrc 'Cargo.toml') 2>&1 | Out-String
$baseExit = $LASTEXITCODE
$env:CARGO_TARGET_DIR = $savedTarget
$baselineStarted.Stop()
if ($baseExit -ne 0) { throw "baseline release build failed: " + $baseOutput.Substring([Math]::Max(0, $baseOutput.Length - 4000)) }
$baseline = Get-Artifact (Join-Path $baseTarget "release/$exeName") '<path>/baseline-target/release/grain'

# ---------------------------------------------------------------------------
# 2) current: this working tree
# ---------------------------------------------------------------------------
Write-Host 'building current working-tree release binary ...'
$currentStarted = [System.Diagnostics.Stopwatch]::StartNew()
$currentOutput = & cargo build --release -p grain --manifest-path (Join-Path $script:RepoRoot 'Cargo.toml') 2>&1 | Out-String
$currentExit = $LASTEXITCODE
$currentStarted.Stop()
if ($currentExit -ne 0) { throw "current release build failed: " + $currentOutput.Substring([Math]::Max(0, $currentOutput.Length - 4000)) }
$current = Get-Artifact (Join-Path $script:RepoRoot "target/$profile/$exeName") '<repo>/target/release/grain'

$delta = [int64]$current.bytes - [int64]$baseline.bytes
$percent = if ($baseline.bytes -gt 0) { [math]::Round(($delta / [double]$baseline.bytes) * 100.0, 4) } else { 0.0 }
$doc = [ordered]@{
    task          = '3-1.3/2.3 (dependency volume evaluation)'
    platform      = 'windows-x64'
    informational = $true
    description   = 'release `grain` binary size before/after the p2-backup-export change (zip dependency + export code)'
    measurement   = [ordered]@{
        profile            = 'workspace [profile.release]: lto="thin", codegen-units=1, strip="symbols"'
        artifact           = "target/$profile/$exeName (single binary)"
        baselineTree       = "committed HEAD $head via 'git archive HEAD' (same machine/profile)"
        baselineWorkaround = 'baseline is built with CARGO_TARGET_DIR in an isolated work tree; current is built in the repository target dir'
        caveat             = 'informational volume check only; not a §9.1 performance budget. Both are shipped-artifact builds under [profile.release] (thin LTO, codegen-units=1, strip=symbols); sha256 may differ between builds due to embedded build/version metadata even for identical source.'
    }
    baseline      = $baseline
    current       = $current
    deltaBytes    = $delta
    deltaPercent  = $percent
    commands      = [ordered]@{
        baseline = 'git archive HEAD | tar -x -> CARGO_TARGET_DIR=<path>/baseline-target cargo build --release -p grain'
        current  = 'cargo build --release -p grain'
    }
    buildTimesMs  = [ordered]@{ baseline = $baselineStarted.ElapsedMilliseconds; current = $currentStarted.ElapsedMilliseconds }
    head          = $head
}
$json = $doc | ConvertTo-Json -Depth 10
$target = Join-Path $script:OutRoot 'release-size-windows-x64.json'
[System.IO.File]::WriteAllText($target, (Protect-Text $json) + "`n", [System.Text.UTF8Encoding]::new($false))
Write-Host ("release size: baseline={0} current={1} delta={2} ({3}%)" -f $baseline.bytes, $current.bytes, $delta, $percent)

$env:TEMP = $script:SavedTemp
$env:TMP = $script:SavedTmp
if (-not $KeepWorkRoot) {
    Remove-Item -LiteralPath $script:Work -Recurse -Force -ErrorAction SilentlyContinue
}
Write-Host "evidence written to $target"
