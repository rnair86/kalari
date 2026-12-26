use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    name = "kalari",
    version,
    about = "Lightweight local runtime for coding agent MCP tools and skills"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run per-session Passthrough stdio MCP server.
    Serve {
        /// Project root path recorded in audit events (defaults to current working directory).
        #[arg(long)]
        project: Option<PathBuf>,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and OS default).
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

fn resolve_db_path(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Some(env_path) = std::env::var_os("KALARI_DB_PATH")
        && !env_path.is_empty()
    {
        return PathBuf::from(env_path);
    }

    #[cfg(windows)]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("kalari")
            .join("kalari.db");
    }

    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("kalari").join("kalari.db");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("kalari")
                .join("kalari.db");
        }
    }

    PathBuf::from("kalari.db")
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Serve {
            project: _project,
            db,
        }) => {
            let db_path = resolve_db_path(db);
            if let Some(parent) = db_path.parent()
                && !parent.as_os_str().is_empty()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                eprintln!(
                    "kalari serve: failed to create database directory '{}': {err}",
                    parent.display()
                );
                return ExitCode::FAILURE;
            }
            if let Err(err) = kalari_mcp::server::serve_stdio(db_path).await {
                eprintln!("kalari serve: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        None => ExitCode::SUCCESS,
    }
}
