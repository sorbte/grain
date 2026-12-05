# Grain P0 closeout task 5.4: Windows cross-session / RDP single-instance probe.
#
# Behavior:
#   1. Enumerates WTS sessions (`WTSEnumerateSessionsW`) and records them.
#   2. If there is no second interactive/connected session besides the current
#      one, it writes `preflight/results/p0-closeout/ci/windows-cross-session.json`
#      with status="blocked" (环境阻塞、未验证), the session list and the exact
#      repro commands, then exits 2. It does NOT create any scheduled task or
#      fake a pass.
#   3. If a second interactive session exists:
#        - starts a real `grain daemon start` on a temporary data dir (idle
#          loopback port) and waits for /health.ready + indexReady;
#        - writes a tiny helper that runs `grain --data-dir <tmp> daemon start
#          --foreground` and records ITS OWN Windows session id;
#        - creates a one-shot interactive scheduled task (`schtasks /create /it`,
#          i.e. it runs in an interactive user session) and runs it;
#        - asserts the second instance was rejected with E_LOCKED and the error
#          mentions the holding pid, and that the helper's session id differs
#          from the current session id (real cross-session evidence);
#        - always deletes the task, stops the daemon and removes the temp dir.
#
# Evidence: preflight/results/p0-closeout/ci/windows-cross-session.json
#
# Usage:
#   pwsh -File preflight/platform/windows-cross-session-probe.ps1
#   pwsh -File preflight/platform/windows-cross-session-probe.ps1 -KeepDataDir
param(
    [string]$OutFile = "",
    [string]$GrainExe = "",
    [switch]$KeepDataDir
)

$ErrorActionPreference = "Stop"
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if (-not $OutFile) { $OutFile = Join-Path $RepoRoot "preflight\results\p0-closeout\ci\windows-cross-session.json" }
if (-not $GrainExe) { $GrainExe = Join-Path $RepoRoot "target\release\grain.exe" }
$OutDir = Split-Path -Parent $OutFile
$BuildTmp = Join-Path $RepoRoot ".buildtmp"
$startedAll = Get-Date
New-Item -ItemType Directory -Force -Path $OutDir, $BuildTmp | Out-Null

$script:dataDir = $null
$script:daemonStarted = $false
$script:daemonPid = $null
$script:taskName = $null
$script:taskCreated = $false

function Log([string]$Message) {
    Write-Host ("[{0:HH:mm:ss}] {1}" -f (Get-Date), $Message)
}

function Get-FreePort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $chosen = ([System.Net.IPEndPoint]$listener.LocalEndpoint).Port
    $listener.Stop()
    return $chosen
}

# --- WTS session enumeration -------------------------------------------------
$wtsCode = @'
using System;
using System.Runtime.InteropServices;
public static class GrainWts {
    public enum WTS_CONNECTSTATE_CLASS {
        Active = 0, Connected = 1, ConnectQuery = 2, Shadow = 3, Disconnected = 4,
        Idle = 5, Listen = 6, Reset = 7, Down = 8, Init = 9
    }
    [StructLayout(LayoutKind.Sequential)]
    public struct WTS_SESSION_INFO {
        public int SessionId;
        public IntPtr pWinStationName;
        public WTS_CONNECTSTATE_CLASS State;
    }
    [DllImport("wtsapi32.dll", SetLastError = true)]
    public static extern int WTSEnumerateSessionsW(IntPtr hServer, int Reserved, int Version, out IntPtr ppSessionInfo, out int pCount);
    [DllImport("wtsapi32.dll")]
    public static extern void WTSFreeMemory(IntPtr pMemory);
    public static string[] Enumerate() {
        IntPtr buffer;
        int count;
        if (WTSEnumerateSessionsW(IntPtr.Zero, 0, 1, out buffer, out count) == 0) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error(), "WTSEnumerateSessionsW failed");
        }
        try {
            var result = new string[count];
            int size = Marshal.SizeOf(typeof(WTS_SESSION_INFO));
            for (int i = 0; i < count; i++) {
                var info = (WTS_SESSION_INFO)Marshal.PtrToStructure(new IntPtr(buffer.ToInt64() + i * size), typeof(WTS_SESSION_INFO));
                string name = Marshal.PtrToStringUni(info.pWinStationName) ?? "";
                result[i] = info.SessionId + "|" + info.State + "|" + name.Replace("|", "_");
            }
            return result;
        } finally {
            WTSFreeMemory(buffer);
        }
    }
}
'@
$sessionEnumerationError = $null
$sessions = @()
try {
    Add-Type -TypeDefinition $wtsCode -ErrorAction Stop
    foreach ($line in [GrainWts]::Enumerate()) {
        $parts = $line -split '\|', 3
        $sessions += [ordered]@{
            sessionId   = [int]$parts[0]
            state       = $parts[1]
            stationName = $parts[2]
        }
    }
} catch {
    $sessionEnumerationError = $_.Exception.Message
    Log "WTS enumeration failed: $sessionEnumerationError"
}
$currentSessionId = (Get-Process -Id $PID).SessionId
$interactive = @($sessions | Where-Object { $_.state -eq "Active" -or $_.state -eq "Connected" })
$otherInteractive = @($interactive | Where-Object { $_.sessionId -ne $currentSessionId })
Log ("WTS sessions: {0}; current session id: {1}; other interactive/connected sessions: {2}" -f `
        (($sessions | ForEach-Object { "$($_.sessionId):$($_.state):$($_.stationName)" }) -join ", "), $currentSessionId, (($otherInteractive | ForEach-Object { $_.sessionId }) -join ","))

$status = "blocked"
$exitCode = 2
$detail = ""
$probe = [ordered]@{
    run                      = $false
    taskName                 = $null
    taskCreated              = $false
    taskRun                  = $false
    secondSessionId          = $null
    crossSessionVerified     = $false
    holderPid                = $null
    secondInstanceExitCode   = $null
    secondInstanceRejected   = $false
    errorMentionsHolderPid   = $false
    outputTail               = $null
}

function Write-Evidence {
    $record = [ordered]@{
        v                = 1
        kind             = "windows-cross-session-probe"
        task             = "p0-closeout task 5.4 - Windows cross-session/RDP single-instance probe (WTS session enumeration + scheduled interactive task second instance)"
        status           = $status
        statusSemantics  = "pass = a second interactive WTS session existed, a scheduled interactive task launched `grain daemon start --foreground` in a different session id, and it was rejected with E_LOCKED mentioning the holding pid; blocked = no second interactive session (or scheduled-task facility unavailable) so the cross-session behavior is UNVERIFIED, no pass is claimed; failed = the probe ran and did not observe the documented rejection."
        generatedAt      = (Get-Date).ToString("o")
        totalWallMs      = [int]((Get-Date) - $startedAll).TotalMilliseconds
        repoRoot         = $RepoRoot
        gitHead          = (& git -C $RepoRoot rev-parse HEAD 2>$null | Out-String).Trim()
        gitDirtyFiles    = (@(& git -C $RepoRoot status --porcelain 2>$null) | Measure-Object).Count
        host             = [ordered]@{
            os           = [System.Environment]::OSVersion.VersionString
            psVersion    = $PSVersionTable.PSVersion.ToString()
            isRdpSession = ($env:SESSIONNAME -like "RDP*")
            sessionName  = $env:SESSIONNAME
        }
        currentSessionId = $currentSessionId
        sessionEnumerationError = $sessionEnumerationError
        sessions         = $sessions
        interactiveSessionCount = $interactive.Count
        otherInteractiveSessionIds = @($otherInteractive | ForEach-Object { $_.sessionId })
        probe            = $probe
        detail           = $detail
        reproCommands    = @(
            "pwsh -File preflight/platform/windows-cross-session-probe.ps1",
            "pwsh -File preflight/p0-bench/measure-rss-windows.ps1   # any daemon start path: 47821 is used by wslrelay on this host, so use a temp data dir + idle daemon.port",
            "# manual equivalent: start a daemon in session A, then from a second interactive session/RDP:",
            "target\release\grain.exe --data-dir <tmp-data-dir> daemon start --foreground   # expect nonzero exit, E_LOCKED, holder pid in stderr"
        )
        limitations      = @(
            "Requires a second interactive/connected WTS session (e.g. a real RDP logon). CI runners have no interactive desktop session, so this probe is blocked there by design.",
            "Task Scheduler `/IT` tasks run in an interactive user session; the probe records the helper's own Windows session id to prove it ran in a different session. If task scheduling is unavailable (policy/permission), the probe records blocked instead of a pass.",
            "The probe uses a throwaway data directory and idle loopback port; no user vault/notes data is touched.",
            "No environment with a second interactive session was available on this host, so the cross-session pass path is implemented but NOT locally verified; blocked evidence is recorded honestly."
        )
    }
    $record | ConvertTo-Json -Depth 12 | Set-Content -LiteralPath $OutFile -Encoding UTF8
    Log "wrote $OutFile"
    return $record
}

if ($sessionEnumerationError) {
    $detail = "WTSEnumerateSessionsW failed; cannot determine interactive sessions: $sessionEnumerationError"
} elseif ($otherInteractive.Count -eq 0) {
    $detail = "environment blocked: only one interactive/connected WTS session (current id $currentSessionId); a second interactive session (e.g. RDP logon) is required. No pass is claimed - cross-session single-instance remains UNVERIFIED on this host."
    Log "ENVIRONMENT BLOCKED: $detail"
} else {
    # --- real cross-session probe -------------------------------------------
    try {
        if (-not (Test-Path $GrainExe)) { throw "grain release binary missing: $GrainExe (run cargo build -p grain --release --locked)" }
        $script:dataDir = Join-Path $BuildTmp ("grain-cross-session-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
        $grainDir = Join-Path $script:dataDir ".grain"
        New-Item -ItemType Directory -Force -Path $grainDir | Out-Null
        $port = Get-FreePort
        @{ v = 1; values = @{ "daemon.port" = $port; "daemon.startTimeoutSeconds" = 120 } } |
            ConvertTo-Json -Depth 5 | Set-Content -LiteralPath (Join-Path $grainDir "settings.json") -Encoding UTF8
        Log "temporary data dir: $($script:dataDir) (daemon.port=$port)"

        # Holder instance in the current session.
        $startOutput = & $GrainExe --data-dir $script:dataDir daemon start 2>&1 | Out-String
        $startExit = $LASTEXITCODE
        if ($startExit -ne 0) { throw "holder daemon failed to start (exit $startExit): $($startOutput.Trim())" }
        $script:daemonStarted = $true
        $deadline = (Get-Date).AddSeconds(120)
        $health = $null
        while ((Get-Date) -lt $deadline) {
            try {
                $health = Invoke-RestMethod -Uri ("http://127.0.0.1:{0}/health" -f $port) -TimeoutSec 5
                if ($health.ready -and $health.indexReady) { break }
            } catch { $health = $null }
            Start-Sleep -Milliseconds 100
        }
        if (-not ($health -and $health.ready -and $health.indexReady)) { throw "holder daemon did not become ready" }
        $record = Get-Content -LiteralPath (Join-Path $grainDir "daemon.json") -Raw | ConvertFrom-Json
        $script:daemonPid = if ($record.pid) { [int]$record.pid } else { $null }
        $probe.holderPid = $script:daemonPid
        Log "holder daemon pid=$($script:daemonPid) ready"

        # Helper executed by the scheduled task in the second interactive session.
        $probeScript = Join-Path $script:dataDir "probe-second-session.ps1"
        $resultPath = Join-Path $script:dataDir "second-session-result.json"
        $escapedGrain = $GrainExe.Replace("'", "''")
        $escapedData = $script:dataDir.Replace("'", "''")
        $escapedResult = $resultPath.Replace("'", "''")
        $helper = @"
`$ErrorActionPreference = 'Continue'
`$sessionId = (Get-Process -Id `$PID).SessionId
`$out = & '$escapedGrain' --data-dir '$escapedData' daemon start --foreground 2>&1 | Out-String
`$exit = `$LASTEXITCODE
[ordered]@{ sessionId = `$sessionId; exitCode = `$exit; output = `$out; finishedAt = (Get-Date).ToString('o') } |
    ConvertTo-Json -Depth 5 | Set-Content -LiteralPath '$escapedResult' -Encoding UTF8
"@
        Set-Content -LiteralPath $probeScript -Value $helper -Encoding UTF8

        $script:taskName = "GrainCrossSessionProbe-" + [guid]::NewGuid().ToString("N").Substring(0, 8)
        $taskAction = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$probeScript`""
        Log "creating interactive scheduled task $($script:taskName)"
        & schtasks.exe /create /tn $script:taskName /tr $taskAction /sc once /st 23:59 /it /f /rl LIMITED *> $null
        $createExit = $LASTEXITCODE
        if ($createExit -ne 0) {
            $detail = "second interactive session present but scheduled task creation failed (schtasks exit $createExit); cross-session single-instance remains UNVERIFIED"
            $status = "blocked"
            $exitCode = 2
        } else {
            $script:taskCreated = $true
            $probe.taskName = $script:taskName
            $probe.taskCreated = $true
            if (Test-Path $resultPath) { Remove-Item -LiteralPath $resultPath -Force }
            & schtasks.exe /run /tn $script:taskName *> $null
            $runExit = $LASTEXITCODE
            $probe.taskRun = ($runExit -eq 0)
            Log "scheduled task run exit=$runExit; waiting for helper result..."
            $deadline = (Get-Date).AddSeconds(90)
            while ((Get-Date) -lt $deadline -and -not (Test-Path $resultPath)) { Start-Sleep -Milliseconds 200 }
            if (-not (Test-Path $resultPath)) {
                $status = "failed"
                $exitCode = 1
                $detail = "scheduled task produced no helper result within 90s; cross-session rejection could not be observed"
            } else {
                $result = Get-Content -LiteralPath $resultPath -Raw | ConvertFrom-Json
                $probe.secondSessionId = [int]$result.sessionId
                $probe.secondInstanceExitCode = [int]$result.exitCode
                $output = [string]$result.output
                $probe.outputTail = if ($output.Length -gt 2000) { $output.Substring($output.Length - 2000) } else { $output }
                $probe.crossSessionVerified = ($probe.secondSessionId -ne $currentSessionId)
                $probe.secondInstanceRejected = ($probe.secondInstanceExitCode -ne 0) -and ($output -match "E_LOCKED")
                $probe.errorMentionsHolderPid = $null -ne $script:daemonPid -and $output.Contains([string]$script:daemonPid)
                if ($probe.crossSessionVerified -and $probe.secondInstanceRejected -and $probe.errorMentionsHolderPid) {
                    $status = "pass"
                    $exitCode = 0
                    $detail = "second instance in WTS session $($probe.secondSessionId) (current session $currentSessionId) was rejected with E_LOCKED mentioning holder pid $($script:daemonPid)"
                } else {
                    $status = "failed"
                    $exitCode = 1
                    $detail = "cross-session probe did not observe the documented rejection: crossSessionVerified=$($probe.crossSessionVerified) rejected=$($probe.secondInstanceRejected) mentionsHolderPid=$($probe.errorMentionsHolderPid)"
                }
            }
        }
    } catch {
        $status = "failed"
        $exitCode = 1
        $detail = "cross-session probe error: $($_.Exception.Message)"
        Log "FAILED: $detail"
    } finally {
        if ($script:taskCreated -and $script:taskName) {
            & schtasks.exe /delete /tn $script:taskName /f *> $null
            Log "deleted scheduled task $($script:taskName)"
        }
        if ($script:daemonStarted -and $script:dataDir) {
            try {
                & $GrainExe --data-dir $script:dataDir daemon stop *> $null
                if ($script:daemonPid) {
                    for ($i = 0; $i -lt 50; $i++) {
                        if (-not (Get-Process -Id $script:daemonPid -ErrorAction SilentlyContinue)) { break }
                        Start-Sleep -Milliseconds 200
                    }
                }
            } catch { Log "daemon stop failed: $($_.Exception.Message)" }
        }
        if ($script:dataDir -and -not $KeepDataDir) {
            Remove-Item -Recurse -Force $script:dataDir -ErrorAction SilentlyContinue
            Log "removed temporary data dir $($script:dataDir)"
        }
    }
}

$record = Write-Evidence
Write-Host ""
Write-Host ("RESULT windows-cross-session: status={0} sessions={1} current={2} otherInteractive={3}" -f `
        $record.status, $record.sessions.Count, $record.currentSessionId, ($record.otherInteractiveSessionIds -join ","))
if ($record.status -eq "blocked") { Write-Host "ENVIRONMENT BLOCKED: $($record.detail)" }
if ($record.status -eq "pass") { exit 0 }
if ($record.status -eq "blocked") { exit 2 }
exit 1
