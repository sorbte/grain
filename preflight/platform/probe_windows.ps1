# Grain preflight: Windows 11 x64 platform capability probe.
# Read-only except temp directories under $env:TEMP (cleaned before exit).
# Output: preflight/results/platform-windows.json
$ErrorActionPreference = 'Stop'
$ResultDir = Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) 'preflight\results'
$OutFile = Join-Path $ResultDir 'platform-windows.json'
$ProbeRoot = Join-Path $env:TEMP ('grain-platform-probe-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force -Path $ProbeRoot, $ResultDir | Out-Null

function Safe([scriptblock]$sb) {
  try { return @{ ok = $true; value = (& $sb) } }
  catch { return @{ ok = $false; error = ($_.Exception.GetType().Name + ': ' + $_.Exception.Message.Split("`n")[0]) } }
}
function Show-Hex([byte[]]$b) { ($b | ForEach-Object { $_.ToString('X2') }) -join ' ' }

$r = [ordered]@{}
$r.generatedAt = (Get-Date).ToString('o')
$r.host = [ordered]@{}
$os = Get-CimInstance Win32_OperatingSystem
$cs = Get-CimInstance Win32_ComputerSystem
$r.host.os = $os.Caption
$r.host.build = $os.BuildNumber
$r.host.arch = $os.OSArchitecture
$r.host.cpuLogical = [Environment]::ProcessorCount
$r.host.ramGB = [math]::Round($cs.TotalPhysicalMemory / 1GB, 1)
$r.host.psVersion = $PSVersionTable.PSVersion.ToString()
$r.host.longPathsEnabled = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem' -Name LongPathsEnabled -ErrorAction SilentlyContinue).LongPathsEnabled
$r.host.git = (git --version 2>&1 | Out-String).Trim()
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
$r.host.cargoOnPath = if ($cargoCmd) { $cargoCmd.Source } else { $null }
$cargoHome = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
$r.host.cargoAtCargoHome = Test-Path $cargoHome
if (Test-Path $cargoHome) {
  $r.host.rustcVersion = (& (Join-Path $env:USERPROFILE '.cargo\bin\rustc.exe') --version 2>&1 | Out-String).Trim()
  $r.host.cargoVersion = (& $cargoHome --version 2>&1 | Out-String).Trim()
}
$r.paths = [ordered]@{
  drive = [ordered]@{}
}
Get-Volume | Where-Object { $_.DriveLetter } | ForEach-Object {
  $r.paths.drive[[string]$_.DriveLetter] = [ordered]@{ fs = $_.FileSystem; sizeGB = [math]::Round($_.Size / 1GB, 0); freeGB = [math]::Round($_.SizeRemaining / 1GB, 0) }
}

# 1) case sensitivity
$r.caseSensitivity = Safe {
  $d = Join-Path $ProbeRoot 'case'; New-Item -ItemType Directory -Path $d | Out-Null
  Set-Content -Path (Join-Path $d 'CaseProbe.txt') -Value 'x' -NoNewline
  $v = [ordered]@{
    lowerVisible = (Test-Path (Join-Path $d 'caseprobe.txt'))
    upperVisible = (Test-Path (Join-Path $d 'CASEPROBE.TXT'))
  }
  Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
  $v
}

# 2) raw LF preservation (direct byte write, no editor)
$r.lfBytes = Safe {
  $p = Join-Path $ProbeRoot 'lf.txt'
  [System.IO.File]::WriteAllBytes($p, [byte[]](0x61, 0x0A, 0x62, 0x0A))
  $hex = Show-Hex ([System.IO.File]::ReadAllBytes($p))
  Remove-Item $p -Force -ErrorAction SilentlyContinue
  $hex
}

# 3) default ACL entry count for a fresh directory
$r.aclDefaultEntries = Safe {
  $d = Join-Path $ProbeRoot 'acl'; New-Item -ItemType Directory -Path $d | Out-Null
  $n = (Get-Acl $d).Access.Count
  Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
  $n
}

# 4) AF_UNIX bind / second bind / socket cleanup
$r.afUnix = Safe {
  $sp = Join-Path $ProbeRoot 'probe.sock'
  $s = [System.Net.Sockets.Socket]::new([System.Net.Sockets.AddressFamily]::Unix, [System.Net.Sockets.SocketType]::Stream, [System.Net.Sockets.ProtocolType]::Unspecified)
  $s.Bind([System.Net.Sockets.UnixDomainSocketEndPoint]::new($sp)); $s.Listen(1)
  $second = 'unknown'
  $s2 = [System.Net.Sockets.Socket]::new([System.Net.Sockets.AddressFamily]::Unix, [System.Net.Sockets.SocketType]::Stream, [System.Net.Sockets.ProtocolType]::Unspecified)
  try { $s2.Bind([System.Net.Sockets.UnixDomainSocketEndPoint]::new($sp)); $second = 'OK(unexpected)'; $s2.Close() }
  catch { $second = 'FAIL: ' + $_.Exception.InnerException.GetType().Name }
  $s.Close()
  $v = [ordered]@{ bind = 'OK'; secondBind = $second; socketFileAfterClose = (Test-Path $sp) }
  Remove-Item $sp -Force -ErrorAction SilentlyContinue
  $v
}

# 5) exclusive lock via share mode + pid-read share mode
$r.exclusiveLock = Safe {
  $p = Join-Path $ProbeRoot 'daemon.lock'
  $holder = [System.IO.FileStream]::new($p, [System.IO.FileMode]::Create, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::Read)
  $second = 'unknown'; $reader = 'unknown'
  try { $fs = [System.IO.FileStream]::new($p, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None); $second = 'OK(unexpected)'; $fs.Close() }
  catch { $second = 'FAIL: ' + $_.Exception.InnerException.GetType().Name }
  try { $fs = [System.IO.FileStream]::new($p, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite); $reader = 'OK'; $fs.Close() }
  catch { $reader = 'FAIL: ' + $_.Exception.InnerException.GetType().Name }
  $holder.Close()
  $v = [ordered]@{ secondExclusive = $second; pidReaderWithReadWriteShare = $reader }
  Remove-Item $p -Force -ErrorAction SilentlyContinue
  $v
}

# 6) replace/get rename while target is open
$r.replaceWhileOpen = Safe {
  $d = Join-Path $ProbeRoot 'replace'; New-Item -ItemType Directory -Path $d | Out-Null
  $dst = Join-Path $d 'dst.txt'; $src = Join-Path $d 'src.txt'; $bak = Join-Path $d 'bak.txt'
  Set-Content -Path $dst -Value 'old' -NoNewline; Set-Content -Path $src -Value 'new' -NoNewline
  $h = [System.IO.FileStream]::new($dst, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::Read)
  $replace = 'unknown'
  try { [System.IO.File]::Replace($src, $dst, $bak); $replace = 'OK(unexpected)' }
  catch { $replace = 'FAIL: ' + $_.Exception.InnerException.GetType().Name }
  $h.Close()
  Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
  $replace
}

# 7) directory FlushFileBuffers (read/write access)
$r.directoryFlush = Safe {
  $d = Join-Path $ProbeRoot 'dirflush'; New-Item -ItemType Directory -Path $d | Out-Null
  $code = @'
using System;
using System.Runtime.InteropServices;
public class GrainDirFlush {
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  static extern IntPtr CreateFileW(string lpFileName, uint dwDesiredAccess, uint dwShareMode, IntPtr lpSecurityAttributes, uint dwCreationDisposition, uint dwFlagsAndAttributes, IntPtr hTemplateFile);
  [DllImport("kernel32.dll", SetLastError=true)]
  static extern bool FlushFileBuffers(IntPtr hFile);
  [DllImport("kernel32.dll", SetLastError=true)]
  static extern bool CloseHandle(IntPtr hObject);
  public static string RunRead(string path) { return Run(path, 0x80000000u); }
  public static string RunWrite(string path) { return Run(path, 0x40000000u); }
  static string Run(string path, uint access) {
    IntPtr h = CreateFileW(path, access, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero);
    if (h == (IntPtr)(-1)) return "CreateFileW FAIL err=" + Marshal.GetLastWin32Error();
    bool ok = FlushFileBuffers(h); int err = Marshal.GetLastWin32Error(); CloseHandle(h);
    return "ok=" + ok + " err=" + err;
  }
}
'@
  Add-Type -TypeDefinition $code -ErrorAction SilentlyContinue | Out-Null
  $v = [ordered]@{ genericRead = [GrainDirFlush]::RunRead($d); genericWrite = [GrainDirFlush]::RunWrite($d) }
  Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
  $v
}

# 8) long path via .NET (Rust std will be tested separately after toolchain install)
$r.longPath = Safe {
  $deep = $ProbeRoot
  for ($i = 0; $i -lt 12; $i++) { $deep = Join-Path $deep ('d' + $i + ('x' * 20)) }
  $create = 'unknown'
  try { [System.IO.Directory]::CreateDirectory($deep) | Out-Null; [System.IO.File]::WriteAllText((Join-Path $deep 'a.txt'), 'x'); $create = 'OK' }
  catch { $create = 'FAIL: ' + $_.Exception.GetType().Name }
  $v = [ordered]@{ pathLength = $deep.Length; longPathsEnabled = $r.host.longPathsEnabled; createWrite = $create }
  Remove-Item -Recurse -Force $ProbeRoot -ErrorAction SilentlyContinue
  $v
}

# 9) git EOL behavior (temp repo; per-command -c, no global config modified)
$r.gitEol = Safe {
  $d = Join-Path $ProbeRoot 'git'; New-Item -ItemType Directory -Path $d | Out-Null
  Push-Location $d
  try {
    git init -q
    [System.IO.File]::WriteAllBytes((Join-Path $d 'lf.md'), [byte[]](0x61, 0x0A, 0x62, 0x0A))
    git -c user.name=probe -c user.email=probe@local -c core.autocrlf=false add lf.md | Out-Null
    git -c user.name=probe -c user.email=probe@local -c core.autocrlf=false commit -qm probe
    Remove-Item lf.md
    git -c core.autocrlf=true checkout -- lf.md 2>$null
    $noAttrs = Show-Hex ([System.IO.File]::ReadAllBytes((Join-Path $d 'lf.md')))
    Remove-Item lf.md
    Set-Content -Path (Join-Path $d '.gitattributes') -Value '* text eol=lf' -Encoding ascii
    git -c user.name=probe -c user.email=probe@local -c core.autocrlf=false add .gitattributes | Out-Null
    git -c user.name=probe -c user.email=probe@local -c core.autocrlf=false commit -qm attrs
    git -c core.autocrlf=true checkout -- lf.md 2>$null
    $withAttrs = Show-Hex ([System.IO.File]::ReadAllBytes((Join-Path $d 'lf.md')))
    [ordered]@{ autocrlfTrueNoAttributes = $noAttrs; autocrlfTrueWithGitattributes = $withAttrs }
  } finally { Pop-Location }
}

$r.probeRoot = $ProbeRoot
$json = $r | ConvertTo-Json -Depth 8
$json | Set-Content -Path $OutFile -Encoding utf8
Remove-Item -Recurse -Force $ProbeRoot -ErrorAction SilentlyContinue
Write-Output ("WROTE " + $OutFile)
Write-Output $json
