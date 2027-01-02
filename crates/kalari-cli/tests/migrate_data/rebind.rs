//! Preparing the agent edits of a migration, which must be exact, reversible
//! and refused when anything drifted.

use super::*;
use kalari_cli::adapters::{BypassContext, Rebind, TargetPatch, inspect_routes};
use kalari_cli::migration::prepare_rebind;

/// The plan for a legacy profile, including its agent entries.
fn planned_routes(profile: &Profile) -> MigrationPlan {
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
    plan
}

/// Prepare the agent edits, which must not change anything on disk.
fn prepare(profile: &Profile, plan: &MigrationPlan) -> Result<Rebind, String> {
    let lease = lock_both(profile);
    let before = tree(&profile.root);
    let rebind = prepare_rebind(&lease, plan);
    assert_eq!(tree(&profile.root), before, "preparing changed the disk");
    rebind
}

fn patch_for<'a>(rebind: &'a Rebind, path: &Path) -> &'a TargetPatch {
    let found: Vec<_> = rebind.patches.iter().filter(|p| p.path == path).collect();
    assert_eq!(found.len(), 1, "expected one patch for {path:?}");
    found[0]
}

#[test]
fn only_the_database_argument_of_a_managed_entry_changes() {
    let profile = Profile::with_legacy();
    // Comments, a byte order mark and Windows line endings must all survive.
    let claude = profile.claude_config();
    let text = std::fs::read_to_string(&claude)
        .unwrap()
        .replace("\r\n", "\n");
    let text = text.replacen(
        '{',
        &format!("{{\n  // mine\n  \"token\": \"{CANARY}\","),
        1,
    );
    std::fs::write(&claude, format!("\u{feff}{}", text.replace('\n', "\r\n"))).unwrap();

    let rebind = prepare(&profile, &planned_routes(&profile)).unwrap();
    assert_eq!(rebind.patches.len(), 2);
    for path in [claude, profile.opencode_config()] {
        let before = std::fs::read_to_string(&path).unwrap();
        let old = json!(profile.legacy_db()).to_string();
        assert_eq!(before.matches(&old).count(), 1);
        let expected = before.replace(&old, &json!(profile.new_db()).to_string());

        let patch = patch_for(&rebind, &path);
        let after = patch.apply(&before).unwrap();
        assert_eq!(after, expected);
        assert_eq!(patch.before_revision, sha256_hex(before.as_bytes()));
        assert_eq!(patch.after_revision, sha256_hex(after.as_bytes()));
        assert_eq!(patch.revert(&after).unwrap(), before);
        // A file that anyone changed since is never edited, in either direction.
        assert!(patch.apply(&after).is_err());
        assert!(patch.apply(&format!("{before} ")).is_err());
        assert!(patch.revert(&format!("{after} ")).is_err());
        // What a journal would keep holds nothing else from the file.
        assert!(!format!("{patch:?}").contains(CANARY));
    }
}

/// Another spelling of the project folder that leads to the same files.
fn project_alias(profile: &Profile) -> PathBuf {
    #[cfg(windows)]
    let alias = profile.root.join("PROJECT");
    #[cfg(unix)]
    let alias = {
        let alias = profile.root.join("alias");
        std::os::unix::fs::symlink(profile.root.join("project"), &alias).unwrap();
        alias
    };
    alias
}

/// Record a second owner of the Claude Code entry through `project`.
fn add_owner(profile: &Profile, project: &Path) {
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            let entries = sidecar["entries"].as_array_mut().unwrap();
            let mut owner = entries[0].clone();
            assert_eq!(owner["agent"], "claude-code");
            owner["project_root"] = json!(project);
            owner["target_path"] = json!(project.join(".mcp.json"));
            owner["backup_path"] = Value::Null;
            entries.push(owner);
        },
    );
}

#[test]
fn shared_consumers_rebind_once_per_physical_target_and_survive() {
    let profile = Profile::with_legacy();
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][0]["consumers"] = json!(["claude-code", "muse-code"]);
        },
    );
    let plan = planned_routes(&profile);
    let targets: Vec<_> = plan
        .targets
        .iter()
        .filter(|target| target.agent == "claude-code")
        .collect();
    assert_eq!(targets.len(), 1, "{:?}", plan.targets);
    let rebind = prepare(&profile, &plan).unwrap();
    assert_eq!(rebind.patches.len(), 2, "one patch per physical target");
    let patch = patch_for(&rebind, &profile.claude_config());
    assert_eq!(patch.edits.len(), 1);
    assert_eq!(patch.edits[0].agent, "claude-code");

    let sidecar: Value = serde_json::from_str(&rebind.sidecar.unwrap()).unwrap();
    let record = sidecar["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["agent"] == "claude-code")
        .unwrap();
    assert_eq!(record["consumers"], json!(["claude-code", "muse-code"]));
    let managed = record["managed_entries"]["kalari"]["args"][4]
        .as_str()
        .unwrap();
    assert_eq!(managed, profile.new_db().to_str().unwrap());
}

#[test]
fn two_owners_of_an_identical_route_share_one_patch() {
    let profile = Profile::with_legacy();
    let alias = project_alias(&profile);
    add_owner(&profile, &profile.root.join("project"));
    add_owner(&profile, &alias);

    let plan = planned_routes(&profile);
    assert_eq!(plan.targets.len(), 4);
    let rebind = prepare(&profile, &plan).unwrap();
    assert_eq!(rebind.patches.len(), 2, "one per file");
    let patch = patch_for(&rebind, &profile.claude_config());
    assert_eq!(patch.edits.len(), 1);
}

/// Do by hand what applying a migration will do, for tests of its result.
fn publish(profile: &Profile) {
    let plan = planned_routes(profile);
    let rebind = prepare(profile, &plan).unwrap();
    let staged_root = staged(profile, &plan);
    std::fs::write(
        staged_root.join("managed-configs.json"),
        rebind.sidecar.unwrap(),
    )
    .unwrap();
    for entry in std::fs::read_dir(&staged_root).unwrap() {
        let entry = entry.unwrap();
        std::fs::rename(entry.path(), profile.new_root().join(entry.file_name())).unwrap();
    }
    std::fs::remove_dir(&staged_root).unwrap();
    for patch in &rebind.patches {
        let text = std::fs::read_to_string(&patch.path).unwrap();
        std::fs::write(&patch.path, patch.apply(&text).unwrap()).unwrap();
    }
    std::fs::rename(
        profile.legacy_db().parent().unwrap(),
        profile.root.join("retired"),
    )
    .unwrap();
}

fn restore_claude(profile: &Profile) -> Value {
    let project = profile.root.join("project");
    let args = ["disconnect", "claude-code", "--restore", "--project"];
    let output = profile.kalari(&[&args[..], &[project.to_str().unwrap()]].concat());
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&std::fs::read(profile.claude_config()).unwrap()).unwrap()
}

#[test]
fn a_rebound_entry_is_still_in_sync_and_can_be_restored() {
    let profile = Profile::with_legacy();
    publish(&profile);

    let sidecar: Value = serde_json::from_slice(
        &std::fs::read(profile.new_root().join("managed-configs.json")).unwrap(),
    )
    .unwrap();
    for (record, path) in [(0, profile.claude_config()), (1, profile.opencode_config())] {
        let record = &sidecar["entries"][record];
        let text = std::fs::read(&path).unwrap();
        assert_eq!(record["synced_sha256"], sha256_hex(&text));
        let config: Value = serde_json::from_slice(&text).unwrap();
        let entry = config
            .pointer("/mcpServers/kalari")
            .or(config.pointer("/mcp/servers/kalari"))
            .unwrap();
        assert_eq!(&record["managed_entries"]["kalari"], entry);
    }
    let backup = sidecar["entries"][0]["backup_path"].as_str().unwrap();
    assert!(Path::new(backup).starts_with(profile.new_root()));
    let legacy = json!(profile.legacy_db()).to_string();
    assert!(!sidecar.to_string().contains(&legacy));

    let restored = restore_claude(&profile);
    assert_eq!(
        restored,
        json!({ "mcpServers": { "demo": { "command": "demo-server" } } })
    );
}

#[test]
fn edits_made_before_the_move_survive_a_later_restore() {
    let profile = Profile::with_legacy();
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["mine"] = json!({ "command": "x" });
    });
    publish(&profile);
    let restored = restore_claude(&profile);
    assert_eq!(
        restored,
        json!({ "mcpServers": {
            "demo": { "command": "demo-server" },
            "mine": { "command": "x" }
        } })
    );
}

/// Records name the resolved destination, while the default follows `HOME`.
#[cfg(unix)]
#[test]
fn a_restore_finds_its_backup_when_home_is_a_link() {
    let mut profile = Profile::with_legacy();
    publish(&profile);
    let link = profile.root.join("home-link");
    std::os::unix::fs::symlink(profile.root.join("home"), &link).unwrap();
    profile.env.insert("HOME", link);
    let restored = restore_claude(&profile);
    assert_eq!(restored["mcpServers"]["demo"]["command"], "demo-server");
}

/// Require a refusal that names what is wrong and leaks nothing.
fn refused_to_prepare(profile: &Profile, plan: &MigrationPlan, mentions: &[&str]) {
    let Err(message) = prepare(profile, plan) else {
        panic!("prepared edits despite {mentions:?}");
    };
    for text in mentions {
        assert!(message.contains(text), "missing {text:?} in: {message}");
    }
    assert!(!message.contains(CANARY), "{message}");
}

#[test]
fn an_altered_managed_entry_is_reported_as_drift() {
    type Edit = fn(&mut Value);
    let altered: [(Edit, &str); 4] = [
        (
            |entry| entry["env"] = json!({ "TOKEN": CANARY }),
            "not a plain",
        ),
        (
            |entry| entry["command"] = json!("/other/kalari"),
            "changed since",
        ),
        (|entry| entry["args"][4] = json!("kalari.db"), "absolute"),
        (
            |entry| {
                let database = entry["args"][4].clone();
                let args = entry["args"].as_array_mut().unwrap();
                args.extend([json!("--db"), database]);
            },
            "not a plain",
        ),
    ];
    for (alter, reason) in altered {
        let profile = Profile::with_legacy();
        let earlier = planned_routes(&profile);
        edit_json(&profile.claude_config(), |config| {
            alter(&mut config["mcpServers"]["kalari"]);
        });
        let claude = profile.claude_config();
        let mentions = [claude.to_str().unwrap(), "mcpServers.kalari", reason];
        // Whether it happened before or after the preview.
        refused_to_prepare(&profile, &planned_routes(&profile), &mentions);
        refused_to_prepare(&profile, &earlier, &mentions);
    }
}

#[test]
fn owners_that_disagree_about_an_entry_are_refused() {
    let profile = Profile::with_legacy();
    add_owner(&profile, &project_alias(&profile));
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][2]["managed_entries"]["kalari"]["command"] = json!("/other/kalari");
        },
    );
    let plan = planned_routes(&profile);
    refused_to_prepare(&profile, &plan, &["mcpServers.kalari", "changed since"]);
}

#[test]
fn a_config_that_cannot_be_reached_is_refused() {
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    std::fs::remove_file(profile.opencode_config()).unwrap();
    let opencode = profile.opencode_config();
    let mentions = [opencode.to_str().unwrap(), "no longer exists"];
    refused_to_prepare(&profile, &plan, &mentions);
}

/// Agents may read either copy, so changing one could leave the other in use.
#[test]
fn an_entry_defined_twice_is_refused() {
    let profile = Profile::with_legacy();
    let claude = profile.claude_config();
    let config: Value = serde_json::from_slice(&std::fs::read(&claude).unwrap()).unwrap();
    let servers = &config["mcpServers"];
    let entry = &servers["kalari"];
    let (command, args) = (&entry["command"], &entry["args"]);
    for twice in [
        format!(r#"{{"mcpServers":{servers},"mcpServers":{servers}}}"#),
        format!(r#"{{"mcpServers":{{"kalari":{entry},"kalari":{entry}}}}}"#),
        format!(
            r#"{{"mcpServers":{{"kalari":{{"type":"stdio","command":{command},"args":{args},"args":{args}}}}}}}"#
        ),
    ] {
        std::fs::write(&claude, twice).unwrap();
        let plan = planned_routes(&profile);
        refused_to_prepare(&profile, &plan, &["mcpServers.kalari", "more than once"]);
        assert!(line_for(&profile.blocked(), &claude).contains("more than once"));
    }
}

#[test]
fn edits_are_not_prepared_from_an_outdated_plan() {
    // Another setting in an agent config.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    edit_json(&profile.claude_config(), |config| {
        config["mine"] = json!(CANARY);
    });
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);

    // The records, in a way that leaves every entry as it was.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| sidecar["entries"][0]["synced_sha256"] = json!(CANARY),
    );
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);

    // Records that disappeared altogether.
    let profile = Profile::with_legacy();
    let plan = planned_routes(&profile);
    std::fs::remove_file(profile.legacy_db().with_file_name("managed-configs.json")).unwrap();
    refused_to_prepare(&profile, &plan, &["changed since the preview"]);
}

#[test]
fn a_backup_outside_the_source_is_never_rebased() {
    let profile = Profile::with_legacy();
    let outside = profile.root.join("outside.json");
    std::fs::write(&outside, CANARY).unwrap();
    edit_json(
        &profile.legacy_db().with_file_name("managed-configs.json"),
        |sidecar| {
            sidecar["entries"][0]["backup_path"] = json!(outside);
            // Without a key there is no agent entry to report it on.
            sidecar["entries"][0]["managed_keys"] = json!([]);
        },
    );
    refused_to_prepare(&profile, &planned_routes(&profile), &["backup"]);
}

#[test]
fn edits_are_not_prepared_without_the_migration_lease() {
    let profile = Profile::with_legacy();
    let elsewhere = profile.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let plan = planned_routes(&profile);
    let elsewhere = elsewhere.join("kalari.db");
    std::fs::create_dir_all(profile.new_root()).unwrap();
    // Both the folder that is read and the one the edits lead to.
    for (source, destination) in [
        (&elsewhere, &profile.new_db()),
        (&profile.legacy_db(), &elsewhere),
    ] {
        let lease = MigrationLease::acquire(source, destination).unwrap();
        assert!(prepare_rebind(&lease, &plan).is_err());
    }
}

#[test]
fn an_installation_without_connected_agents_needs_no_edits() {
    let profile = Profile::with_legacy();
    let mut plan = planned_companions(&profile);
    let records = profile.legacy_db().with_file_name("managed-configs.json");
    std::fs::remove_file(&records).unwrap();
    plan.companions
        .retain(|companion| companion.path != records);
    let rebind = prepare(&profile, &plan).unwrap();
    assert!(rebind.patches.is_empty() && rebind.sidecar.is_none());
}

#[test]
fn an_entry_that_starts_another_database_is_not_edited() {
    let profile = Profile::with_legacy();
    let other = profile.root.join("work").join("kalari.db");
    edit_json(&profile.claude_config(), |config| {
        config["mcpServers"]["kalari"]["args"][4] = json!(other);
    });
    let before = std::fs::read(profile.claude_config()).unwrap();
    let records = profile.legacy_db().with_file_name("managed-configs.json");
    let recorded: Value = serde_json::from_slice(&std::fs::read(records).unwrap()).unwrap();

    let rebind = prepare(&profile, &planned_routes(&profile)).unwrap();
    assert_eq!(rebind.patches.len(), 1);
    patch_for(&rebind, &profile.opencode_config());
    // Its record moves along, but keeps saying what Kalari installed.
    let sidecar: Value = serde_json::from_str(&rebind.sidecar.unwrap()).unwrap();
    for field in ["managed_entries", "synced_sha256", "scrubbed_originals"] {
        assert_eq!(sidecar["entries"][0][field], recorded["entries"][0][field]);
    }
    let backup = sidecar["entries"][0]["backup_path"].as_str().unwrap();
    assert!(Path::new(backup).starts_with(profile.new_root()));

    publish(&profile);
    assert_eq!(std::fs::read(profile.claude_config()).unwrap(), before);
}
