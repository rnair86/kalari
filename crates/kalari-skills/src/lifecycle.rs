//! Fetch, validate and pin a skill. Staging reads only; [`apply`] is the single
//! step that writes, so the caller can show a review in between.

use crate::archive::{Selector, SkillPackage, read_skill};
use crate::error::SkillError;
use crate::parser::{SkillSourceSpec, parse_skill_source};
use crate::store::SkillStore;
use kalari_core::{InstalledSkill, is_valid_skill_name};
use std::future::Future;

/// Where repository contents come from.
pub trait SkillFetcher {
    /// Resolve a branch, tag or commit (`HEAD` for the default branch) to a full commit SHA.
    fn resolve_commit(
        &self,
        owner: &str,
        repo: &str,
        git_ref: &str,
    ) -> impl Future<Output = Result<String, SkillError>>;

    /// Download the `.tar.gz` of the repository at `commit`.
    fn tarball(
        &self,
        owner: &str,
        repo: &str,
        commit: &str,
    ) -> impl Future<Output = Result<Vec<u8>, SkillError>>;
}

/// A validated version that has not been stored yet.
pub struct Staged {
    pub skill: InstalledSkill,
    pub package: SkillPackage,
}

async fn resolve(
    fetcher: &impl SkillFetcher,
    spec: &SkillSourceSpec,
) -> Result<String, SkillError> {
    let git_ref = spec.git_ref.as_deref().unwrap_or("HEAD");
    let commit = fetcher
        .resolve_commit(&spec.owner, &spec.repo, git_ref)
        .await?;
    if commit.len() != 40 || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(SkillError::Invalid(
            "the source did not return a full commit SHA".to_string(),
        ));
    }
    Ok(commit)
}

async fn fetch(
    fetcher: &impl SkillFetcher,
    spec: &SkillSourceSpec,
    commit: &str,
    selector: &Selector<'_>,
) -> Result<SkillPackage, SkillError> {
    let tarball = fetcher.tarball(&spec.owner, &spec.repo, commit).await?;
    read_skill(&tarball, selector)
}

pub async fn stage_install(
    fetcher: &impl SkillFetcher,
    spec: &SkillSourceSpec,
    alias: Option<&str>,
) -> Result<Staged, SkillError> {
    let selector = Selector {
        path: spec.path.as_deref(),
        skill: spec.skill.as_deref(),
        nested: true,
    };
    let commit = resolve(fetcher, spec).await?;
    let package = fetch(fetcher, spec, &commit, &selector).await?;
    let name = alias.unwrap_or(&package.name);
    if !is_valid_skill_name(name) {
        return Err(SkillError::Invalid(format!(
            "skill name '{}' must use a-z, 0-9, '.', '_' or '-'; pass --as <alias>",
            name.escape_default()
        )));
    }
    let mut source_repo = format!("{}/{}", spec.owner, spec.repo);
    if let Some(git_ref) = &spec.git_ref {
        source_repo = format!("{source_repo}#{git_ref}");
    }
    let skill = InstalledSkill {
        skill_name: name.to_string(),
        source_repo,
        source_path: package.path.clone(),
        active_commit: commit,
        active_digest: String::new(),
    };
    Ok(Staged { skill, package })
}

/// Fetch the newest commit of an installed skill, or `None` if it is already active.
pub async fn stage_update(
    fetcher: &impl SkillFetcher,
    current: &InstalledSkill,
) -> Result<Option<Staged>, SkillError> {
    let (repo, git_ref) = match current.source_repo.split_once('#') {
        Some((repo, git_ref)) => (repo, Some(git_ref)),
        None => (current.source_repo.as_str(), None),
    };
    let mut spec = parse_skill_source(repo).map_err(|err| SkillError::Invalid(err.to_string()))?;
    spec.git_ref = git_ref.map(str::to_string);
    let selector = Selector {
        path: Some(&current.source_path),
        skill: None,
        nested: false,
    };
    let commit = resolve(fetcher, &spec).await?;
    if commit == current.active_commit {
        return Ok(None);
    }
    let package = fetch(fetcher, &spec, &commit, &selector).await?;
    let skill = InstalledSkill {
        active_commit: commit,
        active_digest: String::new(),
        ..current.clone()
    };
    Ok(Some(Staged { skill, package }))
}

/// Store the staged files and return the row to record.
pub fn apply(store: &SkillStore, staged: Staged) -> Result<InstalledSkill, SkillError> {
    let active_digest = store.put(&staged.package)?;
    Ok(InstalledSkill {
        active_digest,
        ..staged.skill
    })
}
