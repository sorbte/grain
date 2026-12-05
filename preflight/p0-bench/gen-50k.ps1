# Deterministic 50k-note synthetic corpus generator (Windows wrapper).
#
# The generator itself is preflight/p0-bench/gen-50k.py (single cross-platform
# source, Python 3 stdlib only); this wrapper exists because the P0 bench spec
# asks for gen-50k.ps1 on Windows and gen-50k.sh on Linux/WSL.
#
# Usage: pwsh -File preflight/p0-bench/gen-50k.ps1 -DataDir <tmp data dir> [-Docs 50000] [-Seed 20261205]
param(
    [Parameter(Mandatory = $true)][string]$DataDir,
    [int]$Docs = 50000,
    [uint64]$Seed = 20261205
)

$ErrorActionPreference = "Stop"
$Generator = Join-Path $PSScriptRoot "gen-50k.py"

$Python = Get-Command python3 -ErrorAction SilentlyContinue
if ($null -eq $Python) { $Python = Get-Command python -ErrorAction SilentlyContinue }
if ($null -eq $Python) { throw "python3/python not found on PATH (gen-50k.py needs Python 3)" }

& $Python.Source $Generator $DataDir $Docs $Seed
exit $LASTEXITCODE
