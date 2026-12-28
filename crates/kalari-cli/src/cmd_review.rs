//! Interactive `kalari review [<server>]` command for inspecting and approving
//! or rejecting held server launch commands and canonical tool changes.

use kalari_core::{ApprovedServerRecord, ServerName, ToolReviewRecord};
use kalari_storage::Database;
use std::io::{BufRead, Write};
use std::path::Path;

/// Escape terminal control characters (including ESC and CR) from untrusted
/// upstream metadata so a poisoned tool cannot spoof the review diff.
pub(crate) fn escape_control_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => {
                for escaped in c.escape_default() {
                    out.push(escaped);
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn format_json_field(raw: Option<&str>) -> String {
    match raw {
        None => "<none>".to_string(),
        Some(text) => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(val) => serde_json::to_string_pretty(&val)
                .map(|s| escape_control_chars(&s))
                .unwrap_or_else(|_| escape_control_chars(text)),
            Err(_) => escape_control_chars(text),
        },
    }
}

fn format_text_field(raw: Option<&str>) -> String {
    match raw {
        None => "<none>".to_string(),
        Some(text) => escape_control_chars(text),
    }
}

enum Decision {
    Approve,
    Reject,
    Skip,
}

fn prompt_decision(input: &mut impl BufRead, output: &mut impl Write) -> Result<Decision, String> {
    loop {
        write!(output, "Action [a]pprove / [r]eject / [s]kip: ")
            .map_err(|err| format!("failed to write prompt: {err}"))?;
        output
            .flush()
            .map_err(|err| format!("failed to flush prompt: {err}"))?;

        let mut line = String::new();
        let bytes = input
            .read_line(&mut line)
            .map_err(|err| format!("failed to read input: {err}"))?;
        if bytes == 0 {
            return Ok(Decision::Skip);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "a" | "approve" => return Ok(Decision::Approve),
            "r" | "reject" => return Ok(Decision::Reject),
            "s" | "skip" | "" => return Ok(Decision::Skip),
            other => {
                writeln!(
                    output,
                    "Unrecognized choice '{other}'. Enter a (approve), r (reject), or s (skip)."
                )
                .map_err(|err| format!("failed to write output: {err}"))?;
            }
        }
    }
}

fn render_server_diff(rec: &ApprovedServerRecord, output: &mut impl Write) -> Result<(), String> {
    writeln!(
        output,
        "=== Server command changed: {} ===",
        rec.server_name
    )
    .map_err(|e| e.to_string())?;
    writeln!(output, "  old hash: {}", rec.launch_hash).map_err(|e| e.to_string())?;
    writeln!(
        output,
        "  new hash: {}",
        rec.pending_hash.as_deref().unwrap_or("<none>")
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "- approved_command_json:\n{}",
        format_json_field(Some(&rec.approved_command_json))
    )
    .map_err(|e| e.to_string())?;
    writeln!(
        output,
        "+ pending_command_json:\n{}",
        format_json_field(rec.pending_command_json.as_deref())
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn render_tool_diff(rec: &ToolReviewRecord, output: &mut impl Write) -> Result<(), String> {
    writeln!(
        output,
        "=== Tool {} ({}): {}__{} ===",
        rec.status.as_str(),
        rec.server_name,
        rec.server_name,
        escape_control_chars(&rec.tool_name)
    )
    .map_err(|e| e.to_string())?;

    if rec.description != rec.pending_description {
        writeln!(
            output,
            "  description:\n    - {}\n    + {}",
            format_text_field(rec.description.as_deref()),
            format_text_field(rec.pending_description.as_deref())
        )
        .map_err(|e| e.to_string())?;
    }

    if rec.schema_json != rec.pending_schema_json {
        writeln!(
            output,
            "  inputSchema:\n    - {}\n    + {}",
            format_json_field(rec.schema_json.as_deref()),
            format_json_field(rec.pending_schema_json.as_deref())
        )
        .map_err(|e| e.to_string())?;
    }

    if rec.annotations_json != rec.pending_annotations_json {
        writeln!(
            output,
            "  annotations:\n    - {}\n    + {}",
            format_json_field(rec.annotations_json.as_deref()),
            format_json_field(rec.pending_annotations_json.as_deref())
        )
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// Inspect pending server command and tool changes in `db_path` and apply
/// user approve/reject decisions read from `input`.
pub fn run_review(
    db_path: &Path,
    server_filter: Option<&str>,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let filter = match server_filter {
        Some(raw) => Some(ServerName::parse(raw).map_err(|err| err.to_string())?),
        None => None,
    };

    let db = Database::open(db_path).map_err(|err| err.to_string())?;
    let pending_servers = db
        .list_pending_servers(filter.as_ref())
        .map_err(|err| err.to_string())?;
    let pending_tools = db
        .list_pending_tools(filter.as_ref())
        .map_err(|err| err.to_string())?;

    if pending_servers.is_empty() && pending_tools.is_empty() {
        writeln!(output, "No pending changes to review.").map_err(|e| e.to_string())?;
        return Ok(());
    }

    for rec in pending_servers {
        render_server_diff(&rec, output)?;
        match prompt_decision(input, output)? {
            Decision::Approve => {
                let expected = rec.pending_hash.as_deref().ok_or_else(|| {
                    format!(
                        "server '{}' is missing a pending hash; rerun 'kalari review'",
                        rec.server_name
                    )
                })?;
                db.approve_server_command_change(&rec.server_name, expected)
                    .map_err(|err| err.to_string())?;
                writeln!(output, "Approved command change for '{}'.", rec.server_name)
                    .map_err(|e| e.to_string())?;
            }
            Decision::Reject => {
                db.reject_server_command_change(&rec.server_name)
                    .map_err(|err| err.to_string())?;
                writeln!(output, "Rejected command change for '{}'.", rec.server_name)
                    .map_err(|e| e.to_string())?;
            }
            Decision::Skip => {
                writeln!(output, "Skipped '{}'.", rec.server_name).map_err(|e| e.to_string())?;
            }
        }
    }

    for rec in pending_tools {
        render_tool_diff(&rec, output)?;
        match prompt_decision(input, output)? {
            Decision::Approve => {
                let expected = rec.pending_hash.as_deref().ok_or_else(|| {
                    format!(
                        "tool '{}__{}' is missing a pending hash; rerun 'kalari review'",
                        rec.server_name, rec.tool_name
                    )
                })?;
                db.approve_tool_change(&rec.server_name, &rec.tool_name, expected)
                    .map_err(|err| err.to_string())?;
                writeln!(
                    output,
                    "Approved tool '{}__{}'.",
                    rec.server_name, rec.tool_name
                )
                .map_err(|e| e.to_string())?;
            }
            Decision::Reject => {
                db.reject_tool_change(&rec.server_name, &rec.tool_name)
                    .map_err(|err| err.to_string())?;
                writeln!(
                    output,
                    "Rejected tool '{}__{}'.",
                    rec.server_name, rec.tool_name
                )
                .map_err(|e| e.to_string())?;
            }
            Decision::Skip => {
                writeln!(
                    output,
                    "Skipped tool '{}__{}'.",
                    rec.server_name, rec.tool_name
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }

    Ok(())
}
