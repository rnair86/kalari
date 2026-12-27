# Proof for issue 4

### Run 2026-12-27
- Revision: `81040f535d5b6e99665bcec726d567e564ffd7a6` (clean; all artifacts rerun at this commit)
- Environment: local, Windows 11, real Windows Credential Manager, synthetic canary (deleted after the run)
- Execution: `python e2e.py <kalari> <fake_mcp_server> <out>`; `cargo test -p kalari-mcp --test secret_redaction`; `cargo test -p kalari-storage -- --include-ignored keychain`
- Artifacts: ac1-injection.log, ac2-missing-secret.log, ac3-startup-failure.log, ac3-error-and-crash.log, secret_redaction-tests.log, keychain-tests.log, workspace-checks.log

Verdict: Verified (6 pass, 0 fail, 0 not run). The locked-keychain case is test-only: Credential Manager cannot be locked on this machine.

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | keychain: ref in server env | child receives secret; unrelated parent var stripped | secret received; parent var `<unset>` | ac1-injection.log | pass |
| AC2 | locked SecretStore | KeychainUnavailable, zero spawns | as expected (automated test) | secret_redaction-tests.log | pass |
| AC2 | secret not in real keychain | fail closed, zero spawns | ERR_SECRET_UNRESOLVED, 0 spawns | ac2-missing-secret.log | pass |
| AC3 | server prints secret and fails startup | canary 0 times in stderr and agent error | 0 and 0, [REDACTED] present | ac3-startup-failure.log | pass |
| AC3 (inferred) | protocol error, isError result, crash | canary redacted | 0 occurrences | ac3-error-and-crash.log | pass |
| D-010 | OS keychain set/get/delete | round trip succeeds | passed | keychain-tests.log | pass |
