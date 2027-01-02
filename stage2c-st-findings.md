Re-review round 3, Standards and Design: 15cf9733..2989576e. Read only; no tests run.

Rulings:
- ST9: Fixed. crates/kalari-cli/tests/adapters_and_doctor/shared.rs:1019 now requires a non-zero exit and "conflict" in stderr.
- ST10: Fixed. A search of `crates` and `README.md` at 2989576e finds no review-round IDs, and the behavior descriptions remain.
- ST5, ST7, ST8: unchanged and still open (all Optional, non-blocking). The delta adds one more `seen_errors` dedupe branch in each of `cmd_doctor.rs` and `bypass_warnings`, which falls under ST7.

New findings (numbered from ST11, because ST7 to ST10 were already used in round 2):
ST11 [Nit][regression] crates/kalari-cli/tests/adapters_and_doctor/bypass.rs:1069: removing the IDs left comments starting mid-sentence in lowercase ("after Muse", "one direct entry", "migration inventory", "drive the real CLI", "a record owned"), also at bypass.rs:1103 and :1142, shared.rs:999 and crates/kalari-cli/tests/migrate_data/recovery.rs:591. Why: they read as truncated text. Fix: capitalize the first word of each.

Declined to judge:
- Spec: SP3 doc residue, the SP4 log attachment and the relative-XDG unverified note.

Verdict: Approve
