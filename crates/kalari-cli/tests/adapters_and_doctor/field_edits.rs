//! Tests for reversible field-level adapter edits (Issue #45: AC1, AC2, AC3).

use crate::support::*;
use kalari_cli::adapters::{
    ApplyFault, BypassContext, ConnectRequest, EditMode, RestoreRequest, apply_plan,
    apply_plan_with_fault, disconnect_restore_with_fault, inspect_routes, pending_sidecar_path,
    plan_edit, preview_plan,
};
use kalari_core::{InMemorySecretStore, sha256_hex};
use serde_json::Value;
use std::io::Cursor;
use tempfile::TempDir;

#[test]
fn field_edit_additive_plan_preserves_unrelated_settings_comments_and_bom_without_full_backup() {
    let cases = [
        (
            "claude-code",
            ".mcp.json",
            format!(
                "\u{feff}{{\n  \"unrelated\": {{\"nested\": [1, 2, 3]}},\n  \"mcpServers\": {{\n    \"existing\": {{\"type\": \"stdio\", \"command\": \"existing-bin\", \"env\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n  }}\n}}\n"
            ),
            "/mcpServers",
            false,
        ),
        (
            "opencode",
            ".opencode/opencode.jsonc",
            format!(
                "\u{feff}{{\n  // keep this top comment\n  \"theme\": \"dark\",\n  \"mcp\": {{\n    /* keep this block comment */\n    \"servers\": {{\n      \"existing\": {{\"type\": \"local\", \"command\": [\"existing-bin\"], \"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n    }}\n  }}\n}}\n"
            ),
            "/mcp/servers",
            true,
        ),
    ];

    for (agent, rel_path, raw, pointer, has_comments) in cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = project.path().join(rel_path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&target, &raw).unwrap();

        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };

        let plan = plan_edit(agent, &request, EditMode::Additive)
            .unwrap_or_else(|err| panic!("{agent} plan_edit failed: {err}"));
        assert_no_canary(&format!("{plan:?}"), &format!("{agent} EditPlan Debug"));
        assert_eq!(plan.agent, agent);
        assert_eq!(plan.target_path, std::path::absolute(&target).unwrap());
        assert_eq!(
            plan.original_revision.as_deref(),
            Some(sha256_hex(raw.as_bytes()).as_str())
        );
        assert!(plan.normalized_entries.contains_key("existing"));
        assert_eq!(plan.changed_fields.len(), 1);
        assert_eq!(plan.changed_fields[0].key, "kalari");
        assert!(plan.changed_fields[0].before.is_none());
        assert!(plan.changed_fields[0].after.is_some());
        assert!(
            plan.backup_path.is_none(),
            "{agent} additive edit must not require a full mixed-settings backup"
        );

        let mut preview_buf = Vec::new();
        preview_plan(&plan, &mut preview_buf).unwrap();
        let preview_text = String::from_utf8(preview_buf).unwrap();
        assert_no_canary(&preview_text, &format!("{agent} additive preview"));

        let mut apply_buf = Vec::new();
        apply_plan(&plan, &request, &mut apply_buf)
            .unwrap_or_else(|err| panic!("{agent} apply_plan failed: {err}"));
        let apply_text = String::from_utf8(apply_buf).unwrap();
        assert_no_canary(&apply_text, &format!("{agent} additive apply output"));

        // No full mixed-settings backup was written.
        let backups = state.join("backups");
        assert!(
            !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
            "{agent} additive edit wrote an unexpected backup"
        );

        let connected = std::fs::read_to_string(&target).unwrap();
        assert!(connected.starts_with('\u{feff}'), "{agent} dropped BOM");
        let expected_unrelated_bytes = if has_comments {
            "\"theme\": \"dark\""
        } else {
            "\"unrelated\": {\"nested\": [1, 2, 3]}"
        };
        let expected_existing_bytes = if has_comments {
            format!(
                "\"existing\": {{\"type\": \"local\", \"command\": [\"existing-bin\"], \"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}"
            )
        } else {
            format!(
                "\"existing\": {{\"type\": \"stdio\", \"command\": \"existing-bin\", \"env\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}"
            )
        };
        assert!(
            connected.contains(expected_unrelated_bytes),
            "{agent} modified unrelated bytes on connect: {connected}"
        );
        assert!(
            connected.contains(&expected_existing_bytes),
            "{agent} modified existing server bytes on connect: {connected}"
        );
        if has_comments {
            assert!(
                connected.contains("// keep this top comment"),
                "{agent} dropped line comment: {connected}"
            );
            assert!(
                connected.contains("/* keep this block comment */"),
                "{agent} dropped block comment: {connected}"
            );
        }
        assert!(
            connected.contains("\"kalari\""),
            "{agent} did not insert kalari entry: {connected}"
        );
        let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
        assert_no_canary(&sidecar_text, &format!("{agent} additive sidecar"));

        // Restoring an additive edit removes only Kalari's owned key and preserves
        // the file, comments, BOM, unrelated settings, and existing servers.
        let (restore_res, restore_out) =
            run_disconnect_with(&project, &state, agent, &store, "n\n");
        restore_res.unwrap_or_else(|err| panic!("{agent} restore failed: {err}\n{restore_out}"));
        assert_no_canary(&restore_out, &format!("{agent} additive restore output"));

        assert!(
            target.is_file(),
            "{agent} restore deleted pre-existing file"
        );
        let restored = std::fs::read_to_string(&target).unwrap();
        assert!(
            restored.starts_with('\u{feff}'),
            "{agent} restore dropped BOM"
        );
        assert!(
            restored.contains(expected_unrelated_bytes),
            "{agent} modified unrelated bytes on restore: {restored}"
        );
        assert!(
            restored.contains(&expected_existing_bytes),
            "{agent} modified existing server bytes on restore: {restored}"
        );
        if has_comments {
            assert!(
                restored.contains("// keep this top comment"),
                "{agent} restore dropped line comment: {restored}"
            );
            assert!(
                restored.contains("/* keep this block comment */"),
                "{agent} restore dropped block comment: {restored}"
            );
        }
        assert!(
            !restored.contains("\"kalari\""),
            "{agent} restore left kalari entry: {restored}"
        );
        if !has_comments {
            let parsed: Value =
                serde_json::from_str(restored.trim_start_matches('\u{feff}')).unwrap();
            assert_eq!(parsed["unrelated"]["nested"], serde_json::json!([1, 2, 3]));
            assert!(parsed.pointer(&format!("{pointer}/existing")).is_some());
            assert!(parsed.pointer(&format!("{pointer}/kalari")).is_none());
        }
    }
}

#[test]
fn additive_plan_on_missing_target_removes_created_file_on_restore() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = fixture.target_path(&project);
        assert!(!target.exists());
        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };

        let plan = plan_edit(fixture.name(), &request, EditMode::Additive).unwrap();
        assert!(plan.original_revision.is_none());
        let mut out = Vec::new();
        apply_plan(&plan, &request, &mut out).unwrap();
        assert!(target.is_file());

        let (restore_res, restore_out) =
            run_disconnect_with(&project, &state, fixture.name(), &store, "n\n");
        restore_res.unwrap_or_else(|err| {
            panic!(
                "{} additive create restore failed: {err}\n{restore_out}",
                fixture.name()
            )
        });
        assert!(
            !target.exists(),
            "{}: restoring untouched additive edit on newly created file must remove it",
            fixture.name()
        );
    }
}

#[test]
fn plan_edit_refuses_duplicate_section_keys_without_writing_files() {
    let cases = [
        (
            "claude-code",
            ".mcp.json",
            format!(
                "{{\n  \"mcpServers\": {{}},\n  \"mcpServers\": {{\n    \"demo\": {{\"type\": \"stdio\", \"command\": \"demo-server\", \"env\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n  }}\n}}\n"
            ),
        ),
        (
            "opencode",
            "opencode.json",
            format!(
                "{{\n  \"mcp\": {{\"servers\": {{}}}},\n  \"mcp\": {{\"servers\": {{\n    \"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"], \"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n  }}}}\n}}\n"
            ),
        ),
    ];

    for (agent, rel_path, raw) in cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = project.path().join(rel_path);
        std::fs::write(&target, &raw).unwrap();
        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };

        let err = plan_edit(agent, &request, EditMode::ReplaceServers)
            .expect_err("duplicate section keys must be refused");
        assert!(
            err.contains("defined more than once"),
            "{agent}: unexpected error: {err}"
        );
        assert_no_canary(&err, &format!("{agent} duplicate section error"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), raw);
        assert!(!sidecar_path(&state).exists());
    }
}

#[test]
fn apply_plan_rejects_changed_source_without_replacing_target() {
    for fixture in ADAPTER_FIXTURES {
        for mode in [EditMode::ReplaceServers, EditMode::Additive] {
            let project = TempDir::new().unwrap();
            let state = state_dir(&project);
            std::fs::create_dir_all(&state).unwrap();
            fixture.write_populated(&project);
            let target = fixture.target_path(&project);
            let db = state.join("kalari.db");
            let exe = exe();
            let store = InMemorySecretStore::default();
            let request = ConnectRequest {
                project_root: project.path(),
                state_dir: &state,
                db_path: &db,
                exe: &exe,
                store: &store,
                assume_yes: true,
            };

            let plan = plan_edit(fixture.name(), &request, mode).unwrap();

            // Mutate target after planning (simulates concurrent edit).
            let mut changed = std::fs::read_to_string(&target).unwrap();
            changed.push('\n');
            std::fs::write(&target, &changed).unwrap();

            let mut out = Vec::new();
            let err = apply_plan(&plan, &request, &mut out)
                .expect_err("changed source must be rejected before replacing target");
            assert!(
                err.contains("changed"),
                "{} {mode:?}: unexpected error: {err}",
                fixture.name()
            );
            assert_no_canary(&err, "changed source error");
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                changed,
                "{} {mode:?}: target was overwritten despite revision mismatch",
                fixture.name()
            );
            assert!(!sidecar_path(&state).exists());
            fixture.assert_store_untouched(&store);
        }
    }
}

#[test]
fn apply_plan_rejects_unsafe_backup_without_replacing_target() {
    for fixture in ADAPTER_FIXTURES {
        // Case 1: backup path on disk is a non-file (directory) under backups/.
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        fixture.write_populated(&project);
        let target = fixture.target_path(&project);
        let original = std::fs::read(&target).unwrap();
        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };

        let plan = plan_edit(fixture.name(), &request, EditMode::ReplaceServers).unwrap();
        let backup_path = plan.backup_path.clone().expect("ReplaceServers has backup");
        std::fs::create_dir_all(&backup_path).unwrap();

        let mut out = Vec::new();
        let err = apply_plan(&plan, &request, &mut out)
            .expect_err("non-file backup path must be rejected before replacing target");
        assert!(
            err.contains("non-file") || err.contains("backup"),
            "{}: unexpected error: {err}",
            fixture.name()
        );
        assert_no_canary(&err, "unsafe backup error");
        assert_eq!(std::fs::read(&target).unwrap(), original);
        assert!(!sidecar_path(&state).exists());
        fixture.assert_store_untouched(&store);

        // Case 2: tampered backup path escaping state_dir.
        let project2 = TempDir::new().unwrap();
        let state2 = state_dir(&project2);
        std::fs::create_dir_all(&state2).unwrap();
        fixture.write_populated(&project2);
        let target2 = fixture.target_path(&project2);
        let original2 = std::fs::read(&target2).unwrap();
        let db2 = state2.join("kalari.db");
        let store2 = InMemorySecretStore::default();
        let request2 = ConnectRequest {
            project_root: project2.path(),
            state_dir: &state2,
            db_path: &db2,
            exe: &exe,
            store: &store2,
            assume_yes: true,
        };
        let mut tampered_plan =
            plan_edit(fixture.name(), &request2, EditMode::ReplaceServers).unwrap();
        tampered_plan.backup_path = Some(project2.path().join("escaped-backup.json"));

        let mut out2 = Vec::new();
        let err2 = apply_plan(&tampered_plan, &request2, &mut out2)
            .expect_err("escaped backup path must be rejected before replacing target");
        assert!(
            err2.contains("backup") || err2.contains("refusing"),
            "{}: unexpected error: {err2}",
            fixture.name()
        );
        assert_eq!(std::fs::read(&target2).unwrap(), original2);
        assert!(!sidecar_path(&state2).exists());
        fixture.assert_store_untouched(&store2);
    }
}

#[test]
fn plan_edit_refuses_non_scrubbable_secret_fields_without_leaking_credentials() {
    let cases = [
        (
            "claude-code",
            ".mcp.json",
            serde_json::json!({
                "mcpServers": {
                    "demo": {
                        "type": "stdio",
                        "command": "demo-server",
                        "auth": {
                            "token": CANARY_ENV
                        }
                    }
                }
            }),
        ),
        (
            "opencode",
            "opencode.json",
            serde_json::json!({
                "mcp": {
                    "servers": {
                        "demo": {
                            "type": "local",
                            "command": ["demo-server"],
                            "headers": {
                                "Authorization": format!("Bearer {CANARY_ENV}")
                            }
                        }
                    }
                }
            }),
        ),
        (
            "claude-code",
            ".mcp.json",
            serde_json::json!({
                "mcpServers": {
                    "demo": {
                        "type": "stdio",
                        "command": "demo-server",
                        "extraArgs": ["--token", CANARY_ARG]
                    }
                }
            }),
        ),
        (
            "opencode",
            "opencode.json",
            serde_json::json!({
                "provider": {
                    "openai": {
                        "options": {
                            "apiKey": format!("sk-{CANARY_ENV}")
                        }
                    }
                },
                "mcp": {
                    "servers": {
                        "demo": {
                            "type": "local",
                            "command": ["demo-server"]
                        }
                    }
                }
            }),
        ),
    ];

    for (agent, rel_path, config) in cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = project.path().join(rel_path);
        let raw = serde_json::to_string_pretty(&config).unwrap();
        std::fs::write(&target, &raw).unwrap();

        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };

        let err = plan_edit(agent, &request, EditMode::ReplaceServers)
            .expect_err("non-scrubbable nested secret field must be refused");
        assert!(
            err.contains("non-scrubbable")
                || err.contains("secret")
                || err.contains("unsafe backup"),
            "{agent}: unexpected error: {err}"
        );
        assert_no_canary(&err, &format!("{agent} non-scrubbable error"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), raw);
        assert!(!sidecar_path(&state).exists());
    }

    // Commented-out secrets in JSONC (base64 ==, Bearer, trailing text, multi-line arrays,
    // nested objects, and single-quoted strings containing `"`) must NEVER reach the scrubbed
    // backup or sidecar, while harmless prose comments connect cleanly without false positives.
    let commented_cases = [
        format!(
            "{{\n  // \"API_KEY\": \"{CANARY_ENV}==\"\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  // Authorization: Bearer {CANARY_ENV}\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  // \"API_KEY\": \"{CANARY_ENV}\" (old key)\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  // \"old\": {{\"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  // \"command\": [\n  //   \"--token\",\n  //   \"{CANARY_ARG}\"\n  // ]\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  \"note\": 'a\"b',\n  // \"API_KEY\": \"{CANARY_ENV}\"\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
        format!(
            "{{\n  \"x\": {{\"apiKey\": \"{CANARY_ENV}\"}},\n  \"x\": {{}},\n  \"mcp\": {{\"servers\": {{\"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"]}}}}}}\n}}\n"
        ),
    ];
    for raw in commented_cases {
        let project = TempDir::new().unwrap();
        let state = state_dir(&project);
        std::fs::create_dir_all(&state).unwrap();
        let target = project.path().join(".opencode").join("opencode.jsonc");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, &raw).unwrap();
        let db = state.join("kalari.db");
        let exe = exe();
        let store = InMemorySecretStore::default();
        let request = ConnectRequest {
            project_root: project.path(),
            state_dir: &state,
            db_path: &db,
            exe: &exe,
            store: &store,
            assume_yes: true,
        };
        let plan = plan_edit("opencode", &request, EditMode::ReplaceServers)
            .expect("commented JSONC should plan with comments stripped from backup");
        let mut preview_buf = Vec::new();
        preview_plan(&plan, &mut preview_buf).unwrap();
        let preview_text = String::from_utf8(preview_buf).unwrap();
        if raw.contains("//") {
            assert!(
                preview_text.contains("omitted from the scrubbed backup"),
                "preview should note omitted backup comments: {preview_text}"
            );
        }
        assert_no_canary(&preview_text, "commented JSONC preview");
        apply_plan(&plan, &request, &mut Vec::new()).unwrap();
        let backup_path = plan.backup_path.as_ref().unwrap();
        let backup_text = std::fs::read_to_string(backup_path).unwrap();
        assert_no_canary(&backup_text, "commented JSONC backup");
        let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
        assert_no_canary(&sidecar_text, "commented JSONC sidecar");
    }

    // Harmless prose comments (like `// auth: gateway` or `// the --token flag is set elsewhere`)
    // must connect cleanly without false positives.
    let prose_project = TempDir::new().unwrap();
    let prose_state = state_dir(&prose_project);
    std::fs::create_dir_all(&prose_state).unwrap();
    let prose_target = prose_project
        .path()
        .join(".opencode")
        .join("opencode.jsonc");
    std::fs::create_dir_all(prose_target.parent().unwrap()).unwrap();
    std::fs::write(
        &prose_target,
        "{\n  // auth: gateway\n  // the --token flag is set elsewhere\n  \"mcp\": {\"servers\": {\"demo\": {\"type\": \"local\", \"command\": [\"demo-server\"]}}}\n}\n",
    )
    .unwrap();
    let prose_db = prose_state.join("kalari.db");
    let prose_exe = exe();
    let prose_store = InMemorySecretStore::default();
    let prose_request = ConnectRequest {
        project_root: prose_project.path(),
        state_dir: &prose_state,
        db_path: &prose_db,
        exe: &prose_exe,
        store: &prose_store,
        assume_yes: true,
    };
    plan_edit("opencode", &prose_request, EditMode::ReplaceServers)
        .expect("harmless prose comment must not be rejected as a secret");

    // Empty and keychain-reference flag assignments must remain accepted.
    let safe_project = TempDir::new().unwrap();
    let safe_state = state_dir(&safe_project);
    std::fs::create_dir_all(&safe_state).unwrap();
    let safe_target = safe_project.path().join(".mcp.json");
    std::fs::write(
        &safe_target,
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "demo": {
                    "type": "stdio",
                    "command": "demo-server",
                    "args": ["--password=", "--password=keychain:demo/P"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let safe_db = safe_state.join("kalari.db");
    let safe_request = ConnectRequest {
        project_root: safe_project.path(),
        state_dir: &safe_state,
        db_path: &safe_db,
        exe: &prose_exe,
        store: &prose_store,
        assume_yes: true,
    };
    plan_edit("claude-code", &safe_request, EditMode::ReplaceServers)
        .expect("empty and keychain flag assignments must be accepted");
}

#[test]
fn apply_plan_compensates_failed_sidecar_write_without_exposing_credentials() {
    for fixture in ADAPTER_FIXTURES {
        for mode in [EditMode::ReplaceServers, EditMode::Additive] {
            let project = TempDir::new().unwrap();
            let state = state_dir(&project);
            std::fs::create_dir_all(&state).unwrap();
            fixture.write_populated(&project);
            let target = fixture.target_path(&project);
            let original = std::fs::read_to_string(&target).unwrap();
            let db = state.join("kalari.db");
            let exe = exe();
            let store = InMemorySecretStore::default();
            let request = ConnectRequest {
                project_root: project.path(),
                state_dir: &state,
                db_path: &db,
                exe: &exe,
                store: &store,
                assume_yes: true,
            };

            let plan = plan_edit(fixture.name(), &request, mode).unwrap();
            let mut output = Vec::new();
            let err =
                apply_plan_with_fault(&plan, &request, Some(ApplyFault::SidecarWrite), &mut output)
                    .expect_err("simulated sidecar write failure must return an error");
            let out_text = String::from_utf8(output).unwrap();

            assert!(
                err.contains("sidecar"),
                "{} {mode:?}: unexpected error: {err}",
                fixture.name()
            );
            assert_no_canary(
                &err,
                &format!("{} {mode:?} sidecar failure error", fixture.name()),
            );
            assert_no_canary(
                &out_text,
                &format!("{} {mode:?} sidecar failure output", fixture.name()),
            );

            // Target was compensated back to exact pre-edit contents (previous owned fields restored).
            assert_eq!(
                std::fs::read_to_string(&target).unwrap(),
                original,
                "{} {mode:?}: target not restored after sidecar write failure",
                fixture.name()
            );
            assert!(!sidecar_path(&state).exists());
            assert!(!pending_sidecar_path(&state).exists());
            let backups = state.join("backups");
            assert!(
                !backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none(),
                "{} {mode:?}: backup not cleaned up on compensation",
                fixture.name()
            );
            fixture.assert_store_untouched(&store);
        }
    }
}

#[test]
fn incomplete_sidecar_commit_is_detected_on_restart_as_conflict_before_rewriting() {
    for fixture in ADAPTER_FIXTURES {
        for mode in [EditMode::ReplaceServers, EditMode::Additive] {
            let project = TempDir::new().unwrap();
            let state = state_dir(&project);
            std::fs::create_dir_all(&state).unwrap();
            fixture.write_populated(&project);
            let target = fixture.target_path(&project);
            let db = state.join("kalari.db");
            let exe = exe();
            let store = InMemorySecretStore::default();
            let request = ConnectRequest {
                project_root: project.path(),
                state_dir: &state,
                db_path: &db,
                exe: &exe,
                store: &store,
                assume_yes: true,
            };

            let plan = plan_edit(fixture.name(), &request, mode).unwrap();
            let mut output = Vec::new();
            let crash_err = apply_plan_with_fault(
                &plan,
                &request,
                Some(ApplyFault::CrashAfterTargetWrite),
                &mut output,
            )
            .expect_err("simulated crash must return an error");
            assert_no_canary(&crash_err, "crash error");

            let pending_file = pending_sidecar_path(&state);
            assert!(
                pending_file.is_file(),
                "{} {mode:?}: pending sidecar commit marker must exist after crash",
                fixture.name()
            );
            let pending_text = std::fs::read_to_string(&pending_file).unwrap();
            assert_no_canary(&pending_text, "pending sidecar commit marker");

            if mode == EditMode::ReplaceServers {
                fixture.assert_store_seeded(&store);
                let backup = plan.backup_path.as_ref().unwrap();
                assert!(
                    backup.is_file(),
                    "{}: scrubbed backup must survive crash",
                    fixture.name()
                );
            }

            let target_after_crash = std::fs::read(&target).unwrap();

            // On restart, planning, applying, connecting, restoring, and inspect_routes must
            // detect the incomplete sidecar commit and report a conflict without rewriting.
            let plan_err = plan_edit(fixture.name(), &request, mode)
                .expect_err("plan_edit must report conflict on incomplete sidecar commit");
            assert!(
                plan_err.contains("conflict")
                    && plan_err.contains("incomplete sidecar commit")
                    && plan_err.contains("target matches post-edit revision"),
                "{} {mode:?}: {plan_err}",
                fixture.name()
            );
            if mode == EditMode::ReplaceServers {
                assert!(
                    plan_err.contains("backup path"),
                    "{}: conflict must name backup path: {plan_err}",
                    fixture.name()
                );
            }

            let mut out2 = Vec::new();
            let apply_err = apply_plan(&plan, &request, &mut out2)
                .expect_err("apply_plan must report conflict on incomplete sidecar commit");
            assert!(
                apply_err.contains("conflict") && apply_err.contains("incomplete sidecar commit"),
                "{} {mode:?}: {apply_err}",
                fixture.name()
            );

            let (connect_res, _) =
                run_connect_with_store(&project, &state, fixture.name(), true, "", &store);
            let connect_err =
                connect_res.expect_err("connect must report conflict on incomplete sidecar commit");
            assert!(
                connect_err.contains("conflict")
                    && connect_err.contains("incomplete sidecar commit"),
                "{} {mode:?}: {connect_err}",
                fixture.name()
            );

            let (restore_res, _) =
                run_disconnect_with(&project, &state, fixture.name(), &store, "n\n");
            let restore_err =
                restore_res.expect_err("restore must report conflict on incomplete sidecar commit");
            assert!(
                restore_err.contains("conflict")
                    && restore_err.contains("incomplete sidecar commit"),
                "{} {mode:?}: {restore_err}",
                fixture.name()
            );

            let routes_ctx = BypassContext {
                project_root: project.path(),
                state_dir: &state,
                home: None,
                opencode_config_dir: None,
                muse_config_dir: None,
                db_path: Some(&db),
                exe: Some(&exe),
            };
            let routes_err = inspect_routes(&routes_ctx, &db)
                .expect_err("inspect_routes must report conflict on incomplete sidecar commit");
            assert!(
                routes_err.contains("conflict") && routes_err.contains("incomplete sidecar commit"),
                "{} {mode:?}: {routes_err}",
                fixture.name()
            );

            assert_eq!(
                std::fs::read(&target).unwrap(),
                target_after_crash,
                "{} {mode:?}: target was rewritten despite incomplete sidecar commit",
                fixture.name()
            );

            // In ReplaceServers mode, even if the user deletes the pending marker without
            // clearing the orphaned backup, a subsequent connect must refuse to overwrite it.
            if mode == EditMode::ReplaceServers {
                std::fs::remove_file(&pending_file).unwrap();
                let backup = plan.backup_path.as_ref().unwrap();
                let backup_before = std::fs::read(backup).unwrap();
                let (reconn_res, _) =
                    run_connect_with_store(&project, &state, fixture.name(), true, "", &store);
                let reconn_err = reconn_res
                    .expect_err("reconnecting over an existing unowned backup must be refused");
                assert!(
                    reconn_err.contains("unowned backup"),
                    "{}: {reconn_err}",
                    fixture.name()
                );
                assert_eq!(std::fs::read(backup).unwrap(), backup_before);
            }
        }
    }
}

#[test]
fn restore_compensates_failed_sidecar_write_and_detects_crash_marker() {
    for fixture in ADAPTER_FIXTURES {
        let project = TempDir::new().unwrap();
        let (state, store) = connect_populated_fixture(fixture, &project);
        let target = fixture.target_path(&project);
        let connected_before = std::fs::read(&target).unwrap();
        let sidecar_before = std::fs::read(sidecar_path(&state)).unwrap();

        let request = RestoreRequest {
            project_root: project.path(),
            state_dir: &state,
            store: &store,
        };
        let mut out = Vec::new();
        let err = disconnect_restore_with_fault(
            fixture.name(),
            &request,
            Some(ApplyFault::SidecarWrite),
            &mut Cursor::new("n\n"),
            &mut out,
        )
        .expect_err("simulated restore sidecar failure must return an error");
        assert!(err.contains("sidecar"), "{}: {err}", fixture.name());
        assert_no_canary(&err, "restore sidecar failure error");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            connected_before,
            "{}: target not compensated on restore sidecar failure",
            fixture.name()
        );
        assert_eq!(
            std::fs::read(sidecar_path(&state)).unwrap(),
            sidecar_before,
            "{}: sidecar changed despite write failure",
            fixture.name()
        );
        assert!(!pending_sidecar_path(&state).exists());

        // Crash after target write during restore leaves pending marker and blocks retries.
        let mut out2 = Vec::new();
        let crash_err = disconnect_restore_with_fault(
            fixture.name(),
            &request,
            Some(ApplyFault::CrashAfterTargetWrite),
            &mut Cursor::new("n\n"),
            &mut out2,
        )
        .expect_err("simulated restore crash must return an error");
        assert_no_canary(&crash_err, "restore crash error");
        assert!(pending_sidecar_path(&state).is_file());
        let retry_err = disconnect_restore_with_fault(
            fixture.name(),
            &request,
            None,
            &mut Cursor::new("n\n"),
            &mut Vec::new(),
        )
        .expect_err("retry after restore crash must report conflict");
        assert!(
            retry_err.contains("conflict") && retry_err.contains("incomplete sidecar commit"),
            "{}: {retry_err}",
            fixture.name()
        );
    }
}

#[test]
fn failed_target_write_cleans_up_marker_and_backup_so_retry_succeeds() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    AdapterFixture::ClaudeCode.write_populated(&project);
    let target = AdapterFixture::ClaudeCode.target_path(&project);
    let original = std::fs::read_to_string(&target).unwrap();
    let db = state.join("kalari.db");
    let exe = exe();
    let store = InMemorySecretStore::default();
    let request = ConnectRequest {
        project_root: project.path(),
        state_dir: &state,
        db_path: &db,
        exe: &exe,
        store: &store,
        assume_yes: true,
    };
    let plan = plan_edit("claude-code", &request, EditMode::ReplaceServers).unwrap();

    // Block target replacement while keeping the file readable (Windows: share_mode(1)
    // disallows rename/delete; Unix: read-only parent directory disallows temp file/rename).
    #[cfg(windows)]
    let _guard = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ only
            .open(&target)
            .unwrap()
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    }

    let err =
        apply_plan(&plan, &request, &mut Vec::new()).expect_err("blocked target write must fail");
    assert_no_canary(&err, "blocked target write error");

    // Release the lock/permission block.
    #[cfg(windows)]
    drop(_guard);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(project.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Target is untouched, and marker + backup + keychain entries were cleaned up cleanly.
    assert_eq!(std::fs::read_to_string(&target).unwrap(), original);
    assert!(!pending_sidecar_path(&state).exists());
    let backups = state.join("backups");
    assert!(!backups.exists() || std::fs::read_dir(&backups).unwrap().next().is_none());
    AdapterFixture::ClaudeCode.assert_store_untouched(&store);

    // Retrying now succeeds without any manual cleanup.
    apply_plan(&plan, &request, &mut Vec::new())
        .expect("retry after transient target write failure must succeed");
}

#[test]
fn untouched_replace_servers_restore_preserves_jsonc_comments_key_order_and_unrelated_bytes() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let target = project.path().join(".opencode").join("opencode.jsonc");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let raw = format!(
        "\u{feff}{{\n  // keep header comment\n  \"zebra\": true,\n  \"alpha\": {{\"keep\": [3, 2, 1]}},\n  \"mcp\": {{\n    /* keep servers comment */\n    \"servers\": {{\n      \"demo\": {{\"type\": \"local\", \"command\": [\"demo-server\"], \"environment\": {{\"API_KEY\": \"{CANARY_ENV}\"}}}}\n    }}\n  }}\n}}\n"
    );
    std::fs::write(&target, &raw).unwrap();

    let store = InMemorySecretStore::default();
    let (conn_res, conn_out) =
        run_connect_with_store(&project, &state, "opencode", true, "", &store);
    conn_res.unwrap_or_else(|err| panic!("connect failed: {err}\n{conn_out}"));
    assert_no_canary(&conn_out, "replace-servers connect output");

    // Restore immediately without any hand edits.
    let (rest_res, rest_out) = run_disconnect_with(&project, &state, "opencode", &store, "n\n");
    rest_res.unwrap_or_else(|err| panic!("restore failed: {err}\n{rest_out}"));
    assert_no_canary(&rest_out, "replace-servers restore output");

    let restored = std::fs::read_to_string(&target).unwrap();
    assert!(restored.starts_with('\u{feff}'), "restore dropped BOM");
    assert!(restored.contains("// keep header comment"), "{restored}");
    assert!(
        restored.contains("/* keep servers comment */"),
        "{restored}"
    );
    assert!(restored.contains("\"zebra\": true"), "{restored}");
    assert!(
        restored.contains("\"alpha\": {\"keep\": [3, 2, 1]}"),
        "{restored}"
    );
    assert!(
        restored.find("\"zebra\"").unwrap() < restored.find("\"alpha\"").unwrap(),
        "restore reordered unrelated keys: {restored}"
    );
    assert!(restored.contains("\"demo\""), "{restored}");
    assert!(!restored.contains("\"kalari\""), "{restored}");
    assert_no_canary(&restored, "untouched restore without refill");
}
