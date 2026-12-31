### Run 2026-12-31-r5
- Revision: `e3155263ea3e2201bd72066e964844058967f450` (clean)
- Environment: local Windows 11; Linux container rust:1.89-bookworm. Isolated temporary profiles, no real user data.
- Execution: fmt, clippy and `cargo test --workspace` on both. Fixtures use the real `kalari connect`, `migrate-data --dry-run` and `disconnect --restore`. No command publishes edits yet (out of scope), so tests call `prepare_rebind`.
- Totals: Windows 355 passed, Linux 367 passed, 0 failed.

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Three records own one entry, one through another spelling of the folder | One patch, one edit | As expected (`two_owners_...`) | acceptance.log | pass |
| AC2 | Entry altered before or after the preview: extra env, command, relative path, second --db; defined twice also blocks the dry run | Refused, naming file, entry and reason, no secret shown | As expected (`an_altered_...`) | acceptance.log | pass |
| AC2 | Owners disagree; config missing; entry defined twice; outdated plan | Refused | As expected (4 tests) | acceptance.log | pass |
| AC3 | Entry starts a custom database | File byte-identical, no patch, record kept | As expected (`an_entry_that_starts_another_database_is_not_edited`) | acceptance.log | pass |
| To-Do | Edit changes only the database string and undoes byte for byte (comments, CRLF, BOM) | Exact | As expected (`only_the_database_...`) | acceptance.log | pass |
| To-Do | Records and backups rebased, then real `disconnect --restore` | Original config restored; later hand edits kept | As expected (2 tests) | acceptance.log | pass |
| To-Do | Restore when the home folder is a link (Linux) | Works | Failed before the fix, passes after | linked-home-before-fix.log, acceptance.log | pass |

Verification: Verified. Passed 7, failed 0, not run 0.
