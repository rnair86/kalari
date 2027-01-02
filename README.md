# Kalari

Kalari is a lightweight local Rust runtime that sits between your coding agents (such as Claude Code and OpenCode) and your local MCP tool servers. It gives you one place to control tool permissions, protect API keys, catch silent tool changes, manage skills, and review local call history without needing Docker Desktop or a Node.js runtime for Kalari itself.

```text
Coding Agents (Claude Code, OpenCode)
                |
                v  (stdio JSON-RPC)
         [ kalari serve ]
         - Checks allow / ask / deny rules
         - Prompts you for approval when needed
         - Injects secrets from your OS keychain
         - Detects changed commands or tool definitions
         - Logs activity locally in SQLite
                |
                v  (started lazily on first tool call)
     Local MCP Tool Servers (GitHub, Postgres, etc.)
```

## Why Kalari Exists

When you connect several coding agents to local MCP servers, four problems show up quickly:

1. **Scattered permissions**: Every agent has its own config file and approval rules.
2. **Plaintext API keys**: Tokens often end up sitting in plain JSON files inside your project folders or backups.
3. **Silent updates**: A tool server can change its launch command or tool definitions between runs without telling you.
4. **Heavy startup**: Starting every tool server when an agent opens wastes memory and slows down startup.

Kalari solves these in a single small binary that runs locally and works offline once your servers and skills are installed.

## What Kalari Does

- **Fast Passthrough proxy (`kalari serve`)**: Exposes your approved tools to coding agents under `<server>__<tool>` names. At startup, Kalari reads the tool list straight from a local SQLite database so zero upstream servers are started at boot. Each server is launched lazily only the first time one of its tools is actually called.
- **Live permission rules (`config.toml`)**: Lets you set `allow`, `ask`, or `deny` rules per tool using simple wildcard patterns (for example `github__get_*`). `deny` always wins over `ask` and `allow`, and any tool without a matching rule defaults to `ask`. Rules reload automatically on every call without restarting your coding agent.
- **In-agent approval prompts**: When a tool rule is `ask`, Kalari pauses and prompts you inside your coding agent showing the server, tool name, and full arguments. You must explicitly choose `approve` or `deny` (supporting both MCP `2025-xx` and `2026-07-28`), and Kalari rechecks your rules right before running the tool.
- **OS keychain secret storage**: Moves API keys and tokens out of plaintext agent config files into your operating system's keychain. Kalari passes only a minimal environment to each tool server and scrubs known secrets out of error logs. If the keychain is locked or unavailable, Kalari fails closed instead of falling back to plaintext.
- **Change detection and review (`kalari review`)**: Fingerprints every approved server launch command and every tool definition. If a command or tool schema changes later, Kalari holds it and blocks execution until you inspect the diff and approve or reject it.
- **Safe process launching and limits**: Kalari never invokes a shell (`cmd.exe` or `sh`) when starting upstream servers, resolving Windows `npx` and `uvx` shims directly. It enforces startup and call timeouts, rejects oversized tool responses above 4 MiB, and cleans up child processes when a session ends.
- **Version-pinned skills (`kalari skill` and `load_skill`)**: Installs agent skills from GitHub pinned to an exact commit, lets you review updates or roll back to earlier versions, and serves them to agents through a single built-in `load_skill` tool.
- **Safe agent setup and restore (`kalari connect`, `kalari disconnect --restore`, `kalari doctor`)**: Connects Claude Code and Muse Code (`.mcp.json`) and OpenCode (`opencode.json`) project configs to Kalari with secret-scrubbed backups, warns you if any direct server entries are bypassing Kalari, and lets you cleanly restore your original setup without losing later hand edits. Muse loads `.mcp.json` only in trusted workspaces (trust the folder in Muse; Kalari never grants trust), and Muse cannot approve `ask` tools, so Muse projects are limited to `allow` rules.
- **Local audit history (`kalari history`)**: Records every tool call, skill load, approval decision, latency, and outcome in a local SQLite database on your machine.

> **Security note:** Kalari's permission rules are a practical guardrail, not an OS security boundary. A coding agent with unrestricted shell access runs as the same user on your machine.

## Current Build Status (v1 Headless Runtime)

Kalari v1 is being built in small vertical slices (a GPUI desktop app will follow after v1 is complete):

| Area | Status |
|---|---|
| Workspace, SQLite WAL storage, advisory file locking, clean `kalari-storage` adapter | Done |
| Passthrough `kalari serve` (`2025-xx` + `2026-07-28`), lazy upstream spawn, direct cross-OS shim launcher | Done |
| Permission rule engine (`deny > ask > allow`) and live fail-closed `config.toml` reload | Done |
| Dual-version `ask` elicitation approvals with pre-dispatch recheck | Done |
| OS keychain secret injection and stderr/error redaction | Done |
| Pre-spawn command hash and canonical tool-change detection (`kalari review`) | Done |
| Startup/call timeouts, 4 MiB payload cap, and audit history (`kalari history`) | Done |
| Interactive server onboarding (`kalari add`) | Done |
| Version-pinned skills and `load_skill` tool | Done |
| Agent adapters (`connect`, `disconnect --restore`, `doctor`) and 3-OS CI | Done |

## Quickstart

Requires Rust 1.89 or newer. Install the `kalari` binary from this repository:

```powershell
cargo install --path crates/kalari-cli
```

Then, from a project directory:

```powershell
# 1. Add each local MCP server once (secrets move into your OS keychain).
#    Pass a JSON file containing either an mcpServers object or one server.
kalari add servers.json

# 2. Connect the project-local agent configs to `kalari serve`.
#    Review the previewed diff and confirm, or pass --yes to apply it.
kalari connect claude-code
kalari connect opencode

# 3. Show the database in use, then audit keychain health, config.toml, and
#    any bypassing direct entries.
kalari doctor

# 4. Run the proxy yourself if needed (agents launch it from the configs above).
kalari serve --project .
```

`kalari connect` updates `.mcp.json` for Claude Code and Muse Code and
`opencode.json` / `.opencode/opencode.jsonc` for OpenCode, keeps the original
server definitions
in a secret-scrubbed backup, and records the managed entry and file hash in
`managed-configs.json` beside `kalari.db`. Plaintext secrets are never written
to backups or `managed-configs.json`.

### Where Kalari keeps its data

New installations use `~/.kalari/kalari.db` on every OS (Windows:
`%USERPROFILE%\.kalari\kalari.db`). Config, skills, and backups sit in the same
directory. An installation made by an earlier release stays where it is
(Windows: `%LOCALAPPDATA%\kalari`; macOS:
`~/Library/Application Support/kalari`; Linux: `$XDG_DATA_HOME/kalari` or
`~/.local/share/kalari`).

`--db <path>` overrides the default, then `KALARI_DB_PATH`. Without an override,
Kalari stops before creating anything if both locations hold an installation, if
either one is incomplete or unreadable, or if the profile variables needed to
check them are missing.

If your registered tools seem to be missing, run `kalari doctor` to see which
database is in use and why. The first line names the path and what selected it:

```text
Database: 'C:\Users\you\work.db' (from KALARI_DB_PATH)
Note: without KALARI_DB_PATH, Kalari would use 'C:\Users\you\.kalari\kalari.db' (default home location)
```

The source is `--db`, `KALARI_DB_PATH`, the default home location, or the legacy
location from an earlier release. A path marked `not created yet` has no
database. The note appears when an override points somewhere other than the
default. A `Database mismatch` line means an agent's config for this project
starts Kalari with another database, so the agent does not see the tools listed
in this one. If Kalari cannot choose, `doctor` fails, explains why, and runs no
further checks. To use a database you know, pass `--db <path>` or set
`KALARI_DB_PATH`. `doctor` only reads; it never moves or repairs data.

### Moving an earlier installation to `~/.kalari`

Installations made by earlier releases stay where they are until you move them.
Preview what moving one would involve first:

```powershell
kalari migrate-data --dry-run
```

The preview lists the catalog, the files beside it, every connected agent entry,
and hand-written entries that need updating by hand. It exits with an error when
something blocks the move. It never writes a file, starts a server, or reads the
keychain. Pass `--from <absolute-db>` if the installation is not in the location
used by earlier releases.

To apply the move once no blockers remain and all Kalari sessions are stopped:

```powershell
kalari migrate-data
```

Kalari prints the plan and asks for confirmation before touching anything (pass
`--yes` to skip the prompt). While moving, it holds exclusive `kalari.lease`
locks on both folders, stages and verifies the catalog, config, backups, and
skills, updates managed agent entries, verifies the result, and records a
matching completion marker in both roots.

After completion:

- Running `kalari migrate-data` again reports that the installation is already
  migrated without modifying either root.
- The old installation is kept in place but retired; passing its path with `--db`
  or `KALARI_DB_PATH` is refused so stale sessions cannot write to it.
- `--dry-run`, `--yes`, `--resume`, and `--rollback` are mutually exclusive.

If a move is interrupted or fails verification, ordinary commands remain blocked
on both roots until recovery finishes:

```powershell
# Finish the interrupted move from its journal
kalari migrate-data --resume

# Or undo verified edits and reopen the legacy installation
kalari migrate-data --rollback
```

Both recovery commands refuse missing, conflicting, or corrupt
`migration-journal.json` records, and `--rollback` refuses to undo a completed
migration or overwrite concurrently edited files. If a file was edited while a
move was interrupted, preserve your changes, resolve the conflict reported in
the error message, and rerun `--resume` or `--rollback`.

Releases without `kalari.lease` do not take part in locking. Stop every agent
session started by an older Kalari before moving an installation.

### Restoring an agent config

Run `kalari disconnect <agent> --restore` (or `kalari disconnect <agent>
--restore --project <path>` if you are outside the project root). If the agent
config has not changed since `kalari connect`, Kalari restores the scrubbed
backup. If you
hand-edited it later, Kalari removes only its `kalari` entry, keeps your edits,
and re-adds the original server entries without overwriting names you added.
When scrubbed secrets exist, Kalari asks before writing them back from your OS
keychain as plaintext (default: no).

### Manual restore (if the `kalari` binary cannot run)

1. Open `managed-configs.json` in the Kalari data directory and
   find the entry for your `project_root` where the agent is the record's
   `agent` or appears in its `consumers` list. Note `target_path`,
   `backup_path`, and `managed_keys`.
2. If `consumers` lists any agent other than the one you are disconnecting,
   remove only that agent's name from `consumers` and stop. The shared
   `kalari` entry and backup stay for the remaining consumers, and clients
   that read the shared file may still see the route.
3. Otherwise, edit the target file directly:
   - Claude Code and Muse Code (`.mcp.json`): remove the server named `kalari`
     from `mcpServers`.
   - OpenCode (`opencode.json` or `.opencode/opencode.jsonc`): remove the
     server named `kalari` from `mcp.servers`.
4. Re-add your original server entries (from the scrubbed `backup_path` file
   or the entry's `scrubbed_originals`). Values replaced by
   `keychain:<server>/<VAR>` were scrubbed; re-enter those secrets manually or
   copy them from your OS keychain. Keep any hand edits you made after
   connecting.
5. Remove that entry from `managed-configs.json`, and move or delete the
   backup file after recovering what you need from it (Kalari refuses to
   overwrite an unowned backup). If `managed-configs.pending.json` exists in
   the data directory from an interrupted connect or restore, compare the
   target file against its recorded revisions and backup path, ensure the
   target has the desired contents, and delete `managed-configs.pending.json`
   so a future `kalari connect` starts clean.
6. Validate that the edited JSON/JSONC file parses before starting the agent.
   For Claude Code, re-approve the project servers in Claude if prompted; for
   Muse Code, check the server connection with `muse mcp list` in a trusted
   workspace; for OpenCode, check the server connection with `opencode mcp list`.

## Project Structure

Kalari follows Clean Architecture so pure domain logic stays independent of local storage and CLI details:

```text
crates/
  kalari-core      Pure domain types, port traits (CatalogStore, ConfigStore), config schema, permission rules
  kalari-storage   Local adapters: SQLite WAL store, live config.toml loader, OS advisory file locking
  kalari-mcp       MCP Passthrough server (rmcp), lazy upstream pool, direct cross-OS launcher
  kalari-skills    Skill installer, commit pinning, path validation, rollback
  kalari-cli       The `kalari` command-line binary (composition root)
```

## Building and Testing from Source

Requires Rust 1.89 or newer (`cargo` and `rustc`).

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo deny check licenses
```

CI runs the same checks on Windows, macOS, and Linux (`.github/workflows/ci.yml`).

To run the binary directly:

```powershell
cargo run -p kalari-cli -- --help
```

## Documentation & License

- Full system design: [docs/design/kalari.md](docs/design/kalari.md)
- License: MIT
