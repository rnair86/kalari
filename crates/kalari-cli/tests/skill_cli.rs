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
        all: false,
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
        all: false,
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

struct MultiFakeRepo {
    commit: char,
    entries: Vec<Entry>,
    downloads: Cell<usize>,
}

impl MultiFakeRepo {
    fn new(commit: char, entries: Vec<Entry>) -> Self {
        Self {
            commit,
            entries,
            downloads: Cell::new(0),
        }
    }
}

impl SkillFetcher for MultiFakeRepo {
    async fn resolve_commit(&self, _: &str, _: &str, _: &str) -> Result<String, SkillError> {
        Ok(self.commit.to_string().repeat(40))
    }

    async fn tarball(&self, _: &str, _: &str, _: &str) -> Result<Vec<u8>, SkillError> {
        self.downloads.set(self.downloads.get() + 1);
        Ok(tarball(&self.entries))
    }
}

fn multi_entries() -> Vec<Entry> {
    vec![
        Entry::file(
            "skills/pdf/SKILL.md",
            "---\nname: pdf\ndescription: PDFs\n---\nPdf body\n",
        ),
        Entry::file(
            "skills/docx/SKILL.md",
            "---\nname: docx\ndescription: DOCX\n---\nDocx body\n",
        ),
    ]
}

#[tokio::test]
async fn add_all_yes_installs_all_at_same_commit_from_one_download() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = MultiFakeRepo::new('a', multi_entries());
    let mut output = Vec::new();
    let request = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(&request, &repo, &mut "".as_bytes(), &mut output)
        .await
        .unwrap();
    let shown = String::from_utf8(output).unwrap();
    assert_eq!(repo.downloads.get(), 1);
    let database = Database::open(&db).unwrap();
    assert!(
        database
            .get_skill("pdf")
            .unwrap()
            .unwrap()
            .active_commit
            .starts_with('a')
    );
    assert!(
        database
            .get_skill("docx")
            .unwrap()
            .unwrap()
            .active_commit
            .starts_with('a')
    );
    assert!(shown.contains("installed: pdf, docx"), "{shown}");
}

#[tokio::test]
async fn add_without_all_fails_and_names_all() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = MultiFakeRepo::new('a', multi_entries());
    let request = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: None,
        all: false,
        assume_yes: true,
        db_path: &db,
    };
    let err = run_add_skill(&request, &repo, &mut "".as_bytes(), &mut Vec::new())
        .await
        .unwrap_err();
    assert!(err.contains("--all"), "{err}");
    assert!(
        Database::open(&db)
            .unwrap()
            .list_skills()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn add_all_declining_one_skips_it_and_offers_the_rest() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = MultiFakeRepo::new('a', multi_entries());
    let mut output = Vec::new();
    let request = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: false,
        db_path: &db,
    };
    run_add_skill(&request, &repo, &mut "n\ny\n".as_bytes(), &mut output)
        .await
        .unwrap();
    let shown = String::from_utf8(output).unwrap();
    let database = Database::open(&db).unwrap();
    assert!(database.get_skill("pdf").unwrap().is_none());
    assert!(database.get_skill("docx").unwrap().is_some());
    assert!(shown.contains("skipped: pdf"), "{shown}");
    assert!(shown.contains("installed: docx"), "{shown}");
}

#[tokio::test]
async fn add_all_skips_already_installed_skills() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let first_repo = MultiFakeRepo::new('a', multi_entries());
    let install_pdf = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: Some("pdf"),
        all: false,
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(
        &install_pdf,
        &first_repo,
        &mut "".as_bytes(),
        &mut Vec::new(),
    )
    .await
    .unwrap();

    let second_repo = MultiFakeRepo::new('b', multi_entries());
    let mut output = Vec::new();
    let install_all = AddSkillRequest {
        source: "https://github.com/Anthropics/skills/tree/main/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(&install_all, &second_repo, &mut "".as_bytes(), &mut output)
        .await
        .unwrap();
    let shown = String::from_utf8(output).unwrap();
    let database = Database::open(&db).unwrap();
    assert!(
        database
            .get_skill("pdf")
            .unwrap()
            .unwrap()
            .active_commit
            .starts_with('a')
    );
    assert!(
        database
            .get_skill("docx")
            .unwrap()
            .unwrap()
            .active_commit
            .starts_with('b')
    );
    assert!(shown.contains("skipped: pdf"), "{shown}");
    assert!(shown.contains("installed: docx"), "{shown}");
}

#[tokio::test]
async fn add_all_continues_past_invalid_skill_and_returns_err() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let mut entries = multi_entries();
    entries.push(Entry::file(
        "skills/bad/SKILL.md",
        "---\nname: Bad\u{1b}[2JName!\n---\nInvalid\n",
    ));
    let repo = MultiFakeRepo::new('a', entries);
    let mut output = Vec::new();
    let request = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    let err = run_add_skill(&request, &repo, &mut "".as_bytes(), &mut output)
        .await
        .unwrap_err();
    let shown = String::from_utf8(output).unwrap();
    let database = Database::open(&db).unwrap();
    assert!(database.get_skill("pdf").unwrap().is_some());
    assert!(database.get_skill("docx").unwrap().is_some());
    assert!(
        shown.contains("failed:") && shown.contains("Bad") && shown.contains("skills/bad"),
        "{shown}"
    );
    assert!(!shown.contains('\u{1b}'), "{shown}");
    assert!(err.contains("Bad") && !err.contains('\u{1b}'), "{err}");
}

#[tokio::test]
async fn add_all_fails_duplicate_name_without_overwriting_first() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = MultiFakeRepo::new(
        'a',
        vec![
            Entry::file("first/dup/SKILL.md", "---\nname: dup\n---\nFirst\n"),
            Entry::file("second/dup/SKILL.md", "---\nname: dup\n---\nSecond\n"),
        ],
    );
    let mut output = Vec::new();
    let request = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    let err = run_add_skill(&request, &repo, &mut "".as_bytes(), &mut output)
        .await
        .unwrap_err();
    let shown = String::from_utf8(output).unwrap();
    let installed = Database::open(&db)
        .unwrap()
        .get_skill("dup")
        .unwrap()
        .unwrap();
    assert_eq!(installed.source_path, "first/dup");
    assert!(shown.contains("installed: dup"), "{shown}");
    assert!(
        shown.contains("failed:") && shown.contains("dup"),
        "{shown}"
    );
    assert!(err.contains("dup"), "{err}");
}

#[tokio::test]
async fn add_all_respects_tree_folder_url() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let mut entries = multi_entries();
    entries.push(Entry::file(
        "other/extra/SKILL.md",
        "---\nname: extra\n---\nOutside folder\n",
    ));
    let repo = MultiFakeRepo::new('a', entries);
    let request = AddSkillRequest {
        source: "https://github.com/anthropics/skills/tree/main/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(&request, &repo, &mut "".as_bytes(), &mut Vec::new())
        .await
        .unwrap();
    let database = Database::open(&db).unwrap();
    assert!(database.get_skill("pdf").unwrap().is_some());
    assert!(database.get_skill("docx").unwrap().is_some());
    assert!(database.get_skill("extra").unwrap().is_none());
}

#[tokio::test]
async fn add_all_rejects_skill_and_alias_combinations() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let repo = MultiFakeRepo::new('a', multi_entries());
    for (source, alias, skill) in [
        ("anthropics/skills", Some("one"), None),
        ("anthropics/skills", None, Some("pdf")),
        ("npx skills add anthropics/skills --skill pdf", None, None),
    ] {
        let request = AddSkillRequest {
            source,
            alias,
            skill,
            all: true,
            assume_yes: true,
            db_path: &db,
        };
        let err = run_add_skill(&request, &repo, &mut "".as_bytes(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(err.contains("--all"), "{source}: {err}");
    }
    assert_eq!(repo.downloads.get(), 0);
}

#[tokio::test]
async fn add_all_reports_collision_from_different_source_repo() {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("kalari.db");
    let first_repo = MultiFakeRepo::new('a', multi_entries());
    let install_pdf = AddSkillRequest {
        source: "anthropics/skills",
        alias: None,
        skill: Some("pdf"),
        all: false,
        assume_yes: true,
        db_path: &db,
    };
    run_add_skill(
        &install_pdf,
        &first_repo,
        &mut "".as_bytes(),
        &mut Vec::new(),
    )
    .await
    .unwrap();

    let other_repo = MultiFakeRepo::new('b', multi_entries());
    let mut output = Vec::new();
    let install_all = AddSkillRequest {
        source: "other-org/skills",
        alias: None,
        skill: None,
        all: true,
        assume_yes: true,
        db_path: &db,
    };
    let err = run_add_skill(&install_all, &other_repo, &mut "".as_bytes(), &mut output)
        .await
        .unwrap_err();
    let shown = String::from_utf8(output).unwrap();
    let database = Database::open(&db).unwrap();
    assert_eq!(
        database.get_skill("pdf").unwrap().unwrap().source_repo,
        "anthropics/skills"
    );
    assert!(database.get_skill("docx").unwrap().is_some());
    assert!(
        shown.contains("failed 'pdf'") && shown.contains("--as"),
        "{shown}"
    );
    assert!(
        err.contains("pdf") && err.contains("anthropics/skills"),
        "{err}"
    );
}
