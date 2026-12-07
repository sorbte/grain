#!/usr/bin/env pwsh
<#
.SYNOPSIS
    Collects the p2-disk-quota acceptance evidence on Windows (pwsh 7).

.DESCRIPTION
    Runs the real `grain` binary against a throw-away data directory and records:
      - `disk usage --json` / human output (healthy, over limit, below limit),
      - `doctor check` healthy + `drift_over_limit` / `free_space_low` (exit codes),
      - the `storage.minFreeBytes` write pre-check refusal (`E_IO disk_full`) and
        residue checks (no entry file / no object / no vault entry),
      - `disk usage` read-only semantics on an empty data directory,
      - the focused `cargo test` unit evidence for the write pre-check
        (no file/object/authority row/intent).

    Every output file is sanitized: the local work/data paths, home directory and
    user name are replaced with `<path>` / `<home>` / `<user>` placeholders, so
    no machine-specific path is stored in the repository (AGENTS.md §3).

    Nothing here touches the real user vault/notes/secrets: all data directories
    are created under `-WorkRoot`. Vault-backed refusal uses the debug-build test
    hooks (in-memory keyring, temporary agent dir, low KDF), never the OS
    credential store.

.PARAMETER GrainBin
    Path to the built `grain` binary. Defaults to `<repo>/target/debug/grain(.exe)`.

.PARAMETER OutDir
    Evidence output directory. Defaults to `preflight/results/p2-disk-quota`
    (relative to the repository root).

.PARAMETER WorkRoot
    Writable temporary root for data directories. Defaults to a fresh directory
    under the system temp path. This script makes that directory private (owner
    only) so Grain's data-directory permission checks accept it.

.PARAMETER SkipCargoChecks
    Skips the focused `cargo test` cases (evidence file is then not written).

.PARAMETER SkipAclAdjustment
    Skips making `-WorkRoot` owner-private (only for environments where the ACL
    reset is unavailable; Grain's data-directory permission check then has to
    pass for inherited ACLs on its own).

.PARAMETER KeepWorkRoot
    Keeps the temporary work root for debugging instead of deleting it.

.EXAMPLE
    pwsh -File preflight/p2-disk-quota/collect-evidence.ps1

.EXAMPLE
    pwsh -File preflight/p2-disk-quota/collect-evidence.ps1 -WorkRoot <writable-local-temp>
#>
[CmdletBinding()]
param(
    [string]$GrainBin,
    [string]$OutDir = 'preflight/results/p2-disk-quota',
    [string]$WorkRoot,
    [switch]$SkipCargoChecks,
    [switch]$SkipAclAdjustment,
    [switch]$KeepWorkRoot
)

$ErrorActionPreference = 'Stop'
# Native-command output (e.g. Rust `E_IO` stderr messages) is UTF-8. A fresh
# pwsh process on a non-UTF-8 console code page would decode it with the OEM
# code page and store mojibake in the evidence, so force UTF-8 here.
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$exeName = if ($IsWindows -or $env:OS -eq 'Windows_NT') { 'grain.exe' } else { 'grain' }
if (-not $GrainBin) {
    $GrainBin = Join-Path $script:RepoRoot "target/debug/$exeName"
}
$script:GrainBin = (Resolve-Path -LiteralPath $GrainBin -ErrorAction Stop).Path

if (-not [System.IO.Path]::IsPathRooted($OutDir)) {
    $OutDir = Join-Path $script:RepoRoot $OutDir
}
$script:OutDir = [System.IO.Path]::GetFullPath($OutDir)
New-Item -ItemType Directory -Force -Path $script:OutDir | Out-Null

if (-not $WorkRoot) {
    $WorkRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("grain-p2-disk-quota-" + [guid]::NewGuid().ToString('N'))
}
$script:WorkRoot = [System.IO.Path]::GetFullPath($WorkRoot)
New-Item -ItemType Directory -Force -Path $script:WorkRoot | Out-Null

# The data directories must be private (owner/SYSTEM/Administrators only):
# Grain rejects broad DACLs, and inherited ACEs from a shared temp root would
# make every engine open fail with `permissions_not_private`.
if (($IsWindows -or $env:OS -eq 'Windows_NT') -and -not $SkipAclAdjustment) {
    try {
        & icacls $script:WorkRoot /inheritance:r `
            /grant:r "$($env:USERNAME):(OI)(CI)F" "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" *> $null
    } catch {
        Write-Warning "icacls on WorkRoot failed (continuing): $($_.Exception.Message)"
    }
}

# Debug-build test hooks: in-memory keyring + temporary agent dir + fast KDF.
# None of these touch real machine-level credentials.
$env:GRAIN_TEST_VAULT_KEYRING = 'memory'
$env:GRAIN_TEST_VAULT_AGENT_DIR = Join-Path $script:WorkRoot 'agent-dir'
$env:GRAIN_TEST_VAULT_KDF = 'low'
New-Item -ItemType Directory -Force -Path $env:GRAIN_TEST_VAULT_AGENT_DIR | Out-Null
$env:TEMP = Join-Path $script:WorkRoot 'tmp'
$env:TMP = $env:TEMP
New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null

$script:DataDir = Join-Path $script:WorkRoot 'data'
$script:EmptyDataDir = Join-Path $script:WorkRoot 'empty-data'
New-Item -ItemType Directory -Force -Path $script:DataDir | Out-Null
New-Item -ItemType Directory -Force -Path $script:EmptyDataDir | Out-Null

# Give every data dir its own free daemon port so parallel temp daemons cannot
# collide on the default port (47821).
function New-FreePort {
    $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $port = [int]$listener.LocalEndpoint.Port
    $listener.Stop()
    return $port
}

function Initialize-DataDirPort([string]$DataDir) {
    $grainDir = Join-Path $DataDir '.grain'
    New-Item -ItemType Directory -Force -Path $grainDir | Out-Null
    $port = New-FreePort
    [System.IO.File]::WriteAllText(
        (Join-Path $grainDir 'settings.json'),
        ('{"v":1,"values":{"daemon.port":' + $port + '}}'),
        [System.Text.UTF8Encoding]::new($false)
    )
}

Initialize-DataDirPort $script:DataDir
Initialize-DataDirPort $script:EmptyDataDir

$script:StdoutPath = Join-Path $script:WorkRoot 'stdout.txt'
$script:StderrPath = Join-Path $script:WorkRoot 'stderr.txt'

# ---------------------------------------------------------------------------
# Sanitization + helpers
# ---------------------------------------------------------------------------
$script:SanitizeValues = @(
    @{ Value = $script:GrainBin; Replacement = '<grain-bin>' },
    @{ Value = $script:RepoRoot; Replacement = '<repo>' },
    @{ Value = $script:WorkRoot; Replacement = '<path>' },
    @{ Value = $script:DataDir; Replacement = '<path>' },
    @{ Value = $script:EmptyDataDir; Replacement = '<path>' },
    @{ Value = $env:TEMP; Replacement = '<path>' },
    @{ Value = $env:USERPROFILE; Replacement = '<home>' },
    @{ Value = $env:USERNAME; Replacement = '<user>' }
) | Where-Object { $_.Value -and $_.Value.Length -gt 3 } | Sort-Object { $_.Value.Length } -Descending

function Protect-Text([string]$Text) {
    if ($null -eq $Text) { return '' }
    foreach ($pair in $script:SanitizeValues) {
        $escaped = $pair.Value.Replace('\', '\\')
        $Text = $Text.Replace($escaped, $pair.Replacement)
        $Text = $Text.Replace($pair.Value.Replace('\', '/'), $pair.Replacement)
        $Text = $Text.Replace($pair.Value, $pair.Replacement)
    }
    return $Text
}

$script:Checks = [System.Collections.Generic.List[object]]::new()
function Add-Check([string]$Name, [bool]$Pass, [string]$Detail) {
    $script:Checks.Add([pscustomobject]@{
        name   = $Name
        pass   = $Pass
        detail = (Protect-Text $Detail)
    })
    $label = if ($Pass) { 'PASS' } else { 'FAIL' }
    Write-Host ("[{0}] {1} - {2}" -f $label, $Name, (Protect-Text $Detail))
}

function Write-Evidence([string]$Name, [string]$Text) {
    [System.IO.File]::WriteAllText(
        (Join-Path $script:OutDir $Name),
        (Protect-Text $Text),
        [System.Text.UTF8Encoding]::new($false)
    )
}

function Invoke-GrainAt {
    param(
        [string]$DataDir,
        [string[]]$Arguments,
        [string]$StdinText
    )
    if ($PSBoundParameters.ContainsKey('StdinText')) {
        $StdinText | & $script:GrainBin --data-dir $DataDir @Arguments 1> $script:StdoutPath 2> $script:StderrPath
    } else {
        & $script:GrainBin --data-dir $DataDir @Arguments 1> $script:StdoutPath 2> $script:StderrPath
    }
    $code = $LASTEXITCODE
    return [pscustomobject]@{
        ExitCode = $code
        Stdout   = [System.IO.File]::ReadAllText($script:StdoutPath)
        Stderr   = [System.IO.File]::ReadAllText($script:StderrPath)
    }
}

function Invoke-Grain {
    param([string[]]$Arguments, [string]$StdinText)
    return Invoke-GrainAt -DataDir $script:DataDir -Arguments $Arguments -StdinText $StdinText
}

# Stop one throw-away daemon started for this evidence run. `grain daemon stop`
# is the normal path; if it does not exit within 10 s the exact pid recorded in
# that temp data dir's `daemon.json` is force-stopped (never a user daemon).
function Stop-TempDaemon([string]$DataDir) {
    $recordPath = Join-Path $DataDir '.grain/daemon.json'
    $daemonPid = $null
    try {
        if (Test-Path -LiteralPath $recordPath) {
            $record = [System.IO.File]::ReadAllText($recordPath) | ConvertFrom-Json
            $daemonPid = $record.pid
        }
    } catch { }
    try {
        Invoke-GrainAt -DataDir $DataDir -Arguments @('daemon', 'stop') | Out-Null
    } catch { }
    if ($null -ne $daemonPid) {
        $deadline = (Get-Date).AddSeconds(10)
        while ((Get-Date) -lt $deadline) {
            if (-not (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue)) { break }
            Start-Sleep -Milliseconds 200
        }
        if (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue) {
            Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue
        }
    }
}

function ConvertFrom-JsonText([string]$Text, [string]$What) {
    $trimmed = $Text.Trim()
    if (-not $trimmed.StartsWith('{')) {
        throw "$What is not a JSON object: $trimmed"
    }
    return $trimmed | ConvertFrom-Json -Depth 20
}

function Get-Issue($Report, [string]$Code) {
    if ($null -eq $Report -or $null -eq $Report.issues) { return $null }
    return $Report.issues | Where-Object { $_.code -eq $Code } | Select-Object -First 1
}

function Test-Text([string]$Text, [string]$Pattern) {
    return [bool]($Text -match $Pattern)
}

# ---------------------------------------------------------------------------
# Evidence collection
# ---------------------------------------------------------------------------
$fatal = $null
$grainVersion = (& $script:GrainBin --version 2>&1 | Out-String).Trim()
$commit = ''
try {
    $commit = (& git -C $script:RepoRoot rev-parse --short HEAD 2>$null | Out-String).Trim()
} catch {
    $commit = ''
}
$worktreeDirty = $false
try {
    $worktreeStatus = @(& git -C $script:RepoRoot status --porcelain 2>$null)
    $worktreeDirty = $worktreeStatus.Count -gt 0
} catch {
    $worktreeDirty = $false
}

try {
    # --- 1. Healthy `disk usage`: quota fields, read-only, human limits -----
    $disk = Invoke-Grain @('disk', 'usage', '--json')
    Write-Evidence 'disk-usage-healthy.json' $disk.Stdout
    $diskJson = $null
    try { $diskJson = ConvertFrom-JsonText $disk.Stdout 'disk usage --json' } catch { Add-Check 'healthy.disk_usage_json' $false $_.Exception.Message }
    Add-Check 'healthy.disk_usage_exit_0' ($disk.ExitCode -eq 0) "exitCode=$($disk.ExitCode)"
    if ($diskJson) {
        $missing = @()
        foreach ($field in @('dataDir', 'notes', 'secrets', 'authority', 'objects', 'index', 'audit',
                'drift', 'trash', 'shares', 'backup', 'freeBytes', 'quota')) {
            if ($null -eq $diskJson.PSObject.Properties[$field]) { $missing += $field }
        }
        Add-Check 'healthy.old_fields_and_quota_present' ($missing.Count -eq 0) ("missing=" + ($missing -join ','))
        $quota = $diskJson.quota
        Add-Check 'healthy.quota_categories' ($null -ne $quota.trash -and $null -ne $quota.drift -and
            $null -ne $quota.storage -and $null -ne $quota.backup) 'trash/drift/storage/backup present'
        Add-Check 'healthy.min_free_bytes_default' ($quota.storage.minFreeBytes -eq 268435456) "minFreeBytes=$($quota.storage.minFreeBytes)"
        Add-Check 'healthy.no_over_or_below' ($quota.trash.over -eq $false -and $quota.drift.over -eq $false -and
            $quota.storage.below -eq $false) 'over=false below=false'
        Add-Check 'healthy.backup_limits' ($quota.backup.maxBytes -eq 137438953472 -and
            $quota.backup.partMaxBytes -eq 2147483648 -and $quota.backup.maxParts -eq 64) '128 GiB / 2 GiB / 64'
    }
    Add-Check 'healthy.read_only_no_skeleton' (-not (Test-Path (Join-Path $script:DataDir 'notes')) -and
        -not (Test-Path (Join-Path $script:DataDir 'secrets'))) 'notes/ 与 secrets/ 未被创建'

    $human = Invoke-Grain @('disk', 'usage')
    Write-Evidence 'disk-usage-healthy-human.txt' ("exitCode={0}`n---stdout---`n{1}---stderr---`n{2}" -f $human.ExitCode, $human.Stdout, $human.Stderr)
    Add-Check 'healthy.human_limits' ((Test-Text $human.Stdout 'minFreeBytes=256\.0 MiB') -and
        (Test-Text $human.Stdout 'trash:') -and (Test-Text $human.Stdout 'drift:')) 'human 展示限额'
    Add-Check 'healthy.human_no_markers' (-not (Test-Text $human.Stdout 'over limit') -and
        -not (Test-Text $human.Stdout 'below limit') -and -not (Test-Text $human.Stdout 'grain trash purge')) '健康输出无超限标记'

    $doctor = Invoke-Grain @('doctor', 'check', '--json')
    Write-Evidence 'doctor-healthy.json' $doctor.Stdout
    $doctorJson = $null
    try { $doctorJson = ConvertFrom-JsonText $doctor.Stdout 'doctor check --json' } catch { }
    Add-Check 'healthy.doctor_exit_0' ($doctor.ExitCode -eq 0 -and $null -ne $doctorJson -and $doctorJson.ok -eq $true) "exitCode=$($doctor.ExitCode)"

    # --- 2. Drift over limit -------------------------------------------------
    $evidenceDir = Join-Path $script:DataDir '.grain/drift/20260101T000000Z/notes'
    New-Item -ItemType Directory -Force -Path $evidenceDir | Out-Null
    $evidenceFile = Join-Path $evidenceDir 'a.md'
    [System.IO.File]::WriteAllText($evidenceFile, 'evidence-batch-over-limit')
    $evidenceHash = (Get-FileHash $evidenceFile -Algorithm SHA256).Hash

    $setDrift = Invoke-Grain @('settings', 'set', 'drift.maxBytes', '1')
    Add-Check 'over.set_drift_limit' ($setDrift.ExitCode -eq 0) "exitCode=$($setDrift.ExitCode)"

    $over = Invoke-Grain @('disk', 'usage', '--json')
    Write-Evidence 'disk-usage-over.json' $over.Stdout
    $overJson = $null
    try { $overJson = ConvertFrom-JsonText $over.Stdout 'disk usage over --json' } catch { }
    Add-Check 'over.disk_usage_exit_0' ($over.ExitCode -eq 0) "exitCode=$($over.ExitCode)（超限仍退 0）"
    if ($overJson) {
        Add-Check 'over.quota_trash_drift_flags' ($overJson.quota.drift.over -eq $true -and
            $overJson.quota.drift.maxBytes -eq 1 -and $overJson.quota.drift.usedBytes -gt 1) `
            "drift.usedBytes=$($overJson.quota.drift.usedBytes) maxBytes=$($overJson.quota.drift.maxBytes)"
    }

    $overHuman = Invoke-Grain @('disk', 'usage')
    Write-Evidence 'disk-usage-over-human.txt' ("exitCode={0}`n---stdout---`n{1}---stderr---`n{2}" -f $overHuman.ExitCode, $overHuman.Stdout, $overHuman.Stderr)
    Add-Check 'over.human_markers' ((Test-Text $overHuman.Stdout 'over limit') -and
        (Test-Text $overHuman.Stdout 'grain drift purge')) "exitCode=$($overHuman.ExitCode)"

    $doctorOver = Invoke-Grain @('doctor', 'check', '--json')
    Write-Evidence 'doctor-drift-over.json' ("exitCode={0}`n{1}" -f $doctorOver.ExitCode, $doctorOver.Stdout)
    $doctorOverJson = $null
    try { $doctorOverJson = ConvertFrom-JsonText $doctorOver.Stdout 'doctor check (drift)' } catch { }
    $driftIssue = Get-Issue $doctorOverJson 'drift_over_limit'
    Add-Check 'over.doctor_exit_3' ($doctorOver.ExitCode -eq 3) "exitCode=$($doctorOver.ExitCode)"
    Add-Check 'over.doctor_finding' ($null -ne $driftIssue) 'drift_over_limit'
    if ($driftIssue) {
        Add-Check 'over.doctor_details' ($driftIssue.details.maxBytes -eq 1 -and $driftIssue.details.bytes -gt 1 -and
            $driftIssue.details.keepDays -eq 30) ("bytes=$($driftIssue.details.bytes) maxBytes=$($driftIssue.details.maxBytes) keepDays=$($driftIssue.details.keepDays)")
        Add-Check 'over.doctor_message_remediation' (Test-Text $driftIssue.message 'grain drift purge') $driftIssue.message
    }

    $doctorFix = Invoke-Grain @('doctor', 'check', '--fix-acl', '--json')
    Write-Evidence 'doctor-drift-over-fix-acl.json' ("exitCode={0}`n{1}" -f $doctorFix.ExitCode, $doctorFix.Stdout)
    $doctorFixJson = $null
    try { $doctorFixJson = ConvertFrom-JsonText $doctorFix.Stdout 'doctor check --fix-acl' } catch { }
    Add-Check 'over.fix_acl_keeps_finding' ($doctorFix.ExitCode -eq 3 -and
        $null -ne (Get-Issue $doctorFixJson 'drift_over_limit')) "exitCode=$($doctorFix.ExitCode)"
    Add-Check 'over.doctor_read_only' ((Get-FileHash $evidenceFile -Algorithm SHA256).Hash -eq $evidenceHash) '漂移留证字节未变'

    # --- 3. Free space below `storage.minFreeBytes` --------------------------
    $setMin = Invoke-Grain @('settings', 'set', 'storage.minFreeBytes', '1099511627776')
    Add-Check 'below.set_min_free' ($setMin.ExitCode -eq 0) "exitCode=$($setMin.ExitCode)"

    $below = Invoke-Grain @('disk', 'usage', '--json')
    Write-Evidence 'disk-usage-below.json' $below.Stdout
    $belowJson = $null
    try { $belowJson = ConvertFrom-JsonText $below.Stdout 'disk usage below --json' } catch { }
    Add-Check 'below.disk_usage_exit_0' ($below.ExitCode -eq 0) "exitCode=$($below.ExitCode)（低空间仍退 0）"
    if ($belowJson) {
        Add-Check 'below.quota_flag' ($belowJson.quota.storage.below -eq $true -and
            $belowJson.quota.storage.minFreeBytes -eq 1099511627776) `
            "below=$($belowJson.quota.storage.below) freeBytes=$($belowJson.quota.storage.freeBytes)"
    }

    $belowHuman = Invoke-Grain @('disk', 'usage')
    Write-Evidence 'disk-usage-below-human.txt' ("exitCode={0}`n---stdout---`n{1}---stderr---`n{2}" -f $belowHuman.ExitCode, $belowHuman.Stdout, $belowHuman.Stderr)
    Add-Check 'below.human_markers' ((Test-Text $belowHuman.Stdout 'below limit') -and
        (Test-Text $belowHuman.Stdout 'storage\.minFreeBytes')) "exitCode=$($belowHuman.ExitCode)"

    $doctorBelow = Invoke-Grain @('doctor', 'check', '--json')
    Write-Evidence 'doctor-free-space-low.json' ("exitCode={0}`n{1}" -f $doctorBelow.ExitCode, $doctorBelow.Stdout)
    $doctorBelowJson = $null
    try { $doctorBelowJson = ConvertFrom-JsonText $doctorBelow.Stdout 'doctor check (free space)' } catch { }
    $freeIssue = Get-Issue $doctorBelowJson 'free_space_low'
    Add-Check 'below.doctor_exit_3' ($doctorBelow.ExitCode -eq 3) "exitCode=$($doctorBelow.ExitCode)"
    Add-Check 'below.doctor_finding' ($null -ne $freeIssue) 'free_space_low'
    if ($freeIssue) {
        Add-Check 'below.doctor_details' ($freeIssue.details.freeBytes -lt 1099511627776 -and
            $freeIssue.details.minFreeBytes -eq 1099511627776) `
            "freeBytes=$($freeIssue.details.freeBytes) minFreeBytes=$($freeIssue.details.minFreeBytes)"
    }

    # --- 3b. `drift restore` write pre-check (W-2) ---------------------------
    # The evidence batch injected in step 2 is a real evidence file and the
    # target note does not exist yet, so without the pre-check `drift restore`
    # would write it. Under the 1 TiB threshold it must fail with E_IO and leave
    # no note file/authority row/intent (same mode as `trash restore`).
    $driftRestore = Invoke-Grain @('drift', 'restore', '20260101T000000Z', 'notes/a.md')
    Write-Evidence 'drift-restore-refusal.json' ("exitCode={0}`n---stdout---`n{1}---stderr---`n{2}" -f $driftRestore.ExitCode, $driftRestore.Stdout, $driftRestore.Stderr)
    $restoredNote = Join-Path $script:DataDir 'notes/a.md'
    Add-Check 'drift_restore.refused_exit_3_e_io' ($driftRestore.ExitCode -eq 3 -and
        (Test-Text $driftRestore.Stderr 'E_IO')) "exitCode=$($driftRestore.ExitCode)"
    Add-Check 'drift_restore.actionable_message' ((Test-Text $driftRestore.Stderr '磁盘剩余空间不足') -and
        (Test-Text $driftRestore.Stderr 'storage\.minFreeBytes')) 'stderr 含可操作说明'
    Add-Check 'drift_restore.no_note_file' (-not (Test-Path -LiteralPath $restoredNote)) `
        "noteFileExists=$(Test-Path -LiteralPath $restoredNote)"

    # --- 4. Write pre-check: `secret set` rejected with E_IO disk_full -------
    # The vault-backed path is the CLI content-write surface available to a
    # human operator; it goes through the same `Engine::secret_set` pre-check.
    # Passwords/payloads only ever arrive on stdin; the one-time recovery code
    # printed by `vault init` is deliberately not captured into evidence.
    $password = 'Correct-Horse-Battery-Staple-9!'
    $init = Invoke-Grain @('vault', 'init', '--password-stdin') -StdinText $password
    Add-Check 'write.vault_init' ($init.ExitCode -eq 0) "exitCode=$($init.ExitCode)（stdout 丢弃：含一次性恢复码）"
    $unlock = Invoke-Grain @('vault', 'unlock', '--password-stdin') -StdinText $password
    Add-Check 'write.vault_unlock' ($unlock.ExitCode -eq 0) "exitCode=$($unlock.ExitCode)"

    $payload = '{"v":1,"fields":[{"key":"token","value":"sentinel-not-a-real-secret"}]}'
    $refusal = Invoke-Grain @('secret', 'set', 'p2-disk-quota-evidence', '--fields-stdin') -StdinText $payload
    Write-Evidence 'write-precheck-refusal.json' ("exitCode={0}`n---stdout---`n{1}---stderr---`n{2}" -f $refusal.ExitCode, $refusal.Stdout, $refusal.Stderr)
    # `secret set` is a write command (no `--json`): the stable E_IO code and the
    # actionable message are on stderr. `context.reason=disk_full` is asserted by
    # the focused core test evidence below (`DISK_QUOTA_EVIDENCE` lines).
    Add-Check 'write.refused_exit_3_e_io' ($refusal.ExitCode -eq 3 -and (Test-Text $refusal.Stderr 'E_IO')) `
        "exitCode=$($refusal.ExitCode)"
    Add-Check 'write.actionable_message' ((Test-Text $refusal.Stderr '磁盘剩余空间不足') -and
        (Test-Text $refusal.Stderr 'storage\.minFreeBytes')) 'stderr 含可操作说明'
    Add-Check 'write.no_stdout' ([string]::IsNullOrWhiteSpace($refusal.Stdout)) '失败时 stdout 为空'

    $secretDir = Join-Path $script:DataDir 'secrets'
    $secretFiles = @(Get-ChildItem -Path $secretDir -Filter '*.md' -File -ErrorAction SilentlyContinue)
    $objectDir = Join-Path $script:DataDir '.grain/authority/objects'
    $objectFiles = @(Get-ChildItem -Path $objectDir -Recurse -File -ErrorAction SilentlyContinue)
    $vaultList = Invoke-Grain @('vault', 'list', '--json')
    $vaultListJson = $null
    try { $vaultListJson = ConvertFrom-JsonText $vaultList.Stdout 'vault list --json' } catch { }
    $residue = @(
        "secretEntryFiles=$($secretFiles.Count)",
        "objectFiles=$($objectFiles.Count)",
        "vaultListExitCode=$($vaultList.ExitCode)",
        "vaultListTotal=$($vaultListJson.total)",
        "notesDirExists=$(Test-Path (Join-Path $script:DataDir 'notes'))",
        "secretsDirEntries=$(@(Get-ChildItem -Path $secretDir -ErrorAction SilentlyContinue).Count)"
    ) -join "`n"
    Write-Evidence 'write-precheck-residue.txt' $residue
    Add-Check 'write.no_entry_file' ($secretFiles.Count -eq 0) "secretEntryFiles=$($secretFiles.Count)"
    Add-Check 'write.no_object' ($objectFiles.Count -eq 0) "objectFiles=$($objectFiles.Count)"
    Add-Check 'write.no_vault_entry' ($null -ne $vaultListJson -and $vaultListJson.total -eq 0) "vaultEntries=$($vaultListJson.total)"

    # --- 5. Zero disables the check -----------------------------------------
    $reset = Invoke-Grain @('settings', 'set', 'storage.minFreeBytes', '0')
    Add-Check 'zero.reset' ($reset.ExitCode -eq 0) "exitCode=$($reset.ExitCode)"
    $written = Invoke-Grain @('secret', 'set', 'p2-disk-quota-evidence', '--fields-stdin') -StdinText $payload
    $entryFile = Join-Path $script:DataDir 'secrets/p2-disk-quota-evidence.md'
    Add-Check 'zero.write_succeeds' ($written.ExitCode -eq 0 -and (Test-Path -LiteralPath $entryFile)) `
        "exitCode=$($written.ExitCode) entryExists=$(Test-Path -LiteralPath $entryFile)"

    # --- 6. Focused cargo evidence for zero-residue unit assertions ----------
    if (-not $SkipCargoChecks) {
        Push-Location $script:RepoRoot
        try {
            $cargoLog = [System.Collections.Generic.List[string]]::new()
            $cargoLog.Add("cargo test -p grain-core --lib engine::write::tests::write_precheck")
            $cargoOut = & cargo test -p grain-core --lib 'engine::write::tests::write_precheck' -- --nocapture 2>&1
            $cargoCode = $LASTEXITCODE
            $cargoLog.AddRange([string[]]$cargoOut)
            $cargoLog.Add("exitCode=$cargoCode")
            Add-Check 'zero_residue.core_write_precheck_tests' ($cargoCode -eq 0) "exitCode=$cargoCode"

            $cargoLog.Add("")
            $cargoLog.Add("cargo test -p grain-core --lib secret_set_respects_the_write_space_precheck")
            $cargoOut2 = & cargo test -p grain-core --lib 'secret_set_respects_the_write_space_precheck' -- --nocapture 2>&1
            $cargoCode2 = $LASTEXITCODE
            $cargoLog.AddRange([string[]]$cargoOut2)
            $cargoLog.Add("exitCode=$cargoCode2")
            Add-Check 'zero_residue.core_secret_precheck_test' ($cargoCode2 -eq 0) "exitCode=$cargoCode2"

            $cargoLog.Add("")
            $cargoLog.Add("cargo test -p grain-core --lib drift_restore_respects_the_write_space_precheck")
            $cargoOut3 = & cargo test -p grain-core --lib 'drift_restore_respects_the_write_space_precheck' -- --nocapture 2>&1
            $cargoCode3 = $LASTEXITCODE
            $cargoLog.AddRange([string[]]$cargoOut3)
            $cargoLog.Add("exitCode=$cargoCode3")
            Add-Check 'zero_residue.core_drift_restore_precheck_test' ($cargoCode3 -eq 0) "exitCode=$cargoCode3"

            $cargoLog.Add("")
            $cargoLog.Add("cargo test -p grain-core --lib purge_uses_effective_settings_without_engine_restart")
            $cargoOut4 = & cargo test -p grain-core --lib 'purge_uses_effective_settings_without_engine_restart' -- --nocapture 2>&1
            $cargoCode4 = $LASTEXITCODE
            $cargoLog.AddRange([string[]]$cargoOut4)
            $cargoLog.Add("exitCode=$cargoCode4")
            Add-Check 'settings.purge_uses_effective_settings' ($cargoCode4 -eq 0) "exitCode=$cargoCode4"

            $storeEvidence = ($cargoLog | Where-Object { $_ -match 'DISK_QUOTA_EVIDENCE store' } | Select-Object -First 1)
            Add-Check 'write.context_reason_disk_full' ($null -ne $storeEvidence -and $storeEvidence -match 'reason=disk_full') `
                "core evidence: $storeEvidence"
            $driftEvidence = ($cargoLog | Where-Object { $_ -match 'DISK_QUOTA_EVIDENCE drift_restore' } | Select-Object -First 1)
            Add-Check 'drift_restore.context_reason_disk_full' ($null -ne $driftEvidence -and
                $driftEvidence -match 'reason=disk_full' -and $driftEvidence -match 'noteFile=false') `
                "core evidence: $driftEvidence"
            Write-Evidence 'write-precheck-core-tests.log' ($cargoLog -join "`n")
        } finally {
            Pop-Location
        }
    }

    # --- 7. Empty data directory: read-only `disk usage` ---------------------
    try {
        # S-4: the read-only command may create `.grain/` runtime dirs but must
        # not create or rewrite `settings.json`.
        $emptySettingsPath = Join-Path $script:EmptyDataDir '.grain/settings.json'
        $emptySettingsBefore = (Get-FileHash -LiteralPath $emptySettingsPath -Algorithm SHA256).Hash
        $emptyDisk = Invoke-GrainAt -DataDir $script:EmptyDataDir -Arguments @('disk', 'usage', '--json')
        $emptySettingsAfter = (Get-FileHash -LiteralPath $emptySettingsPath -Algorithm SHA256).Hash
        Write-Evidence 'empty-data-dir-readonly.json' $emptyDisk.Stdout
        $emptyJson = $null
        try { $emptyJson = ConvertFrom-JsonText $emptyDisk.Stdout 'empty disk usage --json' } catch { }
        $emptyNotes = Test-Path (Join-Path $script:EmptyDataDir 'notes')
        $emptySecrets = Test-Path (Join-Path $script:EmptyDataDir 'secrets')
        $quotaPresent = $null -ne $emptyJson -and $null -ne $emptyJson.quota
        $oldFieldCount = 0
        if ($null -ne $emptyJson) {
            $oldFieldCount = @('dataDir', 'notes', 'secrets', 'authority', 'objects', 'index', 'audit',
                'drift', 'trash', 'shares', 'backup', 'freeBytes') |
                Where-Object { $null -ne $emptyJson.PSObject.Properties[$_] } |
                Measure-Object | Select-Object -ExpandProperty Count
        }
        $emptyText = @(
            "exitCode=$($emptyDisk.ExitCode)",
            "notesDirExists=$emptyNotes",
            "secretsDirExists=$emptySecrets",
            "quotaPresent=$quotaPresent",
            "oldFieldCount=$oldFieldCount",
            "settingsHashBefore=$emptySettingsBefore",
            "settingsHashAfter=$emptySettingsAfter",
            "stderr=$($emptyDisk.Stderr.Trim())"
        ) -join "`n"
        Write-Evidence 'empty-data-dir-readonly.txt' $emptyText
        Add-Check 'empty.exit_0' ($emptyDisk.ExitCode -eq 0) "exitCode=$($emptyDisk.ExitCode)"
        Add-Check 'empty.read_only_no_skeleton' (-not $emptyNotes -and -not $emptySecrets) "notesExists=$emptyNotes secretsExists=$emptySecrets"
        Add-Check 'empty.settings_unchanged' ($emptySettingsBefore -eq $emptySettingsAfter) 'settings.json 哈希未变'
        Add-Check 'empty.quota_present_and_old_fields' ($quotaPresent -and $oldFieldCount -eq 12) "quotaPresent=$quotaPresent oldFieldCount=$oldFieldCount"
    } catch {
        Add-Check 'empty.collect' $false $_.Exception.Message
    }
} catch {
    Add-Check 'harness.unexpected_error' $false $_.Exception.ToString()
    $fatal = $_
} finally {
    Stop-TempDaemon $script:DataDir
    Stop-TempDaemon $script:EmptyDataDir
    $failed = @($script:Checks | Where-Object { -not $_.pass })
    $summary = [pscustomobject]@{
        change          = 'p2-disk-quota'
        generatedAt     = (Get-Date).ToUniversalTime().ToString('o')
        grainVersion    = (Protect-Text $grainVersion)
        sourceBaseCommit = $commit
        worktreeDirty   = $worktreeDirty
        grainBin        = '<grain-bin>'
        passed          = ($script:Checks.Count - $failed.Count)
        failed          = $failed.Count
        checks          = $script:Checks
        unverified      = @(
            '真实 ENOSPC（写满磁盘）未注入：写前拒绝用 storage.minFreeBytes=1 TiB 于临时卷复现（不伪造为已验证）',
            'Windows NTFS 磁盘配额/限额策略不在支持范围（不承诺）',
            'backup import merge/replace 的实际接线属依赖 change p2-backup-restore（其任务 9.5）；本 change 只验收可复用的 Engine::ensure_write_space() 入口'
        )
    }
    Write-Evidence 'summary.json' ($summary | ConvertTo-Json -Depth 8)
    if (-not $KeepWorkRoot) {
        $deadline = (Get-Date).AddSeconds(10)
        while ((Test-Path -LiteralPath $script:WorkRoot) -and (Get-Date) -lt $deadline) {
            try {
                Remove-Item -LiteralPath $script:WorkRoot -Recurse -Force -ErrorAction Stop
            } catch {
                Start-Sleep -Milliseconds 250
            }
        }
        if (Test-Path -LiteralPath $script:WorkRoot) {
            Write-Warning "could not remove WorkRoot (daemon/file handles may still be closing)"
        }
    }
}

Write-Host ("evidence: {0} ({1} passed, {2} failed)" -f $script:OutDir, ($script:Checks.Count - @($script:Checks | Where-Object { -not $_.pass }).Count), @($script:Checks | Where-Object { -not $_.pass }).Count)
if ($null -ne $fatal -or @($script:Checks | Where-Object { -not $_.pass }).Count -gt 0) {
    exit 1
}
exit 0
