# Issue 8 evidence

### Run 2026-12-28T212301Z
- Revision: `4a5ddf576f6c11cb0c5b18a3f9bad788be959a37` (clean)
- Environment: local Windows 11, debug build, disposable data directory, live public GitHub API
- Execution: `python run.py <kalari.exe> <run dir>`; `cargo test` for the named suites
- Note: AC3 removed the `#<sha>` pin in the disposable database so `update` could move to the default branch

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Install `npx skills add anthropics/skills --skill pdf -y` with PATH empty | Installs, pinned by full commit SHA | Pinned at 719bc4d770751e89b8937629f83a2f87bcdef070 | 2026-12-28T212301Z/live-run.log | pass |
| AC1 | Query it via load_skill | Returns SKILL.md and logs skill_load | Content returned; activity_events has skill_load/pdf/allow/ok | 2026-12-28T212301Z/live-run.log | pass |
| AC1 | No shell process is run | No process spawning in the skill path | `git grep` over the skill code finds no spawn call (command, file list and exit 1 recorded); live run had an empty PATH | 2026-12-28T212301Z/spawn-search.txt | pass |
| AC2 | `npx evil-pkg` and shell syntax | Rejected | Both exit 1 with a reason | 2026-12-28T212301Z/live-run.log | pass |
| AC2 | Archive with ../escape.txt, links, unsafe names | Rejected before any write | rejects_hostile_archives passes; reader is in-memory | 2026-12-28T212301Z/tests.log | pass |
| AC3 | Update pdf-old 4e6907a -> 719bc4d, then rollback | active_commit returns to A and load_skill serves A | Commit and digest returned to 4e6907a; load_skill served the old content | 2026-12-28T212301Z/live-run.log | pass |
| Extra | Name collision; file path traversal | Refused; --as suggested | Exit 1 suggests --as; ../../kalari.db refused | 2026-12-28T212301Z/live-run.log | pass |
| Extra | 2000-char catalog cap; kalari__load_skill deny/ask | Capped; rules override default allow | load_skill tests pass | 2026-12-28T212301Z/tests.log | pass |

