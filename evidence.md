### Run 2026-12-31 run4 (final revision)
- Revision: fe875b715a9088e28fc00ffe4e266c1a5f012812 (clean)
- Environment: local Windows 11; Linux container rust:1.89-bookworm
- Execution: fmt, clippy -D warnings, full workspace tests; storage and migrate_data tests on Linux
- Artifacts: run4/

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Session killed with changes only in the WAL, then staged and reopened | All history, held tools/server and skill versions present; source byte-identical | As expected; copying kalari.db alone loses the late event | run4/windows-workspace.log, run4/linux.log: staging_keeps_changes_that_are_only_in_the_write_ahead_log | pass |
| AC2 | Source with an invalid row; truncated source | Integrity/read error, nothing left behind | As expected | run4/windows-workspace.log, run4/linux.log: a_damaged_source_is_not_staged | pass |
| AC2 | Missing source | "no database at" error, not created | As expected | run4/windows-workspace.log, run4/linux.log: a_missing_source_is_reported_and_not_created | pass |
| AC3 | OS refuses writes over 8 blocks | Write error, folder removed, source identical and usable | As expected | run4/linux.log: a_destination_that_cannot_hold_the_copy_leaves_the_source_in_charge | pass |
| AC3 | Copy fails midway, is truncated, or differs | Copy removed, source identical | As expected | run4/windows-workspace.log (migration::tests) | pass |
| AC3 | Staging folder of another operation exists | Error, folder untouched | As expected | run4/windows-workspace.log, run4/linux.log: a_folder_left_by_another_operation_is_never_touched | pass |
| Checks | fmt, clippy, workspace tests | Clean | Clean | run4/fmt.log, run4/clippy.log, run4/windows-workspace.log | pass |
| Plan step 1 | Source or destination outside the held lease | Refused, nothing written | As expected | run4/windows-workspace.log: only_databases_held_by_the_migration_are_staged | pass |
| Plan step 4 | Operation ID that is empty or contains a path | Refused, nothing written | As expected | run4/windows-workspace.log, run4/linux.log: an_operation_id_cannot_name_a_folder_elsewhere | pass |
