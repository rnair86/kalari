# Issue #44 Verification Evidence

### Run 2027-01-02T00:20:11Z
- Revision: `4e6fb1e80871e8f349b57316a757d0a4156b91a2` (clean)
- Environment: local Windows 11, cargo test/dev profile, isolated temporary project and state directories, synthetic canaries only
- Execution: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and targeted adapter contract tests through `cargo test -p kalari-cli --test adapters_and_doctor`
- Artifacts: `contract-suite.log`, `ac2-invalid-config.log`, `ac3-hand-edit-restore.log`, `fmt-check.log`, `clippy.log`, `workspace-test.log`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Both original adapters pass common preview and cancellation route | `contract_preview_cancellation_leaves_fixture_untouched` passes for Claude Code and OpenCode; target, sidecar, backups and keychain unchanged; preview output scrubbed | Passed (10/10 contract suite tests) | [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC1 | Both original adapters pass common connect and decoded-entry route | `contract_connect_writes_decoded_entry_backup_and_sidecar` passes for both; decoded entry, scrubbed backup, sidecar record and keychain accounts verified | Passed | [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC1 | Both original adapters pass common repeated-connect and wrong-path routes | `contract_repeated_connect_is_refused_without_changing_state` and `contract_wrong_paths_are_refused_before_touching_files` pass for both | Passed | [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC1 | Both original adapters pass common bypass and restore routes | `contract_bypass_detection_flags_direct_and_tampered_entries` and `contract_restore_untouched_and_opt_in_refill` pass for both | Passed | [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC1 | Both original adapters pass missing-home and migration-path routes | `contract_cli_connect_and_restore_survive_missing_home_variables` and `contract_migration_path_reports_ready_and_rebinds_only_database` pass for both | Passed | [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC2 | Invalid file on connect leaves config unchanged and prints no raw secret | `contract_invalid_files_are_refused_without_changes_or_secret_leaks` passes for both adapters and malformed/invalid-shape cases; no canary in error, output, config, sidecar, backup or keychain | Passed (1/1 targeted test) | [ac2-invalid-config.log](ac2-invalid-config.log), [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| AC3 | Hand edit after connect survives restore | `contract_hand_edited_restore_preserves_unrelated_edit` passes for both adapters; unrelated setting, added top-level field and manual server survive, originals restored | Passed (1/1 targeted test) | [ac3-hand-edit-restore.log](ac3-hand-edit-restore.log), [contract-suite.log](contract-suite.log) (Run 2027-01-02T00:20:11Z) | pass |
| Regression | Format check | `cargo fmt --all -- --check` exits 0 | Exit 0 | [fmt-check.log](fmt-check.log) (Run 2027-01-02T00:20:11Z) | pass |
| Regression | Lint check | `cargo clippy --workspace --all-targets -- -D warnings` exits 0 | Exit 0 | [clippy.log](clippy.log) (Run 2027-01-02T00:20:11Z) | pass |
| Regression | Full workspace tests | `cargo test --workspace` exits 0; all suites pass (1 OS keychain test ignored as designed) | Exit 0 | [workspace-test.log](workspace-test.log) (Run 2027-01-02T00:20:11Z) | pass |

Verification: Verified
Passed: 10 | Failed: 0 | Not run: 0
