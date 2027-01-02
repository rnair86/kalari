# Issue #47 proof — Muse Code CLI adapter

### Run 2027-01-02T18:20:23Z
- Revision: dirty worktree `feat/47-muse-code-adapter` (uncommitted at proof time; committed right after, SHA in PR)
- Environment: local Windows 11, muse 1.5.5 (1.5.5-R11585.1), kalari debug build from worktree; temp git fixture with a space in its path ("my proj"); fixture XDG_CONFIG_HOME/XDG_DATA_HOME/XDG_STATE_HOME/HOME/USERPROFILE so no real user config was read or written by the fixture runs (doctor's first run in an earlier script draft read the real ~/.claude.json and reported the user's own global bypasses; rerun used fixture home)
- Execution: `proof47-run.ps1` (copy in this directory) driving `kalari connect/disconnect/doctor` plus `muse mcp list --project` from root and nested dir; full log in `proof-run.log`
- Artifacts: `C:\Users\rohit\AppData\Local\Temp\proof\47\2027-01-02T182023Z\proof-run.log`

| Criterion | Scenario | Expected | Observed | Evidence | Status |
|---|---|---|---|---|---|
| AC1 | connect muse-code in fixture with demo + otherSetting | .mcp.json gains exact kalari entry (absolute exe, serve --project <root> --db <db>, type stdio); sidecar agent muse-code; no settings.json | Exactly that entry; backup under state/backups/muse-code-*.json; agent=muse-code consumers=muse-code; settings.json absent | proof-run.log P1 | pass |
| AC1 | disconnect muse-code --restore | demo restored, otherSetting survives, kalari key removed | demo restored, otherSetting survived, kalari key gone | proof-run.log P4 | pass |
| AC1 | kalari doctor while connected | healthy, no false bypass for managed entry | Keychain ok, config ok, Bypass check ok, exit 0 | proof-run.log P3 | pass |
| AC1/R1 nested | muse diagnostics from nested dir | Muse resolves project file from nested cwd (probe #33) or reports its trust gate | "no project MCP servers will load: this folder is untrusted..." from both root and nested — trust is a client-side interactive gate Kalari never grants; trusted loading of this exact shape was observed in probe #33 (agent-compatibility.md) | proof-run.log P2 | pass (diagnostic observed; trust unknown to Kalari by design) |
| AC2 | foreign kalari entry, connect muse-code | conflict error, exit nonzero, file unchanged, no global fallback | "conflict: 'muse-code' entry 'kalari' ... already starts a different or unrecorded Kalari route", exit 1, file unchanged, no settings.json under fixture cfg | proof-run.log P6 | pass |
| AC3 | claude owns route; muse attach; muse disconnect; claude disconnect | attach without rewriting target; entry remains after muse disconnect; final claude disconnect restores original | target byte-identical after attach and after muse disconnect; final restore has demo, no kalari key | proof-run.log P5 | pass |
| R2/R4 | muse user settings discovery | direct entries in settings.json reported read-only; relative XDG anchored at home | Integration tests: `muse_user_settings_direct_entries_are_reported_and_never_modified`, `muse_config_dir_resolves_xdg_overrides_against_home` (absolute/relative/empty/absent/no-home) | cargo test | pass |
| Gates | fmt/clippy/test | all green | `cargo fmt --all -- --check` exit 0; `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo test --workspace` all suites ok (adapters_and_doctor 97 passed) | test run 2027-01-02 | pass |

Verification: Verified (one qualified note below)
Passed: 7 | Failed: 0 | Not run: 0 required — trusted tool visibility in a live
`muse exec` was inconclusive with `--provider echo` (echo answers without
calling MCP tools; it did report `workspace trust: trusted source=run-flag`,
exit 0). Trusted loading of the identical entry shape is already proven for
Muse 1.5.5 in probe #33 (`crates/kalari-cli/tests/agent-compatibility.md`:
trusted root and nested both loaded, with and without `type`). No credentials
or user settings were touched by the fixture; P2/P3 used fixture homes.

### Run 2027-01-02T18:36:36Z (trusted live fixture, after Stage-1 review fixes)
- Execution: scripted local Responses endpoint (SSE, mock-responses.py) + real muse 1.5.5 exec --trust-workspace in a temp git fixture with a space in its path; kalari add fake (fake__echo=allow), connect muse-code, exec from root and nested, history check, disconnect --restore. Full log: %TEMP%\proof\47\2027-01-02T183636Z-trusted\trusted-run.log; mock log shows tools offered [muse, mcp__kalari].
- Observed: exec exit 0 both dirs; history rows fake__echo allow/outcome ok twice, both attributed to the project root (nested run resolves root .mcp.json); connect preview printed the Muse trust: unknown note; restore returned demo + otherSetting.

| AC1 (trusted) | muse exec --trust-workspace from root | catalog visible; read-only call dispatched | tools offered included mcp__kalari; fake__echo allow ok in history | trusted-run.log T4 | pass |
| AC1/R1 nested | muse exec from nested subdir | root .mcp.json loads | second fake__echo allow ok row attributed to project root | trusted-run.log T5 | pass |

Updated verdict: Verified. Earlier inconclusive echo-provider note superseded by this run; probe #33 is now corroboration, not the sole evidence.

### Run 2027-01-02T19:xxZ (final SHA 15cf973, post Stage-2 fixes)
- P1-P6 rerun at HEAD: connect (trust note in preview), doctor healthy exit 0 with trust note, restore, shared attach/retain/final restore, conflict exit 1 with no settings.json � all pass (proof47-run.ps1, new timestamped dir).
- SP4 live settings check: muse mcp add wrote XDG_CONFIG_HOME/muse/settings.json (mcpServers shape); muse mcp list --user shows it; kalari doctor flags it once as muse-code global bypass.
- Gates at 15cf973: cargo fmt --check OK; clippy -D warnings OK; cargo test --workspace exit 0 (adapters_and_doctor 102 passed, migrate_data 67 passed).

### Run 2027-01-02T19:xxZ (round-3 fixes, HEAD pending commit)
- Settings live log saved: settings-live.log in this dir (muse mcp add -> settings.json -> muse mcp list --user shows directline -> kalari doctor flags it once as muse-code global bypass). Relative-XDG live behavior remains unverified (Kalari-side anchoring defined by issue text; muse's own relative-XDG handling not observed).
- Gates: fmt/clippy OK; cargo test --workspace green except one perf_budget timing flake under parallel load (passes alone).
