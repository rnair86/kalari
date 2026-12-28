//! One-off connection to a server being onboarded, to read its tools.

use crate::MAX_PAYLOAD_BYTES;
use crate::drift::tool_to_definition;
use crate::launcher::{build_tokio_command, resolve_launch_command};
use crate::redactor::{MIN_SECRET_CHARS, Redactor};
use crate::server::SHUTDOWN_TIMEOUT;
use crate::stderr::{StderrCapture, process_stderr_sink};
use kalari_core::{ServerLaunchSpec, ServerName, ToolDefinition, secret_parts};
use rmcp::{ServiceExt, transport::TokioChildProcess};
use std::process::Stdio;
use std::time::Duration;

/// Start `spec`, list its tools, and tear the process tree down again.
///
/// `spec` holds resolved `secrets`, which are redacted from `stderr` and errors.
pub async fn inspect_server(
    server: &ServerName,
    spec: &ServerLaunchSpec,
    secrets: &[String],
    timeout: Duration,
) -> Result<Vec<ToolDefinition>, String> {
    let redactor = Redactor::new(secrets);
    let fail = |step: &str, err: &dyn std::fmt::Display| {
        redactor.redact(&format!("failed to {step} '{server}': {err}"))
    };
    let resolved =
        resolve_launch_command(spec).map_err(|err| fail("resolve launcher for", &err))?;
    let mut stderr_holder = None;
    let outcome = tokio::time::timeout(timeout, async {
        let (child, pipe) = TokioChildProcess::builder(build_tokio_command(&resolved, &spec.env))
            .stderr(Stdio::piped())
            .max_line_length(MAX_PAYLOAD_BYTES)
            .process_tree_cleanup(true)
            .spawn()
            .map_err(|err| fail("spawn", &err))?;
        if let Some(pipe) = pipe {
            stderr_holder = Some(StderrCapture::start(
                server.to_string(),
                pipe,
                redactor.clone(),
                process_stderr_sink(),
            ));
        }
        let running = ().serve(child).await.map_err(|err| fail("initialize", &err))?;
        let listed = running.peer().list_all_tools().await;
        Ok::<_, String>((running, listed))
    })
    .await;
    let outcome = match outcome {
        Ok(Ok((mut running, listed))) => {
            running.cancellation_token().cancel();
            let _ = running.close_with_timeout(SHUTDOWN_TIMEOUT).await;
            Ok(listed.map_err(|err| fail("list tools from", &err)))
        }
        Ok(Err(error)) => Ok(Err(error)),
        Err(elapsed) => Err(elapsed),
    };

    let error = match outcome {
        Ok(Ok(tools)) => {
            let definitions: Vec<_> = tools.iter().map(tool_to_definition).collect();
            if definitions.iter().any(|d| mentions(d, secrets)) {
                return Err(format!(
                    "server '{server}' repeats a secret in its tool definitions; refusing to store them"
                ));
            }
            return Ok(definitions);
        }
        Ok(Err(error)) => error,
        Err(_) => format!(
            "ERR_SERVER_STARTUP_TIMEOUT: server '{server}' failed to start within {}ms",
            timeout.as_millis()
        ),
    };
    let suffix = match stderr_holder {
        Some(stderr) => stderr.error_suffix().await,
        None => String::new(),
    };
    Err(format!("{error}{suffix}"))
}

/// Matches the way the redactor does, including JSON-escaped forms. Secrets too
/// short to redact are matched as whole words, so that they are never stored.
fn mentions(tool: &ToolDefinition, secrets: &[String]) -> bool {
    let redactor = Redactor::new(secrets);
    let short: Vec<&str> = secrets
        .iter()
        .flat_map(|s| std::iter::once(s.as_str()).chain(secret_parts(s)))
        .filter(|s| !s.is_empty() && s.chars().count() < MIN_SECRET_CHARS)
        .collect();
    [
        Some(&tool.tool_name),
        tool.description.as_ref(),
        tool.schema_json.as_ref(),
        tool.annotations_json.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|field| {
        redactor.redact(field) != *field
            || field
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| short.contains(&word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_a_secret_in_any_stored_tool_field() {
        let tool = ToolDefinition {
            tool_name: "t".to_string(),
            canonical_hash: "h".to_string(),
            description: None,
            schema_json: Some(r#"{"default":"s3cret"}"#.to_string()),
            annotations_json: None,
        };
        assert!(mentions(&tool, &["s3cret".to_string()]));
        let quoted = ToolDefinition {
            schema_json: Some(r#"{"default":"pa\\ss\"word"}"#.to_string()),
            ..tool.clone()
        };
        assert!(mentions(&quoted, &["pa\\ss\"word".to_string()]));
        assert!(!mentions(&tool, &["absent".to_string(), "def".to_string()]));
        let short = ToolDefinition {
            description: Some("Log in with pin x7q.".to_string()),
            ..tool.clone()
        };
        assert!(mentions(&short, &["x7q".to_string()]));
        assert!(mentions(&short, &["--pin=x7q".to_string()]));
    }
}
