# P0 residual hardening task 4.3 — large-body write memory harness, Windows
# (best-effort Windows counterpart of preflight/p0-bench/measure-body-memory-linux.py).
#
# Measures the REAL daemon write path for legal bodies up to 8 MiB through the
# real stateless HTTP `/mcp` endpoint (`tools/call kb_store`, protocol
# 2026-07-28, Bearer token from `.grain/token`):
#   cases: 1/2/4/8 MiB x {single-token, multi-token} (replaceable via -Sizes/-Cases)
#   per case: fresh daemon; idle samples; write; write-after/+1s/+5s samples;
#             restart-after sample; content-length assertion via the stored note.
#
# Windows memory method: Get-Process WorkingSet64 / PrivateMemorySize64 /
# PeakWorkingSet64 / PeakPagedMemorySize64 (same documented approximation as
# §9.3 and the Windows daemon harness — NOT the Linux VmRSS method; the numbers
# are not 1:1 comparable across platforms). This is write-path PEAK evidence for
# design D4, NOT the §9.1 idle steady-state budget; the 8 MiB body contract is
# unchanged.
#
# If a write fails / a daemon does not start or stop / the content assertion
# fails, the case is recorded as failed with the real error — the harness never
# invents memory numbers.
#
# Output path convention (`p0-residual-hardening`):
#   preflight/results/p0-residual-hardening/memory/windows-body-memory.json
#
# Usage:
#   pwsh -File preflight/p0-bench/measure-body-memory-windows.ps1 `
#        -Exe target\release\grain.exe -OutFile preflight/results/p0-residual-hardening/memory/windows-body-memory.json
#   pwsh -File preflight/p0-bench/measure-body-memory-windows.ps1 -Help
param(
    [string]$Exe = "",
    [string]$DataDir = "",
    [string]$OutFile = "preflight/results/p0-residual-hardening/memory/windows-body-memory.json",
    [string]$Rep = "win11-dev-01",
    [int]$Reps = 1,
    [string]$Sizes = "1048576,2097152,4194304,8388608",
    [string]$Cases = "single,multi",
    [switch]$SkipRestart,
    [switch]$Help
)

$ErrorActionPreference = "Stop"
if ($Help) {
    @"
measure-body-memory-windows.ps1 — large-body (1/2/4/8 MiB) write memory harness (task 4.3, best effort)

  -Exe <path>        release grain.exe (default target\release\grain.exe)
  -DataDir <path>    temp data dir (default .buildtmp\body-memory-windows)
  -OutFile <path>    result JSON (repo-relative allowed; default
                     preflight/results/p0-residual-hardening/memory/windows-body-memory.json)
  -Rep <id>          REP id recorded in provenance (default win11-dev-01)
  -Reps <int>        reps per case (default 1; each rep restarts the daemon)
  -Sizes <csv>       body sizes in bytes (default 1048576,2097152,4194304,8388608)
  -Cases <csv>       single,multi (default both)
  -SkipRestart       skip the restart-after sample
  -Help              print this help and exit 0

Windows RSS is Get-Process WorkingSet64/PeakWorkingSet64 approximation; write-path
peak only, NOT the §9.1 idle steady-state budget. Failures are recorded, never faked.
"@ | Write-Host
    exit 0
}

if ($Reps -lt 1) { throw "invalid -Reps $Reps (must be >= 1)" }
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
function Resolve-RepoPath([string]$Path) {
    if ([System.IO.Path]::IsPathRooted($Path)) { return $Path }
    return (Join-Path $RepoRoot $Path)
}
if (-not $Exe) { $Exe = Join-Path $RepoRoot "target\release\grain.exe" }
if (-not (Test-Path -LiteralPath $Exe)) { throw "release binary missing: $Exe" }
$TempDir = Join-Path $RepoRoot ".buildtmp"
if (-not $DataDir) { $DataDir = Join-Path $TempDir "body-memory-windows" }
$ResultPath = Resolve-RepoPath $OutFile
$OutDir = Split-Path -Parent $ResultPath
$LogDir = Join-Path $OutDir "logs"
New-Item -ItemType Directory -Force -Path $OutDir, $LogDir, $TempDir, $DataDir, (Join-Path $DataDir ".grain") | Out-Null
$RunLog = Join-Path $LogDir ("windows-body-memory-" + (Get-Date).ToString("yyyyMMddHHmmss") + ".log")

$sizeList = @($Sizes.Split(",") | ForEach-Object { [int64]$_.Trim() })
$caseModes = @($Cases.Split(",") | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ })
if ($sizeList.Count -eq 0) { throw "no body sizes given" }
foreach ($size in $sizeList) { if ($size -lt 1 -or $size -gt 8MB) { throw "body size out of 1..8 MiB range: $size" } }
if ($caseModes.Count -eq 0 -or @($caseModes | Where-Object { $_ -notin @("single", "multi") }).Count -gt 0) {
    throw "-Cases must be a comma list of 'single' and/or 'multi'"
}

function Log([string]$Message) {
    $line = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message
    Write-Host $line
    Add-Content -Path $RunLog -Value $line -Encoding UTF8
}

function Get-FreePort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $chosen = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    $listener.Stop()
    return $chosen
}

function Read-DaemonRecord {
    $path = Join-Path $DataDir ".grain\daemon.json"
    if (-not (Test-Path -LiteralPath $path)) { return $null }
    try { return (Get-Content -LiteralPath $path -Raw | ConvertFrom-Json) } catch { return $null }
}
function Get-DaemonPid {
    $record = Read-DaemonRecord
    if ($null -eq $record -or $null -eq $record.pid) { return $null }
    return [int]$record.pid
}
function Wait-ProcessExited([int]$ProcessId, [int]$TimeoutMs) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        if ($null -eq (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return $null -eq (Get-Process -Id $ProcessId -ErrorAction SilentlyContinue)
}

function Invoke-Cli {
    param([string[]]$Arguments, [int]$TimeoutMs = 600000)
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Exe
    foreach ($argument in $Arguments) { $psi.ArgumentList.Add($argument) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $process = [System.Diagnostics.Process]::new()
    $process.StartInfo = $psi
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    [void]$process.Start()
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutMs)) {
        try { $process.Kill($true) } catch { }
        throw "grain CLI did not exit within ${TimeoutMs}ms: $($Arguments -join ' ')"
    }
    $sw.Stop()
    $stdout = if ($stdoutTask.Wait(10000)) { $stdoutTask.Result } else { "" }
    $stderr = if ($stderrTask.Wait(2000)) { $stderrTask.Result } else { "" }
    return [pscustomobject][ordered]@{ exitCode = $process.ExitCode; stdout = $stdout; stderr = $stderr; wallMs = [math]::Round($sw.Elapsed.TotalMilliseconds, 2) }
}

function Write-Settings([int]$Port) {
    $settingsPath = Join-Path $DataDir ".grain\settings.json"
    New-Item -ItemType Directory -Force -Path (Split-Path $settingsPath) | Out-Null
    $settings = [ordered]@{ v = 1; values = [ordered]@{ "daemon.port" = $Port; "daemon.startTimeoutSeconds" = 600 } }
    $settings | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $settingsPath -Encoding UTF8
}

$script:Http = [System.Net.Http.HttpClient]::new()
$script:Http.Timeout = [System.TimeSpan]::FromSeconds(2)

function Get-Health([int]$Port) {
    try {
        $response = $script:Http.GetAsync("http://127.0.0.1:$Port/health").GetAwaiter().GetResult()
        if (-not $response.IsSuccessStatusCode) { return $null }
        return ($response.Content.ReadAsStringAsync().GetAwaiter().GetResult() | ConvertFrom-Json)
    } catch { return $null }
}
function Wait-Health([int]$Port, [int]$TimeoutMs) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $health = Get-Health $Port
        if ($null -ne $health -and $health.ready -eq $true) { return $health }
        Start-Sleep -Milliseconds 50
    }
    return $null
}

function Stop-DaemonForCase {
    $daemonPid = Get-DaemonPid
    $stop = $null
    if ($null -ne $daemonPid) {
        try { $stop = Invoke-Cli -Arguments @("--data-dir", $DataDir, "daemon", "stop") -TimeoutMs 120000 } catch { }
        $exited = Wait-ProcessExited $daemonPid 30000
        $forced = $false
        if (-not $exited) {
            $forced = $true
            try { Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue } catch { }
            $exited = Wait-ProcessExited $daemonPid 5000
        }
        return [ordered]@{ daemonPid = $daemonPid; exitCode = if ($stop) { $stop.exitCode } else { $null }; wallMs = if ($stop) { $stop.wallMs } else { $null }; processExited = $exited; forced = $forced }
    }
    return [ordered]@{ daemonPid = $null; exitCode = $null; wallMs = $null; processExited = $true; forced = $false }
}

function Start-DaemonForCase {
    $null = Stop-DaemonForCase
    $grainDir = Join-Path $DataDir ".grain"
    foreach ($logFile in @(Get-ChildItem -LiteralPath $grainDir -File -Filter "daemon.log*" -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $logFile.FullName -Force -ErrorAction SilentlyContinue
    }
    $port = Get-FreePort
    Write-Settings $port
    $outLog = Join-Path $LogDir ("daemon-out-" + (Get-Date).ToString("HHmmssfff") + ".log")
    $errLog = Join-Path $LogDir ("daemon-err-" + (Get-Date).ToString("HHmmssfff") + ".log")
    $startSw = [System.Diagnostics.Stopwatch]::StartNew()
    $process = Start-Process -FilePath $Exe -ArgumentList @("--data-dir", $DataDir, "daemon", "start", "--foreground") `
        -RedirectStandardOutput $outLog -RedirectStandardError $errLog -NoNewWindow -PassThru
    $health = Wait-Health $port 180000
    $startSw.Stop()
    $daemonPid = Get-DaemonPid
    if ($null -eq $health) {
        if ($null -ne $daemonPid) { try { Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue } catch { } }
        try { if (-not $process.HasExited) { $process.Kill($true) } } catch { }
        try { Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue } catch { }
    }
    return [ordered]@{
        exitCode           = if ($null -ne $health) { 0 } else { 1 }
        externalStartupMs  = [math]::Round($startSw.Elapsed.TotalMilliseconds, 2)
        port               = $port
        daemonPid          = $daemonPid
        healthy            = ($null -ne $health)
        health             = $health
        logFiles           = @($outLog, $errLog)
    }
}

function Get-RssSample([string]$Phase, [int]$DaemonPid) {
    $sample = [ordered]@{
        phase = $Phase
        at = (Get-Date).ToString("o")
        workingSetKb = $null; workingSetMb = $null
        privateKb = $null; privateMb = $null
        peakWorkingSetKb = $null; peakWorkingSetMb = $null
        peakPagedKb = $null; peakPagedMb = $null
    }
    try {
        $process = Get-Process -Id $DaemonPid -ErrorAction Stop
        $sample.workingSetKb = [int64][math]::Round($process.WorkingSet64 / 1KB)
        $sample.workingSetMb = [math]::Round($process.WorkingSet64 / 1MB, 2)
        $sample.privateKb = [int64][math]::Round($process.PrivateMemorySize64 / 1KB)
        $sample.privateMb = [math]::Round($process.PrivateMemorySize64 / 1MB, 2)
        $sample.peakWorkingSetKb = [int64][math]::Round($process.PeakWorkingSet64 / 1KB)
        $sample.peakWorkingSetMb = [math]::Round($process.PeakWorkingSet64 / 1MB, 2)
        $sample.peakPagedKb = [int64][math]::Round($process.PeakPagedMemorySize64 / 1KB)
        $sample.peakPagedMb = [math]::Round($process.PeakPagedMemorySize64 / 1MB, 2)
    } catch { }
    return [pscustomobject]$sample
}
function Get-Median([object]$Values) {
    $sorted = @($Values | Where-Object { $null -ne $_ } | Sort-Object)
    $n = $sorted.Count
    if ($n -eq 0) { return $null }
    if ($n % 2 -eq 1) { return [math]::Round([double]$sorted[[int](($n - 1) / 2)], 2) }
    return [math]::Round(([double]$sorted[$n / 2 - 1] + [double]$sorted[$n / 2]) / 2.0, 2)
}
function Measure-Steady([int]$DaemonPid, [string]$Prefix) {
    Start-Sleep -Seconds 2
    $samples = @()
    for ($i = 1; $i -le 3; $i++) {
        $samples += Get-RssSample "$Prefix/sample$i" $DaemonPid
        if ($i -lt 3) { Start-Sleep -Seconds 1 }
    }
    return [ordered]@{
        phase = $Prefix
        samples = $samples
        workingSetMedianMb = Get-Median @($samples | ForEach-Object { $_.workingSetMb })
        peakWorkingSetMaxMb = ($samples | ForEach-Object { $_.peakWorkingSetMb } | Measure-Object -Maximum).Maximum
    }
}

# --- MCP client (same shape as measure-daemon-windows.ps1) ------------------
function New-McpMeta {
    return [ordered]@{
        "io.modelcontextprotocol/protocolVersion"    = "2026-07-28"
        "io.modelcontextprotocol/clientInfo"         = [ordered]@{ name = "grain-residual-body-memory-windows"; version = "0.1.0" }
        "io.modelcontextprotocol/clientCapabilities" = [ordered]@{}
    }
}
$script:McpHttp = [System.Net.Http.HttpClient]::new()
$script:McpHttp.Timeout = [System.TimeSpan]::FromSeconds(300)
function Invoke-McpKbStore {
    param([int]$Port, [string]$Token, [System.Collections.Specialized.OrderedDictionary]$Arguments, [int]$Id)
    $payload = [ordered]@{ jsonrpc = "2.0"; id = $Id; method = "tools/call"; params = [ordered]@{ name = "kb_store"; arguments = $Arguments; _meta = (New-McpMeta) } }
    $body = $payload | ConvertTo-Json -Depth 8 -Compress
    $request = [System.Net.Http.HttpRequestMessage]::new([System.Net.Http.HttpMethod]::Post, "http://127.0.0.1:$Port/mcp")
    $request.Headers.TryAddWithoutValidation("Authorization", "Bearer $Token") | Out-Null
    $request.Headers.TryAddWithoutValidation("MCP-Protocol-Version", "2026-07-28") | Out-Null
    $request.Headers.TryAddWithoutValidation("Mcp-Method", "tools/call") | Out-Null
    $request.Headers.TryAddWithoutValidation("Mcp-Name", "kb_store") | Out-Null
    $request.Headers.TryAddWithoutValidation("Accept", "application/json, text/event-stream") | Out-Null
    $request.Content = [System.Net.Http.StringContent]::new($body, [System.Text.Encoding]::UTF8, "application/json")
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $response = $script:McpHttp.SendAsync($request).GetAwaiter().GetResult()
    $text = $response.Content.ReadAsStringAsync().GetAwaiter().GetResult()
    $sw.Stop()
    $json = $null
    if ($text.Trim()) { try { $json = $text | ConvertFrom-Json } catch { $json = $null } }
    $result = if ($null -ne $json) { $json.result } else { $null }
    $ok = [int]$response.StatusCode -eq 200 -and $null -ne $result -and $result.isError -eq $false
    return [pscustomobject][ordered]@{
        ok = $ok; wallMs = [math]::Round($sw.Elapsed.TotalMilliseconds, 2); httpStatus = [int]$response.StatusCode
        path = if ($ok -and $null -ne $result.structuredContent) { $result.structuredContent.path } else { $null }
        error = if ($ok) { $null } else { $text.Substring(0, [Math]::Min(500, $text.Length)) }
    }
}

function New-Body([int64]$SizeBytes, [string]$Mode) {
    if ($Mode -eq "single") {
        return [pscustomobject]@{ text = ("x" * [int]$SizeBytes); byteLength = [int]$SizeBytes }
    }
    $chunk = "缓存 cache index 链路追踪 "
    $chunkBytes = [System.Text.Encoding]::UTF8.GetByteCount($chunk)
    $repeat = [math]::Floor($SizeBytes / $chunkBytes)
    $text = $chunk * [int]$repeat
    $bytes = [System.Text.Encoding]::UTF8.GetByteCount($text)
    while ($bytes -gt $SizeBytes -and $text.Length -gt 0) {
        $text = $text.Substring(0, $text.Length - 1)
        $bytes = [System.Text.Encoding]::UTF8.GetByteCount($text)
    }
    if ($bytes -lt $SizeBytes) {
        $padding = [int]($SizeBytes - $bytes)
        $text = $text + ("y" * $padding)
        $bytes += $padding
    }
    return [pscustomobject]@{ text = $text; byteLength = [int]$bytes }
}

# --- host provenance --------------------------------------------------------
$os = [System.Environment]::OSVersion
$osVersion = $os.Version.ToString(); $osBuild = $os.Version.Build.ToString(); $osCaption = "unknown"
try { $win = Get-CimInstance Win32_OperatingSystem -ErrorAction Stop; if ($win.Caption) { $osCaption = [string]$win.Caption }; if ($win.Version) { $osVersion = [string]$win.Version }; if ($win.BuildNumber) { $osBuild = [string]$win.BuildNumber } } catch { }
$arch = if ($env:PROCESSOR_ARCHITECTURE -eq "AMD64") { "x86_64" } elseif ($env:PROCESSOR_ARCHITECTURE) { $env:PROCESSOR_ARCHITECTURE } else { "unknown" }
$vmOrPhysical = "unknown"; $vmBasis = "Win32_ComputerSystem unavailable"; $ramMb = $null
try {
    $cs = Get-CimInstance Win32_ComputerSystem -ErrorAction Stop
    $marker = ("$($cs.Manufacturer) $($cs.Model)").ToLowerInvariant()
    $vmBasis = "Win32_ComputerSystem Manufacturer='$($cs.Manufacturer)' Model='$($cs.Model)'"
    if ($marker -match "vmware|virtualbox|qemu|hyper-v|virtual machine|innotek|xen|bochs|parallels|kvm") { $vmOrPhysical = "vm" } else { $vmOrPhysical = "physical" }
    if ($null -ne $cs.TotalPhysicalMemory) { $ramMb = [int64][math]::Round($cs.TotalPhysicalMemory / 1MB) }
} catch { }
$cpuModel = "unknown"; $physicalCores = $null
try {
    $processors = @(Get-CimInstance Win32_Processor -ErrorAction Stop)
    if ($processors.Count -gt 0) {
        $cpuModel = ([string]$processors[0].Name).Trim(); $coreSum = 0; $hasCores = $false
        foreach ($processor in $processors) { if ($null -ne $processor.NumberOfCores) { $coreSum += [int]$processor.NumberOfCores; $hasCores = $true } }
        if ($hasCores) { $physicalCores = $coreSum }
    }
} catch { }
$fsType = "unknown"; $fsSource = "unavailable"
try {
    $probe = $DataDir
    while ($probe -and -not (Test-Path -LiteralPath $probe)) { $parent = Split-Path -Parent $probe; if (-not $parent -or $parent -eq $probe) { break }; $probe = $parent }
    $root = [System.IO.Path]::GetPathRoot((Resolve-Path -LiteralPath $probe).Path)
    $letter = $root.TrimEnd('\').TrimEnd(':')
    $volume = Get-Volume -DriveLetter $letter -ErrorAction SilentlyContinue
    if ($null -ne $volume) { $fsType = [string]$volume.FileSystemType; $fsSource = "Get-Volume" }
} catch { }
$diskType = "unknown"; $diskTypeSource = "Get-PhysicalDisk unavailable"
try {
    $media = @(Get-PhysicalDisk -ErrorAction Stop | ForEach-Object { [string]$_.MediaType } | Where-Object { $_ -and $_ -ne "Unspecified" } | Sort-Object -Unique)
    if ($media.Count -eq 1) { $diskType = $media[0] } elseif ($media.Count -gt 1) { $diskType = "mixed:" + ($media -join ",") }
    if ($media.Count -gt 0) { $diskTypeSource = "Get-PhysicalDisk MediaType" }
} catch { }
$powerPlan = "unknown"
try { $powerOut = (& powercfg /getactivescheme 2>&1 | Out-String).Trim(); $match = [regex]::Match($powerOut, "\(([^)]*)\)"); if ($match.Success) { $powerPlan = $match.Groups[1].Value.Trim() } } catch { }
$defender = [ordered]@{ available = $false; runningMode = $null; realTimeProtection = $null; note = $null }
try { $mp = Get-MpComputerStatus -ErrorAction Stop; $defender.available = $true; $defender.runningMode = [string]$mp.AMRunningMode; $defender.realTimeProtection = [bool]$mp.RealTimeProtectionEnabled } catch { $defender.note = "Get-MpComputerStatus unavailable" }
$indexer = [ordered]@{ available = $false; service = "WSearch"; status = $null; note = $null }
try { $svc = Get-Service -Name WSearch -ErrorAction Stop; $indexer.available = $true; $indexer.status = [string]$svc.Status } catch { $indexer.note = "Get-Service WSearch unavailable" }
$binary = Get-Item -LiteralPath $Exe
$binarySha256 = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash.ToLowerInvariant()
$concurrencyNote = "Other builds/tests/daemons may run on this host while the harness runs; process counts are captured at collection time. Per-process memory is unaffected, write latency can be noisier on a busy host."
$processCounts = [ordered]@{}
foreach ($name in @("grain", "cargo", "rustc")) { try { $processCounts[$name] = @(Get-Process -Name $name -ErrorAction SilentlyContinue).Count } catch { $processCounts[$name] = $null } }
$provenance = [ordered]@{
    schema = "grain/residual-body-memory-windows/1"
    repId = $Rep; platform = "windows"; osVersion = $osVersion; osBuild = $osBuild; osCaption = $osCaption; arch = $arch
    vmOrPhysical = $vmOrPhysical; vmOrPhysicalBasis = $vmBasis; wsl2 = $false; native = $true
    cpuModel = $cpuModel; physicalCores = $physicalCores; logicalCores = [Environment]::ProcessorCount; ramMb = $ramMb
    dataDirFs = $fsType; dataDirFsSource = $fsSource; diskType = $diskType; diskTypeSource = $diskTypeSource
    powerPlan = $powerPlan; powerPlanSource = "powercfg /getactivescheme"
    defender = $defender; indexer = $indexer
    runner = [ordered]@{ kind = "developer-workstation"; isCi = [bool]$env:CI; ciProvider = $null; runnerName = $null }
    hostIdentity = [ordered]@{ hostName = [System.Net.Dns]::GetHostName(); hostIdentityNote = "Windows measurement host identified by hostname/REP only; no user name, user path or token is recorded." }
    concurrency = [ordered]@{ processCounts = $processCounts; note = $concurrencyNote }; concurrencyNote = $concurrencyNote
    binary = $Exe; binaryBytes = $binary.Length; binaryTimestamp = $binary.LastWriteTime.ToString("o"); binarySha256 = $binarySha256
    rustc = (& rustc --version 2>&1 | Out-String).Trim()
    collectedAt = (Get-Date).ToString("o")
    harnessCommandLine = "pwsh -File preflight/p0-bench/measure-body-memory-windows.ps1 -Exe $Exe -DataDir <windows-temp-data-dir> -OutFile <json> -Reps $Reps -Sizes $Sizes -Cases $Cases"
    samplingMethod = "Windows Get-Process WorkingSet64 / PrivateMemorySize64 / PeakWorkingSet64 / PeakPagedMemorySize64 approximation (§9.3 caveat); write-path peak, NOT the §9.1 idle steady-state budget"
    notes = @(
        "Windows best-effort measurement; WorkingSet64/PeakWorkingSet64 are approximations and are not 1:1 comparable with Linux VmRSS.",
        "The 8 MiB body contract and error codes are unchanged; this harness measures resource usage only.",
        "Failures are recorded as failed cases; memory numbers are never invented."
    )
}
Log "provenance: rep=$Rep os=$osVersion build=$osBuild cpu='$cpuModel' physicalCores=$physicalCores logicalCores=$([Environment]::ProcessorCount) ramMb=$ramMb dataDirFs=$fsType diskType=$diskType sha256=$($binarySha256.Substring(0,16))..."

# --- run cases --------------------------------------------------------------
$caseResults = @()
$failures = @()
foreach ($size in $sizeList) {
    foreach ($mode in $caseModes) {
        for ($repIndex = 1; $repIndex -le $Reps; $repIndex++) {
            $label = ("{0}B-{1}-rep{2}" -f $size, $mode, $repIndex)
            Log "case ${label}: starting"
            $case = [ordered]@{
                caseId = $label; bodyBytes = $size; tokenMode = $mode; rep = $repIndex
                status = "failed"; error = $null
                daemonStart = $null; writeReadiness = $null
                idle = $null; writeAfter = $null; plus1s = $null; plus5s = $null
                write = $null; bodyBytesUtf8 = $null; storedFileBytes = $null; bodyVerified = $false
                writePeakWorkingSetMb = $null; settledWorkingSetMb = $null; restartAfter = $null
                finalStop = $null
            }
            try {
                $start = Start-DaemonForCase
                $case.daemonStart = $start
                if (-not $start.healthy -or $null -eq $start.daemonPid) {
                    $case.error = "daemon did not become healthy: $($start | ConvertTo-Json -Compress -Depth 5)"
                    throw $case.error
                }
                $tokenPath = Join-Path $DataDir ".grain\token"
                if (-not (Test-Path -LiteralPath $tokenPath)) { throw "token file missing after daemon start: $tokenPath" }
                $token = (Get-Content -LiteralPath $tokenPath -Raw).Trim()
                # bounded write-readiness warm-up (excluded from the measured write)
                $warmupSw = [System.Diagnostics.Stopwatch]::StartNew(); $warmupOk = $false; $warmupAttempts = 0; $warmupError = $null
                while ($warmupSw.ElapsedMilliseconds -lt 120000) {
                    $warmupAttempts++
                    $probe = Invoke-McpKbStore -Port $start.port -Token $token -Id 900 -Arguments ([ordered]@{
                            title = "body-memory warmup $repIndex $warmupAttempts"; project = "body-memory-probe"; keywords = @("warmup"); body = "warmup 连接 缓存"
                        })
                    if ($probe.ok) { $warmupOk = $true; break }
                    $warmupError = $probe.error
                    Start-Sleep -Milliseconds 200
                }
                $case.writeReadiness = [ordered]@{ ok = $warmupOk; attempts = $warmupAttempts; waitMs = [int]$warmupSw.ElapsedMilliseconds; lastError = $warmupError }
                if (-not $warmupOk) { throw "daemon writes stayed unavailable: $warmupError" }

                $case.idle = Measure-Steady $start.daemonPid "case-$size-$mode-rep$repIndex/idle"
                $body = New-Body $size $mode
                $case.bodyBytesUtf8 = $body.byteLength
                $marker = "body-memory-$size-$mode-$repIndex-" + (Get-Date).ToString("HHmmssfff")
                $write = Invoke-McpKbStore -Port $start.port -Token $token -Id (1000 + $repIndex) -Arguments ([ordered]@{
                        title = "body memory $marker"; project = "body-memory-probe"
                        keywords = @("body-memory", "$size"); tags = @("body-memory"); body = $body.text
                    })
                $case.write = $write
                if (-not $write.ok) { throw "kb_store failed: $($write.error)" }
                $case.writeAfter = Get-RssSample "case-$size-$mode-rep$repIndex/write-after" $start.daemonPid
                Start-Sleep -Seconds 1; $case.plus1s = Get-RssSample "case-$size-$mode-rep$repIndex/plus1s" $start.daemonPid
                Start-Sleep -Seconds 4; $case.plus5s = Get-RssSample "case-$size-$mode-rep$repIndex/plus5s" $start.daemonPid
                $post = @($case.writeAfter, $case.plus1s, $case.plus5s)
                $case.writePeakWorkingSetMb = ($post | ForEach-Object { $_.peakWorkingSetMb } | Where-Object { $null -ne $_ } | Measure-Object -Maximum).Maximum
                $case.settledWorkingSetMb = $case.plus5s.workingSetMb
                $notePath = if ($write.path) { Join-Path $DataDir $write.path } else { $null }
                if ($notePath -and (Test-Path -LiteralPath $notePath)) {
                    $noteBytes = [System.IO.File]::ReadAllBytes($notePath)
                    $case.storedFileBytes = $noteBytes.Length
                    $noteText = [System.Text.Encoding]::UTF8.GetString($noteBytes)
                    $case.bodyVerified = $noteText.Contains($body.text)
                }
                if ($SkipRestart) {
                    $case.restartAfter = $null
                } else {
                    $case.preRestartStop = Stop-DaemonForCase
                    $restart = Start-DaemonForCase
                    if (-not $restart.healthy) { throw "restart daemon did not become healthy" }
                    $case.restartAfter = Measure-Steady $restart.daemonPid "case-$size-$mode-rep$repIndex/restart-after"
                }
                if (-not $case.bodyVerified) { $case.error = "content-length assertion failed: stored note does not contain the requested body" }
                $case.status = if ($case.bodyVerified) { "pass" } else { "failed" }
            } catch {
                if (-not $case.error) { $case.error = $_.Exception.Message }
                $case.status = "failed"
            } finally {
                $case.finalStop = Stop-DaemonForCase
                if (-not $case.finalStop.processExited -or $case.finalStop.forced) {
                    $case.status = "failed"
                    if (-not $case.error) { $case.error = "daemon did not stop cleanly (exited=$($case.finalStop.processExited) forced=$($case.finalStop.forced))" }
                }
            }
            if ($case.status -ne "pass") { $failures += $label }
            Log ("case {0}: status={1} idleRss={2}MB peakWorkingSet={3}MB settled={4}MB verified={5}" -f `
                    $label, $case.status, ($case.idle.workingSetMedianMb), $case.writePeakWorkingSetMb, $case.settledWorkingSetMb, $case.bodyVerified)
            $caseResults += $case
        }
    }
}

$passCases = @($caseResults | Where-Object { $_.status -eq "pass" })
$cleanStops = @($caseResults | Where-Object { $_.finalStop.processExited -and -not $_.finalStop.forced })
$peaks = @($caseResults | ForEach-Object { $_.writePeakWorkingSetMb } | Where-Object { $null -ne $_ })
$settled = @($caseResults | ForEach-Object { $_.settledWorkingSetMb } | Where-Object { $null -ne $_ })
$maxPeak = if ($peaks.Count -gt 0) { ($peaks | Measure-Object -Maximum).Maximum } else { $null }
$maxSettled = if ($settled.Count -gt 0) { ($settled | Measure-Object -Maximum).Maximum } else { $null }
$allVerified = ($caseResults.Count -gt 0) -and (@($caseResults | Where-Object { -not $_.bodyVerified }).Count -eq 0)
$status = if ($caseResults.Count -gt 0 -and $passCases.Count -eq $caseResults.Count -and $allVerified -and $cleanStops.Count -eq $caseResults.Count) { "pass" } else { "failed" }

function New-ProvisionalBudget($Value, [double]$Target, [string]$Note) {
    return [ordered]@{
        target = "<= $Target MB"; thresholdKind = "expected-provisional"; measured = $Value
        status = if ($null -eq $Value) { "missing" } elseif ($Value -le $Target) { "pass" } else { "fail" }
        note = $Note
    }
}

$result = [ordered]@{
    v = 1
    schema = "grain/residual-body-memory-windows/1"
    kind = "daemon-body-memory"
    platform = "windows"
    status = $status
    statusSemantics = "pass = every case completed on a real daemon through the real HTTP /mcp kb_store path, each write succeeded, the stored note body contained the requested content, and every daemon stopped cleanly. The provisional design-D4 memory budget is reported separately; a budget miss does not turn the raw measurement into a pass. Windows WorkingSet64 is an approximation (best effort)."
    processBoundary = [ordered]@{ kind = "daemon"; description = "Real `grain daemon` process + real stateless HTTP /mcp JSON-RPC write path; `grain bench` is NOT used." }
    contractNote = "Write-path peak memory for legal bodies up to 8 MiB. This is NOT the §9.1 idle steady-state RSS budget and must not be merged with it; the 8 MiB body limit, error codes and storage format are unchanged."
    measurementMethod = [ordered]@{
        writePath = "stateless HTTP /mcp JSON-RPC tools/call kb_store (protocol 2026-07-28, Bearer token from .grain/token); daemon started/stopped by this harness"
        sampling = "Windows Get-Process WorkingSet64/PrivateMemorySize64/PeakWorkingSet64/PeakPagedMemorySize64 at idle (ready+2s, 3x1s), write-after, +1s, +5s, restart-after"
        contentLengthAssertion = "after each write the stored note file is read and checked to contain the requested body text; storedFileBytes is recorded"
        bodyGeneration = "single-token = one long ASCII token; multi-token = repeated mixed CJK+ASCII chunks padded to the exact UTF-8 byte size (best effort)"
        reps = $Reps
        note = "Windows method is a documented WorkingSet64 approximation; not 1:1 comparable with Linux VmRSS."
    }
    provenance = $provenance
    settings = [ordered]@{ path = (Join-Path $DataDir ".grain\settings.json"); daemonStartTimeoutSeconds = 600; daemonPort = "ephemeral port per daemon start" }
    cases = $caseResults
    medians = [ordered]@{
        maxWritePeakWorkingSetMb = $maxPeak
        maxSettledWorkingSetMb = $maxSettled
        caseCount = $caseResults.Count
        passCount = $passCases.Count
        bodySizesBytes = @($sizeList)
    }
    budgetComparison = [ordered]@{
        writePeakWorkingSetMb = New-ProvisionalBudget $maxPeak 256.0 "provisional design-D4 worst-token peak budget (initial 256 MB, adjustable via the actual-threshold review); Windows WorkingSet64 approximation; write-path peak only, NOT the §9.1 idle budget"
        writeSettledWorkingSetMb = New-ProvisionalBudget $maxSettled 128.0 "provisional design-D4 settled budget (initial 128 MB, adjustable via the actual-threshold review); measured +5 s after the write"
    }
    errors = @($caseResults | Where-Object { $_.status -ne "pass" } | ForEach-Object { [ordered]@{ caseId = $_.caseId; error = $_.error } })
    generatedAt = (Get-Date).ToString("o")
    limitations = @(
        "Windows best-effort: WorkingSet64/PrivateMemorySize64/PeakWorkingSet64 approximations (§9.3 caveat); page-cache/mmap pages make WorkingSet64 approximate.",
        "PeakWorkingSet64 is a process-lifetime maximum; the write-after sample is taken after the kb_store response, so a transient peak released before the response can be invisible.",
        "The provisional expected budgets are design-D4 initial values; only the actual-threshold review can change them (docs/architecture.md §9.1).",
        "Windows and Linux numbers are not 1:1 comparable (different memory measurement methods).",
        "RSS includes mmap'd index pages; body-memory numbers are write-path resource evidence, not index-size evidence."
    )
}

$tmp = "$ResultPath.tmp"
$result | ConvertTo-Json -Depth 14 | Set-Content -LiteralPath $tmp -Encoding UTF8
Move-Item -LiteralPath $tmp -Destination $ResultPath -Force
Log "wrote $ResultPath"
Write-Host ""
Write-Host ("RESULT body-memory windows: status={0} cases={1} pass={2} maxWritePeakWorkingSet={3}MB maxSettled={4}MB rep={5}" -f `
        $status, $caseResults.Count, $passCases.Count, $maxPeak, $maxSettled, $Rep)
if ($status -ne "pass") { exit 1 }
