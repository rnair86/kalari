//! Installed skill types shared by the installer, storage and `load_skill`.

/// An installed skill and the version it currently serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledSkill {
    pub skill_name: String,
    /// `owner/repo`, with `#ref` when a branch, tag or commit was requested.
    pub source_repo: String,
    /// Skill folder inside the repository; empty for the repository root.
    pub source_path: String,
    pub active_commit: String,
    pub active_digest: String,
}

/// `[a-z0-9][a-z0-9._-]*`, at most 64 characters.
pub fn is_valid_skill_name(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c))
}

/// `name` and `description` from the YAML frontmatter of a `SKILL.md`, on one line each.
pub fn frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return (None, None);
    }
    let lines: Vec<&str> = lines.take_while(|line| line.trim_end() != "---").collect();
    let field = |key: &str| {
        let start = lines
            .iter()
            .position(|line| line.strip_prefix(key).is_some_and(|r| r.starts_with(':')))?;
        let inline = lines[start][key.len() + 1..].trim();
        let block = inline.is_empty() || inline.starts_with(['>', '|']);
        let mut parts = vec![if block { "" } else { inline }];
        parts.extend(
            lines[start + 1..]
                .iter()
                .take_while(|line| line.is_empty() || line.starts_with([' ', '\t']))
                .map(|line| line.trim()),
        );
        let joined = parts
            .join(" ")
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let value = joined.trim_matches(['"', '\'']).to_string();
        (!value.is_empty()).then_some(value)
    };
    (field("name"), field("description"))
}
