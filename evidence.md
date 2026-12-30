# Evidence for issue 34

### Run 2026-12-30T193540Z
- Revision: `7b6dd5895a8bb7aec1c8f1ab5cb42222f9e9d1a0` (clean)
- Environment: local Windows 11, debug build, disposable profile directories (USERPROFILE and LOCALAPPDATA redirected)
- Execution: `bash verify.sh target/debug/kalari.exe`; full gate in gate-summary.log
- Artifacts: `2026-12-30T193540Z/verify.log`, `2026-12-30T193540Z/gate-summary.log`, `verify.sh`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Fresh profile, connect then history | Catalog at <home>/.kalari/kalari.db, no legacy dir | As expected, next command reuses it | 2026-12-30T193540Z/verify.log | pass |
| AC2 | Two installations | Refused, names both and --db | As expected | 2026-12-30T193540Z/verify.log | pass |
| AC2 | Partial legacy state | Refused, nothing created | As expected | 2026-12-30T193540Z/verify.log | pass |
| AC2 | Unreadable legacy root (ACL deny) | Refused, no home catalog | As expected | 2026-12-30T193540Z/verify.log | pass |
| AC2 | USERPROFILE unset | Refused, names variable | As expected | 2026-12-30T193540Z/verify.log | pass |
| AC3 | --db with legacy present | Override used, legacy byte-identical | As expected | 2026-12-30T193540Z/verify.log | pass |
| AC3 | KALARI_DB_PATH with legacy present | Override used, legacy byte-identical | As expected | 2026-12-30T193540Z/verify.log | pass |
| To-Do | Legacy-only, no override | Legacy selected, doctor trusts it | As expected | 2026-12-30T193540Z/verify.log | pass |
| All | macOS and Linux branches | Same rules on those paths | No local Rust toolchain for either OS | Covered by CI unit tests on the PR | not run (CI queued) |
