# Proof Evidence: Issue #45

## Verification Context

### Run 2027-01-02T05:17:00Z
- Revision: `921b9e4596933d34564887313accb51b6c8a362d` (clean)
- Environment: local Windows 11 Pro, Rust workspace (`cargo fmt`, `cargo clippy`, `cargo test --workspace`)
- Execution:
  - `cargo fmt --all -- --check` (`FMT_EXIT=0`)
  - `cargo clippy --workspace --all-targets -- -D warnings` (`CLIPPY_EXIT=0`)
  - `cargo test --workspace --quiet` (`TEST_EXIT=0`: 75/75 `adapters_and_doctor`, 65/65 `migrate_data`, all workspace crates green)
  - `cargo test -p kalari-cli --test adapters_and_doctor field_edits:: -- --nocapture` (11 passed, 0 failed)
  - `cargo test -p kalari-cli --test adapters_and_doctor contract:: -- --nocapture` (10 passed, 0 failed)
- Artifacts:
  - `C:\Users\rohit\.gemini\antigravity-cli\brain\580dcb89-b49f-42ba-8342-3beae6a5cea6\scratch\proof\45\2027-01-02T051700Z\ac-field-edits.log`
  - `C:\Users\rohit\.gemini\antigravity-cli\brain\580dcb89-b49f-42ba-8342-3beae6a5cea6\scratch\proof\45\2027-01-02T051700Z\contract-tests.log`
  - `C:\Users\rohit\.gemini\antigravity-cli\brain\580dcb89-b49f-42ba-8342-3beae6a5cea6\scratch\proof\45\2027-01-02T051700Z\workspace-checks.log`

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | JSON and JSONC fixtures apply reversible field-level plan (additive & replace-servers, existing and newly created targets, untouched and hand-edited restores) | Unrelated settings, comments, key order, BOM, and verbatim untouched bytes remain intact across connect and restore; additive mode needs no full mixed-settings backup and removes newly created files on restore | Both `.mcp.json` and `.opencode/opencode.jsonc` preserved verbatim unrelated settings, existing server bytes, line/block comments, key order, and BOM across both additive and untouched replace-servers connect+restore; additive mode wrote no backup and removed newly created target files on restore | 2027-01-02T051700Z/ac-field-edits.log, 2027-01-02T051700Z/contract-tests.log (Run 2027-01-02T05:17:00Z) | pass |
| AC2 | Changed source revision, unsafe backup path, duplicate section keys, non-scrubbable secret fields, commented secrets, and shadowed duplicate keys | Return an error without replacing the target for changed sources, unsafe backups, duplicate sections, and non-scrubbable fields; strip comments and shadowed duplicate keys from persisted backups (noting omitted comments in preview) so no plaintext secrets ever reach `state/backups`; allow prose comments and empty/keychain flag assignments | All rejection cases returned explicit errors (naming offending field without leaking values) and left target unchanged; commented secrets (base64 `==`, Bearer, trailing text, multi-line arrays, nested JSON, single-quote edge cases) and shadowed duplicate keys never appeared in backups or sidecar; prose comments and `--password=`/`--password=keychain:demo/P` accepted | 2027-01-02T051700Z/ac-field-edits.log (Run 2027-01-02T05:17:00Z) | pass |
| AC3 | Simulated sidecar write failure, transient locked target write failure, and crash-restart incomplete sidecar commit (both connect and restore, both ReplaceServers and Additive) | Sidecar failure compensates by restoring previous owned fields without exposing credentials; transient unchanged target write failure cleans up marker/backup so retry succeeds; crash preserves backup/keychain secrets and pending marker; restart reports target revision state & backup path conflict before rewriting and refuses to overwrite unowned backups | `ApplyFault::SidecarWrite` compensated both connect and restore cleanly; locked target write cleaned up marker/backup/keychain and retry succeeded; `ApplyFault::CrashAfterTargetWrite` left secret-free pending marker, preserved backup/keychain entries, blocked `plan_edit`/`apply_plan`/`connect`/`restore`/`inspect_routes`, and refused overwriting unowned backups | 2027-01-02T051700Z/ac-field-edits.log (Run 2027-01-02T05:17:00Z) | pass |
| Verification | Shared contract tests + full workspace fmt/clippy/test | All existing JSON/JSONC contract tests, migration tests, and workspace checks pass with zero warnings | 10/10 contract tests, 75/75 `adapters_and_doctor`, 65/65 `migrate_data`, `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test --workspace` all passed at `921b9e4` | 2027-01-02T051700Z/ac-field-edits.log, 2027-01-02T051700Z/contract-tests.log, 2027-01-02T051700Z/workspace-checks.log (Run 2027-01-02T05:17:00Z) | pass |

## Verification Verdict

```
Verification: Verified
Passed: 4 | Failed: 0 | Not run: 0
```
