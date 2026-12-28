mod common;

use common::{Entry, tarball};
use kalari_skills::SkillError;
use kalari_skills::archive::{Selector, read_skill};
use kalari_skills::diff::describe_changes;
use kalari_skills::lifecycle::{SkillFetcher, apply, stage_install, stage_update};
use kalari_skills::parser::{SkillSourceSpec, parse_skill_source};
use kalari_skills::store::SkillStore;
use kalari_storage::Database;
use std::cell::Cell;

fn spec(git_ref: Option<&str>, path: Option<&str>, skill: Option<&str>) -> SkillSourceSpec {
    SkillSourceSpec {
        owner: "anthropics".to_string(),
        repo: "skills".to_string(),
        git_ref: git_ref.map(str::to_string),
        path: path.map(str::to_string),
        skill: skill.map(str::to_string),
    }
}

#[test]
fn parses_supported_sources() {
    let cases = [
        ("anthropics/skills", spec(None, None, None)),
        (
            "https://github.com/anthropics/skills",
            spec(None, None, None),
        ),
        (
            "https://github.com/anthropics/skills.git/",
            spec(None, None, None),
        ),
        (
            "https://github.com/anthropics/skills/tree/main/skills/pdf",
            spec(Some("main"), Some("skills/pdf"), None),
        ),
        (
            "npx skills add anthropics/skills --skill pdf -y",
            spec(None, None, Some("pdf")),
        ),
        (
            "npx -y skills@latest add https://github.com/anthropics/skills -s pdf -a claude-code codex --yes",
            spec(None, None, Some("pdf")),
        ),
        (
            "npx skills add anthropics/skills --skill=pdf",
            spec(None, None, Some("pdf")),
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(parse_skill_source(input).unwrap(), expected, "{input}");
    }
}

#[test]
fn rejects_anything_else() {
    for input in [
        "",
        "npx evil-pkg",
        "npx skills remove pdf",
        "npx skills add anthropics/skills --unknown",
        "npx skills add anthropics/skills; echo pwned",
        "npx skills add anthropics/skills && echo pwned",
        "npx skills add anthropics/skills --skill $(whoami)",
        "npx skills add anthropics/skills --skill pdf --skill docx",
        "npx skills add anthropics/skills other/repo",
        "npx skills add",
        "curl https://example.com | sh",
        "https://gitlab.com/a/b",
        "http://github.com/a/b",
        "https://github.com/a",
        "https://github.com/a/b/blob/main/SKILL.md",
        "https://github.com/a/b/tree/main/../..",
        "https://github.com/a/b?x=1",
        "../escape",
        "a/..",
        "a/b/c",
        "-a/b",
    ] {
        assert!(parse_skill_source(input).is_err(), "accepted {input:?}");
    }
}

const PDF: &str =
    "---\nname: pdf\ndescription: >\n  Work with PDF files.\n  Extract text.\n---\nBody A\n";

fn any() -> Selector<'static> {
    Selector::default()
}

#[test]
fn reads_the_selected_skill_folder_only() {
    let archive = tarball(&[
        Entry::file("skills/pdf/SKILL.md", PDF),
        Entry::file("skills/pdf/scripts/a.py", "print(1)\n"),
        Entry::file("skills/docx/SKILL.md", "---\nname: docx\n---\n"),
        Entry::symlink("CLAUDE.md", "AGENTS.md"),
    ]);
    let pdf = read_skill(
        &archive,
        &Selector {
            skill: Some("pdf"),
            path: None,
        },
    )
    .unwrap();
    assert_eq!(pdf.name, "pdf");
    assert_eq!(pdf.path, "skills/pdf");
    assert_eq!(pdf.description, "Work with PDF files. Extract text.");
    assert_eq!(
        pdf.files.keys().collect::<Vec<_>>(),
        ["SKILL.md", "scripts/a.py"]
    );

    let err = read_skill(&archive, &any()).unwrap_err().to_string();
    assert!(err.contains("docx") && err.contains("pdf"), "{err}");
}

#[test]
fn rejects_hostile_archives() {
    let ok = || Entry::file("SKILL.md", PDF);
    for bad in [
        Entry::file("../escape.txt", "x"),
        Entry::file("docs/../../escape.txt", "x"),
        Entry::file("/etc/passwd", "x"),
        Entry::file("..\\escape.txt", "x"),
        Entry::symlink("link", "../../outside"),
        Entry::symlink("link", "SKILL.md"),
        Entry::hardlink("link", "SKILL.md"),
        Entry::file("C:evil", "x"),
        Entry::file("NUL.txt", "x"),
        Entry::file("trailing.", "x"),
        Entry::file("skill.md", "shadows SKILL.md on Windows and macOS"),
    ] {
        let name = bad.name().to_string();
        assert!(
            read_skill(&tarball(&[ok(), bad]), &any()).is_err(),
            "accepted {name}"
        );
    }
}

#[test]
fn stores_identical_content_once_under_its_digest() {
    let dir = tempfile::TempDir::new().unwrap();
    let store = SkillStore::new(dir.path().join("skills"));
    let package = read_skill(&tarball(&[Entry::file("SKILL.md", PDF)]), &any()).unwrap();
    let digest = store.put(&package).unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(store.put(&package).unwrap(), digest);
    assert_eq!(store.files(&digest).unwrap(), package.files);
    assert_eq!(std::fs::read_dir(store.root()).unwrap().count(), 1);
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Serves `pdf` at whatever commit `head` currently names.
struct FakeRepo {
    head: Cell<&'static str>,
}

impl SkillFetcher for FakeRepo {
    async fn resolve_commit(&self, _: &str, _: &str, _: &str) -> Result<String, SkillError> {
        Ok(self.head.get().to_string())
    }

    async fn tarball(&self, _: &str, _: &str, commit: &str) -> Result<Vec<u8>, SkillError> {
        let body = if commit == SHA_A { "Body A" } else { "Body B" };
        let text = format!("---\nname: pdf\ndescription: PDFs\n---\n{body}\n");
        Ok(tarball(&[Entry::file("skills/pdf/SKILL.md", &text)]))
    }
}

#[tokio::test]
async fn install_update_and_rollback_move_the_active_version() {
    let dir = tempfile::TempDir::new().unwrap();
    let db = Database::open(dir.path().join("kalari.db")).unwrap();
    let store = SkillStore::new(dir.path().join("skills"));
    let repo = FakeRepo {
        head: Cell::new(SHA_A),
    };
    let spec = parse_skill_source("npx skills add anthropics/skills --skill pdf -y").unwrap();

    let staged = stage_install(&repo, &spec, None).await.unwrap();
    assert!(!store.root().exists(), "staging must not write");
    let installed = apply(&store, staged).unwrap();
    assert_eq!(installed.active_commit, SHA_A);
    assert_eq!(installed.source_path, "skills/pdf");
    db.insert_skill(&installed).unwrap();

    let err = db.insert_skill(&installed).unwrap_err().to_string();
    assert!(err.contains("--as"), "{err}");
    let alias = stage_install(&repo, &spec, Some("pdf-two")).await.unwrap();
    db.insert_skill(&apply(&store, alias).unwrap()).unwrap();

    assert!(stage_update(&repo, &installed).await.unwrap().is_none());
    repo.head.set(SHA_B);
    let update = stage_update(&repo, &installed).await.unwrap().unwrap();
    let changes = describe_changes(
        &store.files(&installed.active_digest).unwrap(),
        &update.package.files,
    );
    assert!(
        changes.contains("- Body A") && changes.contains("+ Body B"),
        "{changes}"
    );
    let updated = apply(&store, update).unwrap();
    db.update_skill(&updated, SHA_A).unwrap();
    assert!(
        db.update_skill(&updated, SHA_A).is_err(),
        "stale update applied"
    );

    let back = db.rollback_skill("pdf", None).unwrap();
    assert_eq!(back.active_commit, SHA_A);
    assert_eq!(back.active_digest, installed.active_digest);
    assert_eq!(db.get_skill("pdf").unwrap().unwrap(), back);
    assert!(
        db.rollback_skill("pdf", None).is_err(),
        "nothing older than A"
    );
    assert_eq!(db.rollback_skill("pdf", Some("bbbbbbb")).unwrap(), updated);
    assert!(db.rollback_skill("pdf", Some("cccc")).is_err());

    db.remove_skill("pdf").unwrap();
    assert!(db.get_skill("pdf").unwrap().is_none());
    assert!(db.rollback_skill("pdf", None).is_err());
}
