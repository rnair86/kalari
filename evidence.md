# Issue 36 evidence

An earlier run covered `dc7f798`. Every scenario was rerun after the review fixes.

### Run 2026-12-31T041206Z
- Revision: `ff18b246239b7fba2b778541b2e5fe485f47ac17` (clean)
- Environment: local Windows 11, debug builds of the real binaries, disposable directories, only `SystemRoot` in the process environment
- Execution: `verify.py <kalari> <fake_mcp_server>`; full gate (fmt, clippy, cargo deny, cargo test --workspace)
- Artifacts: `2026-12-31T041206Z/verify.log`, `2026-12-31T041206Z/gate-summary.log`, `verify.py`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Launch the generated entry, Claude Code and OpenCode | Seeded tool listed, no upstream start | `demo__echo` listed with the upstream executable deleted | 2026-12-31T041206Z/verify.log | pass |
| AC2 | Change the database in a managed entry, both agents | Flagged as a bypass | `Bypass:` line and exit 1; the unedited entry passes | 2026-12-31T041206Z/verify.log | pass |
| AC3 | Unicode and spaces in project and database paths, no home variables | Catalog reachable | Same listing from an unrelated working directory | 2026-12-31T041206Z/verify.log | pass |
| Plan 1 | Generated launch command | Absolute executable, project and database as separate arguments | Exact argument vector matches | 2026-12-31T041206Z/verify.log | pass |
| Inferred | Database path that is not valid Unicode | Refused before writing | Exit 1, names the path, no config written | 2026-12-31T041206Z/verify.log | pass |
| All | Windows, macOS and Linux | Same tests pass | All three jobs passed at `ff18b24`; the invalid directory name test is left out on macOS | [CI run](https://github.com/rnair86/kalari/actions/runs/52899796323) | pass |
