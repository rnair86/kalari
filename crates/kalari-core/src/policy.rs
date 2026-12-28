//! Permission rule evaluation (`deny > ask > allow`) and mutating-tool detection.

use crate::types::{ServerName, ToolDefinition};
use serde::Deserialize;

/// Variants are declared in precedence order, so the greatest effect wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    #[default]
    Ask,
    Deny,
}

impl Effect {
    /// The spelling used in `config.toml`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// A `match` glob (`*` matches any run of characters) paired with its effect.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(rename = "match")]
    pub pattern: String,
    pub effect: Effect,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    #[serde(default)]
    pub default: Effect,
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Evaluate `perms` for the original (never truncated) `<server>__<tool>` name.
///
/// Every matching rule counts: any `deny` wins, then any `ask`, then any `allow`.
/// Names that match no rule get `perms.default`.
pub fn evaluate_rule(original_name: &str, perms: &PermissionsConfig) -> Effect {
    perms
        .rules
        .iter()
        .filter(|rule| glob_matches(&rule.pattern, original_name))
        .map(|rule| rule.effect)
        .max()
        .unwrap_or(perms.default)
}

fn glob_matches(pattern: &str, name: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(mut remaining) = name.strip_prefix(prefix) else {
        return false;
    };
    let (middle, suffix) = rest.rsplit_once('*').unwrap_or(("", rest));
    for part in middle.split('*') {
        match remaining.find(part) {
            Some(at) => remaining = &remaining[at + part.len()..],
            None => return false,
        }
    }
    remaining.ends_with(suffix)
}

/// MCP behavior hints as stored in the catalog's `annotations_json`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    pub read_only_hint: Option<bool>,
    pub destructive_hint: Option<bool>,
}

/// Whether a tool must be treated as mutating.
pub fn is_mutating(annotations: &ToolAnnotations) -> bool {
    annotations.destructive_hint == Some(true) || annotations.read_only_hint != Some(true)
}

/// Words that keep a tool at `ask` even when it claims to be read-only.
const MUTATING_WORDS: &[&str] = &[
    "add", "apply", "create", "delete", "destroy", "drop", "edit", "exec", "execute", "insert",
    "kill", "merge", "move", "patch", "post", "publish", "push", "put", "remove", "rename", "run",
    "send", "set", "update", "upload", "write",
];

fn sounds_mutating(tool: &str) -> bool {
    let chars: Vec<char> = tool.chars().collect();
    let mut words = vec![String::new()];
    for (i, ch) in chars.iter().enumerate() {
        // Break at `getIssue` and `HTTPPost`, but keep `DELETE` whole.
        let after_lower =
            i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
        let ends_acronym = i > 0
            && chars[i - 1].is_ascii_uppercase()
            && chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
        if !ch.is_ascii_alphanumeric() || (ch.is_ascii_uppercase() && (after_lower || ends_acronym))
        {
            words.push(String::new());
        }
        if ch.is_ascii_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.push(ch.to_ascii_lowercase());
        }
    }
    words.iter().any(|w| MUTATING_WORDS.contains(&w.as_str()))
}

/// One rule per tool for the user to review during `kalari add`.
///
/// Annotations come from the server itself, so the tool name can only tighten
/// the proposal. A `*` in a name would widen an `allow`, so it stays at `ask`.
pub fn propose_initial_rules(server: &ServerName, tools: &[ToolDefinition]) -> Vec<Rule> {
    tools
        .iter()
        .map(|tool| {
            let annotations: ToolAnnotations = tool
                .annotations_json
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok())
                .unwrap_or_default();
            let read_only = !is_mutating(&annotations)
                && !sounds_mutating(&tool.tool_name)
                && !tool.tool_name.contains('*');
            Rule {
                pattern: format!("{server}__{}", tool.tool_name),
                effect: if read_only {
                    Effect::Allow
                } else {
                    Effect::Ask
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(default: Effect, rules: &[(&str, Effect)]) -> PermissionsConfig {
        PermissionsConfig {
            default,
            rules: rules
                .iter()
                .map(|(pattern, effect)| Rule {
                    pattern: pattern.to_string(),
                    effect: *effect,
                })
                .collect(),
        }
    }

    #[test]
    fn deny_beats_ask_beats_allow_regardless_of_rule_order() {
        let allow = ("github__get_*", Effect::Allow);
        let ask = ("github__*", Effect::Ask);
        let deny = ("*__get_secret", Effect::Deny);

        for rules in [[allow, ask, deny], [deny, ask, allow], [ask, deny, allow]] {
            let p = perms(Effect::Allow, &rules);
            assert_eq!(evaluate_rule("github__get_secret", &p), Effect::Deny);
            assert_eq!(evaluate_rule("github__get_issue", &p), Effect::Ask);
        }
        let p = perms(Effect::Ask, &[allow, deny]);
        assert_eq!(evaluate_rule("github__get_issue", &p), Effect::Allow);
    }

    #[test]
    fn unmatched_tool_uses_default_which_is_ask_unless_configured() {
        assert_eq!(
            evaluate_rule("github__get_issue", &PermissionsConfig::default()),
            Effect::Ask
        );
        let p = perms(Effect::Deny, &[("other__*", Effect::Allow)]);
        assert_eq!(evaluate_rule("github__get_issue", &p), Effect::Deny);
    }

    #[test]
    fn wildcard_matches_any_run_and_everything_else_is_literal() {
        for (pattern, name, expected) in [
            ("github__get_issue", "github__get_issue", true),
            ("github__get_issue", "github__get_issues", false),
            ("github__get", "github__get_issue", false),
            ("*", "github__get_issue", true),
            ("github__get_*", "github__get_", true),
            ("*__get_secret", "github__get_secret_v2", false),
            ("*secret*", "vault__read_secret_value", true),
            ("a__*b*c", "a__xbxbxc", true),
            ("a__*b*c", "a__xcxb", false),
            // The prefix and suffix must not claim the same characters.
            ("a__get*get", "a__get", false),
            ("a__x*xy*y", "a__xxy", false),
            ("a__**b", "a__b", true),
            ("GitHub__*", "github__get_issue", false),
            ("a__g.t?", "a__gets", false),
            ("a__*é", "a__café", true),
            ("", "a__b", false),
        ] {
            let p = perms(Effect::Ask, &[(pattern, Effect::Deny)]);
            assert_eq!(
                evaluate_rule(name, &p) == Effect::Deny,
                expected,
                "pattern '{pattern}' against '{name}'"
            );
        }
    }

    #[test]
    fn proposes_allow_only_for_tools_that_look_read_only_in_every_way() {
        let read_only = r#"{"readOnlyHint":true}"#;
        let server = ServerName::parse("demo").unwrap();
        for (name, annotations, expected) in [
            ("get_issue", Some(read_only), Effect::Allow),
            ("listOffsets", Some(read_only), Effect::Allow),
            ("get_issue", None, Effect::Ask),
            ("get_issue", Some("not json"), Effect::Ask),
            (
                "wipe",
                Some(r#"{"readOnlyHint":true,"destructiveHint":true}"#),
                Effect::Ask,
            ),
            ("delete_issue", Some(read_only), Effect::Ask),
            ("createIssue", Some(read_only), Effect::Ask),
            ("*", Some(read_only), Effect::Ask),
            ("DELETE_ISSUE", Some(read_only), Effect::Ask),
            ("GITHUB_DELETE_REPO", Some(read_only), Effect::Ask),
            ("HTTPPost", Some(read_only), Effect::Ask),
            ("S3DeleteObject", Some(read_only), Effect::Ask),
            ("v2Delete", Some(read_only), Effect::Ask),
            ("GET_ISSUE", Some(read_only), Effect::Allow),
        ] {
            let tool = ToolDefinition {
                tool_name: name.to_string(),
                canonical_hash: String::new(),
                description: None,
                schema_json: None,
                annotations_json: annotations.map(str::to_string),
            };
            let rules = propose_initial_rules(&server, &[tool]);
            assert_eq!(rules[0].pattern, format!("demo__{name}"));
            assert_eq!(rules[0].effect, expected, "{name} {annotations:?}");
        }
    }

    #[test]
    fn tool_is_mutating_unless_explicitly_read_only_and_not_destructive() {
        for (json, expected) in [
            (r#"{}"#, true),
            (r#"{"readOnlyHint":false}"#, true),
            (r#"{"destructiveHint":false}"#, true),
            (r#"{"readOnlyHint":true,"destructiveHint":true}"#, true),
            (r#"{"readOnlyHint":true}"#, false),
            (
                r#"{"title":"Get","readOnlyHint":true,"destructiveHint":false}"#,
                false,
            ),
        ] {
            let annotations: ToolAnnotations = serde_json::from_str(json).unwrap();
            assert_eq!(is_mutating(&annotations), expected, "annotations {json}");
        }
    }
}
