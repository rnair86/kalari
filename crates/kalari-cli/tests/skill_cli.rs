#[path = "../../kalari-skills/tests/common/mod.rs"]
mod common;

use common::{Entry, tarball};
use kalari_cli::cmd_add::{AddRequest, run_add};
use kalari_cli::cmd_skill::{
    AddSkillRequest, SkillAction, is_skill_source, run_add_skill, run_skill,
};
use kalari_core::InMemorySecretStore;
use kalari_skills::SkillError;
use kalari_skills::lifecycle::SkillFetcher;
use kalari_storage::Database;
use std::cell::Cell;
use std::path::Path;
use tempfile::TempDir;

struct FakeRepo {
    head: Cell<char>,
}

impl SkillFetcher for FakeRepo {
    async fn resolve_commit(&self, _: &str, _: &str, _: &str) -> Result<String, SkillError> {
        Ok(self.head.get().to_string().repeat(40))
    }

    async fn tarball(&self, _: &str, _: &str, commit: &str) -> Result<Vec<u8>, SkillError> {
        let text = format!(
            "---\nname: pdf\ndescription: PDFs\n---\nBody {}\u{1b}[2J\n",
            &commit[..1]
        );
        Ok(tarball(&[Entry::file("skills/pdf/SKILL.md", &text)]))
    }
}

async fn add(repo: &FakeRepo, db: &Path, answer: &str, yes: bool) -> (Result<(), String>, String) {
    let mut output = Vec::new();
    let request = AddSkillRequest {
        source: "npx skills add anthropics/skills --skill pdf -y",
        alias: None,
        skill: None,
        assume_yes: yes,
        db_path: db,
    };
    let result = run_add_skill(&request, repo, &mut answer.as_bytes(), &mut output).await;
    (result, String::from_utf8(output).unwrap())
}

async fn run(repo: &FakeRepo, db: &Path, action: SkillAction, answer: &str) -> String {
    let mut output = Vec::new();
    run_skill(&action, db, repo, &mut answer.as_bytes(), &mut output)
        .await
        .unwrap();
    String::from_utf8(output).unwrap()
}

fn active(db: &Path) -> String {
    let skill = Database::open(db).unwrap().get_skill("pdf").unwrap();
    skill.unwrap().active_commit[..1].to_string()
}

#[tokio::test]
async fn add_review_update_rollback_remove() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = FakeRepo {
        head: Cell::new('a'),
    };

    // The pasted command's -y never answers Kalari's own review.
    let (result, shown) = add(&repo, &db, "n\n", false).await;
    assert!(result.is_err());
    assert!(
        shown.contains("Body a") && !shown.contains('\u{1b}'),
        "{shown}"
    );
    assert!(!dir.path().join("skills").exists());

    add(&repo, &db, "y\n", false).await.0.unwrap();
    assert_eq!(active(&db), "a");
    let err = add(&repo, &db, "", true).await.0.unwrap_err();
    assert!(err.contains("--as"), "{err}");

    repo.head.set('b');
    let update = SkillAction::Update {
        name: None,
        yes: false,
    };
    let shown = run(&repo, &db, update, "y\n").await;
    assert!(
        shown.contains("+ Body b") && shown.contains("- Body a"),
        "{shown}"
    );
    assert_eq!(active(&db), "b");

    let rollback = SkillAction::Rollback {
        name: "pdf".to_string(),
        commit: None,
    };
    run(&repo, &db, rollback, "").await;
    assert_eq!(active(&db), "a");
    let listed = run(&repo, &db, SkillAction::List, "").await;
    assert!(
        listed.contains("pdf") && listed.contains("anthropics/skills"),
        "{listed}"
    );

    let remove = SkillAction::Remove {
        name: "pdf".to_string(),
    };
    run(&repo, &db, remove, "").await;
    assert!(
        run(&repo, &db, SkillAction::List, "")
            .await
            .contains("No skills")
    );
}

#[test]
fn tells_skill_sources_apart_from_server_input() {
    for source in [
        "anthropics/skills",
        "npx skills add a/b",
        "npx evil-pkg",
        "https://github.com/a/b",
        "https://gitlab.com/a/b",
    ] {
        assert!(is_skill_source(source), "{source}");
    }
    for source in [
        r#"{"command":"npx"}"#,
        "servers.json",
        "configs/servers.json",
        r"C:\configs\servers.json",
        "./servers.txt",
        // `src` is a folder here, so this is a mistyped file path.
        "src/servers",
    ] {
        assert!(!is_skill_source(source), "{source}");
    }
}

#[tokio::test]
async fn declining_one_update_still_offers_the_rest() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = FakeRepo {
        head: Cell::new('a'),
    };
    add(&repo, &db, "", true).await.0.unwrap();
    let second = AddSkillRequest {
        source: "anthropics/skills",
        alias: Some("second"),
        skill: Some("pdf"),
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(&second, &repo, &mut "".as_bytes(), &mut Vec::new())
        .await
        .unwrap();

    repo.head.set('b');
    let update = SkillAction::Update {
        name: None,
        yes: false,
    };
    // Decline 'pdf', accept 'second'.
    let shown = run(&repo, &db, update, "n\ny\n").await;
    assert!(shown.contains("skipped 'pdf'"), "{shown}");
    assert_eq!(active(&db), "a");
    let second = Database::open(&db).unwrap().get_skill("second").unwrap();
    assert!(second.unwrap().active_commit.starts_with('b'));
}

#[tokio::test]
async fn no_server_may_take_the_built_in_name() {
    let dir = TempDir::new().unwrap();
    let request = AddRequest {
        source: r#"{"mcpServers":{"kalari":{"command":"never-started"}}}"#,
        alias: None,
        assume_yes: true,
        db_path: &dir.path().join("kalari.db"),
    };
    let secrets = InMemorySecretStore::default();
    let err = run_add(&request, &secrets, &mut "".as_bytes(), &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.contains("reserved"), "{err}");
}
