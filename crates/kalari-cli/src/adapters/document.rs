//! Format-agnostic config document parsing and lossless field-level editing.
//!
//! Keeps format-specific syntax trees (JSONC CST today, TOML CST later) behind
//! one boundary so agent semantics, restore, inventory, and database rebind do
//! not depend on any single config syntax.

use jsonc_parser::ParseOptions;
use jsonc_parser::cst::{
    CstInputValue, CstNode, CstObject, CstObjectProp, CstRootNode, CstStringLit,
};
use kalari_core::SecretRef;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// UTF-8 byte order mark preserved across lossless edits.
const BYTE_ORDER_MARK: &str = "\u{feff}";

/// Underlying document syntax for an agent configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocumentFormat {
    Jsonc,
}

/// Parsed configuration document supporting lossless field-level edits.
pub(super) struct ConfigDocument {
    format: DocumentFormat,
    has_bom: bool,
    inner: DocumentInner,
}

enum DocumentInner {
    Jsonc(CstRootNode),
}

impl ConfigDocument {
    /// Parse `text` according to `format`, preserving any leading UTF-8 BOM.
    pub(super) fn parse(format: DocumentFormat, text: &str, path: &Path) -> Result<Self, String> {
        let (has_bom, body) = match text.strip_prefix(BYTE_ORDER_MARK) {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        match format {
            DocumentFormat::Jsonc => {
                let root = CstRootNode::parse(body, &ParseOptions::default())
                    .map_err(|err| format!("invalid JSON in '{}': {err}", path.display()))?;
                if root.object_value().is_none() {
                    return Err(format!("expected a JSON object in '{}'", path.display()));
                }
                Ok(Self {
                    format,
                    has_bom,
                    inner: DocumentInner::Jsonc(root),
                })
            }
        }
    }

    /// Empty document for `format` when creating a new target file.
    pub(super) fn empty(format: DocumentFormat, path: &Path) -> Result<Self, String> {
        match format {
            DocumentFormat::Jsonc => Self::parse(format, "{}\n", path),
        }
    }

    /// Decode the entire document into a normalized JSON value.
    pub(super) fn to_serde_value(&self) -> Option<Value> {
        match &self.inner {
            DocumentInner::Jsonc(root) => root.to_serde_value(),
        }
    }

    /// Whether the parsed document contains any comments.
    pub(super) fn has_comments(&self) -> bool {
        match &self.inner {
            DocumentInner::Jsonc(root) => root.children().iter().any(jsonc_node_has_comment),
        }
    }

    /// Render a clean, comment-free serialized copy of the parsed document and verify
    /// that it reparses cleanly with every `expected_present` server entry intact.
    /// Used for scrubbed backups so commented-out credentials can never leak to disk.
    pub(super) fn render_without_comments_and_verify(
        &self,
        section: &str,
        path: &Path,
        expected_present: &BTreeMap<String, Value>,
    ) -> Result<String, String> {
        let value = self
            .to_serde_value()
            .ok_or_else(|| format!("cannot serialize '{}'", path.display()))?;
        let mut rendered = serde_json::to_string_pretty(&value)
            .map_err(|err| format!("cannot serialize '{}': {err}", path.display()))?;
        rendered.push('\n');
        let rendered = if self.has_bom {
            format!("{BYTE_ORDER_MARK}{rendered}")
        } else {
            rendered
        };
        let reparsed = Self::parse(self.format, &rendered, path)
            .map_err(|err| format!("reparse check failed for '{}': {err}", path.display()))?;
        let servers = reparsed.servers(section, path)?.unwrap_or_default();
        for (key, expected) in expected_present {
            if servers.get(key) != Some(expected) {
                return Err(format!(
                    "reparse check failed for '{}': entry '{key}' did not round-trip",
                    path.display()
                ));
            }
        }
        Ok(rendered)
    }

    /// Read normalized server entries from the dotted `section` (e.g. `"mcpServers"` or `"mcp.servers"`).
    /// Returns `Ok(None)` when the section does not exist yet.
    pub(super) fn servers(
        &self,
        section: &str,
        path: &Path,
    ) -> Result<Option<Map<String, Value>>, String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                let Some(servers) = jsonc_section(&root_obj, section, false)? else {
                    return Ok(None);
                };
                match servers.to_serde_value() {
                    Some(Value::Object(map)) => Ok(Some(map)),
                    _ => Err(format!("invalid server section in '{}'", path.display())),
                }
            }
        }
    }

    /// Whether the dotted `section` exists and contains at least one entry.
    pub(super) fn has_any_servers(&self, section: &str, path: &Path) -> Result<bool, String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                let Some(servers) = jsonc_section(&root_obj, section, false)? else {
                    return Ok(false);
                };
                Ok(servers
                    .properties()
                    .iter()
                    .any(|prop| prop.decoded_name().is_some()))
            }
        }
    }

    /// Insert or update a single server entry in `section`, creating `section` if absent.
    pub(super) fn set_server(
        &self,
        section: &str,
        key: &str,
        value: &Value,
        path: &Path,
    ) -> Result<(), String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                let servers = jsonc_section(&root_obj, section, true)?.ok_or_else(|| {
                    format!("cannot create server section in '{}'", path.display())
                })?;
                if let Some(prop) = servers.get(key) {
                    prop.set_value(value_to_input(value));
                } else {
                    servers.append(key, value_to_input(value));
                }
                Ok(())
            }
        }
    }

    /// Remove a single server entry from `section` if present.
    pub(super) fn remove_server(
        &self,
        section: &str,
        key: &str,
        path: &Path,
    ) -> Result<bool, String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                let Some(servers) = jsonc_section(&root_obj, section, false)? else {
                    return Ok(false);
                };
                if let Some(prop) = servers.get(key) {
                    prop.remove();
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    /// Replace all server entries in `section` with `entries`, preserving surrounding
    /// document bytes, comments, and unrelated settings.
    pub(super) fn replace_all_servers(
        &self,
        section: &str,
        entries: &BTreeMap<String, Value>,
        path: &Path,
    ) -> Result<(), String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                let servers = jsonc_section(&root_obj, section, true)?.ok_or_else(|| {
                    format!("cannot create server section in '{}'", path.display())
                })?;
                let keys: Vec<String> = servers
                    .properties()
                    .iter()
                    .filter_map(|prop| prop.decoded_name())
                    .collect();
                for key in keys {
                    if let Some(prop) = servers.get(&key) {
                        prop.remove();
                    }
                }
                for (key, value) in entries {
                    servers.append(key, value_to_input(value));
                }
                Ok(())
            }
        }
    }

    /// Replace matching server entries in `section` in place (used to scrub backups
    /// without disturbing comments or unrelated keys).
    pub(super) fn scrub_servers_in_place(
        &self,
        section: &str,
        scrubbed: &BTreeMap<String, Value>,
        path: &Path,
    ) -> Result<(), String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = jsonc_root_object(root, path)?;
                if let Some(servers) = jsonc_section(&root_obj, section, false)? {
                    for prop in servers.properties() {
                        if let Some(key) = prop.decoded_name()
                            && let Some(value) = scrubbed.get(&key)
                        {
                            prop.set_value(value_to_input(value));
                        }
                    }
                }
                Ok(())
            }
        }
    }

    /// Rewrite `keychain:<account>` string literals in place while preserving comments
    /// and untouched bytes.
    pub(super) fn rewrite_secret_refs(&self, replacements: &BTreeMap<String, String>) {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                if let Some(value) = root.value() {
                    rewrite_cst_refs(&value, replacements);
                }
            }
        }
    }

    /// Locate the raw token text of the final string argument in `section.<key>.<args_field>`,
    /// returning `None` if any path segment is missing or duplicated.
    pub(super) fn find_unique_last_argument_raw(
        &self,
        section: &str,
        key: &str,
        args_field: &str,
    ) -> Option<String> {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let root_obj = root.object_value()?;
                find_jsonc_argument(&root_obj, section, key, args_field).map(|lit| lit.raw_value())
            }
        }
    }

    /// Replace the raw token text of the final string argument in `section.<key>.<args_field>`
    /// only when it is unique and currently equals `expected_raw`.
    pub(super) fn replace_unique_last_argument_raw(
        &self,
        section: &str,
        key: &str,
        args_field: &str,
        expected_raw: &str,
        new_raw: &str,
    ) -> bool {
        match &self.inner {
            DocumentInner::Jsonc(root) => {
                let Some(root_obj) = root.object_value() else {
                    return false;
                };
                let Some(lit) = find_jsonc_argument(&root_obj, section, key, args_field)
                    .filter(|argument| argument.raw_value() == expected_raw)
                else {
                    return false;
                };
                lit.set_raw_value(new_raw.to_string());
                true
            }
        }
    }

    /// Render the edited document back to text, preserving any original UTF-8 BOM.
    pub(super) fn render(&self) -> String {
        let body = match &self.inner {
            DocumentInner::Jsonc(root) => root.to_string(),
        };
        if self.has_bom {
            format!("{BYTE_ORDER_MARK}{body}")
        } else {
            body
        }
    }

    /// Render the document and reparse it from scratch to verify syntax and
    /// expected server entries before writing to disk.
    pub(super) fn render_and_verify(
        &self,
        section: &str,
        path: &Path,
        expected_present: &BTreeMap<String, Value>,
        expected_absent: &[String],
    ) -> Result<String, String> {
        let rendered = self.render();
        let reparsed = Self::parse(self.format, &rendered, path)
            .map_err(|err| format!("reparse check failed for '{}': {err}", path.display()))?;
        let servers = reparsed.servers(section, path)?.unwrap_or_default();
        for (key, expected) in expected_present {
            if servers.get(key) != Some(expected) {
                return Err(format!(
                    "reparse check failed for '{}': entry '{key}' did not round-trip",
                    path.display()
                ));
            }
        }
        for key in expected_absent {
            if servers.contains_key(key) {
                return Err(format!(
                    "reparse check failed for '{}': removed entry '{key}' is still present",
                    path.display()
                ));
            }
        }
        Ok(rendered)
    }
}

fn jsonc_root_object(root: &CstRootNode, path: &Path) -> Result<CstObject, String> {
    root.object_value()
        .ok_or_else(|| format!("expected a JSON object in '{}'", path.display()))
}

fn jsonc_section(
    root_obj: &CstObject,
    section: &str,
    create: bool,
) -> Result<Option<CstObject>, String> {
    let mut current = root_obj.clone();
    let mut prefix = String::new();
    for segment in section.split('.') {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(segment);
        let mut matches = current
            .properties()
            .into_iter()
            .filter(|prop| prop.decoded_name().as_deref() == Some(segment));
        match (matches.next(), matches.next()) {
            (Some(_), Some(_)) => {
                return Err(format!("'{prefix}' is defined more than once"));
            }
            (Some(prop), None) => {
                current = prop
                    .object_value()
                    .ok_or_else(|| format!("'{prefix}' must be an object"))?;
            }
            (None, _) if create => {
                current = current
                    .append(segment, CstInputValue::Object(Vec::new()))
                    .object_value()
                    .ok_or_else(|| format!("cannot create '{prefix}'"))?;
            }
            (None, _) => return Ok(None),
        }
    }
    Ok(Some(current))
}

fn value_to_input(value: &Value) -> CstInputValue {
    match value {
        Value::Null => CstInputValue::Null,
        Value::Bool(flag) => CstInputValue::Bool(*flag),
        Value::Number(number) => CstInputValue::Number(number.to_string()),
        Value::String(text) => CstInputValue::String(text.clone()),
        Value::Array(items) => CstInputValue::Array(items.iter().map(value_to_input).collect()),
        Value::Object(map) => CstInputValue::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), value_to_input(item)))
                .collect(),
        ),
    }
}

fn rewrite_cst_refs(node: &CstNode, replacements: &BTreeMap<String, String>) {
    if let Some(literal) = node.as_string_lit() {
        if let Ok(decoded) = literal.decoded_value()
            && let Ok(Some(reference)) = SecretRef::parse(&decoded)
            && let Some(new_value) = replacements.get(&reference.account())
            && let Ok(raw) = serde_json::to_string(new_value)
        {
            literal.set_raw_value(raw);
        }
    } else if let Some(object) = node.as_object() {
        for prop in object.properties() {
            if let Some(value) = prop.value() {
                rewrite_cst_refs(&value, replacements);
            }
        }
    } else if let Some(array) = node.as_array() {
        for element in array.elements() {
            rewrite_cst_refs(&element, replacements);
        }
    }
}

fn find_jsonc_argument(
    root: &CstObject,
    section: &str,
    key: &str,
    args_field: &str,
) -> Option<CstStringLit> {
    let mut object = root.clone();
    for name in section.split('.').chain([key]) {
        object = only_property(&object, name)?.object_value()?;
    }
    only_property(&object, args_field)?
        .array_value()?
        .elements()
        .last()?
        .as_string_lit()
}

fn only_property(object: &CstObject, name: &str) -> Option<CstObjectProp> {
    let mut found = object
        .properties()
        .into_iter()
        .filter(|property| property.decoded_name().as_deref() == Some(name));
    found.next().filter(|_| found.next().is_none())
}

fn jsonc_node_has_comment(node: &CstNode) -> bool {
    node.is_comment() || node.children().iter().any(jsonc_node_has_comment)
}
