$ErrorActionPreference = "Stop"
$repo = "D:\Projects\Kalari\.worktrees\46-shared-mcp-entry-ownership"
$kalari = Join-Path $repo "target\debug\kalari.exe"
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("kalari46-proof-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $work | Out-Null

function New-Scenario([string]$name) {
    $project = Join-Path $work "$name\project"
    $state = Join-Path $work "$name\state"
    New-Item -ItemType Directory -Force -Path $project, $state | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $project ".mcp.json"), '{"mcpServers":{"demo":{"type":"stdio","command":"demo-server"}},"otherSetting":true}')
    return @{ Project = $project; State = $state; Db = (Join-Path $state "kalari.db") }
}

function Read-Sidecar($scenario) {
    $path = Join-Path $scenario.State "managed-configs.json"
    return (Get-Content -Raw $path | ConvertFrom-Json)
}

function Write-Sidecar($scenario, $sidecar) {
    $path = Join-Path $scenario.State "managed-configs.json"
    [System.IO.File]::WriteAllText($path, ($sidecar | ConvertTo-Json -Depth 20))
}

function Invoke-Kalari([string[]]$argsList) {
    $out = & $kalari @argsList 2>&1 | Out-String
    return @{ Code = $LASTEXITCODE; Output = $out.Trim() }
}

function Connect-Claude($scenario) {
    $r = Invoke-Kalari @("connect", "claude-code", "--yes", "--project", $scenario.Project, "--db", $scenario.Db)
    if ($r.Code -ne 0) { throw "connect failed: $($r.Output)" }
}

$results = @()

foreach ($order in @(@("claude-code", "muse-code"), @("muse-code", "claude-code"))) {
    $s = New-Scenario ("order-" + $order[0])
    $original = [System.IO.File]::ReadAllText((Join-Path $s.Project ".mcp.json"))
    Connect-Claude $s
    $sidecar = Read-Sidecar $s
    $sidecar.entries[0] | Add-Member -NotePropertyName consumers -NotePropertyValue @("claude-code", "muse-code") -Force
    Write-Sidecar $s $sidecar
    $connected = [System.IO.File]::ReadAllText((Join-Path $s.Project ".mcp.json"))

    $first = Invoke-Kalari @("disconnect", $order[0], "--restore", "--project", $s.Project, "--db", $s.Db)
    $afterFirst = [System.IO.File]::ReadAllText((Join-Path $s.Project ".mcp.json"))
    $afterFirstSidecar = Read-Sidecar $s
    if ($first.Code -ne 0) { throw "first disconnect failed: $($first.Output)" }
    if ($afterFirst -ne $connected) { throw "first disconnect rewrote target" }
    if (-not ($afterFirstSidecar.entries[0].consumers -contains $order[1])) { throw "remaining consumer missing" }

    $backup = $afterFirstSidecar.entries[0].backup_path
    $second = Invoke-Kalari @("disconnect", $order[1], "--restore", "--project", $s.Project, "--db", $s.Db)
    $restored = Get-Content -Raw (Join-Path $s.Project ".mcp.json") | ConvertFrom-Json
    if ($second.Code -ne 0) { throw "second disconnect failed: $($second.Output)" }
    if ($restored.otherSetting -ne $true) { throw "unrelated setting lost" }
    if ($null -ne $restored.mcpServers.kalari) { throw "kalari route not removed" }
    if ($restored.mcpServers.demo.command -ne "demo-server") { throw "original server not restored" }
    if ($restored.mcpServers.demo.type -ne "stdio") { throw "original server shape not restored" }
    if (Test-Path $backup) { throw "backup not removed on final release" }
    $finalSidecar = Read-Sidecar $s
    if ($finalSidecar.entries.Count -ne 0) { throw "sidecar not cleared" }
    $results += "AC1 $($order[0])-first: first output=[$($first.Output)]; route retained after first; original restored on final release"
}

$s = New-Scenario "conflict-db"
Connect-Claude $s
$sidecar = Read-Sidecar $s
$sidecar.entries[0] | Add-Member -NotePropertyName consumers -NotePropertyValue @("muse-code") -Force
Write-Sidecar $s $sidecar
$target = Join-Path $s.Project ".mcp.json"
$config = Get-Content -Raw $target | ConvertFrom-Json
$config.mcpServers.kalari.args[$config.mcpServers.kalari.args.Count - 1] = "other.db"
[System.IO.File]::WriteAllText($target, ($config | ConvertTo-Json -Depth 20))
$beforeTarget = [System.IO.File]::ReadAllBytes($target)
$beforeSidecar = [System.IO.File]::ReadAllBytes((Join-Path $s.State "managed-configs.json"))
$conflict = Invoke-Kalari @("connect", "claude-code", "--yes", "--project", $s.Project, "--db", $s.Db)
if ($conflict.Code -eq 0) { throw "conflict attach unexpectedly succeeded" }
$afterTarget = [System.IO.File]::ReadAllBytes($target)
$afterSidecar = [System.IO.File]::ReadAllBytes((Join-Path $s.State "managed-configs.json"))
if ([System.Convert]::ToBase64String($beforeTarget) -ne [System.Convert]::ToBase64String($afterTarget)) { throw "conflict rewrote target" }
if ([System.Convert]::ToBase64String($beforeSidecar) -ne [System.Convert]::ToBase64String($afterSidecar)) { throw "conflict rewrote sidecar" }
$results += "AC2 database conflict: exit=$($conflict.Code); output=[$($conflict.Output)]; target and sidecar byte-identical"

$s = New-Scenario "legacy"
$original = [System.IO.File]::ReadAllText((Join-Path $s.Project ".mcp.json"))
Connect-Claude $s
$sidecar = Read-Sidecar $s
$sidecar.entries[0].PSObject.Properties.Remove("consumers")
Write-Sidecar $s $sidecar
$backup = $sidecar.entries[0].backup_path
if (-not (Test-Path $backup)) { throw "legacy backup missing before restore" }
$legacy = Invoke-Kalari @("disconnect", "claude-code", "--restore", "--project", $s.Project, "--db", $s.Db)
$restored = Get-Content -Raw (Join-Path $s.Project ".mcp.json") | ConvertFrom-Json
if ($legacy.Code -ne 0) { throw "legacy disconnect failed: $($legacy.Output)" }
if ($restored.otherSetting -ne $true) { throw "legacy restore lost unrelated setting" }
if ($null -ne $restored.mcpServers.kalari) { throw "legacy restore kept kalari route" }
if ($restored.mcpServers.demo.command -ne "demo-server") { throw "legacy restore did not restore original server" }
if ($restored.mcpServers.demo.type -ne "stdio") { throw "legacy restore did not restore original shape" }
if (Test-Path $backup) { throw "legacy backup not removed" }
$finalSidecar = Read-Sidecar $s
if ($finalSidecar.entries.Count -ne 0) { throw "legacy sidecar not cleared" }
$results += "AC3 legacy single-owner record: restored original backup and cleared sidecar"

$results | ForEach-Object { Write-Output $_ }
Write-Output "work directory left for inspection: $work"
