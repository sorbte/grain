# Sanitize command/test output before it is stored as repository evidence.
#
# Repo policy: generated evidence must not contain environment-specific details
# (absolute local paths, host/user names, local toolchains, local image tags...).
# This filter only knows *runtime* values (host/user env) and generic path shapes;
# it never hardcodes a machine's literals. Reads stdin, writes sanitized lines.

$ErrorActionPreference = 'Stop'

function Protect([string]$Text) {
    if ($null -eq $Text) { return '' }
    # URL userinfo (credentials/tokens) must never reach stored evidence.
    $Text = [regex]::Replace($Text, '(?i)([a-z][a-z0-9+.-]*://)[^/\s"''`<>@]+@', '$1<credentials>@')
    # Windows drive-letter absolute paths (C:\..., E:/...) → <path>.
    $Text = [regex]::Replace($Text, '(?i)(?<![A-Za-z0-9_])[A-Z]:[\\/][^\s"''`<>|,;)\]]*', '<path>')
    # Linux absolute paths under common runtime roots (incl. mounts) → <path>.
    $Text = [regex]::Replace($Text, '/(?:mnt/[a-z]|root|home/[^/\s]+|tmp)(?:/[^\s"''`<>|,;)\]]*)?', '<path>')
    # UNC-style paths.
    $Text = [regex]::Replace($Text, '(?i)\\\\[^\\\s]+\\[^\s"''`<>|,;)\]]*', '<path>')
    if ($env:COMPUTERNAME) { $Text = $Text.Replace($env:COMPUTERNAME, '<host>') }
    if ($env:USERNAME) { $Text = $Text.Replace($env:USERNAME, '<user>') }
    if ($env:USERPROFILE) { $Text = $Text.Replace($env:USERPROFILE, '<home>') }
    if ($env:HOME) { $Text = $Text.Replace($env:HOME, '<home>') }
    return $Text
}

$reader = [Console]::In
while ($true) {
    $line = $reader.ReadLine()
    if ($null -eq $line) { break }
    [Console]::Out.WriteLine((Protect $line))
}
