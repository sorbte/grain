# Reference Environment Profile (REP) host collector — Windows.
#
# Emits one JSON host profile for a REP (design D2/D6 of the
# `p0-residual-hardening` change): OS version/build, architecture, VM/physical,
# WSL2/native marker, CPU model + physical/logical cores, RAM, data-directory
# filesystem, disk type, power plan, Defender/AV/indexer state (best effort),
# runner/host identity note, concurrency note and collection timestamp.
#
# Every field is measured on this host or explicitly reported as "unknown" with
# an `*_source`/`*_note` field — nothing is guessed silently. The script never
# writes to the measured data directory and never prints user file paths.
#
# REP ids (see preflight/p0-bench/REP.md):
#   win11-dev-01     Windows 11 developer workstation (this collector, native)
#   wsl2-ubuntu2204-dev-01  WSL2 Ubuntu 22.04 (collect-host-profile.sh)
#   linux-ci-ubuntu2204-01  Linux CI native ubuntu-22.04 (collect-host-profile.sh)
#
# Usage:
#   pwsh -File preflight/p0-bench/collect-host-profile.ps1                 # JSON to stdout
#   pwsh -File preflight/p0-bench/collect-host-profile.ps1 -OutFile .buildtmp/host-profile-win.json
#   pwsh -File preflight/p0-bench/collect-host-profile.ps1 -Json -Rep win11-dev-01
#
# Parameters:
#   -OutFile <path>  optional; relative paths resolve against the repo root.
#                    The JSON is also printed to stdout (acceptance checks pipe it).
#   -Json            explicit stdout-JSON switch (JSON is always printed; kept for
#                    the cross-platform acceptance command line `--json`).
#   -Rep <id>        override the derived REP id.
#   -DataDir <path>  directory whose filesystem/disk are recorded (default: the
#                    repository `.buildtmp` dir; the directory is NOT created).
param(
    [string]$OutFile = "",
    [switch]$Json,
    [string]$Rep = "",
    [string]$DataDir = ""
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path

if ($RepoRoot -eq "") { throw "cannot resolve repo root from $PSScriptRoot" }
if (-not $DataDir) { $DataDir = Join-Path $RepoRoot ".buildtmp" }
if ([System.IO.Path]::IsPathRooted($DataDir)) { $resolvedDataDir = $DataDir } else { $resolvedDataDir = Join-Path $RepoRoot $DataDir }
if (-not (Test-Path -LiteralPath $resolvedDataDir)) {
    # Profile the nearest existing ancestor (the directory itself is only a probe
    # target and is never created by this collector).
    $probe = $resolvedDataDir
    while ($probe -and -not (Test-Path -LiteralPath $probe)) {
        $parent = Split-Path -Parent $probe
        if (-not $parent -or $parent -eq $probe) { break }
        $probe = $parent
    }
} elseif ($true) {
    $probe = $resolvedDataDir
}
$probe = if ($probe) { $probe } else { $RepoRoot }

function Resolve-RepoPath([string]$Path) {
    if ([System.IO.Path]::IsPathRooted($Path)) { return $Path }
    return (Join-Path $RepoRoot $Path)
}

# --- OS / arch ----------------------------------------------------------------
$os = [System.Environment]::OSVersion
$osCaption = "unknown"
$osVersion = $os.Version.ToString()
$osBuild = $os.Version.Build.ToString()
try {
    $win = Get-CimInstance Win32_OperatingSystem -ErrorAction Stop
    if ($win.Caption) { $osCaption = [string]$win.Caption }
    if ($win.Version) { $osVersion = [string]$win.Version }
    if ($win.BuildNumber) { $osBuild = [string]$win.BuildNumber }
} catch { }
$arch = "unknown"
if ($env:PROCESSOR_ARCHITECTURE) {
    $arch = switch ($env:PROCESSOR_ARCHITECTURE) {
        "AMD64" { "x86_64" }
        "ARM64" { "aarch64" }
        default { $env:PROCESSOR_ARCHITECTURE }
    }
}

# --- VM or physical -----------------------------------------------------------
$vmOrPhysical = "unknown"
$vmBasis = "Win32_ComputerSystem unavailable"
try {
    $cs = Get-CimInstance Win32_ComputerSystem -ErrorAction Stop
    $manufacturer = [string]$cs.Manufacturer
    $model = [string]$cs.Model
    $vmBasis = "Win32_ComputerSystem Manufacturer='$manufacturer' Model='$model'"
    $marker = ("$manufacturer $model").ToLowerInvariant()
    if ($marker -match "vmware|virtualbox|qemu|hyper-v|virtual machine|innotek|xen|bochs|parallels|kvm") {
        $vmOrPhysical = "vm"
    } else {
        $vmOrPhysical = "physical"
    }
} catch { }

# --- CPU ----------------------------------------------------------------------
$cpuModel = "unknown"
$physicalCores = $null
$logicalCores = [Environment]::ProcessorCount
$maxClockMhz = $null
try {
    $processors = @(Get-CimInstance Win32_Processor -ErrorAction Stop)
    if ($processors.Count -gt 0) {
        $cpuModel = ([string]$processors[0].Name).Trim()
        $coreSum = 0
        $hasCoreCount = $false
        foreach ($processor in $processors) {
            if ($null -ne $processor.NumberOfCores) { $coreSum += [int]$processor.NumberOfCores; $hasCoreCount = $true }
        }
        if ($hasCoreCount) { $physicalCores = $coreSum }
        if ($null -ne $processors[0].MaxClockSpeed) { $maxClockMhz = [int]$processors[0].MaxClockSpeed }
    }
} catch { }

# --- RAM ----------------------------------------------------------------------
$ramMb = $null
try {
    $memory = (Get-CimInstance Win32_ComputerSystem -ErrorAction Stop).TotalPhysicalMemory
    if ($null -ne $memory) { $ramMb = [int64][math]::Round($memory / 1MB) }
} catch { }

# --- Data-directory filesystem / disk type -----------------------------------
function Get-PathVolumeInfo([string]$Path) {
    $info = [ordered]@{ fsType = "unknown"; source = "unavailable"; volume = $null; diskType = "unknown"; diskTypeSource = "unavailable" }
    try {
        $root = [System.IO.Path]::GetPathRoot((Resolve-Path -LiteralPath $Path -ErrorAction Stop).Path)
        $letter = $root.TrimEnd('\').TrimEnd(':')
        $info.volume = "${letter}:"
        $volume = Get-Volume -DriveLetter $letter -ErrorAction SilentlyContinue
        if ($null -ne $volume) {
            $info.fsType = if ($volume.FileSystemType) { [string]$volume.FileSystemType } else { $volume.FileSystem }
            $info.source = "Get-Volume"
        } else {
            $disk = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='${letter}:'" -ErrorAction SilentlyContinue
            if ($null -ne $disk) {
                $info.fsType = [string]$disk.FileSystem
                $info.source = "Win32_LogicalDisk"
            }
        }
    } catch { }
    try {
        $physical = @(Get-PhysicalDisk -ErrorAction SilentlyContinue)
        $mediaTypes = @($physical | ForEach-Object { [string]$_.MediaType } | Where-Object { $_ -and $_ -ne "Unspecified" } | Sort-Object -Unique)
        if ($mediaTypes.Count -eq 1) { $info.diskType = $mediaTypes[0] } elseif ($mediaTypes.Count -gt 1) { $info.diskType = "mixed:" + ($mediaTypes -join ",") }
        if ($mediaTypes.Count -gt 0) { $info.diskTypeSource = "Get-PhysicalDisk MediaType" }
    } catch { }
    return $info
}

$volumeInfo = Get-PathVolumeInfo $probe
# Get-Item fallback for the filesystem type if the WMI/Volume probes failed.
if ($volumeInfo.fsType -eq "unknown") {
    try {
        $item = Get-Item -LiteralPath $probe -ErrorAction Stop
        if ($null -ne $item.PSDrive -and $item.PSDrive.FileSystem) {
            $volumeInfo.fsType = [string]$item.PSDrive.FileSystem
            $volumeInfo.source = "Get-Item PSDrive.FileSystem"
        }
    } catch { }
}

# --- Power plan ---------------------------------------------------------------
$powerPlan = "unknown"
$powerPlanGuid = $null
$powerPlanSource = "unavailable"
try {
    # powercfg encodes its output inconsistently (OEM code page vs UTF-8) depending
    # on how stdout is redirected. Read the raw bytes through the Latin-1 roundtrip
    # and pick the candidate decoding that keeps the GUID and has no replacement
    # characters, so the localized plan name is never mangled.
    $psi = [System.Diagnostics.ProcessStartInfo]::new("powercfg")
    $psi.ArgumentList.Add("/getactivescheme")
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $latin1 = [System.Text.Encoding]::GetEncoding("iso-8859-1")
    $psi.StandardOutputEncoding = $latin1
    $psi.StandardErrorEncoding = $latin1
    $process = [System.Diagnostics.Process]::Start($psi)
    $rawText = $process.StandardOutput.ReadToEnd() + $process.StandardError.ReadToEnd()
    [void]$process.WaitForExit(5000)
    $rawBytes = $latin1.GetBytes($rawText)
    $powerOut = $null
    $oemEncoding = $null
    try { $oemEncoding = [System.Text.Encoding]::GetEncoding([System.Globalization.CultureInfo]::CurrentCulture.TextInfo.OEMCodePage) } catch { }
    foreach ($candidateEncoding in @([System.Text.Encoding]::UTF8, $oemEncoding, [System.Text.Encoding]::Unicode) | Where-Object { $null -ne $_ }) {
        $decoded = $candidateEncoding.GetString($rawBytes)
        if ($decoded -match "GUID:" -and $decoded.IndexOf([char]0xFFFD) -lt 0) { $powerOut = $decoded.Trim(); break }
    }
    if (-not $powerOut) { $powerOut = ([System.Text.Encoding]::UTF8.GetString($rawBytes)).Trim() }
    if ($powerOut) {
        $powerPlanSource = "powercfg /getactivescheme (byte-aware decode)"
        $match = [regex]::Match($powerOut, "GUID:\s*([0-9a-fA-F-]+)\s*\(([^)]*)\)")
        if ($match.Success) {
            $powerPlanGuid = $match.Groups[1].Value
            $powerPlan = $match.Groups[2].Value.Trim()
        } else { $powerPlan = $powerOut }
    }
} catch { }
# --- Defender / AV / indexer (best effort) -----------------------------------
$defender = [ordered]@{ available = $false; runningMode = $null; realTimeProtection = $null; antivirusEnabled = $null; tamperProtection = $null; source = "Get-MpComputerStatus"; note = $null }
try {
    $mp = Get-MpComputerStatus -ErrorAction Stop
    $defender.available = $true
    $defender.runningMode = [string]$mp.AMRunningMode
    $defender.realTimeProtection = [bool]$mp.RealTimeProtectionEnabled
    $defender.antivirusEnabled = [bool]$mp.AntivirusEnabled
    $defender.tamperProtection = [bool]$mp.IsTamperProtected
} catch {
    $defender.note = "Get-MpComputerStatus unavailable: $($_.Exception.Message)"
}
$indexer = [ordered]@{ available = $false; service = "WSearch"; status = $null; startType = $null; source = "Get-Service WSearch"; note = $null }
try {
    $searchService = Get-Service -Name WSearch -ErrorAction Stop
    $indexer.available = $true
    $indexer.status = [string]$searchService.Status
    $indexer.startType = [string]$searchService.StartType
} catch {
    $indexer.note = "Get-Service WSearch unavailable: $($_.Exception.Message)"
}

# --- host identity / runner / concurrency ------------------------------------
$hostName = [System.Net.Dns]::GetHostName()
$isCi = [bool]($env:GITHUB_ACTIONS -eq "true" -or $env:TF_BUILD -or $env:CI)
$runner = [ordered]@{
    kind        = if ($isCi) { "ci-runner" } else { "developer-workstation" }
    isCi        = $isCi
    ciProvider  = if ($env:GITHUB_ACTIONS -eq "true") { "github-actions" } else { $null }
    runnerName  = if ($env:RUNNER_NAME) { $env:RUNNER_NAME } else { $null }
    source      = "environment variables (GITHUB_ACTIONS/TF_BUILD/CI/RUNNER_NAME)"
}
$processCounts = [ordered]@{}
foreach ($name in @("grain", "cargo", "rustc")) {
    try { $processCounts[$name] = @(Get-Process -Name $name -ErrorAction SilentlyContinue).Count } catch { $processCounts[$name] = $null }
}
$concurrencyNote = "Other builds/tests/daemons may run on this host while a measurement runs; the REP records the state at collection time (process counts above), and measurement harnesses must record their own concurrency note. Absolute CLI/startup latencies are noisier on a busy host."

# --- REP id -------------------------------------------------------------------
if (-not $Rep) {
    $windowsMajor = $os.Version.Major
    if ($windowsMajor -ge 10 -and $os.Version.Build -ge 22000) {
        $Rep = "win11-dev-01"
    } elseif ($windowsMajor -ge 10) {
        $Rep = "win10-dev-01"
    } else {
        $Rep = "win-dev-01"
    }
}

$profile = [ordered]@{
    v                  = 1
    schema             = "grain-rep-host-profile-v1"
    kind               = "reference-environment-profile"
    repId              = $Rep
    platform           = "windows"
    collectedAt        = (Get-Date).ToString("o")
    osVersion          = $osVersion
    osBuild            = $osBuild
    osCaption          = $osCaption
    arch               = $arch
    vmOrPhysical       = $vmOrPhysical
    vmOrPhysicalBasis  = $vmBasis
    wsl2               = $false
    native             = $true
    wsl2OrNativeSource = "this collector runs on the Windows host (WSL2 probe: collect-host-profile.sh)"
    cpuModel           = $cpuModel
    physicalCores      = $physicalCores
    logicalCores       = $logicalCores
    cpuMaxClockMhz     = $maxClockMhz
    ramMb              = $ramMb
    dataDirFs          = $volumeInfo.fsType
    dataDirFsSource    = $volumeInfo.source
    dataDirVolume      = $volumeInfo.volume
    dataDirProbe       = "repository .buildtmp (or -DataDir); the path itself is not recorded"
    diskType           = $volumeInfo.diskType
    diskTypeSource     = $volumeInfo.diskTypeSource
    powerPlan          = $powerPlan
    powerPlanGuid      = $powerPlanGuid
    powerPlanSource    = $powerPlanSource
    defender           = $defender
    antivirus          = [ordered]@{
        note = if ($defender.available) { "Microsoft Defender state above; third-party AV not separately enumerated (best effort)" } else { "Defender status unavailable; third-party AV not enumerated (best effort)" }
    }
    indexer            = $indexer
    runner             = $runner
    hostIdentity       = [ordered]@{
        hostName           = $hostName
        hostIdentityNote   = "Windows developer host identified by hostname only; no user name, user paths or tokens are collected."
    }
    concurrency        = [ordered]@{
        note          = $concurrencyNote
        processCounts = $processCounts
    }
    concurrencyNote    = $concurrencyNote
    requiredFields     = [ordered]@{
        repId          = $true
        platform       = $true
        osVersion      = $true
        osBuild        = $true
        arch           = $true
        vmOrPhysical   = $true
        wsl2OrNative   = $true
        cpuModel       = $true
        physicalCores  = $null -ne $physicalCores
        logicalCores   = $true
        ramMb          = $null -ne $ramMb
        dataDirFs      = $true
        diskType       = $true
        powerPlan      = $true
        defender       = $defender.available
        indexer        = $indexer.available
        runnerIdentity = $true
        concurrency    = $true
        collectedAt    = $true
    }
    notes              = @(
        'Best-effort fields are reported as unknown/null with a source/note; they are never guessed.',
        'The REP binds actual thresholds (design D2); changing OS build, reference hardware, WSL2 version, AV/power policy invalidates the old actual threshold and requires re-measurement (see preflight/p0-bench/REP.md).',
        'No user data, tokens, secrets or user file paths are written by this collector.'
    )
}

$jsonText = $profile | ConvertTo-Json -Depth 8
if ($OutFile) {
    $outPath = Resolve-RepoPath $OutFile
    $outDir = Split-Path -Parent $outPath
    if ($outDir) { New-Item -ItemType Directory -Force -Path $outDir | Out-Null }
    $tmp = "$outPath.tmp"
    $jsonText | Set-Content -LiteralPath $tmp -Encoding UTF8
    Move-Item -LiteralPath $tmp -Destination $outPath -Force
    Write-Host "wrote $outPath"
}
Write-Output $jsonText
exit 0
