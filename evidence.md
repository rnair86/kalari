# Verification Evidence: Issue #24

## Verification Context

### Run 2026-12-29T15:36:49Z
- Revision: `d590afc` (`test/24-gate2-missing-tests`, based on `origin/main` `d7b556c`, clean)
- Environment: local Windows (MSVC `14.52.37025` via `vcvars64.bat`, Rust workspace)
- Execution:
  - `cargo fmt --all -- --check` (exit 0)
  - `cargo clippy --workspace --all-targets -- -D warnings` (exit 0)
  - `cargo test --workspace` (exit 0; 236 passed, 0 failed, 1 ignored)
  - Lock check (Run `2026-12-29T15:31:17Z`): temporarily commented out `AdvisoryLock::acquire` in `add_server` and `connect_impl`, ran both concurrency tests, confirmed both failed (`left: 1, right: 4`), and restored both locks.

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Schema-only drift on `demo__echo` | Call fails with `TOOL_HELD_CHANGED` | `schema_only_drift_blocks_call_with_tool_held_changed` passed | `2026-12-29T153649Z/fmt-clippy-test-summary.log` (`change_detection.rs`, 13/13 ok) | pass |
| AC2 | Annotations-only drift on `demo__echo` | Call fails with `TOOL_HELD_CHANGED` | `annotations_only_drift_blocks_call_with_tool_held_changed` passed | `2026-12-29T153649Z/fmt-clippy-test-summary.log` (`change_detection.rs`, 13/13 ok) | pass |
| AC3 | Unchanged approved hash control | Call succeeds with `"ok"` | `unchanged_approved_hash_allows_call_control` passed | `2026-12-29T153649Z/fmt-clippy-test-summary.log` (`change_detection.rs`, 13/13 ok) | pass |
| AC4 | Secret leaked in error, result, and crash | 3 history records, none `started`, no canary bytes in `kalari.db` or `kalari.db-wal` | `history_and_database_bytes_never_contain_leaked_canary` passed | `2026-12-29T153649Z/fmt-clippy-test-summary.log` (`secret_redaction.rs`, 6/6 ok) | pass |
| AC5 | 4 concurrent `add_server` calls (200ms sleep in `before_save`) | All 4 succeed; `config.toml` and DB list all 4; fails without lock | Passed in 0.96s with lock; failed (`left: 1, right: 4`) in 0.32s without lock | `2026-12-29T153117Z/lock-check-without-advisory-lock.log` | pass |
| AC6 | 4 concurrent `run_connect` calls (`assume_yes = false`, 200ms input delay) | All 4 succeed; `managed-configs.json` has 4 entries; fails without lock | Passed in 0.95s with lock; failed (`left: 1, right: 4`) in 0.26s without lock | `2026-12-29T153117Z/lock-check-without-advisory-lock.log` | pass |

## Verification Verdict

Verification: Verified
Passed: 6 | Failed: 0 | Not run: 0
