### Run 2026-12-26T064648Z
- Revision: `171a6bdae644090ded36d35c0d4fe128d35c6ab7` (clean)
- Environment: local, Windows 11, real `kalari.exe serve` over stdio, fake upstream MCP server, disposable temp data dirs
- Execution: `python prove.py target/debug`, then the ticket's verification commands
- Artifacts: `2026-12-26T064648Z/live-run.log`, `2026-12-26T064648Z/checks.log`, `prove.py`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | `github__get_*` allow + `*__get_secret` deny, call `github__get_secret` | Denied, upstream not spawned | `ERR_TOOL_DENIED`, 0 spawns | 2026-12-26T064648Z/live-run.log | pass |
| AC2 | `effect = "block"` in config.toml | Clear error, no start | exit 1, line 3, unknown variant `block` | 2026-12-26T064648Z/live-run.log | pass |
| AC2 | `[servers.a__b]` in config.toml | Clear error, no start | exit 1, line 2, invalid server name | 2026-12-26T064648Z/live-run.log | pass |
| AC3 | Truncated tool allowed, then deny on its original name written mid-session | Second call blocked, same process | `long:ok`, then `ERR_TOOL_DENIED`, same pid | 2026-12-26T064648Z/live-run.log | pass |
| Inferred (D-011, fail closed) | No config.toml, so `ask` | Refused, no spawn | `ERR_APPROVAL_REQUIRED`, 0 spawns | 2026-12-26T064648Z/live-run.log | pass |
| Inferred (fail closed) | Config broken mid-session, then fixed | Blocked, then works | `ERR_CONFIG_INVALID`, then `hi` | 2026-12-26T064648Z/live-run.log | pass |
| Inferred (recheck before dispatch) | Deny written while the upstream is still starting | Waiting call blocked | `ERR_TOOL_DENIED` | 2026-12-26T064648Z/live-run.log | pass |
| Verification commands | fmt, clippy `-D warnings`, `cargo test --workspace` | All pass | exit 0 for all three, 48 tests passed | 2026-12-26T064648Z/checks.log | pass |

Verification: Verified. Passed: 8 | Failed: 0 | Not run: 0
