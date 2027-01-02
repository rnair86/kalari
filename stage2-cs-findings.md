**Findings**

CS1 [Required][regression] crates/kalari-cli/src/recovery/journal.rs:106: `to_patch` accepts only `claude-code` and `opencode`, and the target check at line 478 does the same, so `muse-code.mcpServers` is rejected. Why: if Muse connected first (so it owns the record), `migrate-data` always fails with `corrupt recovery record: unsupported agent section 'muse-code.mcpServers'`. It fails before the journal is saved. Fix: accept `muse-code` with `mcpServers` and `.mcp.json` in both places, and add a migration test with a Muse-owned record.

CS2 [Required][regression] crates/kalari-cli/src/adapters/mod.rs:253: Claude and Muse both audit `.mcp.json`, so each direct entry is reported twice, even in projects that never used Muse. Why: `doctor` and `serve` startup warnings are duplicated for existing Claude users (the probe confirmed this through `bypass_warnings`). `database_mismatches` and config errors take the same loop. Fix: deduplicate project-scope results by physical path and server key, and assert exact counts.

CS3 [Required][regression] crates/kalari-cli/src/adapters/inventory.rs:69: the same overlap lists each manual database reference twice (`claude-code mcpServers.hand` and `muse-code mcpServers.hand`). Why: the migration preview shows one hand-written entry as two. Fix: scan each physical file and section once, and test the count.

CS4 [Required][regression] crates/kalari-cli/src/adapters/mod.rs:218: `agent_connected_for` uses `record_matches_agent`, which also matches the original owner after it has disconnected. Why: after connecting Muse, then Claude, then disconnecting Muse, `doctor` still prints the Muse trust note (consumers are only `["claude-code"]`). Fix: use `entry.has_consumer(agent)` and add that sequence as a test.

CS5 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/shared.rs:973: `muse_config` is never passed to `connect`, so the "created muse user settings" assertion cannot fail. Why: it looks like coverage of the no-global-fallback criterion but adds none. Fix: drop it, or run the CLI with `XDG_CONFIG_HOME` pointing at that directory.

**Floor guard**

`silenced-checker` at `support.rs:64` is dismissed. It is a test-only allow for one lint, with a comment explaining it. I found no weakened assertions; the `muse-code` to `future-agent` renames are needed because `muse-code` is now a known agent.

**Security**

The boundaries are the project `.mcp.json`, Muse `settings.json`, `XDG_CONFIG_HOME`/`HOME` and the sidecar records. The assets are keychain secrets and the agent configs. I found no new secret exposure or write path to user settings.

**Mutation check**

The baseline `adapters_and_doctor` run passed 99 of 99. All three mutations were caught:

| Mutation | Result |
|---|---|
| Invert sibling section match in `inventory.rs` | Killed by `contract_migration_path_reports_ready_and_rebinds_only_database` |
| Invert sibling section match in the bypass audit in `mod.rs` | Killed by `doctor_reports_muse_trust_unknown_without_failing_health` |
| Negate the trust-note gate in `cmd_doctor.rs` | Killed by that test and `doctor_stays_quiet_when_an_override_matches_the_default` |

For CS1, I temporarily made the migration test profile connect `muse-code` instead of `claude-code`. Some of the resulting failures are only tests expecting the old name, but the CLI and `prepare_journal` failures show the error above. I restored every edit and removed the review worktree; the author's checkout is unchanged, and no files were created or modified there.

**Declined to judge:**
- Whether Muse 1.5.5 really behaves as described (trust gate, settings shape, relative `XDG_CONFIG_HOME`): needs a live run.
- Compliance with the design doc and ticket: Spec axis.
- Style and structure: Standards axis.

Verdict: Request changes
