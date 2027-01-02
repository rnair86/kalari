ST1 [Required][regression] crates/kalari-cli/src/adapters/mod.rs:215: `agent_connected_for` is a near-copy of the canonical helper `record_indices_for_consumer` (possible Duplicated Code), but matches with `record_matches_agent`, which also accepts the original `record.agent`. If Muse connects first, Claude attaches and Muse disconnects, the record keeps `agent = muse-code`, so `doctor` still prints the Muse trust note. Why: this contradicts the "actually connected" comment in `cmd_doctor.rs` and D-031, which keeps `agent` for backup naming while consumers track connections. Fix: return `!record_indices_for_consumer(..).is_empty()` (consumer-only, exact root preferred) and add a released-owner test.

ST2 [Optional][regression] README.md:204: manual restore step 3 names only Claude Code and OpenCode, and README.md:40 and :90 describe `connect` the same way, although `muse-code` is now a registered CLI agent. Why: `docs/design/kalari.md` says manual restore steps are documented in `README`, and a Muse-only user gets no matching instruction. Fix: add Muse Code (`.mcp.json`) to those passages, with the workspace-trust and `allow`-rules-only limits.

ST3 [Optional][regression] crates/kalari-cli/src/cmd_doctor.rs:159: `doctor` hardcodes `MUSE_CODE_AGENT` even though `connect_note` is a generic `Format` hook (possible Shotgun Surgery). Why: design §3.4 asks for a single registry covering `doctor`, and the next adapter with a note would be silently skipped here. Fix: iterate the registry and print the note for every connected agent that has one.

ST4 [Optional][regression] crates/kalari-cli/src/adapters/inventory.rs:218: the "a valid record owns this target and section" predicate is repeated at crates/kalari-cli/src/adapters/mod.rs:842 (possible Duplicated Code). Why: inventory and audit must agree on sibling ownership, and the two copies can drift. Fix: extract one helper, such as `record_covering(records, path, format)`, and call it from both.

ST5 [Optional][regression] crates/kalari-cli/src/adapters/mod.rs:81: `home`, `opencode_config_dir` and `muse_config_dir` now travel together through `BypassContext`, `DoctorRequest`, `PreviewRequest` and three `main.rs` sites (possible Data Clumps). Why: D-030 adds two more adapters, and each would repeat this edit, including in every test literal. Fix: bundle them into one `AgentDirs` value resolved once from the environment.

ST6 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/shared.rs:973: dead test code. `muse_config` is never passed to `connect`, so the assertion that `settings.json` does not exist under it cannot fail, and the comment saying it "observes a real path" is misleading. Why: it looks like coverage of the no-global-fallback rule but checks nothing. Fix: run `connect` with `XDG_CONFIG_HOME` pointed at that directory in a child process, or remove the block and its comment.

No conflict with D-030 or D-031 beyond ST1. There is no glossary or ADR directory at the pinned SHA. I reviewed by reading only and ran no tests.

Declined to judge:
- Correctness/Spec: a direct entry in the shared `.mcp.json` appears to be reported twice by `doctor`, `serve` warnings and migration inventory, once per client, including for users who don't use Muse.
- Correctness/Spec: whether the sibling-suppression fallback should require the sibling to be a listed consumer.
- Security: the handling of relative `XDG_CONFIG_HOME` values.

Verdict: Request changes
