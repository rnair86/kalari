# Design: Kalari Local MCP and Skill Runtime

* **Author:** rnair86
* **Date:** 2026-12-25
* **Status:** v1 target design, revised 2026-12-29. Unified storage, migration and three additional CLI adapters are planned. See Gate 2 for release evidence.
* **Decision log:** [decisions.md](../private/decisions.md)
* **Product brief:** [agent-capability-platform.md](../private/agent-capability-platform.md)

## 1. Problem & Scope

Developers using multiple coding agents and local MCP servers face fragmented permissions, secrets stored in plaintext agent config files, silent upstream tool or command changes, and no unified call history. Kalari is a lightweight, MIT-licensed Rust runtime (`kalari` binary, `kalari-*` crates) that sits between coding agents and local stdio MCP servers with no Docker Desktop or Node runtime required for Kalari itself.

### Functional Requirements (v1)
1. **Per-session Passthrough MCP proxy (`kalari serve`):** Expose approved upstream local stdio MCP tools in **Passthrough mode** under `<server>__<tool>` names (server names restricted to `[a-z0-9-]+`, with `kalari` reserved for built-in tools, forbidding `__` so splitting on the first `__` is unambiguous; exposed names capped at 48 characters to leave headroom for client prefixes such as `mcp__kalari__` within 64-character model limits, truncating over 48 chars with a deterministic 6-char hash suffix) plus `load_skill`. Serve the initial `tools/list` directly from stored `approved_tools` in SQLite so **zero upstream servers start at session boot**; start each upstream server lazily only on its first `tools/call`.
2. **Permission enforcement:** Evaluate `allow`, `ask`, and `deny` rules (`deny` > `ask` > `allow`; unmatched default is `ask`) against the **original** `<server>__<tool>` name (never shortened aliases). During `kalari add`, inspect MCP tool annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`) and names to propose initial per-tool rules reviewed once by the user. Define **mutating** as `destructiveHint == true` or `readOnlyHint != true`.
3. **Dual-version elicitation-only `ask` approval flow (D-011, D-014):** Support both legacy stateful MCP (`2025-06-18` / `2025-11-25`) and stateless MCP (`2026-07-28`). Every `ask` prompt displays the server, tool name, and full arguments and requires an explicit `decision` enum (`approve` | `deny`).
   * On `2025-xx` sessions: send server-initiated `elicitation/create` and dispatch only when `action == "accept"` AND `content.decision == "approve"`.
   * On `2026-07-28` sessions: return an `input_required` result with a single-use, HMAC-SHA256-signed `requestState` token (using an ephemeral per-process key) bound to `(server, tool, sha256(canonical_args), nonce, expires_at)`. On the client's retry with `inputResponses` and `requestState`, verify the HMAC, expiry, unused nonce (marking it consumed), exact `canonical_args` hash, `action == "accept"`, and `content.decision == "approve"`.
   * In both modes, recheck config rules and canonical tool/launch hashes immediately before dispatch, and deny immediately (`ERR_APPROVAL_REQUIRED`) if elicitation is unsupported, declined, cancelled, tampered, replayed, or missing `decision: "approve"`.
4. **Secret injection and redaction:** Detect likely secrets in both environment variables and launch arguments during `kalari add`, store them in the OS keychain, pass a minimal environment (`PATH`, OS basics, plus declared variables) to child processes, and redact all known secret values from upstream `stderr` and error responses. Document plainly that secrets injected via CLI launch arguments remain visible in the OS process list (prefer environment variables when the server supports them). Fail closed when the OS keychain is locked or unavailable.
5. **Canonical tool and launch-command change detection:** Store both the approved server launch command (`approved_servers`, using `keychain:` references) and approved tool definitions (`approved_tools`). During `kalari add`, require explicit human approval of the launch command *before* the first server start. At runtime, verify `launch_hash` **before** reading the OS keychain or spawning the server (if changed, store `pending_command_json`, mark `changed_held`, and reject with `SERVER_COMMAND_CHANGED` without starting any process). Once started (or on `notifications/tools/list_changed`), fetch live `tools/list`, compute canonical JSON hashes over `(name, description, inputSchema, annotations)`, exclude any `new_held` or `changed_held` tool from `tools/list`, populate `pending_*` columns for `kalari review`, and return `TOOL_HELD_CHANGED` if called directly.
6. **Skill installation and delivery (`load_skill` only in v1):** Install skills from `owner/repo`, GitHub URLs, or parsed-only `npx skills add` commands (never executed in a shell), pinned by full commit SHA with path-traversal checks, alias enforcement (`--as`) on name collisions, human review, update diffs, and versioned rollback (`skill_versions`). Deliver skills through `load_skill` only in v1: list installed skill names and one-line descriptions both in MCP `InitializeResult.instructions` (so tool-deferring clients can discover skills on cold sessions before calling `ToolSearch`) and inside `load_skill`'s tool description (each within a 2,000-char budget), accept `{ "name": string, "file"?: string }` (path-checked against traversal inside the skill's content-addressed folder), default its rule to `allow` (overridable via `kalari__load_skill`), and log every load in `activity_events` (`event_kind = 'skill_load'`).
7. **Agent onboarding, bypass checks, and working restore:** Connect Claude Code, OpenCode, Codex CLI, Antigravity CLI and Muse Code (§3.4) via project-local configs tracked in sidecar `managed-configs.json` under `kalari.lock`, with preview and secret-scrubbed backups. On final release of a managed entry via `kalari disconnect <agent> --restore`, restore the backup if the file hash still matches last sync; if hand-edited later, remove Kalari's managed entries in place and re-add the original upstream server definitions. In both cases, offer to refill secrets from the OS keychain after an explicit plaintext warning. Check for bypassing direct entries in both `kalari doctor` and `kalari serve` startup.
8. **Local audit history:** Record a pre-dispatch `started` row in SQLite before calling an upstream tool (blocking mutating calls if that write fails), then update with outcome, latency, and argument names (opt-in redacted values for mutating calls).

9. **Unified data and recovery.** Resolve a single user data root, preserve legacy installations and provide explicit offline migration with reversible managed edits (§5.1).

### Scope Boundary (Global vs. Project)
In v1, configured servers, approved tool/command definitions, permission rules, keychain secrets, and installed skills are **user-global** (one local control plane per workstation). Agent config wiring is **project-local**, and every `activity_events` row records `project_root` (from explicit `--project <path>` set by `kalari connect`, falling back to git root or `cwd`). Per-project permission profiles are deferred to post-v1.

### Non-Functional Constraints
* **Platforms:** Windows, macOS, and Linux from day one, tested in CI.
* **Resource footprint:** Single lightweight Rust binary; idle `kalari serve` RSS target <= 20 MB; startup to MCP `initialize` ready <= 100 ms (no upstream servers started at boot); proxy overhead <= 15 ms p95 per tool call excluding upstream execution and human elicitation wait.
* **Offline operation:** Fully functional offline after skills and MCP server packages are installed. Zero telemetry or outbound network calls by default.
* **Safety invariants:** Kalari itself never invokes a shell (`cmd.exe`/`sh`) when launching commands (noting explicitly that `npx` itself may spawn a shell internally for package bin scripts); never retry mutating tool calls automatically; permissions are documented honestly as a guardrail, not an OS security boundary (an agent with unrestricted shell access runs as the same user).

### Explicit Out-of-Scope (v1)
* Guided setup, favorites, project activation, native skill migration, recovery snapshots and eject remain deferred until the v1 storage and adapter work passes Gate 2.
* Search mode (`find`, `describe_tool`, `call_tool`), Progressive Hydration, SQLite FTS5 indexing, and Gate 3 (D-012).
* Hold-and-resume approval, `kalari approve`, `kalari deny`, and `approval_requests` table (D-011).
* New shared project manifest or lockfile format (`agent.toml`/`agent.lock`); Microsoft APM remains optional and external (D-001).
* Always-on background daemon (`kalari daemon`), local encrypted vault (D-010), `dynamic_schema` bypass (D-010), native skill folder copying (D-008), GPUI desktop app (deferred to Gate 4/5), remote HTTP/OAuth servers, and Kalari Enterprise / Gurukkal.

### Coverage Sweep (Addressed or Explicitly Deferred)
* **Media/blobs:** Passed through unchanged in MCP tool responses, rejected cleanly with `ERR_PAYLOAD_TOO_LARGE` above 4 MiB (never silently truncated).
* **IDs:** SQLite history rows use monotonic `INTEGER PRIMARY KEY` plus UUIDv7 session IDs.
* **Search:** Explicitly deferred (D-012); modern target agents handle tool deferral natively.
* **Logs & telemetry:** Local structured stderr logging (`tracing`, secret-redacted) + SQLite `activity_events`; remote telemetry excluded.
* **SLOs:** Local p95 proxy overhead <= 15 ms; startup <= 100 ms; idle RSS <= 20 MB; zero orphan child processes on session exit.

---

## 2. Scale Estimates

| Dimension | Assumption | Estimate | What This Forces |
|---|---|---|---|
| Concurrent agent sessions | 1 to 4 open terminals/IDEs | 1 to 4 `kalari serve` processes | SQLite WAL mode + `busy_timeout = 5000ms` + advisory file lock (`kalari.lock`) for config writes. |
| Configured MCP servers | Typical power user | 5 to 15 servers (3 to 8 active per session) | Initial `tools/list` served from SQLite; lazy upstream spawn strictly on first `tools/call` keeps boot <= 100 ms and idle RSS <= 20 MB. |
| Upstream server RAM | ~100 to 250 MB per Node/Python server x 3 to 8 active | 300 MB to 2 GB per session (1.2 to 8 GB across 4 sessions) | Lazy startup is mandatory; trigger ephemeral IPC host only on observed memory pressure/swapping or >= 2 singleton lock conflicts/week. |
| Tool call throughput | Burst during agent coding loop | 0.5 to 5 calls/sec per session (<= 20 calls/sec total) | Single SQLite WAL database handles > 1,000 writes/sec comfortably. |
| History storage growth | ~300 calls/day x 1.5 KB/row | ~450 KB/day (~165 MB/year) | Default 90-day retention (~40 MB) with automatic startup pruning. |
| Elicitation wait window | Human responds to agent's elicitation prompt | Bounded by client tool timeout (12h OpenCode, ~28h Claude Code) | Upstream 60s execution timer starts *after* elicitation resolves; rules and hashes are rechecked right before dispatch. |

---

## 3. API (Entry Points)

### 3.1 Supported MCP Features (v1)

| MCP Feature | v1 Status | Behavior |
|---|---|---|
| `tools/list` | Supported | Served from SQLite `approved_tools` (zero upstream spawns at boot) plus `load_skill`; held tools excluded. |
| `tools/call` | Supported | Proxied in Passthrough mode with rule, hash, elicitation, and audit checks. |
| `notifications/tools/list_changed` | Supported | Triggers live re-hash of that upstream server's tools; holds new/changed tools and notifies client. |
| `notifications/cancelled` | Supported | Aborts in-flight elicitation wait or forwards cancellation upstream immediately. |
| `elicitation/create` (`2025-xx`) / `input_required` (`2026-07-28`) | Supported (required for `ask`) | Both versions require explicit `decision` enum (`approve` \| `deny`) and full arguments; `2026-07-28` binds a single-use HMAC-signed `requestState` to exact canonical arguments; fails closed if unsupported. |
| `prompts/*`, `resources/*`, `sampling/createMessage`, upstream elicitation | Unsupported in v1 | Not advertised in server capabilities; returns standard MCP method-not-supported error if called. |

### 3.2 Exact Call Execution Order (`kalari serve [--project <path>]`)
1. Resolve `<server>__<tool>` (including shortened alias map) back to original `(server_name, tool_name)`.
2. Check `config.toml` mtime/hash; reload rules if changed since last check.
3. Evaluate permission rules against the original `<server>__<tool>` (`deny > ask > allow`; unmatched default `ask`). If `deny`, log `blocked` and return immediately without spawning the server.
4. If `ask`:
   * On `2025-xx`: verify client advertises elicitation (else deny with `ERR_APPROVAL_REQUIRED`); send `elicitation/create` with full arguments and required `decision` in `["approve", "deny"]`; proceed only on `action == "accept"` AND `content.decision == "approve"`.
   * On `2026-07-28`: if the call has no `inputResponses` + `requestState`, return `input_required` with full arguments, required `decision` in `["approve", "deny"]`, and a single-use HMAC-SHA256 `requestState` bound to `(server, tool, sha256(canonical_args), nonce, expires_at)`. If `inputResponses` + `requestState` are present, verify HMAC, expiry, unused nonce (mark consumed), exact `canonical_args` hash, `action == "accept"`, and `content.decision == "approve"` (else deny with `ERR_APPROVAL_REQUIRED`).
5. Recheck `config.toml` mtime/hash and re-evaluate rules (catches a `deny` rule added while elicitation was waiting).
6. **Before** reading the OS keychain or spawning the server, compute `launch_hash` of the server's configured command + args and compare against `approved_servers.launch_hash`. If mismatched, write `pending_hash` and `pending_command_json`, mark `changed_held`, log `blocked`, and return `SERVER_COMMAND_CHANGED` without reading secrets or starting any process.
7. Start target upstream server lazily if not yet running (minimal env + keychain secrets via direct Windows/Unix launcher) under a dedicated **startup timeout** (default 30s, configurable per server) covering spawn + `initialize` + initial `tools/list`. On startup timeout, kill the child process group, log `outcome = 'timeout'` (`ERR_SERVER_STARTUP_TIMEOUT`), and return an error. On connect (or after `notifications/tools/list_changed`), fetch live `tools/list`, compute canonical hashes of `(name, description, inputSchema, annotations)`, and compare against `approved_tools`. If unseen (`new_held`) or mismatched (`changed_held`), store live definition in `pending_*` columns, exclude from `tools/list`, and reject call with `TOOL_HELD_CHANGED`.
8. Insert `activity_events` row (`outcome = 'started'`). If this write fails for a mutating tool, abort and return `ERR_AUDIT_WRITE_FAILED` without dispatching.
9. Start the upstream execution timer (default 60s), dispatch `tools/call` upstream, enforce 4 MiB response cap (`ERR_PAYLOAD_TOO_LARGE`), redact known secrets from `stderr`/errors, update `activity_events`, and return successful results unchanged (`isError` results are redacted). Never auto-retry mutating calls; on timeout or oversized result for a mutating call, explicitly warn the agent that the call may already have executed upstream.

### 3.3 Human-Facing CLI Surface (`kalari`)

| Command | Purpose | Safety / Idempotency Behavior |
|---|---|---|
| `kalari serve [--project <path>]` | Run per-session Passthrough stdio MCP server | Warns to stderr if bypassing direct entries exist; tears down child process groups on EOF/signal. |
| `kalari add <source> [--as <alias>] [--skill <name> \| --all]` | Add MCP server (JSON paste/file) or skill (`owner/repo`, URL, parsed-only `npx skills add`) | Rejects colliding names unless `--as` is given; `--all` installs every matching skill from one commit/download (up to 500 per run; narrow larger repos with `/tree/<ref>/<folder>`) with per-skill review, skipping already-installed skills from the same source; warns on unpinned `npx -y`; migrates env/arg secrets to keychain; proposes initial per-tool rules for review. |
| `kalari review [<server>]` | Inspect and approve/reject `new_held`, `changed_held`, or command-changed servers | Shows field-level diff between approved and `pending_*` schema, description, annotations, and `approved_command_json` vs. `pending_command_json`. |
| `kalari skill list` / `update [<name>]` / `rollback <name> [<sha>]` / `remove <name>` | List skills, update with diff review, roll back to a previous installed commit, or uninstall | Updates atomic pointer in `skill_versions`; never silent. `remove` deletes the records and keeps stored content. |
| `kalari connect <agent>` | Wire project-local agent config to `kalari serve` | Shows diff, writes secret-scrubbed backup, updates `managed-configs.json` under `kalari.lock`. |
| `kalari disconnect <agent> --restore` | Escape hatch back to direct setup | Restores untouched backup or removes Kalari entries and re-adds originals in place; offers keychain secret refill after plaintext warning. Manual restore steps documented in `README`. |
| `kalari migrate-data [--from <path>] [--dry-run\|--resume\|--rollback]` | Relocate a legacy installation | Preview, apply or recover one offline move (§5.1). |
| `kalari doctor` | Audit keychain, config health, and bypassing servers | Detects direct server entries (including from `apm install`) across project and global agent configs. |
| `kalari history [--tail N] [--server <name>]` | Inspect local tool call and approval log | Displays timestamps, project root, tool, decision, latency, outcome, and arg names. |

---

### 3.4 Agent integration contract (D-030)

Use a single registry for help, connect, disconnect, doctor and startup checks. Each adapter discovers sources, decodes entries, previews a reversible project edit, verifies the effective route and restores its owned changes. Keep global and plugin settings read-only. Check workspace trust and configuration precedence without granting trust. A successful write alone does not establish that a client loaded the entry.

| CLI ID | Project file | User-level discovery | Format and live check |
|---|---|---|---|
| `claude-code` | `.mcp.json` | `~/.claude.json` | JSON `mcpServers`. Check the shared Muse entry before any mutation. |
| `opencode` | `opencode.json` or `.opencode/opencode.jsonc` | Existing OpenCode config resolver | Preserve comments and command arrays. Block competing files. |
| `codex` | `.codex/config.toml` | `$CODEX_HOME/config.toml` or `~/.codex/config.toml` | [Codex CLI](https://developers.openai.com/codex/mcp/) uses trusted project TOML. Preserve surrounding tables, comments and overrides with `toml_edit`. |
| `antigravity` | `.agents/mcp_config.json` | `~/.gemini/config/mcp_config.json` | [Antigravity CLI](https://antigravity.google/docs/mcp/) uses `mcpServers`. Check restricted mode, plugin overlap and deferred tools. |
| `muse-code` | Repository `.mcp.json` | `$XDG_CONFIG_HOME/muse/settings.json` or `~/.config/muse/settings.json` | Test `mcpServers` in a trusted workspace separately from [Muse user settings](https://dev.meta.ai/docs/muse-code/extending). Verify root and nested launch behavior. |

**Managed launch.** Emit an absolute Kalari executable with distinct literal arguments `serve --project <absolute-root> --db <absolute-db>`. Check round trips for spaces, Unicode and client interpolation. Use the same resolver for the CLI and unmanaged-entry audits. Trust an omitted database only when the resolved absolute default matches the audited database. Reject extra overrides. Never fall back to writing global settings. Preserve existing launch, approval and logging invariants.

**Editing.** For new clients add only the Kalari route. Keep unregistered, unsupported and remote entries unchanged and report remaining bypasses. Registration stays with `kalari add`. Parse and reparse losslessly, preserve unrelated settings, redact previews and use a scrubbed, reversible field-level backup for mixed-purpose files. Reject unsafe backups, stale previews, unknown ownership or ambiguous sources. Use directory-relative checks, `kalari.lock`, atomic replacement and compensation if the sidecar update fails.

**Shared Claude Code and Muse Code file.** Index ownership by validated physical target, section and key. Record consumers separately from the exact installed value, original recovery data and last synced digest. Upgrade existing records only after validation. An identical verified route can acquire a second consumer without rewriting the file or backup. Refuse incompatible shapes, different arguments and user-owned collisions. On disconnect retain the route for remaining consumers and warn that both clients may still see a shared file. Only the final release restores the original section, preserving unrelated later edits. Reject conflicting edits and never infer ownership from the name alone.

**Evidence limits.** In the December 2026 cold benchmark, Claude Code went from 4/11 to 11/11 intended skill loads and Muse Code reached 10/11 with both negative controls clean on each. Muse used an explicit database in a trusted workspace and missed `act-on-review`. The runner still reported 203 skills. Its result does not establish isolation, editable shared-file compatibility or elicitation. An earlier Muse CLI project lookup failed in a temporary repository. Reproduce both cases and verify the exact generated shape including Claude's `type` field. OpenCode's headless timeout is unmeasured. Rerun Claude on the final build and qualify each new CLI separately.

**Probe results (S11, 2026-12-30, Windows).** Codex CLI, Antigravity CLI and Muse Code each listed and called a read-only tool through the project entry shapes above. Muse loaded `.mcp.json` with and without `type`, from the root and a nested directory, so the existing Claude Code shape works; the earlier failed lookup did not recur. Codex ignored an untrusted project and passed approve, deny, decline and cancel through its app server. Muse Code 1.5.5 advertises no elicitation, so `ask` tools fail closed and support is limited to `allow` rules. Interactive approval in the Codex and Antigravity terminal UIs and Antigravity's restricted mode are unmeasured. See `crates/kalari-cli/tests/agent-compatibility.md`.

## 4. High-Level Design

```mermaid
flowchart LR
  subgraph Agents["Coding Agents (Local)"]
    A1["Claude Code\n(.mcp.json)"]
    A2["OpenCode\n(opencode.json)"]
    A3["Codex CLI"]
    A4["Antigravity CLI"]
    A5["Muse Code"]
  end

  subgraph Serve["kalari serve (per-session stdio)"]
    MCP["kalari-mcp\nPassthrough Server, Elicitation & Redactor"]
    POL["kalari-core\nPolicy & Canonical Hash"]
    SHIM["Process Launcher\nDirect Shims & Job/PG Cleanup"]
  end

  subgraph CLI["Human Terminal"]
    KCLI["kalari-cli\nadd / review / skill / connect / doctor"]
    SKL["kalari-skills\nGitHub Fetch, Verify, Pin, Rollback"]
  end

  subgraph State["Shared Local State"]
    DB[("SQLite (WAL)\nApproved Servers/Tools, Skills, History")]
    CFG["config.toml &\nmanaged-configs.json (locked)"]
    KC["OS Keychain\n(fail closed)"]
    STORE["Content-Addressed\nSkill Store"]
  end

  subgraph Upstream["Upstream Local MCP Servers"]
    U1["Stdio Server 1\n(lazy on first call)"]
    U2["Stdio Server 2\n(lazy on first call)"]
  end

  A1 -- "stdio JSON-RPC" --> MCP
  A2 -- "stdio JSON-RPC" --> MCP
  A3 -- "stdio JSON-RPC" --> MCP
  A4 -- "stdio JSON-RPC" --> MCP
  A5 -- "stdio JSON-RPC" --> MCP
  MCP --> POL
  POL --> DB
  POL --> CFG
  POL --> SHIM
  SHIM --> KC
  SHIM -- "stdio (minimal env)" --> U1
  SHIM -- "stdio (minimal env)" --> U2
  MCP --> STORE
  KCLI --> DB
  KCLI --> CFG
  KCLI --> KC
  KCLI --> SKL
  SKL --> STORE
```

### Component Justification
* **`kalari-core`:** Pure domain types, storage ports (`CatalogStore`), config parsing, canonical JSON + launch-command hashing, and permission rules (`deny > ask > allow`) with zero SQLite or OS storage dependencies so future services (such as a Postgres-backed Kalari Enterprise) can depend on it directly.
* **`kalari-storage`:** Local persistence adapters implementing `kalari-core` ports: SQLite WAL storage (`Database`, `SqliteCatalogStore`) and OS advisory file locking (`kalari.lock` + atomic replacement). Satisfies <= 15 ms p95 overhead and safe multi-session writes.
* **`kalari-mcp`:** `rmcp`-based Passthrough server + `load_skill`, required-`decision` elicitation coordinator, lazy upstream client pool, secret redactor for `stderr`/errors, 4 MiB payload cap, and direct Windows/Unix process launcher with Job Object / process-group cleanup.
* **`kalari-skills`:** Non-executing `npx skills add` / GitHub URL parser, commit-SHA fetcher, path-traversal validator, content-addressed store, and update diffs; `kalari-storage` records version history and rollback.
* **`kalari-cli`:** Single binary entry point (`serve`, `add`, `review`, `skill`, `connect`, `disconnect --restore`, `doctor`, `history`) plus `migrate-data` and the five project-local adapters in §3.4.

---

## 5. Data Model

### 5.1 Files on disk (default user directory `~/.kalari/`)

#### Root selection (D-028)

Use one per-user directory across operating systems. The database parent also owns config, lock, sidecar, skill store and backups. Keep secrets in the OS keychain. Use the OS profile on Windows and the user's home on Unix. Never search upward from a repository for runtime state or pass a literal tilde to a child. A separate local disk override remains useful with redirected or synced homes.

| OS | New default | Legacy source |
|---|---|---|
| Windows | `%USERPROFILE%\.kalari\kalari.db` | `%LOCALAPPDATA%\kalari\kalari.db` |
| macOS | `~/.kalari/kalari.db` | `~/Library/Application Support/kalari/kalari.db` |
| Linux | `~/.kalari/kalari.db` | `$XDG_DATA_HOME/kalari/kalari.db` or `~/.local/share/kalari/kalari.db` |

Resolve explicit `--db` first, then nonempty `KALARI_DB_PATH`, then the default. Preserve intentional custom databases. Check migration markers on every open, including explicit paths. Without an override, inspect both roots before creating directories or opening SQLite. With no state use the new default. With one complete installation use it and advise migration for a legacy root. With two populated roots require a matching completed migration record or an explicit choice. Reject partial, unreadable or indeterminate state with actionable diagnostics. Never select by modification time. Missing home requires an explicit database. If legacy discovery is unavailable, never assume an existing installation is empty. `doctor` reports the effective path, origin, legacy state and stale connections. Explicit managed paths must work without home or app-data variables.

#### Offline migration and recovery (D-029)

Use `kalari migrate-data --dry-run` for inspection, `kalari migrate-data` to confirm and apply, and `--resume` or `--rollback` for interrupted operations. Accept an explicit absolute legacy database via `--from <path>` when the previous default cannot be inferred. The destination is the home default. Reject ambiguous overrides, overlapping roots and nonempty unrelated destinations. Never migrate from `serve`.

1. **Plan.** Inventory catalog, history, config, skill packages, scrubbed backups, sidecar and every recorded project target. Identify custom databases, unknown manual launchers and unavailable files. Validate ownership and expected entries before editing. Dry run performs no writes, launches or keychain reads.
2. **Quiesce.** Require all sessions and writers to stop, including older binaries. Use a shared lifetime lease for ordinary operations and exclusive migration leases plus configuration locks on both roots in stable order. A configuration lock alone is insufficient. Refuse live or unverifiable sources. Recheck the plan under lock. Journal operation ID, validated roots, phases, sanitized revisions and per-target progress durably before mutation.
3. **Stage.** In private destination-side staging, use a consistent SQLite backup or verified offline checkpoint. Never copy a live main database in isolation. Verify integrity, row counts, history, held approvals, skill digests and recovery artifacts. Reject linked or escaping paths. Recreate locks. Do not duplicate credentials or rewrite keychain references.
4. **Rebind.** Rebase validated backup paths, update only matching managed database arguments, regenerate exact sidecar values and file digests and edit each shared target once. Refresh a synced digest only if the file still matched it, so a later restore keeps edits made after connecting. Preserve independent databases and unrelated settings. Stop on drift. Never persist plaintext originals in journals or backups.
5. **Commit.** Publish using recoverable atomic replacements. Block ordinary access while switching. Verify catalog, history, restore lookup, diagnostics and managed launches under migration control before marking completion. Retain the original as a rollback copy and refuse stale launches against it. A second run reports already migrated. Never automatically delete or merge catalogs.
6. **Recover.** On interruption compare each artifact with journaled before/after revisions. Resume verified steps idempotently or undo owned edits in reverse. Preserve concurrent edits and block uncertain recovery with affected paths. Reopen the original only after verified rollback. After successful cutover, refuse rollback that would discard newer data. Record manual recovery guidance with the release.

#### Files under the selected root

* **`kalari.lease`:** Empty file whose OS lock tracks who uses the installation. Sessions, and commands that open or change the installation, share it for their lifetime; `doctor` and the migration preview only read and take none; a migration holds it exclusively. Neither waits. Older binaries do not take it and must be stopped.
* **`config.toml`:** Human-readable servers, permission rules, retention, timeouts, and keychain references (`keychain:<server>/<var>`). Updated via `kalari.lock` + atomic rename. Never stores plaintext secrets.
* **`managed-configs.json`:** Indexes ownership by validated physical target, section, and managed server key. Each record keeps the original owner `agent` (also naming the backup), a `consumers` list of connected agents (omitted for legacy single-owner records), `project_root`, `target_path`, `owned_section`, `edit_mode` (`replace_servers` or `additive`), `target_existed`, managed server keys, exact installed entries, scrubbed original server definitions, optional backup path, and last synced SHA-256 hash. Shared ownership is matched by physical target and section; only the final consumer release restores the original.
* **`managed-configs.pending.json`:** Secret-free in-flight commit marker written under `kalari.lock` before replacing an agent config target and cleared once `managed-configs.json` commits (or after clean compensation). Records operation, agent, target path, optional backup path, and pre/post revisions so an interrupted commit is reported as a conflict before any rewrite.
* **`skills/<sha256>/`:** Immutable content-addressed skill directories.
* **`kalari.db`:** SQLite with `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`.
* **`.staging-<operation id>/`:** Private folder in which a migration builds and verifies its copy before publishing it. Removed when staging fails.

### 5.2 SQLite Schema

```sql
-- Approved and pending server launch commands (uses keychain: refs, never raw secrets)
CREATE TABLE approved_servers (
  server_name           TEXT PRIMARY KEY,
  launch_hash           TEXT NOT NULL,
  approved_command_json TEXT NOT NULL,
  pending_hash          TEXT,
  pending_command_json  TEXT,
  status                TEXT NOT NULL CHECK (status IN ('approved', 'changed_held')),
  approved_at           INTEGER NOT NULL
);

-- Approved and pending tool definitions (supports real diffing in kalari review)
CREATE TABLE approved_tools (
  server_name              TEXT NOT NULL REFERENCES approved_servers(server_name) ON DELETE CASCADE,
  tool_name                TEXT NOT NULL,
  canonical_hash           TEXT,           -- NULL when status = 'new_held'
  description              TEXT,
  schema_json              TEXT,
  annotations_json         TEXT,
  pending_hash             TEXT,           -- populated when status IN ('new_held', 'changed_held')
  pending_description      TEXT,
  pending_schema_json      TEXT,
  pending_annotations_json TEXT,
  status                   TEXT NOT NULL CHECK (status IN ('approved', 'new_held', 'changed_held', 'rejected')),
  approved_at              INTEGER,
  PRIMARY KEY (server_name, tool_name)
);

-- Installed skills and full version history for rollback
CREATE TABLE installed_skills (
  skill_name       TEXT PRIMARY KEY,
  source_repo      TEXT NOT NULL,
  source_path      TEXT NOT NULL,
  active_commit    TEXT NOT NULL,
  active_digest    TEXT NOT NULL,
  installed_at     INTEGER NOT NULL
);

CREATE TABLE skill_versions (
  skill_name       TEXT NOT NULL REFERENCES installed_skills(skill_name) ON DELETE CASCADE,
  commit_sha       TEXT NOT NULL,
  content_digest   TEXT NOT NULL,
  installed_at     INTEGER NOT NULL,
  PRIMARY KEY (skill_name, commit_sha)
);

-- Local activity history (pre-dispatch 'started' row updated on completion)
CREATE TABLE activity_events (
  event_id         INTEGER PRIMARY KEY AUTOINCREMENT,
  ts               INTEGER NOT NULL,
  session_id       TEXT NOT NULL,
  project_root     TEXT NOT NULL,
  event_kind       TEXT NOT NULL,
  server_name      TEXT,
  capability_name  TEXT,
  decision         TEXT,
  arg_names_json   TEXT,
  redacted_args    TEXT,
  latency_ms       INTEGER,
  outcome          TEXT NOT NULL CHECK (outcome IN ('started', 'ok', 'error', 'timeout', 'cancelled', 'blocked')),
  error_code       TEXT
);
CREATE INDEX idx_activity_ts ON activity_events(ts DESC);
CREATE INDEX idx_activity_server_ts ON activity_events(server_name, ts DESC);
```

### 5.3 OS Keychain Namespace
* Service: `kalari`; Account: `<server_name>/<var_name>` (covers env vars and migrated CLI arg secrets).
* Headless Linux/WSL2: fail closed with an actionable error explaining how to unlock or start a Secret Service daemon.

---

## 6. Key Decisions & Trade-Offs

| Decision | Solves | Worsens | Change it when |
|---|---|---|---|
| Per-session `kalari serve` with lazy spawn on first call (no daemon in v1) | Eliminates daemon startup races, upgrade skew, and cross-OS socket bugs; boot <= 100 ms | Duplicates stateful/heavy servers across sessions (300 MB to 2 GB per session) | Observed workstation memory pressure/swapping or >= 2 singleton lock conflicts/week -> add ephemeral auto-exiting local IPC host |
| Pure Passthrough v1 (`<server>__<tool>` <= 48 chars + `load_skill`; no Search/FTS5) | Keeps Rust binary lean and avoids duplicating deferral already built into Claude Code, Codex, and OpenCode | Provides no startup token reduction on hypothetical agents that lack native deferral | A priority target agent lacks native deferral and causes recurring context bloat -> add Search mode in v1.1 |
| Onboarding-reviewed rules + Elicitation-only `ask` (required `decision` enum) | Stops read-call fatigue, blocks empty-form auto-accept (verified in Gate 1 spike), and cuts hold-and-resume | Non-elicitation MCP clients cannot approve `ask` tools at runtime (fail closed) | A priority target agent lacks MCP elicitation -> add GPUI desktop approval prompt or CLI fallback |
| Kalari itself never invokes a shell; direct Windows `.cmd` shim resolution | Eliminates CVE-2024-24576 batch escaping in Kalari's launcher | `npx` itself may still spawn a shell for package scripts; requires shim upkeep | > 5% of real Windows MCP configs use unsupported wrappers -> add user-confirmed safe-shim allowlist |
| Fail closed on unavailable OS keychain (no v1 vault) | Removes unworkable stdin passphrase UX and plaintext fallback risk | Blocks headless Linux/WSL2 servers without Secret Service until v1.1 | Headless Linux/WSL2 usage requires non-keychain secrets -> add out-of-band secret provider in v1.1 |
| Sidecar `managed-configs.json` + scrubbed backups + working restore | Keeps JSON valid, prevents plaintext secret leaks in backups, preserves post-sync hand edits and restores working server entries | Misses unmigrated global configs until flagged by `kalari doctor` / `serve` warning | Daily usage shows persistent global-config bypasses -> add optional global-config wrapping mode |
| Retain GitHub/`npx skills add` installer in v1 (`load_skill` + `InitializeResult.instructions`) | Preserves owner-fixed skill pinning/rollback while removing fragile dual-delivery detection; surfacing the skill index in `instructions` addresses cold discovery on tool-deferring clients | Script-bearing skills cannot run directly from agent project folders in v1; native/plugin skills in the system prompt can still shadow `load_skill` | Live Claude Code cold-discovery testing (`private/kalari-test`) showed 4/11 discovery without rules when the index only lived in deferred `load_skill` descriptions (vs. 8-9/11 with rules). First ship `InitializeResult.instructions`; if cold discovery still misses or native shadowing persists, revisit D-008 to add native skill folder sync as a conditional follow-up |

**Weakest point of this design:** Per-session `kalari serve` duplicating stateful singleton MCP servers (such as Playwright browsers or local DB-backed servers) across concurrent sessions. When daily use hits observed memory pressure or >= 2 singleton lock conflicts/week, the move is an auto-spawned, auto-exiting local IPC host.

---

## 7. Failure Modes & Degradation

| Dependency / Failure | What Breaks | Degradation & Recovery Path | User Experience |
|---|---|---|---|
| Upstream MCP server hangs during startup or mid-call | Boot (`npx` download / `initialize`) or in-flight `tools/call` stalls | Enforce separate startup timeout (default 30s) and post-elicitation call timeout (default 60s). Kill entire child process group (Windows Job Object / Unix `killpg`). Never auto-retry mutating calls; warn agent a mutating call may already have run. Update `activity_events` to `timeout`/`error`. | Agent receives secret-redacted error (`ERR_SERVER_STARTUP_TIMEOUT` or call timeout) with stderr tail; zero orphan processes. |
| Upstream server returns payload > 4 MiB | Memory spike or context overflow | Enforce hard 4 MiB read limit and fail cleanly with `ERR_PAYLOAD_TOO_LARGE` (never silently truncate). On mutating calls, warn agent the call may already have run. | Clear size-limit error without crashing `kalari serve`. |
| Tool definition or launch command changes | Rug-pull or schema drift | Recompute canonical hash on connect or `notifications/tools/list_changed`. Mark `new_held`/`changed_held`, populate `pending_*` / `pending_command_json`, exclude from `tools/list`, and reject direct calls with `TOOL_HELD_CHANGED`. | User inspects exact tool and command diff via `kalari review <server>` and approves or rejects. |
| Concurrent config edits or mid-wait rule changes | File corruption or stale `ask` check | Protect `config.toml` and `managed-configs.json` with `kalari.lock` + atomic rename. Reload rules on mtime change and recheck rules/hashes *after* elicitation resolves, right before dispatch. | Zero lost edits; new `deny` rule blocks even an in-flight elicitation. |
| Keychain locked or missing (headless Linux/WSL2) | Secret lookup fails at spawn | Fail closed before spawning upstream server; never fall back to plaintext. | Actionable error explaining how to unlock/start the OS keyring. |
| Elicitation declined, cancelled, missing `decision`, or unsupported | `ask` tool cannot run | Treat anything other than `action == "accept"` AND `content.decision == "approve"` as immediate denial (`ERR_APPROVAL_REQUIRED`). | Call never runs unapproved, even on empty-form auto-accept clients. |
| `apm install` adds direct entries back | Agent bypasses Kalari | Both `kalari doctor` and `kalari serve` startup check project and global configs against `managed-configs.json` and warn clearly. | Immediate visibility without overwriting user edits. |
| Shared server or skill name | Silent overwrite or routing ambiguity | Reject duplicate names during `kalari add` unless `--as <alias>` is provided. | Explicit collision error with `--as` suggestion. |
| Kalari itself fails or blocks urgent work | Developer cannot run MCP tools | `kalari disconnect <agent> --restore` restores untouched backups or removes Kalari entries and re-adds original upstream definitions, offering keychain secret refill after a plaintext warning. Manual restore steps documented in `README` if binary cannot run. | Clean path back to direct MCP setup without losing hand edits. |

---

## 8. Scale Evolution

1. **1x (v1 Personal Lightweight Rust Runtime, 1 to 4 sessions, 5 to 15 servers):** Per-session `kalari serve` (Passthrough + `load_skill`) + SQLite WAL + MCP elicitation (`decision` enum).
2. **10x (Power User: 6+ concurrent sessions, remote OAuth servers, GPUI Desktop App):**
   * **Trigger metrics:** Observed workstation memory pressure/swapping from duplicate servers, >= 2 singleton lock conflicts/week, or remote OAuth token refresh races.
   * **Evolution:** Add an auto-spawned, auto-exiting local IPC host (`kalari-daemon` over Unix socket / Windows named pipe) with per-server `isolation = "per-session" | "shared"`, plus the GPUI desktop app (`kalari-app`) after Gate 4 outside-tester validation.
3. **100x (Kalari Enterprise + Gurukkal Admin Console):**
   * **Trigger metric:** Signed paid pilot commitments from >= 3 target organizations.
   * **Evolution:** Separate commercial server providing org catalogs, SSO/RBAC group policies, and centralized audit.

---

## 9. Gates, Verification Plan & Version 1 "Done" Criteria

### Gates

| Gate | Pass Criteria | Status / Next Step |
|---|---|---|
| **Gate 1: Technical spikes & scope lock** | Live `R1` elicitation spike passed in Claude Code and OpenCode (D-011); pure Passthrough v1 locked (D-012); external interviews and mandatory competitor trial waived for personal lightweight Rust build (D-013). | **Passed** (optional CAPA/Docker notes tracked in `docs/private/gate-1-checklist.md`). |
| **Gate 2: v1 Runtime correctness (Done test)** | All verification tests below pass on Windows, macOS, and Linux CI; qualifies all five CLI adapters under §3.4 and verifies storage migration and interrupted recovery; meets startup (<= 100 ms), idle RSS (<= 20 MB), and p95 overhead (<= 15 ms) budgets. | Exit criteria for v1. |
| **Gate 4: Daily dogfooding & GPUI spike** | Owner uses v1 headless CLI on real projects without reverting to direct setup, and GPUI passes text input, accessibility, and high-DPI checks on target OSes. | Start `kalari-app` immediately after Gate 2 + GPUI spike pass (D-013). |
| **Gate 5: Public / Enterprise readiness** | Outside testers validate retention (for public release) or >= 3 organisations commit to paid pilots (for Kalari Enterprise). | Only required if expanding beyond personal/open-source use. |

### Verification & Test Plan (Scriptable Fake MCP Server Harness)
CI runs an automated integration suite on Windows, macOS, and Linux using a deterministic scriptable fake stdio MCP server covering every requirement and failure row:
* **Lazy boot & latency:** Verify `initialize` + `tools/list` completes in <= 100 ms with zero upstream spawns, idle RSS <= 20 MB, and proxy p95 overhead <= 15 ms.
* **Schema & launch drift:** Change a server's launch command in `config.toml` and call a tool -> assert zero keychain reads, zero processes spawned, `pending_command_json` recorded, and `SERVER_COMMAND_CHANGED` returned. Mutate a tool's description/schema/annotations via `notifications/tools/list_changed` -> verify `changed_held`, `pending_*` diff in `kalari review`, exclusion from `tools/list`, and `TOOL_HELD_CHANGED` rejection.
* **Dual-version elicitation safety & mid-wait rules:** On both `2025-xx` (`elicitation/create`) and `2026-07-28` (`input_required` + `requestState`), test empty-form rejection, `action == "accept"` without `decision: "approve"`, tampered arguments on retry (args hash mismatch), replayed `requestState` nonce, expired `requestState`, client lacking elicitation (`ERR_APPROVAL_REQUIRED`), MCP `notifications/cancelled`, and a `deny` rule added mid-wait (recheck before dispatch blocks execution).
* **Rule precedence & long names:** Verify `deny > ask > allow`, server name validation forbidding `__`, rule matching against original names even when truncated at 48 chars, and `kalari add` name-collision rejection unless `--as` is passed.
* **Secret leak sweep & locked keychain:** Plant canary secrets in env, launch args, and fake-server `stderr` -> assert zero canary appearances in `config.toml`, backups, `activity_events`, and agent error responses; verify fail-closed when keychain is locked/unavailable.
* **Config concurrency, bypass & restore:** Test concurrent config writes (`kalari.lock`), bypass detection in `kalari doctor` and `kalari serve`, and `kalari disconnect --restore` preserving post-sync hand edits while re-adding originals.
* **Faults & skill safety:** Test fake server that never answers `initialize` (30s startup timeout + process-group kill + `ERR_SERVER_STARTUP_TIMEOUT`), hung mid-call server (60s post-elicitation timeout + "may have run" warning), 5 MiB payload (`ERR_PAYLOAD_TOO_LARGE`), SQLite write failure blocking mutating dispatch, skill path-traversal/symlink rejection, `skill_versions` rollback, `InitializeResult.instructions` skill index presence and formatting. Verify cold discovery separately in live clients without naming skills or relying on user-rule hints.

### Gate 2 additions for storage and adapters

* **Storage matrix.** On all three operating systems test fresh, legacy-only, conflicting, inaccessible and custom paths, missing environment variables, spaces and Unicode. Verify agent launches with explicit paths and no home variables.
* **Migration matrix.** Seed WAL history, held tools, skills, multiple agents and backups. Inject faults before and after each replacement, exercise resume and rollback, and reject concurrent writers, changed targets, unsafe paths and stale launches. Verify no second active catalog and no plaintext in recovery state.
* **Adapter matrix.** Run one parameterized fixture suite against all five formats or consumers in temporary projects. Cover create, preview, cancellation, duplicate connect, malformed files, bypass, wrong paths, edited restore, failed writes and shared ownership in both orders. Run runtime tests once per platform.
* **Live qualification.** Record CLI build, OS, Kalari revision, project trust and fixture. Verify lazy list, real read-only call, history attribution, explicit approval, denial, cancellation, restart and restore. Test both MCP versions in automation and record the protocol negotiated live. An agent without elicitation must fail closed and be marked limited. Record 11 cold prompts and two negative controls without personal hints or matching native copies. Distinguish misses, extra loads, native shadowing and timeouts. Reuse evidence only for unchanged behavior. Repeat affected rows after changes to shared paths, ownership or delivery. Do not claim parity on the basis of file writes alone.
