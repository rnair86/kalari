# AGENTS.md

## Project

Kalari (`kalari` binary, `kalari-*` crates) is a lightweight, MIT-licensed local Rust runtime that sits between coding agents and local stdio MCP servers. It proxies approved tools in Passthrough mode, checks permissions, runs MCP elicitation approvals, injects secrets from the OS keychain, detects tool and command changes, delivers pinned skills via `load_skill`, and records local call history in SQLite.

- System design (authoritative): `docs/design/kalari.md`
- Decision log (private, overrides drafts on conflict): `docs/private/decisions.md`
- Product brief (private background): `docs/private/agent-capability-platform.md`
- Gate 1 notes & spikes (private): `docs/private/gate-1-checklist.md`, `docs/private/spikes/`
- `docs/private/project-overview.md` is an initial concept draft and out of date. Do not use it.

## Current phase: build (v1 headless runtime)

Design phase is complete (D-001 through D-013). Build v1 in small, independently verifiable slices following `docs/design/kalari.md`. Do not start `kalari-app` (GPUI desktop UI) until v1 headless runtime passes Gate 2.

## Workspace layout

```text
crates/
  kalari-core      pure domain types, ports (CatalogStore, ConfigStore), config schema, canonical hashing, permissions
  kalari-storage   local persistence adapters: SQLite WAL storage, config.toml loader, OS advisory file locking
  kalari-mcp       rmcp Passthrough server, elicitation, lazy upstream pool, redactor, safe shim launcher
  kalari-skills    GitHub / parsed-only npx skills add fetch, path validation, digest store, rollback
  kalari-cli       kalari binary (composition root): serve, add, review, skill, connect, disconnect, doctor, history
```

## Build, test, and quality commands

Run these after every slice before claiming completion:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Check crate licenses in CI with `cargo deny check licenses` (MIT/Apache-2.0/BSD/ISC/Zlib compatible; block GPL-only dependencies).

## Engineering rules

- Work in small vertical slices (1-3 points each) with a single verifiable done check per slice.
- Validate untrusted input at boundaries only (CLI args, JSON-RPC frames, downloaded skill archives, config files).
- **Security and runtime invariants (never violate):**
  - Kalari itself never invokes a shell (`cmd.exe`/`sh`) when launching upstream servers or parsing `npx skills add` commands.
  - Verify `launch_hash` before reading the OS keychain or spawning an upstream process.
  - Serve initial `tools/list` from SQLite; spawn upstream servers lazily only on first `tools/call`.
  - Support both MCP `2025-xx` (server-sent `elicitation/create`) and MCP `2026-07-28` (stateless `input_required` + client retry with `inputResponses` and single-use HMAC-signed `requestState` bound to exact canonical arguments). Both MUST require an explicit `decision` enum (`approve` | `deny`), dispatch only on `action == "accept"` AND `content.decision == "approve"`, and recheck rules and hashes immediately before dispatch.
  - Never write plaintext secrets to `config.toml`, backups, SQLite, or logs; redact known secrets from upstream `stderr` and error responses.
  - Fail closed when the OS keychain is unavailable (no plaintext fallback, no v1 vault).
  - Never retry mutating calls automatically (`destructiveHint == true` or `readOnlyHint != true`).
  - Record a pre-dispatch `started` row in SQLite before calling an upstream tool; block mutating dispatch if that write fails.
  - Guard `config.toml` and `managed-configs.json` writes with `kalari.lock` + atomic rename.
  - Enforce server names `[a-z0-9-]+` (no `__`), 48-char exposed tool cap, 30s startup timeout, 60s post-elicitation call timeout, 4 MiB response cap, and child process-group teardown (Job Object on Windows, `killpg` on Unix).
- Permissions are a guardrail, not an OS security boundary. Never describe them as more.
- Record any new architectural decision in `docs/private/decisions.md` (append-only; mark old decisions `[REPLACED by D-XXX]`).
