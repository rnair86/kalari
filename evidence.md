# Proof Evidence: Issue #43 — Activate verified storage migrations

### Run 2027-01-01T20:49:00Z
- Revision: `db3a304` (clean)
- Environment: local Windows (x86_64-pc-windows-msvc), isolated temp profiles via `crates/kalari-cli/tests/migrate_data.rs`
- Execution:
  - `cargo fmt --all -- --check` (pass)
  - `cargo clippy --workspace --all-targets -- -D warnings` (pass)
  - `cargo test -p kalari-storage` (41 passed, 0 failed, 1 ignored)
  - `cargo test -p kalari-cli --test migrate_data` (65 passed, 0 failed)
- Artifacts:
  - `2027-01-01T204900Z/migrate-data.log`

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Offline move via `kalari migrate-data --yes` | Catalog listing (`serve`), history (`history`), diagnostics (`doctor`), and restore lookup (`disconnect claude-code --restore`) work from `~/.kalari`; legacy DB launch is rejected; fresh DB still opens; retired source cannot be re-migrated into a new empty home | All assertions passed in `migrating_an_idle_installation_applies_verifies_retires_and_is_idempotent` | `2027-01-01T204900Z/migrate-data.log` (Run 2027-01-01T20:49:00Z) | pass |
| AC2 | Failed verification before completing cutover | Ordinary opens on both source and destination remain blocked in `Verifying` phase until safe recovery; non-completed source marker rejects repeat apply | Verified invalid `config.toml` fails in `Verifying`, blocks `Database::open` on both roots, succeeds after restore + resume, and rejects repeat apply when source marker is stuck at `verifying` in `recovery::failed_verification_blocks_ordinary_opens_until_safe_recovery` | `2027-01-01T204900Z/migrate-data.log` (Run 2027-01-01T20:49:00Z) | pass |
| AC3 | Repeated `kalari migrate-data --yes` after completion | Reports already migrated without modifying either root | Printed `Already migrated` and both source and destination directory trees stayed byte-for-byte identical | `2027-01-01T204900Z/migrate-data.log` (Run 2027-01-01T20:49:00Z) | pass |
| Confirmation & leases | Declining prompt cancels; active sessions/prompts block move; idle move succeeds | Declining `n` leaves destination absent; busy roots refuse with `in use` | Passed in `migrating_an_idle_installation_applies_verifies_retires_and_is_idempotent`, `sessions_share_a_catalog_and_keep_a_migration_out`, and `a_command_waiting_for_an_answer_keeps_a_migration_out` | `2027-01-01T204900Z/migrate-data.log` (Run 2027-01-01T20:49:00Z) | pass |
| Quality gates | Workspace fmt, clippy, storage tests, and `migrate_data` suite | All exit 0 with zero warnings | All passed cleanly | `2027-01-01T204900Z/migrate-data.log` (Run 2027-01-01T20:49:00Z) | pass |

## Verification Verdict

Verification: Verified
Passed: 5 | Failed: 0 | Not run: 0
