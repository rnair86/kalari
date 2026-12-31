//! Commits a newly approved server to SQLite and `config.toml` together.

use crate::config::parse;
use crate::db::{Database, map_sqlite_err, now_unix_secs};
use crate::lock::{AdvisoryLock, LOCK_FILE, write_atomic};
use kalari_core::{
    Config, KalariError, Result, Rule, ServerLaunchSpec, ServerName, ToolDefinition,
    launch_command_hash,
};
use rusqlite::params;
use std::io::ErrorKind;
use std::path::Path;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, value};

/// Everything the user approved for one new server.
pub struct NewServer<'a> {
    pub name: &'a ServerName,
    /// Secrets must already be `keychain:` references.
    pub spec: &'a ServerLaunchSpec,
    pub tools: &'a [ToolDefinition],
    pub rules: &'a [Rule],
}

/// Whether `name` is already configured or approved.
pub fn server_exists(db: &Database, config_path: &Path, name: &ServerName) -> Result<bool> {
    let configured = match read(config_path)? {
        Some(contents) => parse(config_path, &contents)?.servers.contains_key(name),
        None => false,
    };
    Ok(configured || db.get_approved_server(name)?.is_some())
}

/// Save the server, its tools, and its rules under `kalari.lock`.
///
/// `before_save` runs under the lock once the name is known to be free. What it
/// returns is handed back on success and dropped, still locked, on failure.
///
/// `config.toml` is written before the database commits, so a crash in between
/// leaves a server that `serve` refuses to start rather than one without rules.
pub fn add_server<G>(
    db: &Database,
    config_path: &Path,
    server: &NewServer<'_>,
    before_save: impl FnOnce() -> Result<G>,
) -> Result<G> {
    let _lock = AdvisoryLock::acquire(config_path.with_file_name(LOCK_FILE))?;
    if server_exists(db, config_path, server.name)? {
        return Err(KalariError::Storage(format!(
            "server '{}' already exists",
            server.name
        )));
    }
    let previous = read(config_path)?;
    let next = edit(config_path, previous.as_deref().unwrap_or_default(), server)?;
    // Never write a file that `serve` would reject.
    parse(config_path, &next)?;
    let guard = before_save()?;

    let tx = db
        .connection()
        .unchecked_transaction()
        .map_err(map_sqlite_err)?;
    let spec = server.spec;
    let now = now_unix_secs();
    tx.execute(
        "INSERT INTO approved_servers
           (server_name, launch_hash, approved_command_json, status, approved_at)
         VALUES (?1, ?2, ?3, 'approved', ?4)",
        params![
            server.name.as_str(),
            launch_command_hash(&spec.command, &spec.args),
            serde_json::to_string(spec)?,
            now
        ],
    )
    .map_err(map_sqlite_err)?;
    for tool in server.tools {
        tx.execute(
            "INSERT INTO approved_tools
               (server_name, tool_name, canonical_hash, description, schema_json,
                annotations_json, status, approved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'approved', ?7)",
            params![
                server.name.as_str(),
                tool.tool_name,
                tool.canonical_hash,
                tool.description,
                tool.schema_json,
                tool.annotations_json,
                now
            ],
        )
        .map_err(map_sqlite_err)?;
    }

    write_atomic(config_path, next.as_bytes())?;
    if let Err(err) = tx.commit() {
        match &previous {
            Some(contents) => write_atomic(config_path, contents.as_bytes())?,
            None => std::fs::remove_file(config_path)?,
        }
        return Err(map_sqlite_err(err));
    }
    Ok(guard)
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn edit(path: &Path, contents: &str, server: &NewServer<'_>) -> Result<String> {
    let invalid = |reason: &str| KalariError::InvalidConfig {
        path: path.to_path_buf(),
        reason: reason.to_string(),
    };
    // `toml_edit` errors quote the source line, which may hold a secret.
    let mut doc: DocumentMut = contents
        .strip_prefix('\u{feff}')
        .unwrap_or(contents)
        .parse()
        .map_err(|_| invalid("not valid TOML"))?;
    if !doc.contains_key("version") {
        doc["version"] = value(i64::from(Config::default().version));
    }

    let mut entry = Table::new();
    entry["command"] = value(server.spec.command.as_str());
    if !server.spec.args.is_empty() {
        entry["args"] = value(server.spec.args.iter().collect::<Array>());
    }
    if !server.spec.env.is_empty() {
        let env: InlineTable = server
            .spec
            .env
            .iter()
            .map(|(k, v)| (k, v.as_str()))
            .collect();
        entry["env"] = value(env);
    }
    table(doc.as_table_mut(), "servers")
        .ok_or_else(|| invalid("'servers' is not a table"))?
        .insert(server.name.as_str(), Item::Table(entry));

    if !server.rules.is_empty() {
        let permissions = table(doc.as_table_mut(), "permissions")
            .ok_or_else(|| invalid("'permissions' is not a table"))?;
        append_rules(permissions, server.rules)
            .ok_or_else(|| invalid("'permissions.rules' is not a list"))?;
    }
    Ok(doc.to_string())
}

/// The table at `key`, created without its own header if absent.
fn table<'a>(parent: &'a mut Table, key: &str) -> Option<&'a mut dyn TableLike> {
    parent
        .entry(key)
        .or_insert_with(|| {
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
}

/// Append to either form of the list: `[[permissions.rules]]` or `rules = [..]`.
fn append_rules(permissions: &mut dyn TableLike, rules: &[Rule]) -> Option<()> {
    let existing = permissions
        .entry("rules")
        .or_insert_with(|| value(Array::new()));
    match existing {
        Item::ArrayOfTables(tables) => {
            for rule in rules {
                let mut entry = Table::new();
                entry["match"] = value(rule.pattern.as_str());
                entry["effect"] = value(rule.effect.as_str());
                tables.push(entry);
            }
        }
        item => {
            let array = item.as_array_mut()?;
            // Comments after the last rule live in `trailing`; keep them there.
            let trailing = array.trailing().as_str().unwrap_or_default();
            let mut lead = format!("{}\n  ", trailing.trim_end());
            for rule in rules {
                let mut entry = InlineTable::new();
                entry.insert("match", rule.pattern.as_str().into());
                entry.insert("effect", rule.effect.as_str().into());
                let entry = toml_edit::Value::InlineTable(entry).decorated(lead, "");
                array.push_formatted(entry);
                lead = "\n  ".to_string();
            }
            array.set_trailing("\n");
            array.set_trailing_comma(true);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigSource;
    use kalari_core::{Effect, evaluate_rule};
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    fn name() -> ServerName {
        ServerName::parse("demo").unwrap()
    }

    fn spec() -> ServerLaunchSpec {
        ServerLaunchSpec {
            command: "demo-server".to_string(),
            args: vec!["--fast".to_string()],
            env: BTreeMap::from([("API_KEY".to_string(), "keychain:demo/API_KEY".to_string())]),
        }
    }

    fn tool(tool_name: &str) -> ToolDefinition {
        ToolDefinition {
            tool_name: tool_name.to_string(),
            canonical_hash: "h".to_string(),
            description: None,
            schema_json: None,
            annotations_json: None,
        }
    }

    fn add(dir: &TempDir, tools: &[ToolDefinition]) -> Result<()> {
        let db = Database::open(dir.path().join("kalari.db"))?;
        let rules = [Rule {
            pattern: "demo__get".to_string(),
            effect: Effect::Allow,
        }];
        add_server(
            &db,
            &dir.path().join("config.toml"),
            &NewServer {
                name: &name(),
                spec: &spec(),
                tools,
                rules: &rules,
            },
            || Ok(()),
        )
    }

    #[test]
    fn prepares_under_the_lock_and_only_for_a_free_name() {
        let dir = TempDir::new().unwrap();
        let db = Database::open(dir.path().join("kalari.db")).unwrap();
        let path = dir.path().join("config.toml");
        let (name, spec) = (name(), spec());
        let server = NewServer {
            name: &name,
            spec: &spec,
            tools: &[],
            rules: &[],
        };
        let locked = || {
            let file = fs::File::open(dir.path().join("kalari.lock")).unwrap();
            Ok(file.try_lock().is_err())
        };

        assert!(add_server(&db, &path, &server, locked).unwrap());

        let again: Result<()> = add_server(&db, &path, &server, || panic!("name is taken"));
        assert!(again.is_err());
    }

    #[test]
    fn saves_the_server_tools_and_rules_keeping_comments_in_both_rule_styles() {
        for existing in [
            None,
            Some(
                "# mine\nversion = 1\n\n[permissions]\nrules = [\n  { match = \"a__*\", effect = \"deny\" }, # keep\n]\n",
            ),
            Some(
                "# mine\nversion = 1\n\n[[permissions.rules]]\nmatch = \"a__*\"\neffect = \"deny\" # keep\n",
            ),
            Some(
                "# mine\nversion = 1\npermissions = { default = \"ask\" }\n\n[servers.a]\ncommand = \"a\" # keep\n",
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("config.toml");
            if let Some(existing) = existing {
                fs::write(&path, existing).unwrap();
            }

            add(&dir, &[tool("get")]).unwrap();

            let written = fs::read_to_string(&path).unwrap();
            if existing.is_some() {
                assert!(written.contains("# mine"), "{written}");
                assert!(written.contains("# keep"), "{written}");
            }
            let config = ConfigSource::open(&path).unwrap().current().unwrap();
            assert_eq!(
                config.servers[&name()].env["API_KEY"],
                "keychain:demo/API_KEY"
            );
            assert_eq!(config.servers[&name()].args, ["--fast"]);
            assert_eq!(
                evaluate_rule("demo__get", &config.permissions),
                Effect::Allow,
                "{written}"
            );

            let db = Database::open(dir.path().join("kalari.db")).unwrap();
            let record = db.get_approved_server(&name()).unwrap().unwrap();
            assert_eq!(
                record.launch_hash,
                launch_command_hash("demo-server", &["--fast".to_string()])
            );
            assert_eq!(db.list_approved_tools().unwrap().len(), 1);
        }
    }

    #[test]
    fn refuses_a_name_that_is_configured_or_approved() {
        let dir = TempDir::new().unwrap();
        add(&dir, &[tool("get")]).unwrap();
        let path = dir.path().join("config.toml");
        let db = Database::open(dir.path().join("kalari.db")).unwrap();

        assert!(add(&dir, &[]).is_err(), "configured and approved");
        fs::remove_file(&path).unwrap();
        assert!(server_exists(&db, &path, &name()).unwrap(), "approved only");

        let other = TempDir::new().unwrap();
        let path = other.path().join("config.toml");
        fs::write(&path, "version = 1\n[servers.demo]\ncommand = \"x\"\n").unwrap();
        let db = Database::open(other.path().join("kalari.db")).unwrap();
        assert!(
            server_exists(&db, &path, &name()).unwrap(),
            "configured only"
        );
    }

    #[test]
    fn a_failed_insert_leaves_neither_file_changed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "version = 1\n").unwrap();

        assert!(add(&dir, &[tool("get"), tool("get")]).is_err());

        assert_eq!(fs::read_to_string(&path).unwrap(), "version = 1\n");
        let db = Database::open(dir.path().join("kalari.db")).unwrap();
        assert!(db.get_approved_server(&name()).unwrap().is_none());
    }

    #[test]
    fn an_unusable_config_is_an_error_that_never_echoes_its_contents() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "version = 1\nT = canary").unwrap();

        let message = add(&dir, &[]).unwrap_err().to_string();

        assert!(!message.contains("canary"), "{message}");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "version = 1\nT = canary"
        );
    }

    #[test]
    fn concurrent_add_server_writes_preserve_all_four_servers() {
        use std::sync::{Arc, Barrier};
        use std::time::Duration;

        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        let db_path = dir.path().join("kalari.db");
        let barrier = Arc::new(Barrier::new(4));

        // Open each Database handle before spawning so the test exercises
        // cross-handle contention serialized by `kalari.lock`.
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let db = Database::open(&db_path).unwrap();
                let config_path = config_path.clone();
                let barrier = Arc::clone(&barrier);
                let server_name = ServerName::parse(format!("server-{i}")).unwrap();
                std::thread::spawn(move || -> Result<ServerName> {
                    let server_spec = spec();
                    let tools = [tool("get")];
                    let rules = [Rule {
                        pattern: format!("{server_name}__get"),
                        effect: Effect::Allow,
                    }];
                    barrier.wait();
                    add_server(
                        &db,
                        &config_path,
                        &NewServer {
                            name: &server_name,
                            spec: &server_spec,
                            tools: &tools,
                            rules: &rules,
                        },
                        || {
                            std::thread::sleep(Duration::from_millis(200));
                            Ok(())
                        },
                    )?;
                    Ok(server_name)
                })
            })
            .collect();

        let added: Vec<ServerName> = handles
            .into_iter()
            .map(|h| h.join().expect("thread panicked").unwrap())
            .collect();
        assert_eq!(added.len(), 4);

        let config = ConfigSource::open(&config_path).unwrap().current().unwrap();
        assert_eq!(config.servers.len(), 4, "{:?}", config.servers.keys());
        let db = Database::open(&db_path).unwrap();
        for name in &added {
            assert!(
                config.servers.contains_key(name),
                "missing {name} in config"
            );
            assert!(
                db.get_approved_server(name).unwrap().is_some(),
                "missing {name} in database"
            );
        }
    }
}
