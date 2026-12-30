# Agent compatibility probes

Observed behavior of coding CLIs against `kalari serve` over stdio. A row is a pass only if it was
observed. "Unmeasured" rows carry a follow-up in the last section.

## Run

- Date: 2026-12-30. OS: Windows 11 Pro, build 26300. macOS and Linux are unmeasured.
- Kalari 0.1.0, debug build of `8c9ac53`.
- Upstream: `fake_mcp_server`, added with `kalari add <json> --as fake --yes --db <db>`.
  Rules: `fake__echo` = allow (read-only), `fake__mutate_item` = ask.

| CLI | Version | MCP protocol | Advertised elicitation |
|---|---|---|---|
| Codex CLI | 0.180.0 | `2026-07-28` | `form`, `url` |
| Antigravity CLI | 1.6.5 | `2026-07-28` | `form`, `url` |
| Muse Code | 1.5.5 | `2025-06-18` | none (`capabilities: {}`) |

## Fixtures and isolation

Each client ran in a throwaway git repository whose path contains a space. The entry pointed at a
stdio logger that forwards to Kalari and records every JSON-RPC line. The logger is omitted from the
shapes below. `<project>` and `<db>` are absolute paths.

| CLI | Isolation | Model |
|---|---|---|
| Codex | `CODEX_HOME=<fixture>` | None for `app-server`. Local scripted Responses endpoint for `exec`. |
| Muse | `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME` set to the fixture | Local scripted Responses endpoint (`--base-url`, dummy `META_API_KEY`). |
| Antigravity | `USERPROFILE` and `HOME` set to the fixture | Real model, signed in through the OS keyring. |

No probe wrote to the real user configuration or trust files.

## Entry shapes

Codex, `<project>/.codex/config.toml`:

```toml
[mcp_servers.kalari]
command = "<kalari>"
args = ["serve", "--project", "<project>", "--db", "<db>"]
```

Antigravity, `<project>/.agents/mcp_config.json`, and Muse, `<project>/.mcp.json`:

```json
{
  "mcpServers": {
    "kalari": {
      "command": "<kalari>",
      "args": ["serve", "--project", "<project>", "--db", "<db>"]
    }
  }
}
```

Muse also accepts the Claude Code form with `"type": "stdio"`.

## Trust and working directory

| Scenario | Codex | Muse | Antigravity |
|---|---|---|---|
| Trusted, project root | Loaded | Loaded, with and without `type` | Trust record not set, see below |
| Trusted, nested directory | Loaded | Loaded, with and without `type` | Trust record not set, see below |
| Untrusted | Not loaded: `unknown MCP server 'kalari'` | Not started: no frames reached Kalari | Unmeasured |

- Codex trust: `[projects.'<project>'] trust_level = "trusted"` in the fixture `CODEX_HOME`.
- Muse trust: `--trust-workspace` (this run only).
- Antigravity: a fresh home with no trust record still loaded the workspace file from the root and a
  nested directory in print mode. Restricted mode was not reproduced, so no trust claim is made.
- `muse mcp list --json` and `agy mcp list` reported no servers although sessions loaded the project
  entry. Do not use either command to verify a connection.

## Calls and approvals

| Scenario | Codex | Muse | Antigravity |
|---|---|---|---|
| `tools/list` | Pass | Pass | Pass |
| Read-only call | Pass | Pass | Pass |
| Approve | Pass (`app-server`) | Unsupported | Unmeasured |
| Deny | Blocked, pass (`app-server`) | Unsupported | Unmeasured |
| Decline | Blocked, pass (`app-server`) | Unsupported | Unmeasured |
| Cancel | Blocked, pass (`app-server`) | Unsupported | Unmeasured |

The Codex `app-server` rows use a script as the app-server client, answering the elicitation that
Codex forwards. They do not exercise the Codex terminal UI, which is unmeasured.

No mutating call was dispatched without an explicit `approve`.

### Headless behavior for `ask` tools

| Command | Observed |
|---|---|
| `codex exec` (`-a on-request` or `-a never`) | Codex cancels before dispatch: `MCP tool call cancelled: interactive approval is unavailable in exec mode`. |
| `codex exec` with `default_tools_approval_mode = "approve"` on the entry | Kalari returns `input_required`, Codex answers `cancel`, Kalari returns `ERR_APPROVAL_REQUIRED`. |
| `muse exec` (default) | Muse denies before dispatch: `this action needs approval, but no one is available to answer it`. |
| `muse exec --approval-mode never --disable-approval` | Kalari returns `ERR_APPROVAL_REQUIRED`: `this client does not support form elicitation`. |
| `agy -p` (default) | Antigravity auto-denies its `mcp` permission. The read-only call ran without it. |
| `agy -p --dangerously-skip-permissions` | Fails in the client: `elicitation result content does not match requested schema: ... missing properties: ["decision"]`. |

## Blockers

- **Muse Code cannot approve `ask` tools.** It advertised no elicitation capability in `muse exec`
  or at interactive startup. Kalari fails closed. Muse support is limited to `allow` rules until the
  client adds form elicitation.
  Reproduce: run the Muse fixture and inspect the `initialize` request for `capabilities`.

No scenario timed out.

## Unmeasured, with follow-up

Set up the fixture above, then run these by hand and check the decision with
`kalari history --db <db>`.

| Gap | Follow-up |
|---|---|
| Codex terminal UI approve, deny, cancel | `CODEX_HOME=<fixture> codex -C <project>`, ask for `fake__mutate_item` with target `x`. Repeat once per answer. |
| Antigravity interactive approve, deny, cancel | From `<project>`, run `agy`, ask for `fake__mutate_item` with target `x`. Repeat once per answer. |
| Antigravity restricted or untrusted workspace | Open `<project>` interactively with a fresh home, decline workspace trust, then ask it to list the Kalari tools. |
| macOS and Linux | Repeat all tables on each OS. |
