# p1-vault-core task 1.3 — dependency / license / binary-size evidence.
#
# Records the new crypto/keyring dependencies, the `cargo deny check` result
# (with the tracked chrono advisory exception), and the Windows release binary
# size delta versus the P0 baseline. Run from the repository root.
param(
    [string]$RepoRoot = "",
    [string]$Out = "preflight/results/p1-vault-core/deps/windows-dependencies.json"
)
$ErrorActionPreference = "Stop"
if (-not $RepoRoot) { $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path }
$OutPath = if ([System.IO.Path]::IsPathRooted($Out)) { $Out } else { Join-Path $RepoRoot $Out }
New-Item -ItemType Directory -Force (Split-Path $OutPath -Parent) | Out-Null
$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) { throw "cargo not found" }
$env:PATH = "$(Split-Path $cargo -Parent);$env:PATH"

# 1. cargo deny (license/advisory/ban/source). The chrono unmaintained advisory is
# an existing P0 dependency exception documented in deny.toml.
$denyLog = Join-Path (Split-Path $OutPath -Parent) "cargo-deny.log"
$denyStart = Get-Date
$denyOutput = & cargo deny check 2>&1
$denyExit = $LASTEXITCODE
$denyOutput | Set-Content -LiteralPath $denyLog -Encoding utf8
$denySeconds = [math]::Round(((Get-Date) - $denyStart).TotalSeconds, 3)

# 2. Release build + size.
$buildLog = Join-Path (Split-Path $OutPath -Parent) "release-build.log"
$buildStart = Get-Date
$buildOutput = & cargo build --release --locked 2>&1
$buildExit = $LASTEXITCODE
$buildOutput | Set-Content -LiteralPath $buildLog -Encoding utf8
$buildSeconds = [math]::Round(((Get-Date) - $buildStart).TotalSeconds, 3)
$exe = Join-Path $RepoRoot "target\release\grain.exe"
$exeInfo = Get-Item -LiteralPath $exe
$sha = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()

# 3. Selected dependency versions from Cargo.lock.
$lock = Get-Content -LiteralPath (Join-Path $RepoRoot "Cargo.lock") -Raw
$wanted = @(
    "argon2", "aes-gcm", "hkdf", "zeroize", "keyring", "base64", "subtle",
    "keyring-core", "windows-native-keyring-store", "zbus-secret-service-keyring-store",
    "zbus", "secret-service", "password-hash"
)
$deps = @()
foreach ($name in $wanted) {
    $pattern = '(?ms)^\[\[package\]\]\s*\r?\nname = "' + [regex]::Escape($name) + '"\r?\nversion = "([^"]+)"'
    $match = [regex]::Match($lock, $pattern)
    if ($match.Success) { $deps += [ordered]@{ name = $name; version = $match.Groups[1].Value } }
}

$baselineBytes = [int64](16.87 * 1MB)  # P0 Windows release recorded in docs/p0-acceptance-report.md
$record = [ordered]@{
    v = 1
    kind = "p1-vault-core-dependencies"
    generatedAt = (Get-Date).ToUniversalTime().ToString("o")
    rep = "win11-dev-01"
    platform = "windows"
    cargoDeny = [ordered]@{
        exitCode = $denyExit
        log = (Resolve-Path $denyLog).Path
        seconds = $denySeconds
        note = "chrono RUSTSEC-2026-0543 is ignored in deny.toml as an existing P0 dependency with no safe upgrade; recorded as a known dependency-migration item"
    }
    releaseBuild = [ordered]@{
        exitCode = $buildExit
        log = (Resolve-Path $buildLog).Path
        seconds = $buildSeconds
        binary = $exe
        bytes = $exeInfo.Length
        mib = [math]::Round($exeInfo.Length / 1MB, 2)
        sha256 = $sha
    }
    baseline = [ordered]@{
        source = "docs/p0-acceptance-report.md §6 (Windows release 16.87 MiB)"
        bytes = $baselineBytes
        deltaBytes = $exeInfo.Length - $baselineBytes
        deltaMib = [math]::Round(($exeInfo.Length - $baselineBytes) / 1MB, 2)
        target = "Windows ≤36 MB expected"
        status = if ($exeInfo.Length -le 36MB) { "pass" } else { "fail" }
    }
    dependencies = $deps
    platforms = [ordered]@{
        windows = "release build + cargo deny executed on this host"
        linux = "same workspace builds in WSL2/ext4; see preflight/results/p1-vault-core/linux/"
    }
    limitations = @(
        "Windows release size is not directly comparable to Linux size; Linux release size is recorded separately.",
        "cargo deny verifies the current lockfile only; it is not a vulnerability scan of future updates.",
        "The chrono advisory exception is a tracked migration item, not a claim that chrono is safe to keep forever."
    )
}
$record | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $OutPath -Encoding utf8
Write-Host ("RESULT dependencies: cargoDenyExit={0} releaseExit={1} binaryMiB={2} deltaMiB={3}" -f $denyExit, $buildExit, $record.releaseBuild.mib, $record.baseline.deltaMib)
if ($denyExit -ne 0 -or $buildExit -ne 0) { exit 1 }
exit 0
