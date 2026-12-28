//! Strict parsing of skill sources. Input is only tokenized, never executed.

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSourceSpec {
    pub owner: String,
    pub repo: String,
    /// Branch, tag or commit. Refs containing `/` cannot be told apart from the path.
    pub git_ref: Option<String>,
    /// Skill folder inside the repository.
    pub path: Option<String>,
    /// Skill name requested with `--skill`.
    pub skill: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("unsupported skill source: {0}")]
pub struct ParseError(&'static str);

pub fn parse_skill_source(input: &str) -> Result<SkillSourceSpec, ParseError> {
    let tokens: Vec<&str> = input.split_whitespace().collect();
    match tokens.as_slice() {
        [] => Err(ParseError("it is empty")),
        ["npx", rest @ ..] => parse_npx(input, rest),
        [source] => parse_source(source),
        _ => Err(ParseError(
            "expected one source or an 'npx skills add' command",
        )),
    }
}

fn parse_npx(input: &str, tokens: &[&str]) -> Result<SkillSourceSpec, ParseError> {
    if input
        .trim()
        .contains(|c: char| ";&|<>$`\\\"'(){}\r\n".contains(c))
    {
        return Err(ParseError("shell syntax is not allowed"));
    }
    let mut tokens = tokens
        .iter()
        .copied()
        .skip_while(|t| matches!(*t, "-y" | "--yes"));
    let package = tokens.next().unwrap_or_default();
    if package != "skills" && !package.starts_with("skills@") {
        return Err(ParseError("only 'npx skills add' is supported"));
    }
    if tokens.next() != Some("add") {
        return Err(ParseError("only 'npx skills add' is supported"));
    }

    let mut source = None;
    let mut skill = None;
    let mut tokens = tokens.peekable();
    while let Some(token) = tokens.next() {
        let value = match token {
            "-y" | "--yes" => continue,
            "-a" | "--agent" => {
                while tokens
                    .next_if(|t| !t.starts_with('-') && !t.contains('/'))
                    .is_some()
                {}
                continue;
            }
            "-s" | "--skill" => tokens.next(),
            _ if token.starts_with("--skill=") => token.strip_prefix("--skill="),
            _ if token.starts_with('-') => return Err(ParseError("unrecognized flag")),
            _ => {
                if source.replace(parse_source(token)?).is_some() {
                    return Err(ParseError("expected exactly one source"));
                }
                continue;
            }
        };
        let value = value
            .filter(|v| !v.is_empty() && !v.starts_with('-') && *v != "*")
            .ok_or(ParseError("--skill needs a name"))?;
        if skill.replace(value.to_string()).is_some() {
            return Err(ParseError("install one skill at a time"));
        }
    }

    let mut spec = source.ok_or(ParseError("the command names no source"))?;
    spec.skill = skill;
    Ok(spec)
}

fn parse_source(source: &str) -> Result<SkillSourceSpec, ParseError> {
    const BAD: ParseError = ParseError("expected owner/repo or a https://github.com URL");
    let (rest, is_url) = match source.strip_prefix("https://github.com/") {
        Some(rest) => (rest.trim_end_matches('/'), true),
        None => (source, false),
    };
    let parts: Vec<&str> = rest.split('/').collect();
    let (owner, repo, tail) = match parts.as_slice() {
        [owner, repo] => (*owner, *repo, None),
        [owner, repo, "tree", git_ref, path @ ..] if is_url => {
            (*owner, *repo, Some((*git_ref, path)))
        }
        _ => return Err(BAD),
    };
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if !is_segment(owner) || !is_segment(repo) {
        return Err(BAD);
    }

    let mut git_ref = None;
    let mut path = None;
    if let Some((r, segments)) = tail {
        if !is_segment(r) || !segments.iter().all(|s| is_segment(s)) {
            return Err(BAD);
        }
        git_ref = Some(r.to_string());
        path = (!segments.is_empty()).then(|| segments.join("/"));
    }
    Ok(SkillSourceSpec {
        owner: owner.to_string(),
        repo: repo.to_string(),
        git_ref,
        path,
        skill: None,
    })
}

/// A GitHub name, ref or folder that is safe to place in an API URL.
fn is_segment(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}
