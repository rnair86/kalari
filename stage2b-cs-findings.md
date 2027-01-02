Delta re-review: 5547d2fc59d15d6d83430c8d6c443ab054e36b17 .. 15cf97338148197fbcf87c00f84eb615661f8e68

**Rulings**

- CS1 Fixed: crates/kalari-cli/src/recovery/journal.rs:107 and :479. Test `muse_owned_record_prepares_journal_and_switches` (tests/migrate_data/recovery.rs:596). Connecting `muse-code` as the harness owner no longer produces any "corrupt recovery record" error (the 9 failures in that probe are tests expecting the `claude-code` name).
- CS2 Fixed (behavior): crates/kalari-cli/src/cmd_doctor.rs:108 and :149, crates/kalari-cli/src/adapters/mod.rs:360. Test coverage is incomplete, see CS6 and CS7.
- CS3 Fixed: crates/kalari-cli/src/adapters/inventory.rs:78. Test `inventory_reports_shared_manual_reference_once`.
- CS4 Fixed: crates/kalari-cli/src/adapters/mod.rs:222. Test `doctor_drops_muse_trust_note_after_muse_releases_shared_entry`.
- CS5 Fixed: crates/kalari-cli/tests/adapters_and_doctor/shared.rs:999 onward now runs the real CLI with XDG_CONFIG_HOME pointed at the checked directory. See CS8 for a small remaining weakness.

Also checked: `record_covering` (adapters/mod.rs:238) is used by both the inventory and the bypass audit with no behavior problem found. The `agent_names()` note loop (cmd_doctor.rs:177) is consumer-gated per agent. No new suppressions or weakened assertions in the delta.

**New findings**

CS6 [Required][regression] crates/kalari-cli/src/adapters/mod.rs:360: disabling the `bypass_warnings` dedupe leaves all 169 tests passing. Why: the `serve` startup half of CS2 can regress unnoticed. Fix: add a test that calls `bypass_warnings` with one direct entry in `.mcp.json` and asserts exactly one warning (and one error line for a malformed `.mcp.json`).

CS7 [Required][regression] crates/kalari-cli/src/cmd_doctor.rs:108: disabling the database-mismatch dedupe leaves all 169 tests passing. Why: duplicate "Database mismatch" lines can return unnoticed. Fix: add a `doctor` test with a shared `.mcp.json` entry naming another database that asserts exactly one mismatch line.

CS8 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/shared.rs:1019: the CLI run only asserts a non-zero exit. Why: any failure (bad argument, startup error) would pass without reaching the conflict path; today stderr does report the conflict. Fix: also assert stderr contains `conflict`.

CS9 [FYI][regression] crates/kalari-cli/src/cmd_doctor.rs:149: the first report wins, so a Muse-only project's shared `.mcp.json` entry is labelled "claude-code project config". Why: slightly confusing output, no behavior impact. Fix: none required.

**Mutation check**

Baseline on 15cf973: `adapters_and_doctor` 102 passed, `migrate_data` 67 passed.

| Mutation | Result |
|---|---|
| Remove `muse-code` from the journal target arm (journal.rs:479) | Killed by `muse_owned_record_prepares_journal_and_switches` |
| Disable `bypass_warnings` bypass dedupe (mod.rs:360) | Survived (CS6) |
| Disable doctor database-mismatch dedupe (cmd_doctor.rs:108) | Survived (CS7) |

Worktree note: `.worktrees\review-15cf973` already existed when I started and I had not created it, so I used `.worktrees\review-15cf973-cs` and removed only that one. All edits there were restored before removal.

**Declined to judge:**
- Live Muse 1.5.5 behavior, including the new README claims about trust and `ask` tools.
- The D-031 decision reference and README wording: Spec and Standards axes.
- fmt and clippy were not run (tooling enforces them).

Verdict: Request changes
