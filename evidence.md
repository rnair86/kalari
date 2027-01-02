# Issue #46 verification evidence

## Verification Context

### Run 2027-01-02T040000Z (current)
- Revision: `6841bb857183a4a92a86e79da340d73f9a956ade` (clean; external-review final test fix)
- Environment: local Windows; Rust workspace test/debug binaries; isolated temp projects and state directories
- Scope disclosure: The Muse Code adapter is S15 (#47) and is not part of this slice. Shared-owner scenarios simulate the second consumer by adding `muse-code` to the validated sidecar `consumers` list (in both automated tests and `verify-cli.ps1`). They verify sidecar/restore shared-ownership semantics, not a live Muse Code client integration.
- Execution:
  - `cargo test -p kalari-cli --test adapters_and_doctor shared_entry` (16 passed)
  - `cargo test -p kalari-cli --test adapters_and_doctor unknown_consumer_without_sidecar` (1 passed)
  - `cargo test -p kalari-cli --test migrate_data shared_consumers_rebind` (1 passed)
  - `verify-cli.ps1` driving `target/debug/kalari.exe` through AC1 both orders, AC2 database conflict, AC3 legacy restore
  - `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace`
- Artifacts:
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/shared-entry-tests.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/unknown-consumer-test.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/shared-rebind-test.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/cli-scenarios.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/verify-cli.ps1`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/workspace-test.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/fmt-check.log`
  - `https://github.com/rnair86/kalari/blob/755d7548ffeb859fa924c30e2f7e038f326b0dee/2027-01-02T040000Z/clippy.log`

### Earlier runs (preserved)
- `2027-01-02T000000Z` at `8d991eecc8448ef29cb515ce4d1d93b80f6d5532` (initial implementation)
- `2027-01-02T010000Z` at `0bd20a2cbd349fc8387ccb8d979f74f54552be46` (self-review fixes)
- `2027-01-02T020000Z` at `d34a06b557e3ba55d7fe43dcb96ad6a9d58baebf` (external-review round 1 fixes)
- `2027-01-02T030000Z` at `e6945ed4a2080f52c9bbd4dadd7610077f3e13cd` (external-review round 2 fixes)

## Evidence Table

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Two compatible consumers disconnect in claude-first order | Entry and backup remain until final release; only final release restores original once | First output warns shared visibility, keeps route and backup, leaves `muse-code`; second restores original, removes backup and clears sidecar | `2027-01-02T040000Z/cli-scenarios.log`, `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| AC1 | Two compatible consumers disconnect in muse-first order | Entry and backup remain until final release; only final release restores original once | First output warns shared visibility, keeps route and backup, leaves `claude-code`; second restores original, removes backup and clears sidecar | `2027-01-02T040000Z/cli-scenarios.log`, `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| AC2 | Attach with conflicting executable, shape, project, or database | Reject collision without rewriting target, backup, sidecar, or keychain | Live-target and stored-record executable/shape/project/database conflicts rejected with conflict reason; target, sidecar, backup bytes identical; preview cancellation untouched; unowned route in another state directory rejected | `2027-01-02T040000Z/shared-entry-tests.log`; CLI database conflict in `2027-01-02T040000Z/cli-scenarios.log` (Run 2027-01-02T040000Z) | pass |
| AC2 | Compatible second consumer attach | Attach without rewriting target or backup; stored entry and digest preserved | Sidecar consumers extended, target and backup byte-identical, no new backup, stored entry/digest unchanged; preview warns shared visibility | `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| AC3 | Legacy single-owner record read/validate/restore | Retains original backup and restore semantics | Restored original config once for legacy records with or without `managed_entries`, removed backup, cleared sidecar | `2027-01-02T040000Z/cli-scenarios.log`, `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| AC1/R2 | Migration rebind, physical spelling, and exact-root preference | Rebind once per physical target, preserve consumers, disconnect via aliases with exact root preferred | One claude patch; consumers preserved; disconnect through alternate root spelling restored original; duplicate-spelling records select exact root first and leave the expected record | `2027-01-02T040000Z/shared-rebind-test.log`, `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| R4 | Stale/changed shared consumer state, malformed ownership, duplicate live keys, aliased audit | Flag for review, no silent release, no duplicate audit bypass | Known incompatible consumer, changed shared entry, malformed consumer lists, missing ownership halves, and duplicate live kalari keys reject with conflict/review; post-owner-release inventory, aliased-root audit, and exact-root audit preference stay clean; unrecognized consumer warned and retained | `2027-01-02T040000Z/shared-entry-tests.log` (Run 2027-01-02T040000Z) | pass |
| Quality gate | fmt, clippy, workspace tests on clean commit | All pass | fmt check clean; clippy clean; full workspace tests passed on clean revision `6841bb8` | `2027-01-02T040000Z/fmt-check.log`, `2027-01-02T040000Z/clippy.log`, `2027-01-02T040000Z/workspace-test.log` (Run 2027-01-02T040000Z) | pass |
| Live integration | Attach and disconnect a real second Muse Code client | Live Muse Code client uses shared entry | Not run: Muse Code adapter is S15 (#47), not present in this build; shared ownership uses seeded sidecar consumer | Missing Muse Code adapter (#47) | not run |

## Verification Verdict

Incomplete
Passed: 8 | Failed: 0 | Not run: 1
The only unrun scenario is the live Muse Code client, deferred to #47 and outside this slice's target files; shared ownership semantics were verified with a validated seeded consumer.
