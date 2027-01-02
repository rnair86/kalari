$ErrorActionPreference = "Continue"
$kalari = "D:\Projects\Kalari\.worktrees\47-muse-code-adapter\target\debug\kalari.exe"
$fake = "D:\Projects\Kalari\.worktrees\47-muse-code-adapter\target\debug\fake_mcp_server.exe"
$stamp = [DateTime]::UtcNow.ToString("yyyy-MM-ddTHHmmssZ")
$proof = Join-Path $env:TEMP "proof\47\$stamp-trusted"
New-Item -ItemType Directory -Path $proof -Force | Out-Null
$log = Join-Path $proof "trusted-run.log"
function Log($text) { $text | Tee-Object -FilePath $log -Append }

$root = Join-Path $env:TEMP ("kalari-47-trusted-" + [guid]::NewGuid().ToString("N"))
$proj = Join-Path $root "my proj"
$state = Join-Path $root "state"
$cfg = Join-Path $root "cfg"; $data = Join-Path $root "data"; $xstate = Join-Path $root "xstate"
$fhome = Join-Path $root "home"
New-Item -ItemType Directory -Path $proj, $state, $cfg, $data, $xstate, $fhome -Force | Out-Null
$db = Join-Path $state "kalari.db"
$env:XDG_CONFIG_HOME = $cfg; $env:XDG_DATA_HOME = $data; $env:XDG_STATE_HOME = $xstate
$env:HOME = $fhome; $env:USERPROFILE = $fhome
$env:META_API_KEY = "dummy"
Push-Location $proj
git init -q; git config user.email t@t.t; git config user.name t
Set-Content README.md "x"; git add README.md; git commit -qm init | Out-Null

Log "=== T1: kalari add fake server ==="
$serverJson = Join-Path $root "server.json"
Set-Content $serverJson ('{"command":"' + ($fake -replace '\\','\\') + '","args":[]}')
$out = & $kalari add $serverJson --as fake --yes --db $db 2>&1 | Out-String
Log $out
Log "--- config.toml:"
Log (Get-Content (Join-Path $state "config.toml") -Raw)

Log "=== T2: kalari connect muse-code ==="
Set-Content .mcp.json '{"mcpServers":{"demo":{"type":"stdio","command":"demo-server","args":["--serve"]}},"otherSetting":true}'
$out = & $kalari connect muse-code --project $proj --db $db --yes 2>&1 | Out-String
Log $out

Log "=== T3: start mock Responses endpoint ==="
$mockLog = Join-Path $proof "mock-requests.log"
$env:MOCK_LOG = $mockLog; $env:MOCK_PORT = "18765"
$mock = Start-Process python -ArgumentList (Join-Path $env:TEMP "proof\47\mock-responses.py") -PassThru -WindowStyle Hidden
Start-Sleep -Seconds 2
Log ("mock pid=" + $mock.Id)

Log "=== T4: muse exec trusted from project root ==="
$out = muse exec --trust-workspace --base-url http://127.0.0.1:18765/v1 --model muse-spark-1.1 "Use the fake echo MCP tool to echo hello-47" 2>&1 | Out-String
Log $out
Log "exec exit=$LASTEXITCODE"
Log "--- kalari history:"
$out = & $kalari history --db $db 2>&1 | Out-String
Log $out

Log "=== T5: muse exec trusted from nested dir ==="
New-Item -ItemType Directory -Path nested -Force | Out-Null
Push-Location nested
$out = muse exec --trust-workspace --base-url http://127.0.0.1:18765/v1 --model muse-spark-1.1 "Use the fake echo MCP tool to echo hello-47" 2>&1 | Out-String
Log $out
Log "exec exit=$LASTEXITCODE"
Pop-Location
$out = & $kalari history --db $db 2>&1 | Out-String
Log "--- kalari history after nested:"
Log $out

Log "=== T6: mock request log ==="
Log (Get-Content $mockLog -Raw)
Stop-Process -Id $mock.Id -Force -ErrorAction SilentlyContinue

Log "=== T7: disconnect muse-code --restore ==="
$out = ("y`n" | & $kalari disconnect muse-code --restore --project $proj --db $db 2>&1 | Out-String)
Log $out
Log (Get-Content .mcp.json -Raw)
Log "FIXTURE=$root"
Log "PROOF=$proof"
Pop-Location
