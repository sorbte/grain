# 7.7 Docker/Gitea real-remote acceptance (p2-sync-git)
#
# Uses ONLY images already present in the local Docker daemon (no pull).
# Test data lives under -WorkRoot on a data drive (not the system drive);
# containers are removed in cleanup, one temporary network, no named volumes.
#
# Scenarios:
#   1. Gitea HTTP remote, two Linux client containers simulate two machines (pull/push roundtrip)
#   2. Gitea SSH remote with real host keys: `sync trust-host --yes` then push/pull
#   3. Windows host <-> Linux container LF/sha256 byte identity
#   4. Non-fast-forward push against the real remote -> E_CONFLICT and remote unchanged
#
# Writes summary.json/logs into -OutDir and proves cleanup (docker ps/images/volumes
# before+after, temp dir deleted).

param(
    [Parameter(Mandatory = $true)][string]$GrainBin,
    [Parameter(Mandatory = $true)][string]$GrainLinuxBin,
    [Parameter(Mandatory = $true)][string]$OutDir,
    # Working root on a data drive (test data must not live on the system drive).
    [Parameter(Mandatory = $true)][string]$WorkRoot,
    [string]$GiteaImage = 'gitea/gitea:latest',
    # Linux client image. Must provide git + ssh(-keyscan) + bash + curl and a
    # glibc-compatible runtime for $GrainLinuxBin, unless -ClientGlibcDir supplies
    # the glibc loader/libraries to mount next to it.
    [string]$ClientImage = 'debian:stable',
    # Optional: local directory containing `ld-linux-x86-64.so.2`, `libc.so.6`,
    # `libm.so.6`, `libgcc_s.so.1` from a glibc system. When set, it is mounted at
    # /glibc and every Linux client command runs the (glibc-linked) grain binary
    # through that loader, so a musl/Alpine client image can be reused without
    # pulling a new image.
    [string]$ClientGlibcDir = ''
)


# Generated evidence must not carry environment-specific details (absolute local
# paths, host/user names, local image tags). Runtime values are replaced here.
function Protect([string]$Text) {
    if ($null -eq $Text) { return '' }
    $Text = [regex]::Replace($Text, '(?i)([a-z][a-z0-9+.-]*://)[^/\s"''`<>@]+@', '$1<credentials>@')
    $Text = [regex]::Replace($Text, '(?i)(?<![A-Za-z0-9_])[A-Z]:[\\/][^\s"''`<>|,;)\]]*', '<path>')
    $Text = [regex]::Replace($Text, '/(?:mnt/[a-z]|root|home/[^/\s]+|tmp)(?:/[^\s"''`<>|,;)\]]*)?', '<path>')
    $Text = [regex]::Replace($Text, '(?i)\\\\[^\\\s]+\\[^\s"''`<>|,;)\]]*', '<path>')
    $Text = $Text.Replace($clientImage, '<client-image>').Replace($giteaImage, '<remote-image>')
    if ($env:COMPUTERNAME) { $Text = $Text.Replace($env:COMPUTERNAME, '<host>') }
    if ($env:USERNAME) { $Text = $Text.Replace($env:USERNAME, '<user>') }
    if ($env:USERPROFILE) { $Text = $Text.Replace($env:USERPROFILE, '<home>') }
    if ($env:HOME) { $Text = $Text.Replace($env:HOME, '<home>') }
    return $Text
}
$giteaImage = $GiteaImage
$clientImage = $ClientImage
$netName = 'grain-p2sync-net'
$root = $WorkRoot
$giteaName = 'grain-p2sync-gitea'
$clientA = 'grain-p2sync-cli-a'
$clientB = 'grain-p2sync-cli-b'
# Command prefix for the Linux grain binary inside client containers. When
# -ClientGlibcDir is used the binary is still executed directly (its ELF
# interpreter path is supplied by a mounted glibc loader), so this stays the path
# of the binary.
$grainLinuxPrefix = '/work/linux-grain/grain'
$hostPort = 0
$caseResults = New-Object System.Collections.Generic.List[object]
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$logPath = Join-Path $OutDir 'docker-acceptance.log'
function Log([string]$message) {
    $line = Protect ("[{0}] {1}" -f (Get-Date -Format 'HH:mm:ss.fff'), $message)
    Write-Host $line
    Add-Content -Path $logPath -Value $line
}
function Fail([string]$message) { Log "FAILED: $message"; throw $message }
function Case([string]$name, [scriptblock]$body) {
    $watch = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $detail = Protect "$(& $body)"
        $caseResults.Add([pscustomobject]@{ case = $name; status = 'pass'; ms = $watch.ElapsedMilliseconds; detail = $detail })
        Log "E2E {`"case`":`"$name`",`"status`":`"pass`",`"ms`":$($watch.ElapsedMilliseconds),`"detail`":`"$detail`"}"
    } catch {
        $caseResults.Add([pscustomobject]@{ case = $name; status = 'fail'; ms = $watch.ElapsedMilliseconds; detail = "$($_.Exception.Message)" })
        Log "E2E {`"case`":`"$name`",`"status`":`"fail`",`"ms`":$($watch.ElapsedMilliseconds),`"detail`":`"$($_.Exception.Message)`"}"
        throw
    }
}
function DockerCli([string[]]$arguments) {
    $output = & docker @arguments 2>&1
    if ($LASTEXITCODE -ne 0) { throw "docker $($arguments -join ' ') 失败：$($output | Out-String)" }
    return ($output | Out-String).Trim()
}
function ExecIn([string]$container, [string]$command) {
    $output = & docker exec $container bash -lc $command 2>&1
    $code = $LASTEXITCODE
    return [pscustomobject]@{ Code = $code; Text = ($output | Out-String) }
}
function AssertExec([string]$container, [string]$command, [string]$what) {
    $result = ExecIn $container $command
    if ($result.Code -ne 0) { Fail "$what 失败（exit=$($result.Code)）：$($result.Text)" }
    return $result.Text
}
function Start-ClientDaemon([string]$container, [string]$dataDir, [int]$port) {
    # Explicit per-data-dir port: a container may host several test daemons, and
    # Grain never auto-increments daemon.port.
    $json = '{"v":1,"values":{"daemon.port":' + $port + '}}'
    $command = "mkdir -p '" + $dataDir + "/.grain' && printf %s '" + $json + "' > '" + $dataDir + "/.grain/settings.json' && " + $script:grainLinuxPrefix + " --data-dir '" + $dataDir + "' daemon start"
    return AssertExec $container $command "daemon start $dataDir"
}
function Free-Port {
    $listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, 0)
    $listener.Start(); $port = $listener.LocalEndpoint.Port; $listener.Stop(); return $port
}
function ApiRequest([string]$method, [string]$path, $body = $null) {
    $pair = [Convert]::ToBase64String([Text.Encoding]::ASCII.GetBytes('grain:grainpass123'))
    $uri = "http://127.0.0.1:$hostPort/api/v1$path"
    if ($null -eq $body) {
        return Invoke-RestMethod -Uri $uri -Method $method -Headers @{ Authorization = "Basic $pair" } -TimeoutSec 15
    }
    return Invoke-RestMethod -Uri $uri -Method $method -Headers @{ Authorization = "Basic $pair" } -ContentType 'application/json' -Body ($body | ConvertTo-Json -Depth 8 -Compress) -TimeoutSec 15
}
# --- Windows-side MCP helper (stores one note through the local daemon) -----------
function Invoke-McpStore([string]$dataDir, [string]$title, [string]$body) {
    $record = Get-Content (Join-Path $dataDir '.grain/daemon.json') -Raw | ConvertFrom-Json
    $token = (Get-Content (Join-Path $dataDir '.grain/token') -Raw).Trim()
    $headers = @{
        Authorization = "Bearer $token"
        'Content-Type' = 'application/json'
        Accept = 'application/json, text/event-stream'
        'MCP-Protocol-Version' = '2026-07-28'
        'Mcp-Method' = 'tools/call'
        'Mcp-Name' = 'kb_store'
    }
    $meta = @{
        'io.modelcontextprotocol/protocolVersion' = '2026-07-28'
        'io.modelcontextprotocol/clientInfo' = @{ name = 'docker-acceptance'; version = '1.0.0' }
        'io.modelcontextprotocol/clientCapabilities' = @{}
    }
    $payload = @{
        jsonrpc = '2.0'; id = 1; method = 'tools/call'
        params = @{
            name = 'kb_store'
            arguments = @{ title = $title; project = 'grain'; keywords = @('sync'); body = $body }
            _meta = $meta
        }
    } | ConvertTo-Json -Depth 12 -Compress
    $response = Invoke-WebRequest -Uri ("http://127.0.0.1:" + $record.port + '/mcp') -Method Post -Headers $headers -Body $payload -TimeoutSec 30
    if ($response.Content -notmatch 'notes/') { Fail "kb_store 响应异常：$($response.Content)" }
    $path = [regex]::Match($response.Content, 'notes/[^"]+\.md').Value
    if (-not $path) { Fail "kb_store 未返回路径：$($response.Content)" }
    return $path
}
function Wait-QuietCommit([string]$dataDir, [int]$timeoutMs = 30000) {
    $statePath = Join-Path $dataDir '.grain/sync-state.json'
    $deadline = (Get-Date).AddMilliseconds($timeoutMs)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path $statePath) {
            $state = Get-Content $statePath -Raw | ConvertFrom-Json
            if ($state.lastRun -and $state.lastRun.op -eq 'commit' -and $state.lastRun.result -eq 'ok') { return }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "静默提交未出现：$dataDir"
}
# --- Hooks mounted into client containers ----------------------------------------
# The client image only needs git/ssh/bash/curl (no node); both hooks speak the
# daemon's loopback HTTP MCP endpoint with curl.
$storeSh = @'
#!/bin/bash
set -euo pipefail
dir="$1"; title="$2"; body="$3"
token="$(cat "$dir/.grain/token")"
port="$(sed -n 's/.*"port"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$dir/.grain/daemon.json" | head -1)"
payload="{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"kb_store\",\"arguments\":{\"title\":\"$title\",\"project\":\"grain\",\"keywords\":[\"sync\"],\"body\":\"$body\"},\"_meta\":{\"io.modelcontextprotocol/protocolVersion\":\"2026-07-28\",\"io.modelcontextprotocol/clientInfo\":{\"name\":\"docker-acceptance\",\"version\":\"1.0.0\"},\"io.modelcontextprotocol/clientCapabilities\":{}}}}"
response="$(curl -sS -X POST "http://127.0.0.1:$port/mcp" -H "Authorization: Bearer $token" -H 'Content-Type: application/json' -H 'Accept: application/json, text/event-stream' -H 'MCP-Protocol-Version: 2026-07-28' -H 'Mcp-Method: tools/call' -H 'Mcp-Name: kb_store' --data "$payload")"
path="$(printf '%s' "$response" | grep -o 'notes/[^"]*\.md' | head -1 || true)"
if [ -z "$path" ]; then echo "kb_store failed: $response" >&2; exit 2; fi
printf '%s\n' "$path"
'@
$waitSh = @'
#!/bin/bash
set -u
dir="$1"; timeout_ms="${2:-30000}"
deadline=$(( $(date +%s%3N) + timeout_ms ))
state="$dir/.grain/sync-state.json"
while [ "$(date +%s%3N)" -lt "$deadline" ]; do
  if [ -f "$state" ] && grep -Eq '"op": *"commit"' "$state" 2>/dev/null && grep -Eq '"result": *"ok"' "$state" 2>/dev/null; then exit 0; fi
  sleep 0.1
done
echo "quiet commit timeout" >&2
exit 1
'@
$imagesBefore = @(docker images -q).Count
$volumeIdsBefore = @(docker volume ls -q)
$volumesBefore = $volumeIdsBefore.Count
$psBefore = (@(docker ps -a --format '{{.Names}}') -join ",")
$hadPreviousRoot = Test-Path $root
try {
    if ($hadPreviousRoot) { Remove-Item -LiteralPath $root -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $root, "$root/gitea-data", "$root/linux-grain", "$root/client-hooks", "$root/data-a", "$root/data-b", "$root/data-b2", "$root/data-win", "$root/data-win-pull", "$root/data-conflict-a", "$root/data-conflict-b", "$root/client-ssh" | Out-Null
    Copy-Item $GrainLinuxBin (Join-Path $root "linux-grain/grain") -Force
    $clientExtraMounts = @()
    $clientExtraEnv = @()
    if ($ClientGlibcDir -ne '') {
        $loader = Join-Path $ClientGlibcDir 'ld-linux-x86-64.so.2'
        if (-not (Test-Path $loader)) {
            Fail "ClientGlibcDir 缺少 ld-linux-x86-64.so.2：$ClientGlibcDir"
        }
        # glibc-linked Linux binary on a musl/Alpine client image: mount the glibc
        # loader at the interpreter path the binary expects and the libraries at
        # /glibc (LD_LIBRARY_PATH). The binary is still executed directly, so its
        # /proc/self/exe is the real grain path (a direct loader invocation would
        # break `grain daemon start`'s child process re-exec).
        $clientExtraMounts = @(
            '-v', "${ClientGlibcDir}:/glibc:ro",
            '-v', "${loader}:/lib64/ld-linux-x86-64.so.2:ro"
        )
        $clientExtraEnv = @('-e', 'LD_LIBRARY_PATH=/glibc')
        Log "client glibc shim mounted (loader at /lib64/ld-linux-x86-64.so.2; ClientGlibcDir placeholder)"
    }
    $hookDir = Join-Path $root 'client-hooks'
    New-Item -ItemType Directory -Force -Path $hookDir | Out-Null
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    [System.IO.File]::WriteAllText((Join-Path $hookDir 'store.sh'), ($storeSh -replace "`r`n", "`n"), $utf8)
    [System.IO.File]::WriteAllText((Join-Path $hookDir 'wait-commit.sh'), ($waitSh -replace "`r`n", "`n"), $utf8)
    $hostPort = Free-Port
    DockerCli @('network', 'create', $netName) | Out-Null
    Log "network=$netName hostPort=$hostPort root=$root"

    # --- Gitea: real git server (HTTP + SSH), fixed public host key --------------
    $nil = DockerCli @('run', '-d', '--rm', '--name', $giteaName, '--network', $netName, '--network-alias', 'gitea',
        '-v', "${root}/gitea-data:/data",
        '-p', "127.0.0.1:${hostPort}:3000",
        '-e', 'GITEA__database__DB_TYPE=sqlite3',
        '-e', 'GITEA__security__INSTALL_LOCK=true',
        '-e', 'GITEA__server__ROOT_URL=http://gitea:3000/',
        '-e', 'GITEA__server__SSH_DOMAIN=gitea',
        '-e', 'GITEA__server__SSH_PORT=22',
        '-e', 'GITEA__server__SSH_LISTEN_PORT=22',
        $giteaImage)
    Log "gitea container=$nil"
    $deadline = (Get-Date).AddSeconds(120)
    $ready = $false
    while ((Get-Date) -lt $deadline) {
        try {
            $version = (Invoke-WebRequest -Uri "http://127.0.0.1:$hostPort/api/v1/version" -TimeoutSec 3).Content
            if ($version -match '1\.27') { $ready = $true; break }
        } catch {}
        Start-Sleep -Milliseconds 500
    }
    if (-not $ready) { Fail "Gitea 120s 内未就绪" }
    Log "gitea ready: $version"
    # Create user + repositories (admin CLI must run as the git user inside the image).
    DockerCli @('exec', '-u', 'git', $giteaName, 'gitea', 'admin', 'user', 'create', '--username', 'grain', '--password', 'grainpass123', '--email', 'grain@example.test', '--admin', '--must-change-password=false') | Out-Null
    foreach ($repo in @('notes', 'notes-ssh', 'notes-win', 'notes-conflict')) {
        ApiRequest 'Post' '/user/repos' @{ name = $repo; private = $false; auto_init = $false } | Out-Null
    }
    Log "gitea user grain + repos created"

    # --- two Linux client containers (one network, bind mounts from -WorkRoot) ---
    # `--tmpfs /data` overrides the image's VOLUME /data so the ephemeral client
    # containers never create anonymous volumes (cleanup must show +0 volumes).
    $clientRunArgs = @('-v', "${root}:/work", '-w', '/work', '--tmpfs', '/data') + $clientExtraMounts + $clientExtraEnv
    foreach ($pair in @(@($clientA, 'data-a'), @($clientB, 'data-b'))) {
        DockerCli (@('run', '-d', '--rm', '--name', $pair[0], '--network', $netName) + $clientRunArgs + @('--entrypoint', 'sleep', $clientImage, 'infinity')) | Out-Null
    }
    Log "client containers up: $clientA $clientB"

    Case 'http_two_linux_clients_roundtrip' {
        $a = "--data-dir /work/data-a"
        $b = "--data-dir /work/data-b"
        Start-ClientDaemon $clientA '/work/data-a' 39101 | Out-Null
        Start-ClientDaemon $clientB '/work/data-b' 39201 | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $a sync init --remote http://grain:grainpass123@gitea:3000/grain/notes.git" 'A sync init' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync init --remote http://grain:grainpass123@gitea:3000/grain/notes.git" 'B sync init' | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $a sync config --quiet 1 --auto false --pull-on-start false" 'A config' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync config --quiet 1 --auto false --pull-on-start false" 'B config' | Out-Null
        $pathA = (AssertExec $clientA "bash /work/client-hooks/store.sh /work/data-a 'From A' 'alpha needleA'" 'A store').Trim()
        AssertExec $clientA "bash /work/client-hooks/wait-commit.sh /work/data-a 30000" 'A quiet commit' | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $a sync push" 'A push' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync pull" 'B pull' | Out-Null
        $gotB = AssertExec $clientB "$grainLinuxPrefix $b notes get '$pathA'" 'B get A note'
        if ($gotB -notmatch 'needleA') { Fail "B 读不到 A 的笔记：$gotB" }
        $pathB = (AssertExec $clientB "bash /work/client-hooks/store.sh /work/data-b 'From B' 'beta needleB'" 'B store').Trim()
        AssertExec $clientB "bash /work/client-hooks/wait-commit.sh /work/data-b 30000" 'B quiet commit' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync push" 'B push' | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $a sync pull" 'A pull' | Out-Null
        $gotA = AssertExec $clientA "$grainLinuxPrefix $a notes get '$pathB'" 'A get B note'
        if ($gotA -notmatch 'needleB') { Fail "A 读不到 B 的笔记：$gotA" }
        return "HTTP roundtrip ok: A->B=$pathA B->A=$pathB"
    }

    Case 'ssh_real_remote_trusted_host_key' {
        # Separate keys per machine; Gitea maps the SSH key to the `grain` user.
        AssertExec $clientA "mkdir -p /root/.ssh && ssh-keygen -t ed25519 -N '' -f /root/.ssh/id_ed25519" 'A ssh key' | Out-Null
        $pubA = (AssertExec $clientA "cat /root/.ssh/id_ed25519.pub" 'A pubkey').Trim()
        ApiRequest 'Post' '/user/keys' @{ title = 'client-a'; key = $pubA } | Out-Null
        $a = "--data-dir /work/data-a"
        AssertExec $clientA "$grainLinuxPrefix $a sync init --remote ssh://git@gitea:22/grain/notes-ssh.git" 'A ssh init' | Out-Null
        $trust = AssertExec $clientA "$grainLinuxPrefix $a sync trust-host --yes" 'A trust-host'
        if ($trust -notmatch 'SHA256:') { Fail "trust-host 未展示指纹：$trust" }
        $knownHosts = AssertExec $clientA "cat /work/data-a/.grain/known_hosts" 'known_hosts'
        if ($knownHosts -notmatch 'gitea') { Fail "known_hosts 未写入 gitea：$knownHosts" }
        $pathSsh = (AssertExec $clientA "bash /work/client-hooks/store.sh /work/data-a 'Ssh Note' 'ssh needleSsh'" 'A ssh store').Trim()
        AssertExec $clientA "bash /work/client-hooks/wait-commit.sh /work/data-a 30000" 'A ssh quiet commit' | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $a sync push" 'A ssh push' | Out-Null
        # Machine B pulls the same SSH repo after trusting the same real host key.
        AssertExec $clientB "mkdir -p /root/.ssh && ssh-keygen -t ed25519 -N '' -f /root/.ssh/id_ed25519" 'B ssh key' | Out-Null
        $pubB = (AssertExec $clientB "cat /root/.ssh/id_ed25519.pub" 'B pubkey').Trim()
        ApiRequest 'Post' '/user/keys' @{ title = 'client-b'; key = $pubB } | Out-Null
        $b = "--data-dir /work/data-b"
        AssertExec $clientB "$grainLinuxPrefix $b sync init --remote ssh://git@gitea:22/grain/notes-ssh.git" 'B ssh init' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync trust-host --yes" 'B trust-host' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $b sync pull" 'B ssh pull' | Out-Null
        $got = AssertExec $clientB "$grainLinuxPrefix $b notes get '$pathSsh'" 'B ssh get'
        if ($got -notmatch 'needleSsh') { Fail "B 未通过 SSH pull 读到笔记：$got" }
        return "SSH real remote ok: trust-host fingerprint SHA256 shown, known_hosts written, push/pull ok ($pathSsh)"
    }

    Case 'windows_linux_lf_sha256_identity' {
        $winDir = Join-Path $root 'data-win'
        # Explicit free port: the host may have other grain daemons/tests running;
        # the daemon never auto-increments ports.
        New-Item -ItemType Directory -Force -Path (Join-Path $winDir '.grain') | Out-Null
        @{ v = 1; values = @{ 'daemon.port' = (Free-Port) } } | ConvertTo-Json -Depth 6 | Set-Content -Path (Join-Path $winDir '.grain/settings.json') -Encoding utf8
        $winStart = & $GrainBin '--data-dir' $winDir 'daemon' 'start' 2>&1
        if ($LASTEXITCODE -ne 0) { Fail "Windows daemon start 失败：$($winStart | Out-String)" }

        try {
            $win = "& `"$GrainBin`" --data-dir `"$winDir`""
            $init = & $GrainBin '--data-dir' $winDir 'sync' 'init' '--remote' "http://grain:grainpass123@127.0.0.1:$hostPort/grain/notes-win.git" 2>&1
            if ($LASTEXITCODE -ne 0) { Fail "Windows init 失败：$init" }
            $null = & $GrainBin '--data-dir' $winDir 'sync' 'config' '--quiet' '1' '--auto' 'false' '--pull-on-start' 'false' 2>&1
            $winPath = Invoke-McpStore -dataDir $winDir -title 'Win Note' -body 'win needleWin'
            Wait-QuietCommit -dataDir $winDir
            $push = & $GrainBin '--data-dir' $winDir 'sync' 'push' 2>&1
            if ($LASTEXITCODE -ne 0) { Fail "Windows push 失败：$push" }
            # Linux client pulls the Windows-authored note into a fresh data dir.
            $b2 = "--data-dir /work/data-win-pull"
            Start-ClientDaemon $clientB '/work/data-win-pull' 39202 | Out-Null
            AssertExec $clientB "$grainLinuxPrefix $b2 sync init --remote http://grain:grainpass123@gitea:3000/grain/notes-win.git" 'win-pull init' | Out-Null
            AssertExec $clientB "$grainLinuxPrefix $b2 sync pull" 'win-pull pull' | Out-Null
            $winFile = Join-Path $winDir ($winPath -replace '/', '\')
            $winSha = (Get-FileHash -Algorithm SHA256 -LiteralPath $winFile).Hash
            $linuxSha = (AssertExec $clientB "sha256sum '/work/data-win-pull/$winPath' | cut -d' ' -f1" 'linux sha256').Trim().ToUpperInvariant()
            if ($winSha -ne $linuxSha) { Fail "sha256 不一致：win=$winSha linux=$linuxSha" }
            $winBytes = (Get-Item -LiteralPath $winFile).Length
            $cr = (AssertExec $clientB "grep -c $'\r' '/work/data-win-pull/$winPath' || true" 'CR check').Trim()
            if ($cr -ne '0') { Fail "Linux 侧出现 CR 字节（count=$cr）" }
            return "LF/sha256 identity ok: sha256=$winSha bytes=$winBytes CR=0 (Windows file == Linux pulled file)"
        } finally {
            & $GrainBin '--data-dir' $winDir 'daemon' 'stop' 2>&1 | Out-Null
        }
    }

    Case 'real_remote_non_fast_forward_is_conflict_and_remote_unchanged' {
        $ca = "--data-dir /work/data-conflict-a"
        $cb = "--data-dir /work/data-conflict-b"
        Start-ClientDaemon $clientA '/work/data-conflict-a' 39103 | Out-Null
        Start-ClientDaemon $clientB '/work/data-conflict-b' 39203 | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $ca sync init --remote http://grain:grainpass123@gitea:3000/grain/notes-conflict.git" 'conflict A init' | Out-Null
        AssertExec $clientB "$grainLinuxPrefix $cb sync init --remote http://grain:grainpass123@gitea:3000/grain/notes-conflict.git" 'conflict B init' | Out-Null
        foreach ($cmd in @(
            "$grainLinuxPrefix $ca sync config --quiet 1 --auto false --pull-on-start false",
            "$grainLinuxPrefix $cb sync config --quiet 1 --auto false --pull-on-start false"
        )) {
            $pair = if ($cmd -like "*data-conflict-a*") { $clientA } else { $clientB }
            AssertExec $pair $cmd 'conflict config' | Out-Null
        }
        $null = AssertExec $clientA "bash /work/client-hooks/store.sh /work/data-conflict-a 'Conflict A' 'a needleA'" 'conflict A store'
        AssertExec $clientA "bash /work/client-hooks/wait-commit.sh /work/data-conflict-a 30000" 'conflict A commit' | Out-Null
        AssertExec $clientA "$grainLinuxPrefix $ca sync push" 'conflict A push' | Out-Null
        $null = AssertExec $clientB "bash /work/client-hooks/store.sh /work/data-conflict-b 'Conflict B' 'b needleB'" 'conflict B store'
        AssertExec $clientB "bash /work/client-hooks/wait-commit.sh /work/data-conflict-b 30000" 'conflict B commit' | Out-Null
        $remoteBefore = (AssertExec $clientA "git ls-remote http://grain:grainpass123@gitea:3000/grain/notes-conflict.git refs/heads/main" 'remote head before').Trim()
        $rejected = ExecIn $clientB "$grainLinuxPrefix $cb sync push"
        if ($rejected.Code -eq 0) { Fail '非快进 push 未被拒绝' }
        if ($rejected.Text -notmatch 'E_CONFLICT') { Fail "非快进 push 错误不是 E_CONFLICT：$($rejected.Text)" }
        $remoteAfter = (AssertExec $clientA "git ls-remote http://grain:grainpass123@gitea:3000/grain/notes-conflict.git refs/heads/main" 'remote head after').Trim()
        if ($remoteBefore -ne $remoteAfter) { Fail "冲突后远端被改变：before=$remoteBefore after=$remoteAfter" }
        return "non-fast-forward ok: B push exit=$($rejected.Code) E_CONFLICT, remote unchanged ($remoteBefore)"
    }

    $summary = [pscustomobject]@{
        platform = 'windows+docker-linux'
        remoteImage = '<remote-image>'
        clientImage = '<client-image>'
        clientImageMode = $(if ($ClientGlibcDir -ne '') { 'local-image plus mounted glibc loader (no image pull, no image build)' } else { 'local-image' })
        network = $netName
        cases = @($caseResults | ForEach-Object {
            [pscustomobject]@{ case = $_.case; status = $_.status; ms = $_.ms; detail = (Protect "$($_.detail)") }
        })
        passed = ($caseResults | Where-Object { $_.status -eq 'pass' }).Count
        failed = ($caseResults | Where-Object { $_.status -eq 'fail' }).Count
        environmentCountsNote = 'images/volumes 的本地环境绝对计数按 AGENTS §3 不入库；只保留本次运行的增量结论（见 cleanup.json）。'
        provenance = '本轮最终代码重跑：使用当前工作树构建的 Windows 与 Linux grain 二进制；远端镜像与客户端镜像均为本地已有镜像（未从 registry 拉取）。'
    }
    $summary | ConvertTo-Json -Depth 8 | Set-Content -Path (Join-Path $OutDir 'summary.json') -Encoding utf8
    Log "SUMMARY passed=$($summary.passed) failed=$($summary.failed)"
} finally {
    # --- cleanup (containers/net/temp dir), then prove no residue -----------------
    foreach ($name in @($clientA, $clientB, $giteaName)) {
        & docker rm -f $name 2>&1 | Out-Null
    }
    & docker network rm $netName 2>&1 | Out-Null
    Start-Sleep -Milliseconds 500
    # Anonymous volumes created by this run must not survive the cleanup (the
    # client containers mount tmpfs over the image VOLUME, this is the safety net).
    $newVolumeIds = @(docker volume ls -q | Where-Object { $volumeIdsBefore -notcontains $_ })
    foreach ($volumeId in $newVolumeIds) { & docker volume rm $volumeId 2>&1 | Out-Null }
    if ($newVolumeIds.Count -gt 0) { Start-Sleep -Milliseconds 300 }
    $volumeIdsAfter = @(docker volume ls -q)
    $leftoverVolumes = @($volumeIdsAfter | Where-Object { $volumeIdsBefore -notcontains $_ })
    $volumesAfter = $volumeIdsAfter.Count
    $psAfter = (& docker ps -a --format '{{.Names}}' 2>&1 | Out-String)
    $leftover = @($clientA, $clientB, $giteaName) | Where-Object { $psAfter -match [regex]::Escape($_) }
    $imagesAfter = @(docker images -q).Count
    $cleanup = [pscustomobject]@{
        timestamp = (Get-Date).ToUniversalTime().ToString('o')
        containersLeftover = $leftover
        imagesCountBefore = '<local-env-count>'
        imagesCountAfter = '<local-env-count>'
        imagesAdded = $imagesAfter - $imagesBefore
        volumesCountBefore = '<local-env-count>'
        volumesCountAfter = '<local-env-count>'
        volumesAdded = $volumesAfter - $volumesBefore
        leftoverVolumes = $leftoverVolumes.Count
        tempRoot = '<path>'
        cleanupScope = '仅覆盖本次最终代码重跑：本前缀容器、临时 network、临时数据目录已清理；绝对镜像/卷计数按 AGENTS §3 用占位符，仅保留增量。'
        provenance = '本轮最终代码重跑（当前工作树构建的 Windows 与 Linux grain 二进制）。'
    }
    if (Test-Path $root) {
        $sizeBytes = (Get-ChildItem $root -Recurse -File -ErrorAction SilentlyContinue | Measure-Object -Property Length -Sum).Sum
        $cleanup | Add-Member -NotePropertyName tempBytesBeforeDelete -NotePropertyValue $sizeBytes
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
    $cleanup | Add-Member -NotePropertyName tempDeleted -NotePropertyValue (-not (Test-Path $root))
    $cleanup | ConvertTo-Json -Depth 6 | Set-Content -Path (Join-Path $OutDir 'cleanup.json') -Encoding utf8
    if ($cleanup.containersLeftover.Count -gt 0 -or -not $cleanup.tempDeleted -or $cleanup.leftoverVolumes -gt 0) {
        Log "CLEANUP INCOMPLETE leftover=$($cleanup.containersLeftover -join ',') tempDeleted=$($cleanup.tempDeleted) leftoverVolumes=$($cleanup.leftoverVolumes)"
        exit 1
    }
    Log "cleanup ok: no leftover containers, temp dir deleted, images +$($cleanup.imagesAdded), volumes +$($cleanup.volumesAdded), leftoverVolumes=$($cleanup.leftoverVolumes)"
}
