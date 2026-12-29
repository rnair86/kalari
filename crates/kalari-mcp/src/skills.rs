//! The `load_skill` tool: serves installed skill files from the content store.

use crate::MAX_PAYLOAD_BYTES;
use crate::audit::record_skill_load;
use crate::naming::CatalogEntry;
use crate::server::{KalariServer, blocked};
use kalari_core::{
    ActivityOutcome, Effect, InstalledSkill, PermissionsConfig, RESERVED_SERVER_NAME, ServerName,
    SkillCatalog, evaluate_rule, extract_arg_names_json, frontmatter,
};
use rmcp::{
    ErrorData as McpError, RoleServer,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject, Tool,
        ToolAnnotations,
    },
    service::RequestContext,
};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub(crate) const LOAD_SKILL: &str = "load_skill";

/// Character budget for the tool description, which lists installed skills.
const DESCRIPTION_BUDGET: usize = 2000;
const SUMMARY_CHARS: usize = 160;
const MAX_LISTED_FILES: usize = 1000;

pub(crate) struct Skills {
    pub(crate) catalog: Arc<dyn SkillCatalog>,
    pub(crate) root: PathBuf,
}

/// `kalari__load_skill` is the name permission rules and approvals use.
fn permission_entry() -> Result<CatalogEntry, McpError> {
    Ok(CatalogEntry {
        exposed_name: LOAD_SKILL.to_string(),
        server_name: ServerName::parse(RESERVED_SERVER_NAME)
            .map_err(|err| McpError::internal_error(err.to_string(), None))?,
        original_tool_name: LOAD_SKILL.to_string(),
        description: None,
        schema_json: None,
        annotations_json: None,
    })
}

fn skill_dir(root: &Path, skill: &InstalledSkill) -> PathBuf {
    root.join(&skill.active_digest)
}

impl Skills {
    fn format_skill_list(&self, header: &str, skills: &[InstalledSkill]) -> String {
        let mut text = header.to_string();
        // Room for the closing "and N more" line.
        let limit = DESCRIPTION_BUDGET - 60;
        let names: usize = skills
            .iter()
            .map(|skill| skill.skill_name.chars().count() + "\n- : ".len())
            .sum();
        let spare = limit.saturating_sub(text.chars().count() + names);
        let per_summary = (spare / skills.len().max(1)).min(SUMMARY_CHARS);
        for (index, skill) in skills.iter().enumerate() {
            let summary: String = if per_summary == 0 {
                String::new()
            } else {
                let body = fs::read_to_string(skill_dir(&self.root, skill).join("SKILL.md"))
                    .unwrap_or_default();
                frontmatter(&body)
                    .1
                    .unwrap_or_default()
                    .chars()
                    .take(per_summary)
                    .collect()
            };
            let line = format!("\n- {}: {summary}", skill.skill_name);
            if text.chars().count() + line.chars().count() > limit {
                text.push_str(&format!("\n- and {} more", skills.len() - index));
                break;
            }
            text.push_str(&line);
        }
        text
    }

    /// MCP `InitializeResult.instructions` listing installed skills, or `None` when empty/unreadable.
    pub(crate) fn instructions(&self) -> Option<String> {
        let skills = match self.list() {
            Ok(skills) => skills,
            Err(err) => {
                eprintln!("kalari serve: cannot list skills: {}", err.message);
                return None;
            }
        };
        if skills.is_empty() {
            return None;
        }
        Some(self.format_skill_list(
            "Kalari has installed skills. When one fits the task, load it with Kalari's load_skill tool:",
            &skills,
        ))
    }

    /// The tool as listed, with one line per installed skill within the budget.
    pub(crate) fn tool(&self) -> Result<Tool, McpError> {
        let skills = self.list()?;
        let header = "Load an installed skill's instructions (SKILL.md), or one of its files. Installed skills:";
        let description = if skills.is_empty() {
            format!("{header} none.")
        } else {
            self.format_skill_list(header, &skills)
        };

        let mut schema = JsonObject::new();
        schema.insert("type".to_string(), "object".into());
        schema.insert(
            "properties".to_string(),
            serde_json::json!({
                "name": { "type": "string", "description": "Installed skill name" },
                "file": { "type": "string", "description": "File inside the skill; defaults to SKILL.md" }
            }),
        );
        schema.insert("required".to_string(), serde_json::json!(["name"]));
        let mut tool = Tool::new(LOAD_SKILL, description, Arc::new(schema));
        tool.annotations = Some(ToolAnnotations::new().read_only(true));
        Ok(tool)
    }

    fn list(&self) -> Result<Vec<InstalledSkill>, McpError> {
        self.catalog
            .list_skills()
            .map_err(|err| McpError::internal_error(err.to_string(), None))
    }

    /// `SKILL.md` plus a file listing, or only the requested `file`.
    fn read(&self, name: &str, file: Option<&str>) -> Result<Vec<ContentBlock>, McpError> {
        let skill = self
            .list()?
            .into_iter()
            .find(|skill| skill.skill_name == name)
            .ok_or_else(|| McpError::invalid_params("unknown skill", None))?;
        let dir = skill_dir(&self.root, &skill);
        let text = read_inside(&dir, file.unwrap_or("SKILL.md"))?;
        let mut content = vec![ContentBlock::text(text)];
        if file.is_none() {
            let mut files = list_files(&dir);
            files.sort();
            content.push(ContentBlock::text(format!(
                "\nFiles in this skill (load one with the `file` argument):\n{}",
                files.join("\n")
            )));
        }
        Ok(content)
    }
}

/// Read a UTF-8 file that stays inside `dir` after links are resolved.
fn read_inside(dir: &Path, file: &str) -> Result<String, McpError> {
    let refused = || McpError::invalid_params("no such file in this skill", None);
    let relative = Path::new(file);
    let plain = !file.contains('\\')
        && relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)));
    if file.is_empty() || !plain {
        return Err(refused());
    }
    let root = dir.canonicalize().map_err(|_| refused())?;
    let path = root.join(relative).canonicalize().map_err(|_| refused())?;
    if !path.starts_with(&root) || !path.is_file() {
        return Err(refused());
    }
    let size = fs::metadata(&path).map_err(|_| refused())?.len();
    if size > MAX_PAYLOAD_BYTES as u64 {
        return Err(blocked("ERR_PAYLOAD_TOO_LARGE", "the file is too large"));
    }
    fs::read_to_string(&path)
        .map_err(|_| McpError::invalid_params("the file is not UTF-8 text", None))
}

fn list_files(dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(current).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            } else if let Ok(relative) = entry.path().strip_prefix(dir)
                && files.len() < MAX_LISTED_FILES
            {
                files.push(relative.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    files
}

impl KalariServer {
    /// Default `allow`; rules matching `kalari__load_skill` still apply.
    async fn skill_effect(&self) -> Result<Effect, McpError> {
        let config = self.current_config().await?;
        let permissions = PermissionsConfig {
            default: Effect::Allow,
            rules: config.permissions.rules.clone(),
        };
        Ok(evaluate_rule(
            &permission_entry()?.original_name(),
            &permissions,
        ))
    }

    pub(crate) async fn load_skill(
        &self,
        skills: Arc<Skills>,
        request: &CallToolRequestParams,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let argument = |key: &str| {
            request
                .arguments
                .as_ref()
                .and_then(|args| args.get(key))
                .map(|value| {
                    value.as_str().map(str::to_string).ok_or_else(|| {
                        McpError::invalid_params("'name' and 'file' must be strings", None)
                    })
                })
                .transpose()
        };
        let name = argument("name")?
            .ok_or_else(|| McpError::invalid_params("'name' is required", None))?;
        let file = argument("file")?;
        // Only an installed name is written to history.
        let lookup = Arc::clone(&skills);
        let wanted = name.clone();
        let installed = tokio::task::spawn_blocking(move || {
            Ok::<_, McpError>(lookup.list()?.iter().any(|s| s.skill_name == wanted))
        })
        .await
        .map_err(|err| McpError::internal_error(format!("skill task failed: {err}"), None))??;
        if !installed {
            return Err(McpError::invalid_params("unknown skill", None));
        }
        let mut known = request.arguments.clone().unwrap_or_default();
        known.retain(|key, _| key == "name" || key == "file");
        let arg_names = extract_arg_names_json(Some(&known));
        let record = |decision, outcome, error_code| {
            record_skill_load(
                self.history(),
                self.session_id(),
                self.project_root(),
                &name,
                &arg_names,
                decision,
                outcome,
                error_code,
            )
        };

        let effect = self.skill_effect().await?;
        if effect == Effect::Deny {
            record("deny", ActivityOutcome::Blocked, Some("ERR_TOOL_DENIED")).await;
            return Err(blocked(
                "ERR_TOOL_DENIED",
                "'kalari__load_skill' is denied by a permission rule",
            ));
        }
        if effect == Effect::Ask {
            let entry = permission_entry()?;
            match self.request_approval(&entry, request, context).await {
                Ok(Some(input_required)) => {
                    return Ok(CallToolResponse::InputRequired(input_required));
                }
                Ok(None) => {}
                Err(err) => {
                    record(
                        "ask",
                        ActivityOutcome::Blocked,
                        Some("ERR_APPROVAL_REQUIRED"),
                    )
                    .await;
                    return Err(err);
                }
            }
            // A deny rule added while the approval was open still wins.
            if self.skill_effect().await? == Effect::Deny {
                record("ask", ActivityOutcome::Blocked, Some("ERR_TOOL_DENIED")).await;
                return Err(blocked(
                    "ERR_TOOL_DENIED",
                    "'kalari__load_skill' is denied by a permission rule",
                ));
            }
        }

        let decision = effect.as_str();
        let wanted = name.clone();
        let content = tokio::task::spawn_blocking(move || skills.read(&wanted, file.as_deref()))
            .await
            .map_err(|err| McpError::internal_error(format!("skill task failed: {err}"), None))?;
        match content {
            Ok(content) => {
                record(decision, ActivityOutcome::Ok, None).await;
                Ok(CallToolResponse::Complete(CallToolResult::success(content)))
            }
            Err(err) => {
                record(decision, ActivityOutcome::Error, Some("ERR_SKILL_FILE")).await;
                Err(err)
            }
        }
    }
}
