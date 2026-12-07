# p2-sync-git acceptance summary generator (pwsh 7).
#
# Builds <OutDir>/windows-acceptance.json from the durable run artifacts; the summary
# is therefore always a script product and must never be hand-edited:
#   <OutDir>/acceptance.jsonl               one JSON line per case (case result evidence)
#   <OutDir>/windows-acceptance.runs.jsonl  one JSON line per batch run (run metadata)
#   <OutDir>/windows-acceptance.log         last batch log (cross-checked when present)
#
# Rerun command (also documented in preflight/results/p2-sync-git/README.md):
#   pwsh -File preflight/p2-sync-git/summarize-acceptance.ps1 -OutDir preflight/results/p2-sync-git
#
# Rules enforced here (a mismatch exits non-zero instead of writing a plausible summary):
# - case/status/ms/detail/platform of every case comes ONLY from acceptance.jsonl;
# - scope/code version/times come ONLY from windows-acceptance.runs.jsonl (the batch
#   run ledger); the script never reads the summary JSON it is about to write;
# - every acceptance.jsonl case must be covered by at least one recorded batch, and no
#   batch may reference a case that is absent from acceptance.jsonl. A -Resume run may
#   re-run a case already recorded by an earlier batch: the latest batch then owns the
#   current result and the earlier batch lists it in rerunCases (its caseMsTotal only
#   sums the cases still owned by that batch);
# - when windows-acceptance.log is present, its SUMMARY times and per-case results are
#   cross-checked against the last batch record and acceptance.jsonl.
#
# Only repository-relative artifact names and timestamps are emitted; no local paths,
# host/user names, toolchain values or image tags are written.

param(
    [string]$OutDir = ''
)

$ErrorActionPreference = 'Stop'

if ($OutDir -eq '') {
    # script lives in preflight/p2-sync-git/; evidence lives in preflight/results/p2-sync-git/
    $OutDir = Join-Path (Split-Path -Parent $PSScriptRoot) 'results/p2-sync-git'
}

function Format-InstantValue($value) {
    if ($null -eq $value) { return '' }
    if ($value -is [datetime]) { return $value.ToUniversalTime().ToString('o') }
    if ($value -is [datetimeoffset]) { return $value.ToUniversalTime().ToString('o') }
    return ([string]$value).Trim()
}

function Convert-ToInstant($value, [string]$what) {
    if ($value -is [datetime]) { return [datetimeoffset]::new($value) }
    if ($value -is [datetimeoffset]) { return $value }
    $text = Format-InstantValue $value
    if ([string]::IsNullOrWhiteSpace($text)) { throw "$what 时间为空" }
    try { return [datetimeoffset]::Parse($text, [System.Globalization.CultureInfo]::InvariantCulture) }
    catch { throw "$what 时间不可解析：$text" }
}

function Assert-SameInstant($left, $right, $what) {
    $a = Convert-ToInstant $left $what
    $b = Convert-ToInstant $right $what
    if ($a.UtcTicks -ne $b.UtcTicks) { throw "$what 不一致：$left vs $right" }
}
# ConvertFrom-Json turns ISO-8601 strings into DateTime on some PowerShell versions.
# The summary must echo the recorded timestamps verbatim, so keep dates as strings when
# the cmdlet supports -DateKind; otherwise the parse is still correct (formatted output
# uses Convert-ToInstant).
$script:JsonOptions = @{}
if ((Get-Command ConvertFrom-Json).Parameters.ContainsKey('DateKind')) { $script:JsonOptions['DateKind'] = 'String' }
function ConvertFrom-JsonText([string]$text) {
    return ($text | ConvertFrom-Json @script:JsonOptions)
}

try {
    $jsonlPath = Join-Path $OutDir 'acceptance.jsonl'
    $runsPath = Join-Path $OutDir 'windows-acceptance.runs.jsonl'
    $logPath = Join-Path $OutDir 'windows-acceptance.log'
    $jsonPath = Join-Path $OutDir 'windows-acceptance.json'

    # ---- case results (single source: acceptance.jsonl) --------------------
    if (-not (Test-Path $jsonlPath)) { throw "缺少用例结果 $jsonlPath" }
    $results = New-Object System.Collections.Generic.List[object]
    $lineNumber = 0
    foreach ($lineText in Get-Content $jsonlPath) {
        $lineNumber++
        $trimmed = $lineText.Trim()
        if ($trimmed -eq '') { continue }
        try { $entry = ConvertFrom-JsonText $trimmed }
        catch { throw "acceptance.jsonl 第 $lineNumber 行不是合法 JSON" }
        foreach ($field in @('case', 'status', 'ms', 'platform')) {
            if ($null -eq $entry.$field) { throw "acceptance.jsonl 第 $lineNumber 行缺字段 $field" }
        }
        if (@('pass', 'fail') -notcontains [string]$entry.status) {
            throw "acceptance.jsonl 第 $lineNumber 行 status 非 pass/fail：$($entry.status)"
        }
        $results.Add($entry)
    }
    if ($results.Count -eq 0) { throw "acceptance.jsonl 没有用例结果" }

    $passed = @($results | Where-Object { $_.status -eq 'pass' }).Count
    $failed = @($results | Where-Object { $_.status -eq 'fail' }).Count

    $resultByCase = @{}
    foreach ($entry in $results) {
        $name = [string]$entry.case
        if ($resultByCase.ContainsKey($name)) { throw "acceptance.jsonl 用例重复：$name" }
        $resultByCase[$name] = $entry
    }

    # ---- batch run metadata (single source: runs ledger) -------------------
    if (-not (Test-Path $runsPath)) { throw "缺少批运行记录 $runsPath（无批记录时无法生成 runs/provenance）" }
    $runs = New-Object System.Collections.Generic.List[object]
    $lineNumber = 0
    foreach ($lineText in Get-Content $runsPath) {
        $lineNumber++
        $trimmed = $lineText.Trim()
        if ($trimmed -eq '') { continue }
        try { $run = ConvertFrom-JsonText $trimmed }
        catch { throw "windows-acceptance.runs.jsonl 第 $lineNumber 行不是合法 JSON" }
        if ($null -eq $run.batch) { throw "windows-acceptance.runs.jsonl 第 $lineNumber 行缺 batch" }
        $batch = 0
        if (-not [int]::TryParse([string]$run.batch, [ref]$batch)) {
            throw "windows-acceptance.runs.jsonl 第 $lineNumber 行 batch 不是整数：$($run.batch)"
        }
        $caseNames = @($run.cases | ForEach-Object { [string]$_ } | Where-Object { $_ -ne '' })
        if ($caseNames.Count -eq 0) { throw "windows-acceptance.runs.jsonl 第 $lineNumber 行 cases 为空" }
        $runs.Add([pscustomobject]@{
                batch                = $batch
                cases                = $caseNames
                scope                = [string]$run.scope
                codeVersion          = [string]$run.codeVersion
                startedAt            = (Format-InstantValue $run.startedAt)
                finishedAt           = (Format-InstantValue $run.finishedAt)
                timestamps           = [string]$run.timestamps
                timestampsProvenance = [string]$run.timestampsProvenance
                source               = [string]$run.source
            })
    }
    if ($runs.Count -eq 0) { throw "windows-acceptance.runs.jsonl 没有批运行记录" }
    $runs = @($runs | Sort-Object { $_.batch })

    $batchSeen = @{}
    # Latest batch that ran a case; -Resume re-runs may replace an earlier result, so a
    # case may legitimately be recorded by several batches (the latest one owns the
    # case result in acceptance.jsonl).
    $caseOwner = @{}
    foreach ($run in $runs) {
        if ($batchSeen.ContainsKey($run.batch)) { throw "批运行记录批次号重复：$($run.batch)" }
        $batchSeen[$run.batch] = $true
        $seenInRun = @{}
        foreach ($name in $run.cases) {
            if ($seenInRun.ContainsKey($name)) { throw "批运行记录 batch=$($run.batch) 内用例重复：$name" }
            $seenInRun[$name] = $true
            if (-not $resultByCase.ContainsKey($name)) {
                throw "批运行记录 batch=$($run.batch) 引用了 acceptance.jsonl 中不存在的用例：$name"
            }
            $caseOwner[$name] = $run.batch
        }
    }
    $uncovered = @($results | Where-Object { -not $caseOwner.ContainsKey([string]$_.case) } | ForEach-Object { $_.case })
    if ($uncovered.Count -gt 0) {
        throw "acceptance.jsonl 中以下用例未归属任何批次：$($uncovered -join ', ')"
    }

    # ---- per-run view (case ms totals are derived, never hand-copied) -----
    $runView = New-Object System.Collections.Generic.List[object]
    foreach ($run in $runs) {
        # Cases re-run by a later batch are listed in rerunCases; caseMsTotal only adds
        # the current acceptance.jsonl ms of cases still owned by this batch.
        $ownedCases = @($run.cases | Where-Object { $caseOwner[$_] -eq $run.batch })
        $rerunCases = @($run.cases | Where-Object { $caseOwner[$_] -ne $run.batch })
        $caseMsTotal = 0
        foreach ($name in $ownedCases) {
            $caseMsTotal += [int]$resultByCase[$name].ms
        }
        $spanMs = $null
        if ($run.startedAt -ne '' -and $run.finishedAt -ne '') {
            $started = Convert-ToInstant $run.startedAt "batch=$($run.batch) startedAt"
            $finished = Convert-ToInstant $run.finishedAt "batch=$($run.batch) finishedAt"
            $spanMs = [int]($finished - $started).TotalMilliseconds
        }
        $view = [ordered]@{
            batch                = $run.batch
            scope                = $run.scope
            cases                = $run.cases
            codeVersion          = $run.codeVersion
            startedAt            = $(if ($run.startedAt -eq '') { $null } else { $run.startedAt })
            finishedAt           = $(if ($run.finishedAt -eq '') { $null } else { $run.finishedAt })
            timestamps           = $run.timestamps
            timestampsProvenance = $run.timestampsProvenance
            caseMsTotal          = $caseMsTotal
            spanMs               = $spanMs
            source               = $run.source
        }
        if ($rerunCases.Count -gt 0) { $view['rerunCases'] = $rerunCases }
        $runView.Add([pscustomobject]$view)
    }

    # ---- cross-check against the last-batch log (no silent disagreement) ---
    $logChecked = $false
    $logSummary = $null
    if (Test-Path $logPath) {
        $logRaw = Get-Content $logPath -Raw
        if ($null -ne $logRaw) {
            $marker = 'SUMMARY '
            $markerAt = $logRaw.IndexOf($marker)
            if ($markerAt -ge 0) {
                try { $logSummary = ConvertFrom-JsonText ($logRaw.Substring($markerAt + $marker.Length).Trim()) }
                catch { throw "windows-acceptance.log 的 SUMMARY 不是合法 JSON" }
            }
        }
    }
    $lastRun = $runView[$runView.Count - 1]
    if ($null -ne $logSummary) {
        Assert-SameInstant $logSummary.startedAt $lastRun.startedAt 'log SUMMARY startedAt 与最后一批记录'
        Assert-SameInstant $logSummary.finishedAt $lastRun.finishedAt 'log SUMMARY finishedAt 与最后一批记录'
        $logCases = @($logSummary.cases)
        if ($logCases.Count -ne $results.Count) {
            throw "windows-acceptance.log SUMMARY 的用例数（$($logCases.Count)）与 acceptance.jsonl（$($results.Count)）不一致"
        }
        $logByCase = @{}
        foreach ($logCase in $logCases) { $logByCase[[string]$logCase.case] = $logCase }
        foreach ($entry in $results) {
            $name = [string]$entry.case
            if (-not $logByCase.ContainsKey($name)) { throw "windows-acceptance.log SUMMARY 缺用例 $name" }
            $logCase = $logByCase[$name]
            foreach ($field in @('status', 'ms')) {
                if ([string]$logCase.$field -ne [string]$entry.$field) {
                    throw "windows-acceptance.log SUMMARY 与 acceptance.jsonl 不一致：$name.$field（log=$($logCase.$field) jsonl=$($entry.$field)）"
                }
            }
        }
        if ([string]$logSummary.passed -ne [string]$passed -or [string]$logSummary.failed -ne [string]$failed) {
            throw "windows-acceptance.log SUMMARY 的 passed/failed 与 acceptance.jsonl 不一致"
        }
        $logChecked = $true
    }

    # ---- summary ----------------------------------------------------------
    $topStartedAt = $lastRun.startedAt
    $topFinishedAt = $lastRun.finishedAt
    if ($null -eq $topStartedAt -or $null -eq $topFinishedAt) {
        if ($null -eq $logSummary) { throw "最后一批缺少 startedAt/finishedAt，且没有可交叉核对的 windows-acceptance.log" }
        $topStartedAt = Format-InstantValue $logSummary.startedAt
        $topFinishedAt = Format-InstantValue $logSummary.finishedAt
    }

    $versions = @($runView | ForEach-Object { $_.codeVersion } | Sort-Object -Unique)
    $codeText = $(if ($versions.Count -eq 1) {
            "各批 codeVersion 一致：$($versions[0])"
        } else {
            "各批 codeVersion：" + (($runView | ForEach-Object { "batch $($_.batch)=$($_.codeVersion)" }) -join '；')
        })
    $batchText = (($runView | ForEach-Object { "批 $($_.batch)：$($_.scope)" }) -join '；')
    $crossCheckText = $(if ($logChecked) { '顶层时间与用例结果已与 windows-acceptance.log 的 SUMMARY 交叉核对一致。' }
        else { '没有可用的 windows-acceptance.log SUMMARY 可交叉核对；顶层时间取自最后一批运行记录。' })
    $rerunCount = @($runView | Where-Object { $_.rerunCases }).Count
    $rerunText = $(if ($rerunCount -gt 0) { "有 $rerunCount 批包含后续批次重跑替换的用例（见各批 rerunCases；这些批次的 caseMsTotal 只累加仍由该批负责的用例）。" } else { '' })
    $provenance = ("{0}/{1} 用例结果来自 acceptance.jsonl（{2}）；分 {3} 批运行：{4}。" +
        "-Resume 续跑只替换被重跑的用例，acceptance.jsonl 保留其它批次结果。" + $rerunText +
        "顶层 startedAt/finishedAt 取最后一批（批 {5}）的时间，只覆盖本次进程，不代表全部用例的时间范围；每例耗时见 cases[].ms。" +
        "cases/passed/failed 由 acceptance.jsonl 机械汇总；runs 来自 windows-acceptance.runs.jsonl（每条记录的 timestampsProvenance 说明其时间来源）。{6}" +
        "本文件由 preflight/p2-sync-git/summarize-acceptance.ps1 生成，勿手改。") -f `
        $results.Count, $results.Count, $codeText, $runView.Count, $batchText, $lastRun.batch, $crossCheckText

    $summary = [ordered]@{}
    $summary['platform'] = 'windows'
    $summary['startedAt'] = $topStartedAt
    $summary['finishedAt'] = $topFinishedAt
    $summary['passed'] = $passed
    $summary['failed'] = $failed
    $summary['cases'] = $results.ToArray()
    $summary['grainBin'] = '<grain-bin>'
    $summary['note'] = 'Informational 50k run (if enabled) is not a §9.1 budget.'
    $summary['runs'] = $runView.ToArray()
    $summary['provenance'] = $provenance
    $summary | ConvertTo-Json -Depth 10 | Set-Content -Path $jsonPath -Encoding utf8
    Write-Host ("generated {0} (cases={1} passed={2} failed={3} runs={4})" -f $jsonPath, $results.Count, $passed, $failed, $runView.Count)
    exit 0
} catch {
    Write-Host ("summarize-acceptance: {0}" -f $_.Exception.Message) -ForegroundColor Red
    Write-Host $_.ScriptStackTrace
    exit 2
}
