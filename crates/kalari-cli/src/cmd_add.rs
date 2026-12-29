//! `kalari add <source>`: review a server's command, move its secrets into the
//! keychain, and approve its tools and initial permission rules.

use kalari_core::{
    InMemorySecretStore, KalariError, RESERVED_SERVER_NAME, SecretRef, SecretStore,
    ServerLaunchSpec, ServerName, migrate_secrets, propose_initial_rules, resolve_secrets,
};
use kalari_mcp::inspect::inspect_server;
use kalari_mcp::server::DEFAULT_SERVER_STARTUP_TIMEOUT;
use kalari_storage::{Database, NewServer, add_server, server_exists};
use serde_json::{Map, Value};
use std::io::{BufRead, Write};
use std::path::Path;

pub struct AddRequest<'a> {
    /// Pasted `mcpServers` or single-server JSON, or a path to a file of it.
    pub source: &'a str,
    pub alias: Option<&'a str>,
    /// Answer every confirmation with yes.
    pub assume_yes: bool,
    pub db_path: &'a Path,
}

/// One server from the input, not yet approved.
struct Candidate {
    name: ServerName,
    spec: ServerLaunchSpec,
    ignored_keys: Vec<String>,
}

fn read_source(source: &str) -> Result<Value, String> {
    let start = source.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let text = if start.starts_with('{') {
        source.to_string()
    } else if source.contains(['{', '"', '\n']) && !Path::new(source).is_file() {
        // Mistyped JSON, not a path: it must not be echoed back.
        return Err("input is not valid JSON and is not a file path".to_string());
    } else {
        std::fs::read_to_string(source).map_err(|err| {
            format!(
                "cannot read '{source}': {err}; for a skill, use https://github.com/<owner>/<repo>"
            )
        })?
    };
    // serde's message can quote the input, which may hold a secret.
    serde_json::from_str(text.trim().trim_start_matches('\u{feff}')).map_err(|err| {
        format!(
            "input is not valid JSON at line {} column {}",
            err.line(),
            err.column()
        )
    })
}

fn candidates(json: Value, alias: Option<&str>) -> Result<Vec<Candidate>, String> {
    let Value::Object(mut root) = json else {
        return Err("expected a JSON object".to_string());
    };
    let entries: Vec<(Option<String>, Value)> = match root.remove("mcpServers") {
        Some(Value::Object(servers)) => servers.into_iter().map(|(k, v)| (Some(k), v)).collect(),
        Some(_) => return Err("'mcpServers' must be an object".to_string()),
        None => vec![(None, Value::Object(root))],
    };
    if entries.is_empty() {
        return Err("no servers found under 'mcpServers'".to_string());
    }
    if alias.is_some() && entries.len() > 1 {
        return Err("--as renames one server, but the input holds several".to_string());
    }
    // `--as` is refused for a batch, so it needs different advice.
    let rename = if entries.len() == 1 {
        "pass --as <alias>"
    } else {
        "rename it in the input"
    };
    entries
        .into_iter()
        .map(|(key, entry)| {
            let raw = alias
                .map(str::to_string)
                .or(key)
                .ok_or("a single server object has no name; pass --as <name>")?;
            let name = ServerName::parse(raw).map_err(|err| format!("{err}; {rename}"))?;
            // `kalari__*` rules belong to built-in tools such as `load_skill`.
            if name.as_str() == RESERVED_SERVER_NAME {
                return Err(format!("server name '{name}' is reserved; {rename}"));
            }
            candidate(name, entry)
        })
        .collect()
}

fn candidate(name: ServerName, entry: Value) -> Result<Candidate, String> {
    let Value::Object(mut entry) = entry else {
        return Err(format!("server '{name}' must be an object"));
    };
    let kind = entry.remove("type");
    let is_stdio = kind.is_none_or(|kind| kind.as_str() == Some("stdio"));
    if !is_stdio || !entry.contains_key("command") {
        return Err(format!(
            "server '{name}' is not a local stdio server with a 'command'"
        ));
    }
    let mut known = Map::new();
    for key in ["command", "args", "env"] {
        if let Some(value) = entry.remove(key) {
            known.insert(key.to_string(), value);
        }
    }
    let spec = serde_json::from_value(Value::Object(known)).map_err(|_| {
        format!(
            "server '{name}': 'command' must be a string, 'args' a list of strings, \
             and 'env' an object of strings"
        )
    })?;
    Ok(Candidate {
        name,
        spec,
        ignored_keys: entry.into_iter().map(|(key, _)| key).collect(),
    })
}

/// Imported JSON must not be able to hand one server another server's secret.
fn reject_foreign_references(name: &ServerName, spec: &ServerLaunchSpec) -> Result<(), String> {
    for value in spec.args.iter().chain(spec.env.values()) {
        let reference = SecretRef::parse(value).map_err(|err| format!("server '{name}': {err}"))?;
        if let Some(reference) = reference
            && reference.account().split_once('/').map(|(s, _)| s) != Some(name.as_str())
        {
            return Err(format!(
                "server '{name}' refers to another server's secret ({reference})"
            ));
        }
    }
    Ok(())
}

fn write_failed(err: std::io::Error) -> String {
    format!("failed to write output: {err}")
}

/// The message `confirm` returns when the answer is no.
pub(crate) const CANCELLED: &str = "cancelled";

pub(crate) fn confirm(
    question: &str,
    assume_yes: bool,
    input: &mut (impl BufRead + ?Sized),
    output: &mut (impl Write + ?Sized),
) -> Result<(), String> {
    if assume_yes {
        return Ok(());
    }
    write!(output, "{question} [y/N]: ").map_err(write_failed)?;
    output.flush().map_err(write_failed)?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|err| format!("failed to read input: {err}"))?;
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => Err(CANCELLED.to_string()),
    }
}

/// Values are printed with `{:?}` so control characters cannot disguise them.
fn preview(
    server: &Candidate,
    spec: &ServerLaunchSpec,
    secrets_in_args: bool,
    output: &mut impl Write,
) -> Result<(), String> {
    let mut text = format!(
        "\n=== Add server: {} ===\n  command: {:?}\n",
        server.name, spec.command
    );
    for arg in &spec.args {
        text.push_str(&format!("  arg:     {arg:?}\n"));
    }
    for (key, value) in &spec.env {
        text.push_str(&format!("  env:     {key:?} = {value:?}\n"));
    }
    // Checked before migration, which hides a placeholder behind a reference.
    let input = &server.spec;
    if input
        .args
        .iter()
        .chain(input.env.values())
        .any(|v| v.contains("${"))
    {
        text.push_str(
            "Warning: ${...} placeholders are not expanded; they are passed to the server as written.\n",
        );
    }
    if let Some(package) = server.spec.unpinned_npx_package() {
        text.push_str(&format!(
            "Warning: unpinned npx package {package:?}; its code can change between runs. \
             Pin an exact version, such as name@1.2.3.\n"
        ));
    }
    if secrets_in_args {
        text.push_str(
            "Warning: secrets passed as arguments stay visible in the OS process list. \
             Use an env var instead if the server supports one.\n",
        );
    }
    if !server.ignored_keys.is_empty() {
        text.push_str(&format!(
            "Warning: these settings are not supported and are ignored: {:?}\n",
            server.ignored_keys
        ));
    }
    text.push_str("Plain values above are saved as shown in config.toml.\n");
    output.write_all(text.as_bytes()).map_err(write_failed)
}

/// Puts the secret store back as it was unless the server is saved.
struct StoredSecrets<'a> {
    store: &'a dyn SecretStore,
    previous: Vec<(SecretRef, Option<String>)>,
}

impl StoredSecrets<'_> {
    fn set(&mut self, reference: SecretRef, value: &str) -> Result<(), KalariError> {
        let previous = self.store.get(&reference)?;
        self.store.set(&reference, value)?;
        self.previous.push((reference, previous));
        Ok(())
    }

    fn keep(mut self) {
        self.previous.clear();
    }
}

impl Drop for StoredSecrets<'_> {
    fn drop(&mut self) {
        for (reference, previous) in &self.previous {
            let restored = match previous {
                Some(value) => self.store.set(reference, value),
                None => self.store.delete(reference),
            };
            if restored.is_err() {
                eprintln!("kalari add: could not clean up keychain entry '{reference}'");
            }
        }
    }
}

async fn onboard(
    server: Candidate,
    request: &AddRequest<'_>,
    db: &Database,
    config_path: &Path,
    store: &dyn SecretStore,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let name = &server.name;
    let (spec, found) = migrate_secrets(name, &server.spec);
    let secrets_in_args = spec
        .args
        .iter()
        .any(|arg| matches!(SecretRef::parse(arg), Ok(Some(_))));
    preview(&server, &spec, secrets_in_args, output)?;
    confirm(
        "Store its secrets and start this server?",
        request.assume_yes,
        input,
        output,
    )?;

    // The server is inspected with secrets held in memory, so cancelling later
    // leaves the keychain untouched. Reading first fails closed before a spawn.
    let staged = InMemorySecretStore::default();
    for value in spec.args.iter().chain(spec.env.values()) {
        if let Some(reference) = SecretRef::parse(value).map_err(|err| err.to_string())?
            && let Some(secret) = store.get(&reference).map_err(|err| err.to_string())?
        {
            staged
                .set(&reference, &secret)
                .map_err(|err| err.to_string())?;
        }
    }
    for (reference, value) in &found {
        staged
            .set(reference, value)
            .map_err(|err| err.to_string())?;
    }
    let resolved = resolve_secrets(&spec, &staged).map_err(|err| err.to_string())?;
    let tools = inspect_server(
        name,
        &resolved.spec,
        &resolved.secrets,
        DEFAULT_SERVER_STARTUP_TIMEOUT,
    )
    .await?;

    let rules = propose_initial_rules(name, &tools);
    writeln!(output, "\nProposed rules for {} tool(s):", tools.len()).map_err(write_failed)?;
    for rule in &rules {
        writeln!(output, "  {:<5} {:?}", rule.effect.as_str(), rule.pattern)
            .map_err(write_failed)?;
    }
    confirm(
        "Save the server, its tools, and these rules?",
        request.assume_yes,
        input,
        output,
    )?;

    let stored = add_server(
        db,
        config_path,
        &NewServer {
            name,
            spec: &spec,
            tools: &tools,
            rules: &rules,
        },
        // Under the lock, so a concurrent add cannot interleave keychain writes.
        || {
            let mut stored = StoredSecrets {
                store,
                previous: Vec::new(),
            };
            for (reference, value) in found {
                stored.set(reference, &value)?;
            }
            Ok(stored)
        },
    )
    .map_err(|err| err.to_string())?;
    stored.keep();
    writeln!(
        output,
        "Added '{name}'. Edit its rules in config.toml at any time."
    )
    .map_err(write_failed)
}

pub async fn run_add(
    request: &AddRequest<'_>,
    store: &dyn SecretStore,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(), String> {
    let servers = candidates(read_source(request.source)?, request.alias)?;
    let db = Database::open(request.db_path).map_err(|err| err.to_string())?;
    let config_path = request.db_path.with_file_name("config.toml");
    // Reject every bad entry before the first server is started.
    for server in &servers {
        reject_foreign_references(&server.name, &server.spec)?;
        if server_exists(&db, &config_path, &server.name).map_err(|err| err.to_string())? {
            // `--as` is refused for a batch, so it needs different advice.
            let advice = if servers.len() == 1 {
                "pass --as <alias> to add it under another name"
            } else {
                "remove or rename it in the input"
            };
            return Err(format!("server '{}' already exists; {advice}", server.name));
        }
    }
    let mut added: Vec<String> = Vec::new();
    for server in servers {
        let name = server.name.to_string();
        if let Err(err) = onboard(server, request, &db, &config_path, store, input, output).await {
            let mut message = format!("{err}\n'{name}' was not saved");
            if !added.is_empty() {
                message.push_str(&format!("; already added: {}", added.join(", ")));
            }
            return Err(message);
        }
        added.push(name);
    }
    Ok(())
}
