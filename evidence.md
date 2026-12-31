# Issue 35 evidence

Earlier runs covered `f969aca` and `a830589`. Every scenario was rerun after the review fixes.

### Run 2026-12-31T033833Z
- Revision: `b5c8589ee4060b88d7cc03291f4787e3ac112e6f` (clean)
- Environment: local Windows 11, debug build of the real binary, disposable profiles
- Execution: `verify.sh <kalari binary>`; full gate (fmt, clippy, cargo deny, cargo test --workspace)
- Artifacts: `2026-12-31T033833Z/verify.log`, `2026-12-31T033833Z/gate-summary.log`, `verify.sh`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Legacy installation only | Path and legacy origin shown | First line names the legacy path and "legacy location from an earlier release" | 2026-12-31T033833Z/verify.log | pass |
| AC2 | Two installations | Unsuccessful exit, path-selection hint | Exit 1, names both paths and `--db <path>`, no other checks run | 2026-12-31T033833Z/verify.log | pass |
| AC3 | `--db` with no home variables, secret in config and environment | Custom path shown, no secret | Path and "from --db" shown, secret absent from all output | 2026-12-31T033833Z/verify.log | pass |
| To-Do | `KALARI_DB_PATH` hides a home installation | Origin and mismatch explained | Origin shown, note names the hidden default | 2026-12-31T033833Z/verify.log | pass |
| To-Do | Connected agent starts another database | Both paths named | Exit 1, mismatch line names the agent's database | 2026-12-31T033833Z/verify.log | pass |
| To-Do | Data directory moved, managed agent on the old path | Stale path named | Exit 1, mismatch line names the old database | 2026-12-31T033833Z/verify.log | pass |
| Plan 2 | All scenarios | Read-only | File list and hashes unchanged after every run | 2026-12-31T033833Z/verify.log | pass |
| Inferred | Fresh profile | Missing database is visible | "not created yet" shown, nothing created | 2026-12-31T033833Z/verify.log | pass |
| All | Windows, macOS and Linux, including the Unix-only link test | Same tests pass | All three jobs passed at `b5c8589` | [CI run](https://github.com/rnair86/kalari/actions/runs/52895578496) | pass |
