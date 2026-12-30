### Run 2026-12-30T054739Z
- Revision: `745a47e` (docs only; Kalari binary built from `8c9ac53`), clean
- Environment: local, Windows 11 26300, codex 0.180.0, muse 1.5.5, agy 1.6.5
- Execution: codex_probe.py, muse_probe.py, exec_probe.py, agy_probe.py, muse_tui.py (copies in run folder)
- Checks: cargo fmt, clippy -D warnings, cargo test --workspace passed

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Codex list, read call, approve/deny/decline/cancel (app-server) | only approve dispatches | as expected | 2026-12-30T054739Z/codex-app-server.txt | pass |
| AC1 | Codex trusted root+nested vs untrusted | untrusted not loaded | unknown MCP server | 2026-12-30T054739Z/codex-app-server.txt | pass |
| AC1 | Codex headless | route and approval result recorded | cancelled, not dispatched | 2026-12-30T054739Z/codex-exec.txt, 2026-12-30T055244Z-gate-off/codex-exec-gate-off.txt, 2026-12-30T055244Z-gate-off/codex-exec-gate-off-frames.log | pass |
| AC1 | Muse .mcp.json with/without type, root+nested, untrusted | recorded | loads; untrusted sends no frames | 2026-12-30T054739Z/muse-discovery.txt | pass |
| AC1/AC2 | Muse ask tool | recorded blocker, no dispatch | no elicitation capability; fails closed | 2026-12-30T054739Z/muse-exec-default.txt, 2026-12-30T055244Z-gate-off/muse-exec-gate-off.txt, muse-tui-frames.log | pass |
| AC1/AC2 | Antigravity route and headless ask | recorded, no dispatch | echo ok root+nested; ask not dispatched | 2026-12-30T054739Z/agy-print.txt, agy-root-frames.log, agy-skip-permissions-frames.log, 2026-12-30T055244Z-gate-off/agy-nested-frames.log | pass |
| Constraint | No real config or trust file holds a fixture path | no match | no match | 2026-12-30T055244Z-gate-off/real-config-check.txt | pass |
| AC3 | Codex TUI and Antigravity interactive approvals, agy restricted mode, macOS/Linux | behavior observed or blocker | not exercised; approval menus need a person | 2026-12-30T055244Z-gate-off/agent-compatibility.md | not run |

### Run 2026-12-30T055244Z-gate-off
- Revision: `0ce3bc8` (docs only), clean
- Execution: GATE_OFF=1 exec_probe.py codex and muse; fmt, clippy, test (2026-12-30T055244Z-gate-off/checks.log)
