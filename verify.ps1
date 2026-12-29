param(
    [Parameter(Mandatory = $true)][string]$Worktree,
    [Parameter(Mandatory = $true)][string]$OutDir
)

$ErrorActionPreference = 'Stop'
$kalari = Join-Path $Worktree 'target\debug\kalari.exe'
if (-not (Test-Path $kalari)) {
    throw "kalari binary not built at $kalari"
}
$OutDir = (Resolve-Path $OutDir).Path
$tempRoot = Join-Path $env:TEMP ("opencode\kalari-proof-9-" + [guid]::NewGuid().ToString('N'))
$project = Join-Path $tempRoot 'project'
$state = Join-Path $tempRoot 'state'
$emptyHome = Join-Path $tempRoot 'empty-home'
New-Item -ItemType Directory -Path $project, $state, $emptyHome -Force | Out-Null
$originalHome = $env:HOME
$originalUserProfile = $env:USERPROFILE
$originalXdgConfigHome = $env:XDG_CONFIG_HOME
$env:HOME = $emptyHome
$env:USERPROFILE = $emptyHome
$env:XDG_CONFIG_HOME = Join-Path $emptyHome '.config'

$canaryEnv = 'PROOF_CANARY_ENV_9f2c1d7a'
$canaryArg = 'PROOF_CANARY_ARG_7a4b3e11'
$canaryOpencode = 'PROOF_CANARY_OPENCODE_55c0e9'
$dbPath = Join-Path $state 'kalari.db'

function Assert($condition, $message) {
    if (-not $condition) { throw "ASSERTION FAILED: $message" }
}

function Invoke-Kalari([string[]]$Arguments, [string]$LogName, [string]$InputText = '') {
    $logPath = Join-Path $OutDir $LogName
    if ($InputText) {
        $output = $InputText | & $kalari @Arguments 2>&1
    } else {
        $output = & $kalari @Arguments 2>&1
    }
    $exit = $LASTEXITCODE
    $text = ($output | Out-String)
    Set-Content -Path $logPath -Value $text -Encoding utf8
    return [pscustomobject]@{ ExitCode = $exit; Text = $text; Log = $logPath }
}

function Save-Copy([string]$Source, [string]$Destination) {
    Copy-Item -Path $Source -Destination (Join-Path $OutDir $Destination) -Force
}

# --- Seed project-local agent configs with plaintext canaries ---
$claudePath = Join-Path $project '.mcp.json'
$claudeSeed = @"
{
  "mcpServers": {
    "proof-claude": {
      "type": "stdio",
      "command": "demo-server",
      "args": ["--token=$canaryArg"],
      "env": { "API_KEY": "$canaryEnv", "MODE": "fast" }
    }
  },
  "otherSetting": true
}
"@
Set-Content -Path $claudePath -Value $claudeSeed -Encoding utf8

$opencodePath = Join-Path $project 'opencode.json'
$opencodeSeed = @"
{
  "`$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "proof-opencode": {
        "type": "local",
        "command": ["demo-server", "--api-key", "$canaryOpencode"],
        "environment": { "API_KEY": "$canaryEnv", "MODE": "fast" }
      }
    }
  },
  "theme": "dark"
}
"@
Set-Content -Path $opencodePath -Value $opencodeSeed -Encoding utf8

# --- Scenario AC1: connect both agents, scrubbed backup + sidecar ---
$claudeConnect = Invoke-Kalari @('connect', 'claude-code', '--yes', '--project', $project, '--db', $dbPath) 'connect-claude.log'
Assert ($claudeConnect.ExitCode -eq 0) "connect claude-code failed: $($claudeConnect.Text)"
$claudeConnected = Get-Content -Raw $claudePath | ConvertFrom-Json
$claudeServers = @($claudeConnected.mcpServers.PSObject.Properties.Name)
Assert ($claudeServers.Count -eq 1 -and $claudeServers[0] -eq 'kalari') "claude config was not replaced with only kalari: $claudeServers"
Assert ($claudeConnected.otherSetting -eq $true) 'claude top-level settings lost'
$claudeArgs = @($claudeConnected.mcpServers.kalari.args)
Assert ($claudeArgs -contains 'serve') 'claude kalari entry lacks serve'
$projectIndex = [Array]::IndexOf($claudeArgs, '--project')
Assert ($projectIndex -ge 0 -and $claudeArgs[$projectIndex + 1] -eq $project) 'claude kalari entry lacks --project <root>'
Save-Copy $claudePath 'claude-connected.json'

$opencodeConnect = Invoke-Kalari @('connect', 'opencode', '--yes', '--project', $project, '--db', $dbPath) 'connect-opencode.log'
Assert ($opencodeConnect.ExitCode -eq 0) "connect opencode failed: $($opencodeConnect.Text)"
$opencodeConnected = Get-Content -Raw $opencodePath | ConvertFrom-Json
$ocServers = @($opencodeConnected.mcp.servers.PSObject.Properties.Name)
Assert ($ocServers.Count -eq 1 -and $ocServers[0] -eq 'kalari') 'opencode config was not replaced with only kalari'
Assert ($opencodeConnected.mcp.servers.kalari.type -eq 'local') 'opencode kalari entry type is not local'
$ocCommand = @($opencodeConnected.mcp.servers.kalari.command)
Assert ($ocCommand -contains 'serve') 'opencode kalari entry lacks serve'
$ocProjectIndex = [Array]::IndexOf($ocCommand, '--project')
Assert ($ocProjectIndex -ge 0 -and $ocCommand[$ocProjectIndex + 1] -eq $project) 'opencode kalari entry lacks --project <root>'
Save-Copy $opencodePath 'opencode-connected.json'

$sidecarPath = Join-Path $state 'managed-configs.json'
Assert (Test-Path $sidecarPath) 'managed-configs.json was not written'
$sidecar = Get-Content -Raw $sidecarPath | ConvertFrom-Json
Assert (@($sidecar.entries).Count -eq 2) 'managed-configs.json must record both agents'
Save-Copy $sidecarPath 'managed-configs.json'
$scanFiles = @($claudePath, $opencodePath, $sidecarPath)
$backupPaths = @()
foreach ($entry in $sidecar.entries) {
    Assert ($entry.managed_keys -contains 'kalari') "managed_keys missing kalari for $($entry.agent)"
    Assert ($entry.synced_sha256.Length -eq 64) "synced_sha256 missing for $($entry.agent)"
    Assert (@($entry.scrubbed_originals.PSObject.Properties.Name).Count -eq 1) "scrubbed_originals missing original server for $($entry.agent)"
    Assert (Test-Path $entry.backup_path) "backup missing for $($entry.agent)"
    $backupName = "backup-$($entry.agent).json"
    Save-Copy $entry.backup_path $backupName
    $scanFiles += $entry.backup_path
    $backupPaths += $entry.backup_path
}
$scanText = ($scanFiles | ForEach-Object { Get-Content -Raw $_ }) -join "`n"
$scanLog = @()
foreach ($canary in @($canaryEnv, $canaryArg, $canaryOpencode)) {
    $leaked = $scanText.Contains($canary)
    $scanLog += "canary '$canary' present=$leaked"
    Assert (-not $leaked) "canary leaked: $canary"
}
$scanLog += "canaries scanned in: $($scanFiles -join ', ')"
Set-Content -Path (Join-Path $OutDir 'canary-scan.log') -Value ($scanLog -join "`n") -Encoding utf8

# --- Scenario AC2: direct bypass entry flagged by doctor and serve, file untouched ---
$claudeWithBypass = Get-Content -Raw $claudePath | ConvertFrom-Json
$claudeWithBypass.mcpServers | Add-Member -NotePropertyName 'apm-added' -NotePropertyValue ([pscustomobject]@{ type = 'stdio'; command = 'apm-server'; args = @('serve') })
$claudeWithBypassText = $claudeWithBypass | ConvertTo-Json -Depth 20
Set-Content -Path $claudePath -Value $claudeWithBypassText -Encoding utf8
Save-Copy $claudePath 'claude-with-bypass.json'
$beforeHash = (Get-FileHash -Algorithm SHA256 -Path $claudePath).Hash

$doctor = Invoke-Kalari @('doctor', '--project', $project, '--db', $dbPath) 'doctor-bypass.log'
Assert ($doctor.Text.Contains('apm-added')) 'doctor did not flag apm-added'
Assert ($doctor.Text.Contains('bypassing direct MCP server')) 'doctor did not use explicit bypass wording'
$afterDoctorHash = (Get-FileHash -Algorithm SHA256 -Path $claudePath).Hash
Assert ($beforeHash -eq $afterDoctorHash) 'doctor modified .mcp.json'

$serveInput = @(
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"proof","version":"0.1.0"}}}',
    '{"jsonrpc":"2.0","method":"notifications/initialized"}'
) -join "`n"
$serve = Invoke-Kalari @('serve', '--project', $project, '--db', $dbPath) 'serve-bypass.log' ($serveInput + "`n")
Assert ($serve.ExitCode -eq 0) "serve exited $($serve.ExitCode): $($serve.Text)"
Assert ($serve.Text.Contains('apm-added')) 'serve did not warn about apm-added'
Assert ($serve.Text.Contains('bypassing')) 'serve did not warn about bypassing'
$afterServeHash = (Get-FileHash -Algorithm SHA256 -Path $claudePath).Hash
Assert ($beforeHash -eq $afterServeHash) 'serve modified .mcp.json'

# --- Scenario AC3: hand-edit after connect, restore preserves edits and originals ---
$handEdited = Get-Content -Raw $claudePath | ConvertFrom-Json
$handEdited.mcpServers | Add-Member -NotePropertyName 'manual' -NotePropertyValue ([pscustomobject]@{ type = 'stdio'; command = 'manual-server' })
$handEdited | Add-Member -NotePropertyName 'userEdit' -NotePropertyValue ([pscustomobject]@{ keep = $true })
Set-Content -Path $claudePath -Value ($handEdited | ConvertTo-Json -Depth 20) -Encoding utf8
Save-Copy $claudePath 'claude-hand-edited.json'

$disconnectClaude = Invoke-Kalari @('disconnect', 'claude-code', '--restore', '--project', $project, '--db', $dbPath) 'disconnect-claude.log' "n`n"
Assert ($disconnectClaude.ExitCode -eq 0) "disconnect claude failed: $($disconnectClaude.Text)"
Assert ($disconnectClaude.Text.Contains('PLAINTEXT')) 'disconnect did not print explicit plaintext warning'
$restoredClaudeText = Get-Content -Raw $claudePath
Assert (-not ($restoredClaudeText.Contains($canaryEnv) -or $restoredClaudeText.Contains($canaryArg))) 'canary restored after declining refill'
Assert (-not $restoredClaudeText.Contains('kalari')) 'kalari entry remained after restore'
$restoredClaude = $restoredClaudeText | ConvertFrom-Json
Assert ($restoredClaude.userEdit.keep -eq $true) 'user top-level hand edit lost'
Assert ($restoredClaude.mcpServers.manual.command -eq 'manual-server') 'user-added server lost'
Assert ($restoredClaude.mcpServers.'proof-claude'.env.MODE -eq 'fast') 'original proof-claude MODE not restored'
Assert ($restoredClaude.mcpServers.'proof-claude'.env.API_KEY -eq '') 'scrubbed API_KEY should be empty when refill declined'
Assert ($restoredClaude.mcpServers.PSObject.Properties.Name -contains 'apm-added') 'user-added apm-added entry lost'
Save-Copy $claudePath 'claude-restored.json'

$disconnectOpencode = Invoke-Kalari @('disconnect', 'opencode', '--restore', '--project', $project, '--db', $dbPath) 'disconnect-opencode.log' "n`n"
Assert ($disconnectOpencode.ExitCode -eq 0) "disconnect opencode failed: $($disconnectOpencode.Text)"
$restoredOpencodeText = Get-Content -Raw $opencodePath
Assert (-not $restoredOpencodeText.Contains($canaryEnv)) 'opencode canary env restored'
Assert (-not $restoredOpencodeText.Contains($canaryOpencode)) 'opencode canary arg restored'
Assert (-not $restoredOpencodeText.Contains('kalari')) 'opencode kalari entry remained'
$restoredOpencode = $restoredOpencodeText | ConvertFrom-Json
Assert ($restoredOpencode.theme -eq 'dark') 'opencode theme lost'
Assert ($restoredOpencode.mcp.servers.'proof-opencode'.environment.MODE -eq 'fast') 'opencode original env not restored'
Save-Copy $opencodePath 'opencode-restored.json'

$sidecarAfter = Get-Content -Raw $sidecarPath | ConvertFrom-Json
Assert (@($sidecarAfter.entries).Count -eq 0) 'sidecar entries not cleared after restores'
Save-Copy $sidecarPath 'managed-configs-restored.json'

# Remove synthetic proof keychain entries created by connect.
if ($IsWindows -and (Get-Command cmdkey -ErrorAction SilentlyContinue)) {
    foreach ($target in @(
        'proof-claude/API_KEY.kalari',
        'proof-claude/TOKEN.kalari',
        'proof-opencode/API_KEY.kalari',
        'proof-opencode/API_KEY_2.kalari'
    )) {
        & cmdkey /delete:$target 2>$null | Out-Null
    }
}

Set-Content -Path (Join-Path $OutDir 'scenario-summary.log') -Value @(
    'AC1 connect claude-code: PASS',
    'AC1 connect opencode: PASS',
    'AC1 secret-scrubbed backups + sidecar canary scan: PASS',
    'AC2 doctor bypass flag without edit: PASS',
    'AC2 serve bypass warning without edit (exit 0): PASS',
    'AC3 hand-edited claude restore preserves edits and restores originals: PASS',
    'AC3 opencode restore: PASS',
    "temp state retained at: $tempRoot"
) -Encoding utf8
$env:HOME = $originalHome
$env:USERPROFILE = $originalUserProfile
$env:XDG_CONFIG_HOME = $originalXdgConfigHome
Write-Output "ALL SCENARIOS PASSED"
