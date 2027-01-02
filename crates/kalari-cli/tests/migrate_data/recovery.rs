//! Interrupted migration journaling, fault-injected resume, and rollback tests.

use super::*;
use kalari_cli::adapters::{BypassContext, inspect_routes};
use kalari_cli::migration::prepare_rebind;
use kalari_cli::recovery::{
    FaultPoint, MigrationJournal, MigrationPhase, execute_switch, load_journal, prepare_journal,
    resume_migration, rollback_migration,
};
use kalari_storage::MIGRATION_JOURNAL_FILE;

/// Prepare a full synthetic migration fixture up through staging + journaling,
/// injecting a canary secret into the agent config to prove the journal never
/// stores original settings or credentials.
fn prepare_fixture(profile: &Profile, operation_id: &str) -> (MigrationPlan, MigrationJournal) {
    let claude = profile.claude_config();
    let text = std::fs::read_to_string(&claude).unwrap();
    let with_secret = text.replacen('{', &format!("{{\"apiKey\":\"{CANARY}\","), 1);
    std::fs::write(&claude, with_secret).unwrap();

    let mut plan = planned_companions(profile);
    let source_root = plan.source.parent().unwrap().to_path_buf();
    let context = BypassContext {
        project_root: &source_root,
        state_dir: &source_root,
        home: None,
        opencode_config_dir: None,
        muse_config_dir: None,
        db_path: None,
        exe: None,
    };
    plan.targets = inspect_routes(&context, &plan.source).unwrap().targets;

    let lease = lock_both(profile);
    let staged_db = stage_catalog(
        &lease,
        &profile.legacy_db(),
        &profile.new_db(),
        operation_id,
    )
    .unwrap();
    let staged_root = staged_db.parent().unwrap().to_path_buf();
    stage_companions(&lease, &plan, &staged_root).unwrap();
    let rebind = prepare_rebind(&lease, &plan).unwrap();
    let journal = prepare_journal(&lease, &plan, &rebind, &staged_root, operation_id).unwrap();

    // Journal and source marker must never contain original settings or secrets.
    let dest_raw =
        std::fs::read_to_string(profile.new_root().join(MIGRATION_JOURNAL_FILE)).unwrap();
    let src_raw = std::fs::read_to_string(source_root.join(MIGRATION_JOURNAL_FILE)).unwrap();
    assert!(
        !dest_raw.contains(CANARY),
        "secret leaked into destination journal"
    );
    assert!(
        !src_raw.contains(CANARY),
        "secret leaked into source marker"
    );
    assert!(
        !dest_raw.contains("apiKey"),
        "unrelated setting leaked into journal"
    );

    (plan, journal)
}

#[test]
fn resuming_twice_from_every_injected_interruption_point_produces_identical_verified_state() {
    // Baseline: uninterrupted switch produces the reference final state.
    let baseline = Profile::with_legacy();
    let (_plan, mut base_journal) = prepare_fixture(&baseline, "op-base");
    let file_count = base_journal.files.len();
    let target_count = base_journal.targets.len();
    assert!(file_count >= 3, "expected db, config, sidecar/skills");
    assert_eq!(target_count, 2, "expected claude-code and opencode targets");

    {
        let lease = lock_both(&baseline);
        let outcome = execute_switch(&lease, &mut base_journal, None).unwrap();
        assert_eq!(outcome.phase, MigrationPhase::Completed);
        assert!(!outcome.already_completed);
    }

    let expected_new_root = tree(&baseline.new_root());
    let expected_claude = std::fs::read(baseline.claude_config()).unwrap();
    let expected_opencode = std::fs::read(baseline.opencode_config()).unwrap();
    // Destination database opens cleanly after completion; legacy source is blocked as retired.
    drop(Database::open(baseline.new_db()).unwrap());
    assert!(Database::open(baseline.legacy_db()).is_err());

    // Build every fault injection point across files, targets, and verification.
    let mut faults = vec![FaultPoint::AfterPrepare];
    for i in 0..file_count {
        faults.push(FaultPoint::BeforeFile(i));
        faults.push(FaultPoint::AfterFile(i));
    }
    for i in 0..target_count {
        faults.push(FaultPoint::BeforeTarget(i));
        faults.push(FaultPoint::AfterTarget(i));
    }
    faults.push(FaultPoint::BeforeVerify);
    faults.push(FaultPoint::AfterVerifyBeforeComplete);

    for fault in faults {
        let profile = Profile::with_legacy();
        let (_plan, mut journal) = prepare_fixture(&profile, "op-base");
        {
            let lease = lock_both(&profile);
            let err = execute_switch(&lease, &mut journal, Some(&fault))
                .expect_err(&format!("expected injected fault at {fault:?}"));
            assert!(err.contains("injected fault"), "{fault:?}: {err}");
        }
        // After simulated crash (lease dropped), ordinary opens on BOTH roots are blocked.
        assert!(
            Database::open(profile.legacy_db()).is_err(),
            "legacy open must be blocked at {fault:?}"
        );
        assert!(
            Database::open(profile.new_db()).is_err(),
            "destination open must be blocked at {fault:?}"
        );

        // First resume finishes the migration.
        let first = resume_migration(&profile.new_root(), None)
            .unwrap_or_else(|err| panic!("first resume failed at {fault:?}: {err}"));
        assert_eq!(first.phase, MigrationPhase::Completed, "{fault:?}");
        assert!(!first.already_completed, "{fault:?}");
        let state_after_first = (
            tree(&profile.new_root()),
            std::fs::read(profile.claude_config()).unwrap(),
            std::fs::read(profile.opencode_config()).unwrap(),
        );

        // Second resume is idempotent and yields the exact same verified state.
        let second = resume_migration(&profile.new_root(), None)
            .unwrap_or_else(|err| panic!("second resume failed at {fault:?}: {err}"));
        assert_eq!(second.phase, MigrationPhase::Completed, "{fault:?}");
        assert!(second.already_completed, "{fault:?}");
        let state_after_second = (
            tree(&profile.new_root()),
            std::fs::read(profile.claude_config()).unwrap(),
            std::fs::read(profile.opencode_config()).unwrap(),
        );

        assert_eq!(
            state_after_first, state_after_second,
            "second resume mutated state at {fault:?}"
        );
        // Compare verified destination database catalog & agent configs against baseline.
        assert_eq!(
            inspect_catalog(&profile.new_db()).unwrap(),
            inspect_catalog(&baseline.new_db()).unwrap(),
            "catalog mismatch at {fault:?}"
        );
        let normalize = |bytes: &[u8], root: &Path| {
            let escaped = json!(root).to_string();
            let escaped = escaped.trim_matches('"');
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .replace(escaped, "<ROOT>")
                .replace(&root.to_string_lossy().into_owned(), "<ROOT>")
        };
        assert_eq!(
            normalize(&state_after_second.1, &profile.root),
            normalize(&expected_claude, &baseline.root),
            "claude config mismatch at {fault:?}"
        );
        assert_eq!(
            normalize(&state_after_second.2, &profile.root),
            normalize(&expected_opencode, &baseline.root),
            "opencode config mismatch at {fault:?}"
        );
        // Same set of relative files in destination root (staging cleaned up).
        let rel = |root: &Path, map: &BTreeMap<PathBuf, Option<Vec<u8>>>| -> Vec<String> {
            map.keys()
                .map(|p| {
                    let s = p
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    if s.starts_with("backups/claude-code-") && s.ends_with(".json") {
                        "backups/claude-code-<HASH>.json".to_string()
                    } else {
                        s
                    }
                })
                .collect()
        };
        assert_eq!(
            rel(&profile.new_root(), &state_after_second.0),
            rel(&baseline.new_root(), &expected_new_root),
            "destination file layout mismatch at {fault:?}"
        );
        // Destination opens cleanly after completion; legacy source stays retired.
        drop(Database::open(profile.new_db()).unwrap());
        assert!(Database::open(profile.legacy_db()).is_err());
    }
}

#[test]
fn journal_load_rejects_missing_corrupt_and_path_escaping_records() {
    let profile = Profile::with_legacy();
    let (_plan, _journal) = prepare_fixture(&profile, "op-bad");
    let journal_path = profile.new_root().join(MIGRATION_JOURNAL_FILE);
    let valid = std::fs::read(&journal_path).unwrap();

    // Non-skills/<digest> SkillPackage relative_path is rejected.
    edit_json(&journal_path, |doc| {
        if let Some(files) = doc["files"].as_array_mut() {
            for file in files {
                if file["kind"] == "skill_package" {
                    file["relative_path"] = json!("skills");
                }
            }
        }
    });
    assert!(
        load_journal(&profile.new_root())
            .unwrap_err()
            .contains("skill package path")
    );

    // Path escape in file relative_path (restoring valid journal first).
    std::fs::write(&journal_path, &valid).unwrap();
    edit_json(&journal_path, |doc| {
        doc["files"][0]["relative_path"] = json!("../escape.db");
    });
    assert!(
        load_journal(&profile.new_root())
            .unwrap_err()
            .contains("escapes")
    );

    // Unsupported target filename is rejected.
    std::fs::write(&journal_path, &valid).unwrap();
    edit_json(&journal_path, |doc| {
        doc["targets"][0]["path"] = json!(profile.root.join("project").join("arbitrary.json"));
    });
    assert!(
        load_journal(&profile.new_root())
            .unwrap_err()
            .contains("unsupported target")
    );

    // Corrupt JSON.
    std::fs::write(&journal_path, "{broken").unwrap();
    assert!(load_journal(&profile.new_root()).is_err());

    // Missing journal.
    std::fs::remove_file(&journal_path).unwrap();
    assert!(load_journal(&profile.new_root()).is_err());
}

#[test]
fn rolling_back_a_partially_applied_operation_reopens_the_legacy_installation() {
    for fault in [
        FaultPoint::AfterPrepare,
        FaultPoint::AfterFile(0),
        FaultPoint::BeforeTarget(0),
        FaultPoint::AfterTarget(0),
        FaultPoint::AfterTarget(1),
        FaultPoint::BeforeVerify,
        FaultPoint::AfterVerifyBeforeComplete,
    ] {
        let profile = Profile::with_legacy();
        let (_plan, mut journal) = prepare_fixture(&profile, "op-rb");
        let original_claude = std::fs::read(profile.claude_config()).unwrap();
        let original_opencode = std::fs::read(profile.opencode_config()).unwrap();
        let original_catalog = inspect_catalog(&profile.legacy_db()).unwrap();

        {
            let lease = lock_both(&profile);
            let err = execute_switch(&lease, &mut journal, Some(&fault)).unwrap_err();
            assert!(err.contains("injected fault"), "{fault:?}: {err}");
        }
        assert!(Database::open(profile.legacy_db()).is_err(), "{fault:?}");

        let outcome = rollback_migration(&profile.new_root())
            .unwrap_or_else(|err| panic!("rollback failed at {fault:?}: {err}"));
        assert_eq!(outcome.phase, MigrationPhase::RollingBack, "{fault:?}");

        // Agent configs are restored byte-for-byte to their pre-migration state.
        assert_eq!(
            std::fs::read(profile.claude_config()).unwrap(),
            original_claude,
            "claude config not reverted at {fault:?}"
        );
        assert_eq!(
            std::fs::read(profile.opencode_config()).unwrap(),
            original_opencode,
            "opencode config not reverted at {fault:?}"
        );

        // Destination files, staging dir, and both markers are cleaned up.
        assert!(!profile.new_db().exists(), "{fault:?}");
        assert!(
            !profile.new_root().join(MIGRATION_JOURNAL_FILE).exists(),
            "{fault:?}"
        );
        assert!(
            !profile
                .legacy_db()
                .with_file_name(MIGRATION_JOURNAL_FILE)
                .exists(),
            "{fault:?}"
        );
        assert!(!journal.staged_root.exists(), "{fault:?}");

        // Legacy installation can be reopened cleanly with intact data.
        drop(Database::open(profile.legacy_db()).unwrap());
        assert_eq!(
            inspect_catalog(&profile.legacy_db()).unwrap(),
            original_catalog,
            "{fault:?}"
        );
    }
}

#[test]
fn rolling_back_preserves_a_concurrently_edited_target_and_reports_a_conflict() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-conflict");
    let original_opencode = std::fs::read(profile.opencode_config()).unwrap();

    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::BeforeVerify)).unwrap_err();
    }

    // Concurrently edit Claude's config after it was switched.
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["user_added"] = json!({ "command": "custom-tool" });
    });
    let concurrent_claude = std::fs::read(profile.claude_config()).unwrap();

    let err = rollback_migration(&profile.new_root()).unwrap_err();
    assert!(err.contains("conflict"), "{err}");
    assert!(
        err.contains(&profile.claude_config().display().to_string()),
        "{err}"
    );
    assert!(!err.contains(CANARY), "secret leaked into conflict error");

    // The concurrently edited target MUST be preserved byte-for-byte.
    assert_eq!(
        std::fs::read(profile.claude_config()).unwrap(),
        concurrent_claude
    );
    // The unedited target was safely compensated back to its original state.
    assert_eq!(
        std::fs::read(profile.opencode_config()).unwrap(),
        original_opencode
    );
    // Because a conflict remains, the operation stays blocked (uncertain state).
    assert!(Database::open(profile.legacy_db()).is_err());
    assert!(Database::open(profile.new_db()).is_err());
    // Resuming while rolling back is also refused.
    assert!(resume_migration(&profile.new_root(), None).is_err());
}

#[test]
fn rollback_is_refused_after_verified_completion() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-done");
    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, None).unwrap();
    }
    let err = rollback_migration(&profile.new_root()).unwrap_err();
    assert!(err.contains("completed"), "{err}");
    drop(Database::open(profile.new_db()).unwrap());
}

#[test]
fn cli_blocks_ordinary_commands_when_interrupted_and_recovers_with_rollback() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-cli-rb");
    let original_claude = std::fs::read(profile.claude_config()).unwrap();

    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::BeforeTarget(1))).unwrap_err();
    }

    let legacy_db = profile.legacy_db().to_string_lossy().into_owned();
    let new_db = profile.new_db().to_string_lossy().into_owned();

    // Ordinary commands are blocked before dispatch on both roots after crash (no lease held).
    for args in [
        vec!["history", "--db", &legacy_db],
        vec!["review", "--db", &legacy_db],
        vec!["doctor", "--db", &legacy_db],
        vec!["serve", "--db", &legacy_db],
        vec!["history", "--db", &new_db],
    ] {
        let output = profile.kalari(&args);
        assert!(!output.status.success(), "{args:?} should be blocked");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("op-cli-rb"), "{args:?}: {stderr}");
    }

    // Rollback through the real CLI compensates edits and reopens legacy.
    let rb = profile.kalari(&["migrate-data", "--rollback"]);
    assert!(
        rb.status.success(),
        "rollback failed: {}",
        String::from_utf8_lossy(&rb.stderr)
    );
    assert_eq!(
        std::fs::read(profile.claude_config()).unwrap(),
        original_claude
    );

    // Legacy installation can now be opened by ordinary commands again.
    let hist = profile.kalari(&["history", "--db", &legacy_db]);
    assert!(
        hist.status.success(),
        "history should succeed after rollback: {}",
        String::from_utf8_lossy(&hist.stderr)
    );
}

#[test]
fn cli_migrate_data_resume_completes_interrupted_migration_idempotently() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-cli-res");

    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::AfterFile(1))).unwrap_err();
    }

    // First CLI resume completes the migration.
    let first = profile.kalari(&["migrate-data", "--resume"]);
    assert!(
        first.status.success(),
        "first resume failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    // Second CLI resume is idempotent.
    let second = profile.kalari(&["migrate-data", "--resume"]);
    assert!(
        second.status.success(),
        "second resume failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // Destination opens cleanly via CLI (both with --db and default selection); retired legacy is refused.
    let new_db = profile.new_db().to_string_lossy().into_owned();
    let legacy_db = profile.legacy_db().to_string_lossy().into_owned();
    let hist_default = profile.kalari(&["history"]);
    assert!(
        hist_default.status.success(),
        "default history without --db failed after resume: {}",
        String::from_utf8_lossy(&hist_default.stderr)
    );
    let hist_new = profile.kalari(&["history", "--db", &new_db]);
    assert!(
        hist_new.status.success(),
        "history on migrated db failed: {}",
        String::from_utf8_lossy(&hist_new.stderr)
    );
    let hist_legacy = profile.kalari(&["history", "--db", &legacy_db]);
    assert!(
        !hist_legacy.status.success(),
        "stale history on retired legacy db should be refused"
    );
}

#[test]
fn resume_preserves_concurrently_edited_target_and_omitted_db_reports_interruption() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-res-conf");
    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::BeforeTarget(0))).unwrap_err();
    }

    // Even without --db (both kalari.db files now exist on disk), ordinary CLI
    // commands report the interrupted migration rather than generic ambiguity.
    let omitted = profile.kalari(&["history"]);
    assert!(!omitted.status.success());
    let stderr = String::from_utf8_lossy(&omitted.stderr);
    assert!(stderr.contains("op-res-conf"), "{stderr}");

    // Concurrently edit Claude's config before resume.
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["concurrent"] = json!({ "command": "keep-me" });
    });
    let concurrent = std::fs::read(profile.claude_config()).unwrap();

    let err = resume_migration(&profile.new_root(), None).unwrap_err();
    assert!(err.contains("conflict"), "{err}");
    assert_eq!(std::fs::read(profile.claude_config()).unwrap(), concurrent);
}

#[test]
fn rollback_resumes_cleanly_from_rolling_back_phase() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-rb-resume");
    let original_claude = std::fs::read(profile.claude_config()).unwrap();
    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::AfterTarget(1))).unwrap_err();
    }
    // Simulate a crash mid-rollback by marking the journal as rolling_back.
    edit_json(&profile.new_root().join(MIGRATION_JOURNAL_FILE), |doc| {
        doc["phase"] = json!("rolling_back");
    });

    let outcome = rollback_migration(&profile.new_root()).unwrap();
    assert_eq!(outcome.phase, MigrationPhase::RollingBack);
    assert_eq!(
        std::fs::read(profile.claude_config()).unwrap(),
        original_claude
    );
    drop(Database::open(profile.legacy_db()).unwrap());
}

#[test]
fn failed_verification_blocks_ordinary_opens_until_safe_recovery() {
    let profile = Profile::with_legacy();
    let (_plan, mut journal) = prepare_fixture(&profile, "op-verify-fail");

    // Replace destination config.toml with invalid TOML and pause at
    // BeforeVerify, then resume to exercise verify_switched_state.
    {
        let lease = lock_both(&profile);
        execute_switch(&lease, &mut journal, Some(&FaultPoint::BeforeVerify)).unwrap_err();
    }

    let config_path = profile.new_root().join("config.toml");
    let valid_config = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, "invalid = [toml\n").unwrap();

    // Update the journal's expected revision for config.toml so the failure
    // specifically exercises config validation during verification rather than
    // the file SHA check.
    let bad_rev = sha256_hex(b"invalid = [toml\n");
    edit_json(&profile.new_root().join(MIGRATION_JOURNAL_FILE), |doc| {
        for file in doc["files"].as_array_mut().unwrap() {
            if file["relative_path"] == "config.toml" {
                file["expected_revision"] = json!(bad_rev);
            }
        }
    });

    let err = resume_migration(&profile.new_root(), None).unwrap_err();
    assert!(
        err.contains("verification failed") && err.contains("config.toml"),
        "{err}"
    );
    let journal_after = load_journal(&profile.new_root()).unwrap();
    assert_eq!(journal_after.phase, MigrationPhase::Verifying);

    // Ordinary opens remain blocked on both roots until safe recovery.
    assert!(Database::open(profile.legacy_db()).is_err());
    assert!(Database::open(profile.new_db()).is_err());

    // Restore valid config and its matching journal revision, then resume.
    std::fs::write(&config_path, &valid_config).unwrap();
    let good_rev = sha256_hex(&valid_config);
    edit_json(&profile.new_root().join(MIGRATION_JOURNAL_FILE), |doc| {
        for file in doc["files"].as_array_mut().unwrap() {
            if file["relative_path"] == "config.toml" {
                file["expected_revision"] = json!(good_rev);
            }
        }
    });
    let outcome = resume_migration(&profile.new_root(), None).unwrap();
    assert_eq!(outcome.phase, MigrationPhase::Completed);
    drop(Database::open(profile.new_db()).unwrap());
    assert!(Database::open(profile.legacy_db()).is_err());

    // A completed destination paired with a non-completed source marker must
    // not be reported as already migrated by `kalari migrate-data --yes`.
    edit_json(
        &profile.legacy_db().with_file_name(MIGRATION_JOURNAL_FILE),
        |doc| {
            doc["phase"] = json!("verifying");
        },
    );
    let repeat = profile.kalari(&["migrate-data", "--yes"]);
    assert!(!repeat.status.success(), "{repeat:?}");
    let stderr = String::from_utf8_lossy(&repeat.stderr);
    assert!(stderr.contains("source marker"), "{stderr}");
}

/// Stage-2 CS1/SP1: a record owned by `muse-code` (connected first, so
/// Muse is the recorded agent) must survive journal preparation and the
/// switch; the recovery journal accepts `muse-code` + `mcpServers` +
/// `.mcp.json` like the other `.mcp.json` client.
#[test]
fn muse_owned_record_prepares_journal_and_switches() {
    let profile = Profile::with_legacy();
    // Rewrite the `.mcp.json` record as Muse-owned, as if Muse connected
    // first and Claude never attached.
    let sidecar_path = profile
        .legacy_db()
        .parent()
        .unwrap()
        .join("managed-configs.json");
    let mut sidecar: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&sidecar_path).unwrap()).unwrap();
    let record = sidecar["entries"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["agent"] == "claude-code")
        .expect("claude-owned .mcp.json record");
    record["agent"] = json!("muse-code");
    record["consumers"] = json!(["muse-code"]);
    // Backup file names embed the owner agent; rename along with the record.
    let old_backup = record["backup_path"].as_str().unwrap().to_string();
    let new_backup = old_backup.replace("claude-code-", "muse-code-");
    std::fs::rename(&old_backup, &new_backup).unwrap();
    record["backup_path"] = json!(new_backup);
    std::fs::write(
        &sidecar_path,
        serde_json::to_string_pretty(&sidecar).unwrap(),
    )
    .unwrap();

    let (_plan, mut journal) = prepare_fixture(&profile, "op-muse");
    assert!(
        journal
            .targets
            .iter()
            .flat_map(|target| &target.edits)
            .any(|edit| edit.agent == "muse-code"),
        "journal has no muse-code edit: {journal:?}"
    );
    // The journal also round-trips through strict load validation.
    let loaded = load_journal(&profile.new_root()).unwrap();
    assert_eq!(loaded.targets.len(), journal.targets.len());

    let lease = lock_both(&profile);
    let outcome = execute_switch(&lease, &mut journal, None).unwrap();
    assert_eq!(outcome.phase, MigrationPhase::Completed);
    let migrated = std::fs::read_to_string(profile.claude_config()).unwrap();
    let new_db = profile.new_db().to_string_lossy().into_owned();
    assert!(
        migrated.contains(&new_db.replace('\\', "\\\\")) || migrated.contains(&new_db),
        "migrated .mcp.json does not point at the new database: {migrated}"
    );
}
