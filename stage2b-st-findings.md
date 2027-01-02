Re-review of 5547d2fc..15cf9733 (Standards and Design). Read only; no tests run.

Rulings:
- ST1: Fixed. crates/kalari-cli/src/adapters/mod.rs:222 delegates to `record_indices_for_consumer`, so matching is consumer-only. Covered by `doctor_drops_muse_trust_note_after_muse_releases_shared_entry` (crates/kalari-cli/tests/adapters_and_doctor/bypass.rs:1067).
- ST2: Fixed. README.md:40, :90, :205 and :223 now include Muse Code, with the trust and `allow`-only limits at :40.
- ST3: Fixed. crates/kalari-cli/src/cmd_doctor.rs:177 iterates `agent_names()`.
- ST4: Fixed. crates/kalari-cli/src/adapters/mod.rs:238 `record_covering` is used by both inventory and audit.
- ST5: Not fixed (deferred by the author as a follow-up). Optional, so it does not block.
- ST6: Fixed. crates/kalari-cli/tests/adapters_and_doctor/shared.rs:999 runs the real CLI with `XDG_CONFIG_HOME` set to the checked directory. See ST9 for a remaining weakness.

New findings:
ST7 [Optional][regression] crates/kalari-cli/src/cmd_doctor.rs:105: sibling-report deduplication is hand-written in three places (`cmd_doctor.rs`, `bypass_warnings` at crates/kalari-cli/src/adapters/mod.rs:354, `inspect_routes` at crates/kalari-cli/src/adapters/inventory.rs:77), and two of them recover identity by cutting the agent name off a formatted message with `split_once(' ')` (possible Duplicated Code and Primitive Obsession). Why: a wording change to either message silently changes what counts as a duplicate, and `doctor` and `serve` can drift apart. Fix: keep path and key as structured fields for mismatches and manual references, and deduplicate the audit reports in one shared helper before formatting.
ST8 [Optional][pre-existing] crates/kalari-cli/src/recovery/journal.rs:106: the journal keeps its own agent-to-section and agent-to-file tables (also at :479), which this delta extends by hand for `muse-code` (possible Repeated Switches). Why: design §3.4 asks for a single adapter registry, and the missing Muse arms show the failure mode that Codex and Antigravity would repeat. Fix: derive section and allowed project files from `format_for(agent)`.
ST9 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/shared.rs:1019: the child-process check asserts only a non-zero exit. Why: a startup or argument error would also pass without reaching the conflict path. Fix: also assert that stderr names the `kalari` entry conflict.
ST10 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/bypass.rs:1067: new test comments cite review-round IDs (`Stage-2 CS4/ST1`, `CS2`, `CS3`, and `CS5` in shared.rs:999, `CS1/SP1` in crates/kalari-cli/tests/migrate_data/recovery.rs:591). Why: the IDs resolve to nothing in the repository, and the global rules limit comments to non-obvious intent. Fix: drop the IDs and keep the behavior description (issue #47 may be cited, as the other tests do).

Declined to judge:
- Correctness/Spec: completeness of `muse-code` support in the recovery journal, and the choice of which client's name survives deduplication.
- Proof/Docs accuracy: README.md:223 tells users to run `muse mcp list`. The repository only evidences `muse mcp add`, and `muse` is not installed here, so I could not verify the command.

Verdict: Approve
