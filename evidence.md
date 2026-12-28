# Issue #7 verification: kalari add

### Run 2026-12-28T18:32:04Z
- Revision: `3ebc33d32734090fadd69fd0e4e9260e5011ead3` (clean)
- Environment: local, Windows 11, rustc 1.101.0, debug build, real Windows Credential Manager, throwaway database, fake MCP server
- Execution: `python -I prove.py <repo> <run-dir>`; `cargo fmt --all -- --check`; `cargo clippy --workspace --all-targets -- -D warnings`; `cargo test --workspace` (158 passed)
- Sanitized: local paths replaced with `<repo>` and `<proof-dir>`; test secrets replaced in logs
- Supersedes run 2026-12-28T16:48:08Z (revision 0089c9b)

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | Add a server with an `API_KEY` secret | Secret in keychain, `config.toml` holds only the reference, server, tools and rules saved | As expected; 7 tools and rules saved, comments kept, no plaintext secret in state files | 2026-12-28T183204Z/happy-path-pass.log | pass |
| AC2 | Add an existing name without `--as` | Non-zero exit suggesting `--as`, config unchanged | As expected | 2026-12-28T183204Z/duplicate-name-pass.log | pass |
| AC2 | Add the same input with `--as` | Saved under the alias | As expected | 2026-12-28T183204Z/alias-pass.log | pass |
| AC3 | Unpinned `npx -y` with `--token=` | Unpinned warning, argument shown as keychain reference | As expected; declined, nothing saved | 2026-12-28T183204Z/unpinned-npx-declined-pass.log | pass |
| AC3 | `--token=` argument migrated on save | Stored in keychain, reference in config | As expected | 2026-12-28T183204Z/happy-path-pass.log | pass |
| Inferred | Decline the proposed rules | Nothing saved, new keychain entries removed | As expected | 2026-12-28T183204Z/rules-declined-cleans-up-pass.log | pass |
| Inferred | `kalari serve` uses the added server | Allowed tool runs with the real secret; unapproved mutating tool is refused | As expected | 2026-12-28T183204Z/serve-uses-onboarded-server-pass.log | pass |
| Checks | fmt, clippy, tests on the final revision | All exit 0 | All exit 0 | 2026-12-28T183204Z/checks.log | pass |

Verification: Verified. Passed: 8 | Failed: 0 | Not run: 0
