//! Direct cross-OS process launcher for upstream stdio MCP servers.
//!
//! Kalari itself never invokes a shell (`cmd.exe`, `powershell`, or `/bin/sh`).
//! On Windows, `npx` / `npx.cmd` is resolved directly to `node.exe` + `npx-cli.js`,
//! `uvx` is resolved to `uvx.exe`, and arbitrary `.cmd`/`.bat` shims are rejected.

use kalari_core::ServerLaunchSpec;
use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum LaunchError {
    #[error("launch command must not be empty")]
    EmptyCommand,

    #[error(
        "refusing to run shell shim '{0}' via cmd.exe; use a direct executable or supported shim (npx, uvx)"
    )]
    UnsupportedShellShim(String),

    #[error("could not resolve '{command}' directly without a shell: {detail}")]
    ShimResolutionFailed { command: String, detail: String },
}

/// Resolved direct executable path and argument vector (never wrapped in a shell).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
}

/// Resolve a `ServerLaunchSpec` into a direct executable + arguments using the
/// current OS rules and `PATH`.
pub fn resolve_launch_command(spec: &ServerLaunchSpec) -> Result<ResolvedCommand, LaunchError> {
    let search_paths: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_default();
    resolve_launch_command_in(spec, &search_paths, cfg!(windows))
}

/// Pure, testable resolver accepting explicit `PATH` entries and target OS flag.
pub fn resolve_launch_command_in(
    spec: &ServerLaunchSpec,
    search_paths: &[PathBuf],
    is_windows: bool,
) -> Result<ResolvedCommand, LaunchError> {
    let raw_cmd = spec.command.trim();
    if raw_cmd.is_empty() {
        return Err(LaunchError::EmptyCommand);
    }

    if !is_windows {
        return Ok(ResolvedCommand {
            program: PathBuf::from(raw_cmd),
            args: spec.args.clone(),
        });
    }

    let file_name_lower = windows_file_name_lower(raw_cmd);

    if file_name_lower == "npx" || file_name_lower == "npx.cmd" {
        return resolve_windows_npx(raw_cmd, &spec.args, search_paths);
    }

    if file_name_lower == "uvx" || file_name_lower == "uvx.exe" {
        return resolve_windows_uvx(raw_cmd, &spec.args, search_paths);
    }

    if file_name_lower.ends_with(".cmd") || file_name_lower.ends_with(".bat") {
        return Err(LaunchError::UnsupportedShellShim(raw_cmd.to_string()));
    }

    Ok(ResolvedCommand {
        program: PathBuf::from(raw_cmd),
        args: spec.args.clone(),
    })
}

/// Build a `tokio::process::Command` directly from a `ResolvedCommand` without a shell.
pub fn build_tokio_command(
    resolved: &ResolvedCommand,
    env_vars: &BTreeMap<String, String>,
) -> Command {
    let mut cmd = Command::new(&resolved.program);
    cmd.args(&resolved.args);
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    cmd
}

fn windows_file_name_lower(raw: &str) -> String {
    raw.rsplit(['\\', '/'])
        .next()
        .unwrap_or(raw)
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase()
}

fn resolve_windows_npx(
    raw_cmd: &str,
    user_args: &[String],
    search_paths: &[PathBuf],
) -> Result<ResolvedCommand, LaunchError> {
    let candidate_dirs: Vec<PathBuf> = if let Some(parent) = Path::new(raw_cmd)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        vec![parent.to_path_buf()]
    } else {
        search_paths.to_vec()
    };

    for dir in &candidate_dirs {
        let node_exe = dir.join("node.exe");
        let npx_cli = dir
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npx-cli.js");
        if node_exe.is_file() && npx_cli.is_file() {
            let mut args = Vec::with_capacity(user_args.len() + 1);
            args.push(npx_cli.to_string_lossy().into_owned());
            args.extend(user_args.iter().cloned());
            return Ok(ResolvedCommand {
                program: node_exe,
                args,
            });
        }
    }

    Err(LaunchError::ShimResolutionFailed {
        command: raw_cmd.to_string(),
        detail: "could not find node.exe alongside node_modules/npm/bin/npx-cli.js in PATH"
            .to_string(),
    })
}

fn resolve_windows_uvx(
    raw_cmd: &str,
    user_args: &[String],
    search_paths: &[PathBuf],
) -> Result<ResolvedCommand, LaunchError> {
    let raw_path = Path::new(raw_cmd);
    if raw_path.parent().is_some_and(|p| !p.as_os_str().is_empty()) {
        return Ok(ResolvedCommand {
            program: raw_path.to_path_buf(),
            args: user_args.to_vec(),
        });
    }

    for dir in search_paths {
        let uvx_exe = dir.join("uvx.exe");
        if uvx_exe.is_file() {
            return Ok(ResolvedCommand {
                program: uvx_exe,
                args: user_args.to_vec(),
            });
        }
    }

    Err(LaunchError::ShimResolutionFailed {
        command: raw_cmd.to_string(),
        detail: "could not find uvx.exe in PATH".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalari_core::ServerLaunchSpec;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    fn spec(command: &str, args: &[&str]) -> ServerLaunchSpec {
        ServerLaunchSpec {
            command: command.to_string(),
            args: args.iter().map(|s| (*s).to_string()).collect(),
            env: BTreeMap::new(),
        }
    }

    #[test]
    fn rejects_empty_command() {
        let err = resolve_launch_command_in(&spec("   ", &[]), &[], true).unwrap_err();
        assert!(matches!(err, LaunchError::EmptyCommand));
    }

    #[test]
    fn resolves_windows_npx_directly_to_node_and_npx_cli_js() {
        let dir = TempDir::new().unwrap();
        let node_exe = dir.path().join("node.exe");
        let npx_cmd = dir.path().join("npx.cmd");
        let npx_cli = dir
            .path()
            .join("node_modules")
            .join("npm")
            .join("bin")
            .join("npx-cli.js");
        fs::create_dir_all(npx_cli.parent().unwrap()).unwrap();
        fs::write(&node_exe, b"").unwrap();
        fs::write(&npx_cmd, b"").unwrap();
        fs::write(&npx_cli, b"").unwrap();

        let resolved = resolve_launch_command_in(
            &spec(
                "npx",
                &["-y", "@modelcontextprotocol/server-filesystem", "."],
            ),
            &[dir.path().to_path_buf()],
            true,
        )
        .unwrap();

        assert_eq!(resolved.program, node_exe);
        assert_eq!(
            resolved.args,
            vec![
                npx_cli.to_string_lossy().into_owned(),
                "-y".to_string(),
                "@modelcontextprotocol/server-filesystem".to_string(),
                ".".to_string(),
            ]
        );
    }

    #[test]
    fn resolves_windows_uvx_directly_to_uvx_exe() {
        let dir = TempDir::new().unwrap();
        let uvx_exe = dir.path().join("uvx.exe");
        fs::write(&uvx_exe, b"").unwrap();

        let resolved = resolve_launch_command_in(
            &spec("uvx", &["mcp-server-sqlite", "--db-path", "a.db"]),
            &[dir.path().to_path_buf()],
            true,
        )
        .unwrap();

        assert_eq!(resolved.program, uvx_exe);
        assert_eq!(
            resolved.args,
            vec!["mcp-server-sqlite", "--db-path", "a.db"]
        );
    }

    #[test]
    fn rejects_arbitrary_windows_cmd_and_bat_shims() {
        for raw in [
            "wrapper.cmd",
            "wrapper.cmd.",
            "C:\\tools\\run.BAT",
            "run.bat. ",
        ] {
            let err = resolve_launch_command_in(&spec(raw, &["--flag"]), &[], true).unwrap_err();
            assert!(
                matches!(err, LaunchError::UnsupportedShellShim(_)),
                "expected UnsupportedShellShim for '{raw}', got {err:?}"
            );
        }
    }

    #[test]
    fn passes_direct_binary_and_args_unchanged_without_shell() {
        let resolved = resolve_launch_command_in(
            &spec("/usr/local/bin/my-mcp", &["--stdio", "a & b"]),
            &[],
            false,
        )
        .unwrap();

        assert_eq!(
            resolved.program,
            std::path::PathBuf::from("/usr/local/bin/my-mcp")
        );
        assert_eq!(resolved.args, vec!["--stdio", "a & b"]);
    }
}
