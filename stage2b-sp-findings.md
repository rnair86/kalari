Stage-2 Spec re-review, delta 5547d2f..15cf973. Reviewed by reading; I did not run tests or live checks.

## Rulings

SP1 [Required]: Fixed. crates/kalari-cli/src/recovery/journal.rs:107 and :479 accept `muse-code` with `mcpServers` and `.mcp.json`. crates/kalari-cli/tests/migrate_data/recovery.rs:596 covers prepare, load and switch for a Muse-owned record. It has no rollback case, but rollback goes through the same `to_patch`.

SP2 [Optional]: Fixed. Duplicates are removed in crates/kalari-cli/src/cmd_doctor.rs:149 (also mismatches and config errors), crates/kalari-cli/src/adapters/mod.rs:360 (serve warnings) and crates/kalari-cli/src/adapters/inventory.rs:78 (manual references). Tests at bypass.rs:1104 and :1143 cover doctor bypasses and inventory, not serve warnings.

SP3 [Optional]: Not fixed, retention accepted as non-blocking. crates/kalari-cli/src/adapters/mod.rs:321 still replaces `..`, rooted and drive-relative values with `~/.config/muse`. The rule is defensible as an author choice but is not in the spec, and doctor can still print "Bypass check: ok" after scanning a different file from the one Muse may read. The explanation is an inline comment at that site; the public doc comment at :303 does not mention the fallback, contrary to the author's note.

SP4 [Optional]: Partial. C:\Users\rohit\AppData\Local\Temp\proof\47\2027-01-02T182023Z\evidence.md:40 reports the live check, but I found no log or script under %TEMP%\proof\47 showing `muse mcp add`, `muse mcp list --user` or the doctor output. It also reports no relative XDG case. Attach the log, including a relative value, or mark that case unverified.

SP5 [Optional]: Fixed. C:\Users\rohit\AppData\Local\Temp\proof\47\2027-01-02T190103Z\proof-run.log reruns P1-P6 just after the 15cf973 commit time, with the trust note in P1, P3 and P5 and the expected conflict in P6. The log does not print the SHA; the revision rests on evidence.md:38. The trusted exec run was not repeated at 15cf973.

SP6 [FYI]: Fixed. README.md:40 states that Muse cannot approve `ask` tools and that Muse projects are limited to `allow` rules.

## New findings

None.

## Declined to judge

- Whether `record_covering` (crates/kalari-cli/src/adapters/mod.rs:238), which now also accepts an agent-matching record without validating it, is safe against stale or forged records (Correctness/Security).
- Doctor and test structure choices (Standards).

Verdict: Approve
