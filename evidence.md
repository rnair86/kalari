# Verification Evidence: Issue #1 (Slice S2)

## Verification Context

### Run 2026-12-26T03:44:00Z
- Revision: `b811ee91b66f52d15ca39a16f23f0807883fc02b` (clean)
- Environment: local Windows (`rustc 1.100.0`, `kalari.exe` debug binary, `fake_mcp_server.exe` debug binary, isolated temp SQLite WAL DB per session)
- Execution:
  - `cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace` (30/30 tests passed)
  - `cargo build --bin kalari --bin fake_mcp_server`
  - `python verify_issue_1.py target/debug/kalari.exe target/debug/fake_mcp_server.exe 2026-12-26T034400Z`
- Note: An earlier uncached first launch immediately after compiling `bcea8f5` measured `154.73 ms` (cold Windows Defender scan on debug binary); all subsequent runs measured `44–63 ms` including process startup (`tools/list` alone ~4 ms).
- Artifacts:
  - `2026-12-26T034400Z/kalari-serve-2025-11-25.log`
  - `2026-12-26T034400Z/kalari-serve-2026-07-28.log`

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 (2025-xx) | `initialize` (`2025-11-25`) + `tools/list` on seeded SQLite DB | Both tools returned under `<server>__<tool>` in <= 100 ms with 0 upstream spawns | Returned `fake-srv__echo` and truncated long tool in 59.73 ms with 0 spawns (`spawns_after_list=0`) | `2026-12-26T034400Z/kalari-serve-2025-11-25.log` (Run 2026-12-26T03:44:00Z) | pass |
| AC1 (2026-07-28) | `server/discover` + `tools/list` (`2026-07-28`) on seeded SQLite DB | Advertises `2026-07-28`, returns both tools in <= 100 ms with 0 upstream spawns | Advertised `2026-07-28`, returned both tools in 60.95 ms with 0 spawns (`spawns_after_list=0`) | `2026-12-26T034400Z/kalari-serve-2026-07-28.log` (Run 2026-12-26T03:44:00Z) | pass |
| AC2 (Invalid input) | `tools/call` for unknown tool `unknown__tool` on both protocols | JSON-RPC `-32602` invalid params error with 0 upstream spawns | Returned error `-32602` on both `2025-11-25` and `2026-07-28` with 0 spawns (`spawns_after_invalid=0`) | `2026-12-26T034400Z/kalari-serve-2025-11-25.log`, `2026-12-26T034400Z/kalari-serve-2026-07-28.log` (Run 2026-12-26T03:44:00Z) | pass |
| AC3 (Edge case & lazy spawn) | First valid `tools/call` + second `tools/call` on > 48-char tool name | Truncated exposed name <= 48 chars with deterministic 6-char hex suffix; routes to original upstream tool; lazy spawns exactly once | Exposed `fake-srv__very_long_tool_name_exceeding_f_88b18d` (len=48), returned `hello-*` and `long:roundtrip`, total spawns = 1 across both calls | `2026-12-26T034400Z/kalari-serve-2025-11-25.log`, `2026-12-26T034400Z/kalari-serve-2026-07-28.log` (Run 2026-12-26T03:44:00Z) | pass |

Verification: Verified
Passed: 4 | Failed: 0 | Not run: 0
