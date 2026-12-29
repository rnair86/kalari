# Proof Evidence: Issue #29

## Verification Context

### Run 2026-12-29T22:45:00Z
- Revision: `b76e88be8f79ce4e3630396783b202044b89cd53` (clean; proof collected on identical working tree immediately prior to commit)
- Environment: local Windows (`cargo test --workspace`, release `D:\Projects\Kalari\.worktrees\29-skill-instructions\target\release\kalari.exe`, Claude Code CLI `claude.exe` with `--setting-sources project`)
- Execution:
  - `node verify-live-serve.mjs` (release `kalari serve` on empty DB, 2025-11-25 `initialize`, 2026-07-28 `server/discover`)
  - `node bench-claude-cold.mjs` (13 cold prompts against release `kalari.exe` with 11 installed skills)
  - `opencode run --format json --archived --standalone` probe timed out at 90s with no output (OpenCode requires interactive fresh sessions per issue #29)
- Artifacts:
  - `2026-12-29T224500Z/live-serve.log`
  - `2026-12-29T224500Z/claude-cold.log`

### Run 2026-12-29T23:15:00Z
- Revision: `01a66250703eadcff3292170854d0d4d6d06fd77` (clean; post-review fix moving `skills.instructions()` to async `initialize`/`discover` via `spawn_blocking` and skipping `SKILL.md` reads when `per_summary == 0`)
- Environment: local Windows (`cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`)
- Execution:
  - `cargo test -p kalari-mcp --test load_skill` (14/14 passed)
  - `cargo test -p kalari-mcp --test perf_budget` (2/2 passed: boot <= 100 ms, proxy p95 <= 15 ms)
  - `cargo test -p kalari-cli --test perf_budget` (1/1 passed: idle RSS <= 20 MB)
  - `cargo test --workspace` (all workspace suites passed)
- Artifacts:
  - `2026-12-29T231500Z/load-skill-tests.log`
  - `2026-12-29T231500Z/perf-mcp.log`
  - `2026-12-29T231500Z/perf-cli.log`

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | `initialize` (`2025-11-25`) with installed skills | `result.instructions` starts with required header and lists each skill name and description | Release `kalari serve` returned exact header + all 11 skills; `load_skill` test passed after review fix | `2026-12-29T231500Z/load-skill-tests.log` (Run 2026-12-29T23:15:00Z), `2026-12-29T224500Z/live-serve.log` (Run 2026-12-29T22:45:00Z) | pass |
| AC2 | `server/discover` (`2026-07-28`) with installed skills | `result.instructions` matches `initialize` instructions | Release `kalari serve` `server/discover` matched `initialize` byte-for-byte; `load_skill` test passed after review fix | `2026-12-29T231500Z/load-skill-tests.log` (Run 2026-12-29T23:15:00Z), `2026-12-29T224500Z/live-serve.log` (Run 2026-12-29T22:45:00Z) | pass |
| AC3 | `initialize` with 300 skills with long descriptions | `result.instructions` <= 2000 chars and ends with `- and N more` | `initialize_instructions_cap_300_long_skills_at_2000_chars` passed | `2026-12-29T231500Z/load-skill-tests.log` (Run 2026-12-29T23:15:00Z) | pass |
| AC4 | `initialize` with 0 skills or unconfigured skill catalog | `result.instructions` is absent | Release `kalari serve` omitted `instructions` on empty DB; `initialize_omits_instructions_when_empty_or_unconfigured` passed | `2026-12-29T231500Z/load-skill-tests.log` (Run 2026-12-29T23:15:00Z), `2026-12-29T224500Z/live-serve.log` (Run 2026-12-29T22:45:00Z) | pass |
| AC5 | `initialize` with unreadable skill catalog | `initialize` succeeds without `instructions` | `upstream_tools_stay_listed_when_the_skill_catalog_fails` passed | `2026-12-29T231500Z/load-skill-tests.log` (Run 2026-12-29T23:15:00Z) | pass |
| AC6 | Performance budget tests (`kalari-mcp` + `kalari-cli`) | Boot <= 100 ms and idle RSS <= 20 MB | `kalari-mcp` `perf_budget` (2/2) and `kalari-cli` `perf_budget` (1/1) passed | `2026-12-29T231500Z/perf-mcp.log`, `2026-12-29T231500Z/perf-cli.log` (Run 2026-12-29T23:15:00Z) | pass |
| AC7 (Claude Code) | Cold 13-prompt benchmark on Claude Code with release binary and 11 skills | Hit counts recorded and posted on issue #29 | **11/11 skills triggered, 2/2 negatives passed** (up from 4/11 baseline); posted as comment on issue #29 and copied to `private/kalari-test/clean-instructions.log` | `2026-12-29T224500Z/claude-cold.log` (Run 2026-12-29T22:45:00Z) | pass |
| AC7 (OpenCode) | Cold prompts on OpenCode in fresh sessions | OpenCode hit counts measured | Headless `opencode run --standalone` timed out at 90s; owner approved proceeding with OpenCode manual fresh-session check as an approved gap | Approved gap by owner (2026-12-29) | not run |
