use clap::{Parser, Subcommand};
use kalari_cli::adapters::{self, BypassContext, ConnectRequest, RestoreRequest, state_dir_for};
use kalari_cli::cmd_add::{AddRequest, run_add};
use kalari_cli::cmd_connect::{run_connect, run_disconnect};
use kalari_cli::cmd_doctor::{DoctorRequest, report_storage, run_doctor};
use kalari_cli::cmd_skill::{
    AddSkillRequest, SkillAction, is_skill_source, run_add_skill, run_skill,
};
use kalari_cli::migration::{
    PreviewRequest, check_default_interrupted_operation, check_interrupted_operation,
    run_migration, run_preview, run_resume, run_rollback,
};
use kalari_cli::paths::{DbOrigin, create_parent_dir, select_db};
use kalari_cli::{cmd_history, cmd_review};
use kalari_core::{DEFAULT_RETENTION_DAYS, HistoryStore};
use kalari_skills::github::GitHubFetcher;
use kalari_skills::store::SkillStore;
use kalari_storage::{
    ConfigSource, Lease, OsKeychainStore, SqliteCatalogStore, SqliteHistoryStore,
    SqliteSkillCatalog,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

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
    /// Review and add an MCP server or a skill.
    Add {
        /// Server JSON or its file path; or a skill as `owner/repo`, a GitHub
        /// URL, or an `npx skills add` command (parsed, never run).
        source: String,

        /// Name to add the server under.
        #[arg(long = "as", value_name = "ALIAS")]
        alias: Option<String>,

        /// Skill to install from a repository that holds several.
        #[arg(long)]
        skill: Option<String>,

        /// Install every matching skill in a repository (up to 500 per run).
        #[arg(long, conflicts_with_all = ["skill", "alias"])]
        all: bool,

        /// Accept the command and proposed rules without asking.
        #[arg(long)]
        yes: bool,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Run per-session Passthrough stdio MCP server.
    Serve {
        /// Project root path recorded in local audit history (defaults to enclosing git root or cwd).
        #[arg(long)]
        project: Option<PathBuf>,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        /// Permission rules are read from `config.toml` in the same directory.
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Inspect and approve or reject held server commands and tool changes.
    Review {
        /// Optional server name filter.
        server: Option<String>,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Manage installed skills.
    Skill {
        #[command(subcommand)]
        command: SkillCommand,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long, global = true)]
        db: Option<PathBuf>,
    },

    /// Inspect local tool call and approval history.
    History {
        /// Show the most recent N events.
        #[arg(long)]
        tail: Option<usize>,

        /// Filter history to a single server name.
        #[arg(long)]
        server: Option<String>,

        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Wire a project-local agent config to `kalari serve`.
    Connect {
        /// Agent to connect: `claude-code`, `muse-code` or `opencode`.
        agent: String,
        /// Project root directory (defaults to enclosing git root or cwd).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Apply the previewed change without asking.
        #[arg(long)]
        yes: bool,
        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Restore a project-local agent config created by `kalari connect`.
    Disconnect {
        /// Agent to restore: `claude-code`, `muse-code` or `opencode`.
        agent: String,
        /// Restore the saved configuration.
        #[arg(long)]
        restore: bool,
        /// Project root directory (defaults to enclosing git root or cwd).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },

    /// Move an earlier installation to `~/.kalari`.
    MigrateData {
        /// List what would move and what blocks it, without changing anything.
        #[arg(long, conflicts_with_all = ["resume", "rollback", "yes"])]
        dry_run: bool,
        /// Resume an interrupted migration from its durable journal.
        #[arg(long, conflicts_with_all = ["dry_run", "rollback", "from", "yes"])]
        resume: bool,
        /// Roll back an interrupted migration and compensate verified edits.
        #[arg(long, conflicts_with_all = ["dry_run", "resume", "from", "yes"])]
        rollback: bool,
        /// Apply the previewed migration without asking.
        #[arg(long, conflicts_with_all = ["dry_run", "resume", "rollback"])]
        yes: bool,
        /// Absolute path of the database to move (defaults to the location
        /// used by earlier releases).
        #[arg(long, value_name = "ABSOLUTE_DB")]
        from: Option<PathBuf>,
    },

    /// Show the database in use, then audit keychain health, config.toml, and
    /// bypassing agent server entries.
    Doctor {
        /// Project root directory (defaults to enclosing git root or cwd).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Path to the Kalari SQLite database (overrides KALARI_DB_PATH and the default location).
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum SkillCommand {
    /// List installed skills and their pinned commits.
    List,
    /// Review and apply the newest commit of one or all skills.
    Update {
        name: Option<String>,
        /// Apply without asking.
        #[arg(long)]
        yes: bool,
    },
    /// Serve an earlier installed version.
    Rollback {
        name: String,
        /// Commit SHA or prefix; defaults to the previous version.
        commit: Option<String>,
    },
    /// Uninstall a skill.
    Remove { name: String },
}

impl From<SkillCommand> for SkillAction {
    fn from(command: SkillCommand) -> Self {
        match command {
            SkillCommand::List => Self::List,
            SkillCommand::Update { name, yes } => Self::Update { name, yes },
            SkillCommand::Rollback { name, commit } => Self::Rollback { name, commit },
            SkillCommand::Remove { name } => Self::Remove { name },
        }
    }
}

fn resolve_project_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return PathBuf::new();
    };
    for ancestor in cwd.ancestors() {
        if ancestor.join(".git").exists() {
            return ancestor.to_path_buf();
        }
    }
    cwd
}

/// Choose the database, verify no interrupted migration blocks it, and keep
/// its folder from being migrated for as long as the returned lease lives.
fn open_installation(db: Option<PathBuf>) -> Result<(PathBuf, Lease), String> {
    check_default_interrupted_operation(db.as_deref())?;
    let selection = select_db(db)?;
    let explicit_override = matches!(selection.origin, DbOrigin::Flag | DbOrigin::Environment);
    check_interrupted_operation(&selection.path, explicit_override)?;
    let db_path = create_parent_dir(selection.path)?;
    let lease = Lease::shared(&db_path).map_err(|err| err.to_string())?;
    check_interrupted_operation(&db_path, explicit_override)?;
    Ok((db_path, lease))
}

/// Resolve the database for read-oriented commands and reject interrupted or
/// corrupt migration state before dispatching.
fn select_ready_db(db: Option<PathBuf>) -> Result<kalari_cli::paths::DbSelection, String> {
    check_default_interrupted_operation(db.as_deref())?;
    let selection = select_db(db)?;
    let explicit_override = matches!(selection.origin, DbOrigin::Flag | DbOrigin::Environment);
    check_interrupted_operation(&selection.path, explicit_override)?;
    Ok(selection)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Add {
            source,
            alias,
            skill,
            all,
            yes,
            db,
        }) => {
            let (db_path, _lease) = match open_installation(db) {
                Ok(opened) => opened,
                Err(msg) => {
                    eprintln!("kalari add: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let mut input = std::io::stdin().lock();
            let mut output = std::io::stdout();
            if is_skill_source(&source) {
                let request = AddSkillRequest {
                    source: &source,
                    alias: alias.as_deref(),
                    skill: skill.as_deref(),
                    all,
                    assume_yes: yes,
                    db_path: &db_path,
                };
                let result = match GitHubFetcher::new() {
                    Ok(fetcher) => run_add_skill(&request, &fetcher, &mut input, &mut output).await,
                    Err(err) => Err(err.to_string()),
                };
                if let Err(err) = result {
                    eprintln!("kalari add: {err}");
                    return ExitCode::FAILURE;
                }
                return ExitCode::SUCCESS;
            }
            if skill.is_some() {
                eprintln!("kalari add: --skill applies only to skill sources");
                return ExitCode::FAILURE;
            }
            if all {
                eprintln!("kalari add: --all applies only to skill sources");
                return ExitCode::FAILURE;
            }
            let request = AddRequest {
                source: &source,
                alias: alias.as_deref(),
                assume_yes: yes,
                db_path: &db_path,
            };
            if let Err(err) = run_add(&request, &OsKeychainStore, &mut input, &mut output).await {
                eprintln!("kalari add: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Serve { project, db }) => {
            let (db_path, _lease) = match open_installation(db) {
                Ok(opened) => opened,
                Err(msg) => {
                    eprintln!("kalari serve: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let state_dir = state_dir_for(&db_path).to_path_buf();
            let config = match ConfigSource::open(db_path.with_file_name("config.toml")) {
                Ok(config) => config,
                Err(err) => {
                    eprintln!("kalari serve: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let store = Arc::new(SqliteCatalogStore::new(db_path.clone()));
            let skills_root = SkillStore::root_for(&db_path);
            let skills = Arc::new(SqliteSkillCatalog::new(db_path.clone()));
            let had_database = db_path.exists();
            let history = Arc::new(SqliteHistoryStore::new(db_path.clone()));
            let retention_days = config
                .current()
                .map(|c| c.retention_days)
                .unwrap_or(DEFAULT_RETENTION_DAYS);
            // Startup retention pruning is best-effort so old history never blocks serving.
            if had_database {
                let _ = history.prune_older_than(retention_days);
            }
            let project_path = resolve_project_root(project);
            let project_root = project_path.to_string_lossy().into_owned();
            let home = adapters::home_dir_from_env();
            let opencode_dir = adapters::opencode_config_dir_from_env(home.as_deref());
            let muse_dir = adapters::muse_config_dir_from_env(home.as_deref());
            let bypass_warnings = {
                let trusted_exe = std::env::current_exe().ok();
                let context = BypassContext {
                    project_root: &project_path,
                    state_dir: &state_dir,
                    home: home.as_deref(),
                    opencode_config_dir: opencode_dir.as_deref(),
                    muse_config_dir: muse_dir.as_deref(),
                    db_path: Some(&db_path),
                    exe: trusted_exe.as_deref(),
                };
                adapters::bypass_warnings(&context)
            };
            let serve_options = kalari_mcp::server::ServeOptions {
                project_root,
                startup_warnings: bypass_warnings,
            };
            if let Err(err) = kalari_mcp::server::serve_stdio_with_history(
                store,
                Arc::new(config),
                Arc::new(OsKeychainStore),
                history,
                serve_options,
                skills,
                skills_root,
            )
            .await
            {
                eprintln!("kalari serve: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Review { server, db }) => {
            let db_path = match select_ready_db(db) {
                Ok(selection) => selection.path,
                Err(msg) => {
                    eprintln!("kalari review: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let mut input = stdin.lock();
            let mut output = stdout.lock();
            if let Err(err) =
                cmd_review::run_review(&db_path, server.as_deref(), &mut input, &mut output)
            {
                eprintln!("kalari review: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Skill { command, db }) => {
            let (db_path, _lease) = match open_installation(db) {
                Ok(opened) => opened,
                Err(msg) => {
                    eprintln!("kalari skill: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let mut input = std::io::stdin().lock();
            let mut output = std::io::stdout();
            let result = match GitHubFetcher::new() {
                Ok(fetcher) => {
                    run_skill(&command.into(), &db_path, &fetcher, &mut input, &mut output).await
                }
                Err(err) => Err(err.to_string()),
            };
            if let Err(err) = result {
                eprintln!("kalari skill: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::History { tail, server, db }) => {
            let db_path = match select_ready_db(db) {
                Ok(selection) => selection.path,
                Err(msg) => {
                    eprintln!("kalari history: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let stdout = std::io::stdout();
            let mut output = stdout.lock();
            if let Err(err) =
                cmd_history::run_history(&db_path, tail, server.as_deref(), &mut output)
            {
                eprintln!("kalari history: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Connect {
            agent,
            project,
            yes,
            db,
        }) => {
            let (db_path, _lease) = match open_installation(db) {
                Ok(opened) => opened,
                Err(msg) => {
                    eprintln!("kalari connect: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let project_root = resolve_project_root(project);
            let state_dir = state_dir_for(&db_path);
            let exe = match std::env::current_exe() {
                Ok(path) => path,
                Err(err) => {
                    eprintln!("kalari connect: cannot locate kalari executable: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let store = OsKeychainStore;
            let request = ConnectRequest {
                project_root: &project_root,
                state_dir,
                db_path: &db_path,
                exe: &exe,
                store: &store,
                assume_yes: yes,
            };
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let mut input = stdin.lock();
            let mut output = stdout.lock();
            if let Err(err) = run_connect(&agent, &request, &mut input, &mut output) {
                eprintln!("kalari connect: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Disconnect {
            agent,
            restore,
            project,
            db,
        }) => {
            if !restore {
                eprintln!("kalari disconnect: pass --restore to restore the saved configuration");
                return ExitCode::FAILURE;
            }
            let (db_path, _lease) = match open_installation(db) {
                Ok(opened) => opened,
                Err(msg) => {
                    eprintln!("kalari disconnect: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let project_root = resolve_project_root(project);
            let state_dir = state_dir_for(&db_path);
            let store = OsKeychainStore;
            let request = RestoreRequest {
                project_root: &project_root,
                state_dir,
                store: &store,
            };
            let stdin = std::io::stdin();
            let stdout = std::io::stdout();
            let mut input = stdin.lock();
            let mut output = stdout.lock();
            if let Err(err) = run_disconnect(&agent, restore, &request, &mut input, &mut output) {
                eprintln!("kalari disconnect: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Some(Commands::Doctor { project, db }) => {
            if let Err(msg) = check_default_interrupted_operation(db.as_deref()) {
                eprintln!("kalari doctor: {msg}");
                return ExitCode::FAILURE;
            }
            let selection = match select_db(db) {
                Ok(selection) => selection,
                Err(msg) => {
                    eprintln!("kalari doctor: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let explicit_override =
                matches!(selection.origin, DbOrigin::Flag | DbOrigin::Environment);
            let project_root = resolve_project_root(project);
            let home = adapters::home_dir_from_env();
            let opencode_dir = adapters::opencode_config_dir_from_env(home.as_deref());
            let muse_dir = adapters::muse_config_dir_from_env(home.as_deref());
            let request = DoctorRequest {
                project_root: &project_root,
                db_path: &selection.path,
                home: home.as_deref(),
                opencode_config_dir: opencode_dir.as_deref(),
                muse_config_dir: muse_dir.as_deref(),
            };
            let stdout = std::io::stdout();
            let mut output = stdout.lock();
            let result = report_storage(&selection, &mut output)
                .and_then(|()| check_interrupted_operation(&selection.path, explicit_override))
                .and_then(|()| run_doctor(&request, &OsKeychainStore, &mut output));
            match result {
                Ok(report) if report.healthy => ExitCode::SUCCESS,
                Ok(_) => ExitCode::FAILURE,
                Err(err) => {
                    eprintln!("kalari doctor: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(Commands::MigrateData {
            dry_run,
            resume,
            rollback,
            yes,
            from,
        }) => {
            let mut input = std::io::stdin().lock();
            let mut output = std::io::stdout().lock();
            let result = if resume {
                run_resume(&mut output)
            } else if rollback {
                run_rollback(&mut output)
            } else {
                let home = adapters::home_dir_from_env();
                let opencode_dir = adapters::opencode_config_dir_from_env(home.as_deref());
                let muse_dir = adapters::muse_config_dir_from_env(home.as_deref());
                let request = PreviewRequest {
                    from,
                    home: home.as_deref(),
                    opencode_config_dir: opencode_dir.as_deref(),
                    muse_config_dir: muse_dir.as_deref(),
                };
                if dry_run {
                    run_preview(&request, &mut output)
                } else {
                    run_migration(&request, yes, &mut input, &mut output)
                }
            };
            if let Err(err) = result {
                eprintln!("kalari migrate-data: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        None => ExitCode::SUCCESS,
    }
}
