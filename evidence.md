# Verification Evidence: Issue #6 (S7)

## Verification Context

### Run 2026-12-28T07:59:00Z
- Revision: `fc3fc6785608205bd9acb414ac61e2426cc92ad6` (clean)
- Environment: local Windows (Rust 1.101.0 / cargo, `rmcp 3.17.0`, SQLite WAL)
- Execution:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace` (all passing; `fault_isolation` 9/9, `passthrough_skeleton` 5/5, `policy_reload` 5/5, `secret_redaction` 5/5, `history_cli` 2/2, `kalari-storage` 17/17 + 1 ignored keychain)
- Artifacts:
  - `2026-12-28T075900Z/workspace-tests.log`

### Run 2026-12-28T07:55:00Z
- Revision: `883346efdfbcea44943ee1d1495734e9bc9aa653` (clean)
- Environment: local Windows (Rust 1.101.0 / cargo, `rmcp 3.17.0`, SQLite WAL)
- Execution:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace` (all passing; `fault_isolation` 9/9, `passthrough_skeleton` 5/5, `policy_reload` 5/5, `secret_redaction` 5/5, `history_cli` 2/2, `kalari-storage` 17/17 + 1 ignored keychain)
- Artifacts:
  - `2026-12-28T075500Z/workspace-tests.log`

### Run 2026-12-28T07:43:00Z
- Revision: `4655b6b189ff743e2f9b7beacc1b9034617b3f05` (clean)
- Environment: local Windows (Rust 1.101.0 / cargo, `rmcp 3.17.0`, SQLite WAL)
- Execution:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace` (all passing; `fault_isolation` 7/7 including delayed elicitation and read-only timeout; `passthrough_skeleton` 5/5 in 0.42s rerun after parallel timing spike)
- Artifacts:
  - `2026-12-28T074300Z/workspace-tests.log`

### Run 2026-12-28T07:28:00Z
- Revision: `029daa36049fe2937597bff2dce75090b67d14cc` (clean)
- Environment: local Windows (Rust 1.101.0 / cargo, `rmcp 3.17.0`, SQLite WAL)
- Execution:
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
  - `cargo test -p kalari-mcp --test fault_isolation -- --nocapture`
  - `cargo test -p kalari-cli --test history_cli -- --nocapture`
  - `cargo tree -p kalari-core`
- Artifacts:
  - `2026-12-28T072800Z/fault-isolation.log`
  - `2026-12-28T072800Z/history-cli.log`
  - `2026-12-28T072800Z/kalari-core-tree.log`

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Normal tool call records `started` -> `ok` with latency, `project_root`, arg names only (no secrets) | `activity_events` row transitions `started` -> `ok`, `arg_names_json` has `["text"]`, zero secret values | Passed in `normal_call_records_started_to_ok_with_arg_names_only_no_secrets` | `2026-12-28T072800Z/fault-isolation.log` (Run 2026-12-28T07:28:00Z) | pass |
| AC1 | `kalari history --tail N --server <name>` displays recorded events | Filters by tail and server; prints timestamp, project root, tool, decision, latency, outcome, arg names | Passed in `kalari_history_filters_by_tail_and_server` and `kalari_history_handles_missing_db_gracefully` | `2026-12-28T072800Z/history-cli.log` (Run 2026-12-28T07:28:00Z) | pass |
| AC2 | Hung `initialize` triggers startup timeout and kills grandchild process group | Returns `ERR_SERVER_STARTUP_TIMEOUT` and grandchild PID exits | Passed in `hung_initialize_triggers_startup_timeout_and_kills_grandchild` | `2026-12-28T072800Z/fault-isolation.log` (Run 2026-12-28T07:28:00Z) | pass |
| AC2 | Hung mid-call `tools/call` times out, kills grandchild, warns on mutating call, never retries | Returns `ERR_CALL_TIMEOUT` with "may already have run", call marker count is 1, grandchild PID exits, DB outcome is `timeout` | Passed in `hung_mid_call_times_out_kills_grandchild_and_warns_on_mutating_call` | `2026-12-28T072800Z/fault-isolation.log` (Run 2026-12-28T07:28:00Z) | pass |
| AC2 | 5 MiB oversized response rejected without truncation | Returns `ERR_PAYLOAD_TOO_LARGE` with mutating warning, DB outcome is `error` + `ERR_PAYLOAD_TOO_LARGE` | Passed in `oversized_5mib_response_is_rejected_with_payload_too_large` | `2026-12-28T072800Z/fault-isolation.log` (Run 2026-12-28T07:28:00Z) | pass |
| AC3 | Simulated SQLite write failure on mutating tool blocks upstream dispatch | Returns `ERR_AUDIT_WRITE_FAILED`, call marker file is never created; read-only tool still succeeds | Passed in `failed_audit_write_blocks_mutating_call_and_allows_read_only_call` | `2026-12-28T072800Z/fault-isolation.log` (Run 2026-12-28T07:28:00Z) | pass |
| R4 | 90-day startup pruning removes old `activity_events` rows | Rows older than 90 days deleted, newer rows preserved | Passed in `activity_events_record_started_finish_filter_tail_and_prune` | `cargo test --workspace` (Run 2026-12-28T07:28:00Z) | pass |
| R6 | `kalari-core` stays dependency-pure | No `rusqlite`, `toml`, or `tempfile` in `kalari-core` dependency tree | Only `serde`, `serde_json`, `sha2`, `thiserror` | `2026-12-28T072800Z/kalari-core-tree.log` (Run 2026-12-28T07:28:00Z) | pass |

## Verification Verdict

Verification: Verified
Passed: 8 | Failed: 0 | Not run: 0
