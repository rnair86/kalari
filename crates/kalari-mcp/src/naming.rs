//! Deterministic Passthrough tool naming (`<server>__<tool>` capped at 48 chars)
//! and bidirectional lookup catalog.

use crate::MAX_EXPOSED_TOOL_NAME_LEN;
use kalari_core::{ApprovedToolRecord, ServerName};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use thiserror::Error;

const HASH_SUFFIX_HEX_LEN: usize = 6;
const TRUNCATED_PREFIX_MAX_BYTES: usize = MAX_EXPOSED_TOOL_NAME_LEN - 1 - HASH_SUFFIX_HEX_LEN;

#[derive(Debug, Error)]
pub enum NamingError {
    #[error(
        "exposed tool name collision on '{exposed_name}' between '{first_original}' and '{second_original}'"
    )]
    ExposedNameCollision {
        exposed_name: String,
        first_original: String,
        second_original: String,
    },
}

/// Format the Passthrough exposed name `<server>__<tool>`.
///
/// If the original name exceeds `MAX_EXPOSED_TOOL_NAME_LEN` (48 bytes),
/// truncates on a UTF-8 character boundary to at most 41 bytes and appends
/// `_{hex6}` where `hex6` is the first 6 lowercase hex characters of
/// `SHA-256("<server>__<tool>")`.
pub fn format_exposed_tool_name(server: &ServerName, tool: &str) -> String {
    let original = format!("{server}__{tool}");
    if original.len() <= MAX_EXPOSED_TOOL_NAME_LEN {
        return original;
    }

    let digest = Sha256::digest(original.as_bytes());
    let hex6 = format!("{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2]);
    let mut prefix_end = TRUNCATED_PREFIX_MAX_BYTES.min(original.len());
    while prefix_end > 0 && !original.is_char_boundary(prefix_end) {
        prefix_end -= 1;
    }
    format!("{}_{}", &original[..prefix_end], hex6)
}

/// A single entry in the Passthrough tool catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    pub exposed_name: String,
    pub server_name: ServerName,
    pub original_tool_name: String,
    pub description: Option<String>,
    pub schema_json: Option<String>,
    pub annotations_json: Option<String>,
}

impl CatalogEntry {
    /// The untruncated `<server>__<tool>` name that permission rules match.
    pub fn original_name(&self) -> String {
        format!("{}__{}", self.server_name, self.original_tool_name)
    }
}

/// Bidirectional Passthrough catalog mapping exposed names back to
/// `(server_name, original_tool_name)`.
#[derive(Debug, Clone, Default)]
pub struct ToolCatalog {
    entries: Vec<CatalogEntry>,
    by_exposed: HashMap<String, usize>,
}

impl ToolCatalog {
    pub fn from_approved_tools(records: Vec<ApprovedToolRecord>) -> Result<Self, NamingError> {
        let mut entries: Vec<CatalogEntry> = Vec::with_capacity(records.len());
        let mut by_exposed: HashMap<String, usize> = HashMap::with_capacity(records.len());

        for record in records {
            let exposed_name = format_exposed_tool_name(&record.server_name, &record.tool_name);
            if let Some(&existing_idx) = by_exposed.get(&exposed_name) {
                let existing = &entries[existing_idx];
                return Err(NamingError::ExposedNameCollision {
                    exposed_name,
                    first_original: existing.original_name(),
                    second_original: format!("{}__{}", record.server_name, record.tool_name),
                });
            }
            let idx = entries.len();
            by_exposed.insert(exposed_name.clone(), idx);
            entries.push(CatalogEntry {
                exposed_name,
                server_name: record.server_name,
                original_tool_name: record.tool_name,
                description: record.description,
                schema_json: record.schema_json,
                annotations_json: record.annotations_json,
            });
        }

        Ok(Self {
            entries,
            by_exposed,
        })
    }

    pub fn entries(&self) -> &[CatalogEntry] {
        &self.entries
    }

    pub fn resolve(&self, exposed_name: &str) -> Option<&CatalogEntry> {
        self.by_exposed
            .get(exposed_name)
            .map(|&idx| &self.entries[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MAX_EXPOSED_TOOL_NAME_LEN;
    use kalari_core::{ApprovedToolRecord, ServerName};

    #[test]
    fn short_names_pass_through_unchanged() {
        let srv = ServerName::parse("github").unwrap();
        let exposed = format_exposed_tool_name(&srv, "get_issue");
        assert_eq!(exposed, "github__get_issue");
        assert!(exposed.len() <= MAX_EXPOSED_TOOL_NAME_LEN);
    }

    #[test]
    fn exact_48_char_name_is_not_truncated() {
        let srv = ServerName::parse("srv").unwrap();
        // "srv__" is 5 chars, so 43-char tool name hits exactly 48.
        let tool = "a".repeat(43);
        let exposed = format_exposed_tool_name(&srv, &tool);
        assert_eq!(exposed.len(), 48);
        assert_eq!(exposed, format!("srv__{tool}"));
    }

    #[test]
    fn over_48_char_name_truncates_with_deterministic_6_hex_hash_suffix() {
        let srv = ServerName::parse("fake-srv").unwrap();
        let tool = "very_long_tool_name_exceeding_forty_eight_characters_total";
        let exposed_a = format_exposed_tool_name(&srv, tool);
        let exposed_b = format_exposed_tool_name(&srv, tool);

        assert_eq!(exposed_a, exposed_b);
        assert_eq!(exposed_a.len(), MAX_EXPOSED_TOOL_NAME_LEN);
        assert_eq!(
            exposed_a,
            "fake-srv__very_long_tool_name_exceeding_f_88b18d"
        );
    }

    #[test]
    fn multibyte_utf8_name_truncates_safely_within_48_bytes() {
        let srv = ServerName::parse("ab").unwrap();
        // "ab__" is 4 bytes; each 'é' is 2 bytes, so byte 41 falls inside a 2-byte char
        // (bytes 40..42) and must back up to byte 40 ("ab__" + 18 * 'é').
        let tool = "é".repeat(25);
        let exposed = format_exposed_tool_name(&srv, &tool);
        let expected_prefix = format!("ab__{}_", "é".repeat(18));
        assert!(exposed.starts_with(&expected_prefix));
        assert_eq!(exposed.len(), expected_prefix.len() + 6);
        assert!(exposed.len() <= MAX_EXPOSED_TOOL_NAME_LEN);
    }

    #[test]
    fn catalog_maps_exposed_names_back_to_original_server_and_tool() {
        let srv = ServerName::parse("fake-srv").unwrap();
        let long_tool = "very_long_tool_name_exceeding_forty_eight_characters_total".to_string();
        let records = vec![
            ApprovedToolRecord {
                server_name: srv.clone(),
                tool_name: "echo".to_string(),
                description: Some("Echo".to_string()),
                schema_json: Some("{\"type\":\"object\"}".to_string()),
                annotations_json: None,
            },
            ApprovedToolRecord {
                server_name: srv.clone(),
                tool_name: long_tool.clone(),
                description: None,
                schema_json: None,
                annotations_json: None,
            },
        ];

        let catalog = ToolCatalog::from_approved_tools(records).unwrap();
        assert_eq!(catalog.entries().len(), 2);

        let short_entry = catalog.resolve("fake-srv__echo").unwrap();
        assert_eq!(short_entry.server_name, srv);
        assert_eq!(short_entry.original_tool_name, "echo");

        let long_exposed = format_exposed_tool_name(&srv, &long_tool);
        let long_entry = catalog.resolve(&long_exposed).unwrap();
        assert_eq!(long_entry.server_name, srv);
        assert_eq!(long_entry.original_tool_name, long_tool);

        assert!(catalog.resolve("unknown__tool").is_none());
    }

    #[test]
    fn catalog_rejects_exposed_name_collisions() {
        let srv = ServerName::parse("fake-srv").unwrap();
        let long_tool = "very_long_tool_name_exceeding_forty_eight_characters_total".to_string();
        let truncated = format_exposed_tool_name(&srv, &long_tool);
        // Strip "fake-srv__" so a literal tool produces the exact same 48-byte exposed name.
        let colliding_literal = truncated.strip_prefix("fake-srv__").unwrap().to_string();

        let records = vec![
            ApprovedToolRecord {
                server_name: srv.clone(),
                tool_name: long_tool,
                description: None,
                schema_json: None,
                annotations_json: None,
            },
            ApprovedToolRecord {
                server_name: srv,
                tool_name: colliding_literal,
                description: None,
                schema_json: None,
                annotations_json: None,
            },
        ];

        let err = ToolCatalog::from_approved_tools(records).unwrap_err();
        assert!(matches!(err, NamingError::ExposedNameCollision { .. }));
    }
}
