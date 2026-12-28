//! Skill installation through `kalari add` and `kalari skill ...`.

use crate::cmd_add::confirm;
use crate::cmd_review::escape_control_chars;
use kalari_core::{InstalledSkill, KalariError};
use kalari_skills::SkillError;
use kalari_skills::diff::describe_changes;
use kalari_skills::lifecycle::{SkillFetcher, Staged, apply, stage_install, stage_update};
use kalari_skills::parser::parse_skill_source;
use kalari_skills::store::SkillStore;
use kalari_storage::Database;
use std::io::{BufRead, Write};
use std::path::Path;

/// The message `confirm` returns when the answer is no.
const CANCELLED: &str = "cancelled";

pub struct AddSkillRequest<'a> {
    pub source: &'a str,
    pub alias: Option<&'a str>,
    /// Skill to pick from a repository that holds several.
    pub skill: Option<&'a str>,
    pub assume_yes: bool,
    pub db_path: &'a Path,
}

pub enum SkillAction {
    List,
    Update {
        name: Option<String>,
        yes: bool,
    },
    Rollback {
        name: String,
        commit: Option<String>,
    },
    Remove {
        name: String,
    },
}

/// Whether `kalari add <source>` names a skill rather than an MCP server.
pub fn is_skill_source(source: &str) -> bool {
    let source = source.trim();
    if source.starts_with("npx ") || source.starts_with("https://") {
        return true;
    }
    let local_folder = source
        .split_once('/')
        .is_some_and(|(first, _)| Path::new(first).is_dir());
    !source.ends_with(".json")
        && !local_folder
        && parse_skill_source(source).is_ok()
        && !Path::new(source).is_file()
}

fn say(output: &mut impl Write, text: &str) -> Result<(), String> {
    writeln!(output, "{}", escape_control_chars(text))
        .map_err(|err| format!("failed to write output: {err}"))
}

fn open(db_path: &Path) -> Result<(Database, SkillStore), String> {
    let db = Database::open(db_path).map_err(|err| err.to_string())?;
    let store = SkillStore::new(SkillStore::root_for(db_path));
    Ok((db, store))
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn message(err: SkillError) -> String {
    err.to_string()
}

fn show_new(staged: &Staged, output: &mut impl Write) -> Result<(), String> {
    let skill = &staged.skill;
    say(output, &format!("skill: {}", skill.skill_name))?;
    say(
        output,
        &format!(
            "source: {} at {} (folder '{}')",
            skill.source_repo, skill.active_commit, skill.source_path
        ),
    )?;
    say(
        output,
        &format!("description: {}", staged.package.description),
    )?;
    say(output, "files:")?;
    for (path, data) in &staged.package.files {
        say(output, &format!("  {path} ({} bytes)", data.len()))?;
    }
    // `load_skill` serves every file, so every text file is shown for review.
    for (path, data) in &staged.package.files {
        if let Ok(text) = std::str::from_utf8(data) {
            say(output, &format!("--- {path} ---"))?;
            say(output, text)?;
            say(output, &format!("--- end of {path} ---"))?;
        }
    }
    Ok(())
}

pub async fn run_add_skill(
    request: &AddSkillRequest<'_>,
    fetcher: &impl SkillFetcher,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let mut spec = parse_skill_source(request.source).map_err(|err| err.to_string())?;
    if let Some(skill) = request.skill {
        if spec.skill.as_deref().is_some_and(|other| other != skill) {
            return Err("--skill disagrees with the skill named in the source".to_string());
        }
        spec.skill = Some(skill.to_string());
    }
    let (db, store) = open(request.db_path)?;
    let staged = stage_install(fetcher, &spec, request.alias)
        .await
        .map_err(message)?;
    let name = staged.skill.skill_name.clone();
    if db
        .get_skill(&name)
        .map_err(|err| err.to_string())?
        .is_some()
    {
        return Err(format!(
            "skill '{name}' already exists; pass --as <alias> to install it under another name, \
             or run 'kalari skill update {name}'"
        ));
    }
    show_new(&staged, output)?;
    confirm("Install this skill?", request.assume_yes, input, output)?;
    let skill = apply(&store, staged).map_err(message)?;
    db.insert_skill(&skill).map_err(|err| err.to_string())?;
    say(
        output,
        &format!("installed '{name}' at {}", short(&skill.active_commit)),
    )
}

async fn update_one(
    current: &InstalledSkill,
    assume_yes: bool,
    db: &Database,
    store: &SkillStore,
    fetcher: &impl SkillFetcher,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let name = &current.skill_name;
    let Some(staged) = stage_update(fetcher, current).await.map_err(message)? else {
        let pinned = current
            .source_repo
            .ends_with(&format!("#{}", current.active_commit));
        let state = if pinned {
            "is pinned to a commit and does not update"
        } else {
            "is up to date"
        };
        return say(output, &format!("'{name}' {state}"));
    };
    say(
        output,
        &format!(
            "'{name}': {} -> {}",
            short(&current.active_commit),
            short(&staged.skill.active_commit)
        ),
    )?;
    let installed = store.files(&current.active_digest).map_err(message)?;
    let changes = describe_changes(&installed, &staged.package.files);
    if changes.is_empty() {
        say(output, "no file changes")?;
    } else {
        say(output, &changes)?;
    }
    confirm(&format!("Update '{name}'?"), assume_yes, input, output)?;
    let next = apply(store, staged).map_err(message)?;
    db.update_skill(&next, &current.active_commit)
        .map_err(|err| err.to_string())?;
    say(
        output,
        &format!("updated '{name}' to {}", short(&next.active_commit)),
    )
}

pub async fn run_skill(
    action: &SkillAction,
    db_path: &Path,
    fetcher: &impl SkillFetcher,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let (db, store) = open(db_path)?;
    let installed = |name: &str| {
        db.get_skill(name)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| format!("skill '{name}' is not installed"))
    };
    match action {
        SkillAction::List => {
            let skills = db.list_skills().map_err(|err| err.to_string())?;
            if skills.is_empty() {
                return say(output, "No skills installed.");
            }
            for skill in skills {
                say(
                    output,
                    &format!(
                        "{}  {}  {}",
                        skill.skill_name,
                        short(&skill.active_commit),
                        skill.source_repo
                    ),
                )?;
            }
            Ok(())
        }
        SkillAction::Update { name, yes } => {
            let targets = match name {
                Some(name) => vec![installed(name)?],
                None => db.list_skills().map_err(|err| err.to_string())?,
            };
            // One declined or broken skill must not stop the others.
            let mut failures = Vec::new();
            for current in &targets {
                match update_one(current, *yes, &db, &store, fetcher, input, output).await {
                    Err(err) if err == CANCELLED => {
                        say(output, &format!("skipped '{}'", current.skill_name))?;
                    }
                    Err(err) => failures.push(format!("'{}': {err}", current.skill_name)),
                    Ok(()) => {}
                }
            }
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures.join("; "))
            }
        }
        SkillAction::Rollback { name, commit } => {
            let skill = db
                .rollback_skill(name, commit.as_deref(), |digest| {
                    store.files(digest).map(drop).map_err(|err| {
                        KalariError::Skill(format!("that version's files are unreadable: {err}"))
                    })
                })
                .map_err(|err| err.to_string())?;
            say(
                output,
                &format!("'{name}' now serves {}", short(&skill.active_commit)),
            )
        }
        SkillAction::Remove { name } => {
            db.remove_skill(name).map_err(|err| err.to_string())?;
            say(output, &format!("removed '{name}'"))
        }
    }
}
