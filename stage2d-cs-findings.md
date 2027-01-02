Delta re-review round 4: 2989576ee71ac167048af45456340c369716f583 .. 1891c30041525f73364310a077b1a02c611bbec5

**Rulings**

- CS10 Fixed: `corrupt_sidecar_is_reported_once_by_doctor_and_serve_warnings` (crates/kalari-cli/tests/adapters_and_doctor/bypass.rs:1259) covers crates/kalari-cli/src/cmd_doctor.rs:168 and crates/kalari-cli/src/adapters/mod.rs:383.
- CS11 Fixed: crates/kalari-cli/tests/adapters_and_doctor/bypass.rs:1069, :1103, :1142, shared.rs:999 and tests/migrate_data/recovery.rs:591 are capitalized.

The `muse_config_dir` doc change (adapters/mod.rs:309, "otherwise `None`") matches the code.

**New findings**

CS12 [Required][regression] crates/kalari-cli/src/cmd_doctor.rs:157: doctor's per-report error dedupe has no test; disabling it leaves `adapters_and_doctor` (105) and `migrate_data` (67) passing. Why: a malformed shared `.mcp.json` can go back to being reported twice by `doctor` unnoticed. Fix: in `serve_bypass_warnings_report_shared_findings_once`, or a sibling test, also call `run_doctor` on the malformed file and assert exactly one "could not check configs:" line. This is not new in this round's delta: the line arrived in 15cf973 and I missed it in rounds 2 and 3.

**Mutation check**

Baseline on 1891c30: `adapters_and_doctor` 105 passed, `migrate_data` 67 passed.

| Mutation | Result |
|---|---|
| Disable doctor whole-audit error dedupe (cmd_doctor.rs:168) | Killed by `corrupt_sidecar_is_reported_once_by_doctor_and_serve_warnings` |
| Disable `bypass_warnings` error-arm dedupe (mod.rs:383) | Killed by the same test |
| Disable doctor per-report error dedupe (cmd_doctor.rs:157) | Survived (CS12) |

Note on the third run: it used all `kalari-cli` tests, where 7 `add_server` tests and 1 `serve_cli` test also failed. The `add_server` failures reproduce unmutated and come from a package-only run not building `fake_mcp_server.exe`; I did not confirm the cause of the `serve_cli` failure. `cargo test --workspace` was not run.

All review worktrees I created were restored and removed; the author's checkout was not edited.

**Declined to judge:**
- Live Muse behavior.
- Spec wording of the XDG fallback: Spec axis.
- fmt and clippy were not run (tooling enforces them).

Verdict: Request changes
