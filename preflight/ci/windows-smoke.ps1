# Grain CI: Windows native toolchain smoke + (with -Full) product workspace gates.
# Run with PowerShell 7: pwsh -File preflight/ci/windows-smoke.ps1 [-Full]
param(
  [switch]$Full
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
$Work = Join-Path ([IO.Path]::GetTempPath()) ('grain-win-smoke-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force -Path $Work | Out-Null

$cargo = (Get-Command cargo -ErrorAction SilentlyContinue).Source
if (-not $cargo) {
  $candidate = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
  if (Test-Path $candidate) { $cargo = $candidate }
}
if (-not $cargo) { throw 'cargo not found. Install Rust (rustup or winget Rustlang.Rust.GNU/MSVC).' }
$cargoBin = Split-Path $cargo -Parent
$env:Path = "$cargoBin;$env:Path"
# Rust GNU needs a mingw linker. Common local install:
$mingw = 'E:\msys64\ucrt64\bin'
if ((Test-Path -LiteralPath 'E:\') -and (Test-Path -LiteralPath (Join-Path $mingw 'x86_64-w64-mingw32-gcc.exe'))) {
  $env:Path = "$mingw;$env:Path"
}

Write-Output ("cargo: " + (& $cargo --version))
Write-Output ("rustc: " + (& (Join-Path $cargoBin 'rustc.exe') --version))
Write-Output ("target: " + (& (Join-Path $cargoBin 'rustc.exe') -vV | Select-String '^host:').Line)

$src = Join-Path $Work 'hello.rs'
Set-Content -Path $src -Value 'fn main() { println!("grain windows smoke ok"); }' -Encoding ascii
$exe = Join-Path $Work 'hello.exe'
& (Join-Path $cargoBin 'rustc.exe') -O $src -o $exe
& $exe
Write-Output ("exeSize=" + (Get-Item $exe).Length)

if ($Full) {
  Push-Location $Root
  try {
    Write-Output '=== cargo fmt --all --check ==='
    & $cargo fmt --all --check
    Write-Output '=== cargo clippy --workspace --all-targets -- -D warnings ==='
    & $cargo clippy --workspace --all-targets -- -D warnings
    Write-Output '=== cargo test --workspace --all-targets ==='
    & $cargo test --workspace --all-targets
    Write-Output '=== cargo build --workspace --release --locked ==='
    & $cargo build --workspace --release --locked
  } finally {
    Pop-Location
  }
}

Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
Write-Output 'windows-smoke: OK'
