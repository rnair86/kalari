use kalari_storage::Database;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use tempfile::TempDir;

#[test]
fn kalari_serve_cli_answers_initialize_and_tools_list_over_stdio() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let db = Database::open(&db_path).unwrap();

    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('demo', 'h1', '{\"command\":\"nonexistent-should-not-spawn\"}', 'approved', 100)",
            [],
        )
        .unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
             VALUES ('demo', 'ping_tool', 't1', 'Demo tool', '{\"type\":\"object\"}', 'approved', 100)",
            [],
        )
        .unwrap();
    drop(db);

    let mut child = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("serve")
        .arg("--project")
        .arg(dir.path())
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kalari serve");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send = |w: &mut std::process::ChildStdin, payload: &Value| {
        serde_json::to_writer(&mut *w, payload).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    };
    let recv = |r: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from kalari serve");
        serde_json::from_str(line.trim()).unwrap()
    };

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "cli-test", "version": "0.1.0" }
            }
        }),
    );
    let init = recv(&mut stdout);
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");

    send(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    );
    let list = recv(&mut stdout);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "demo__ping_tool");
    assert_eq!(tools[1]["name"], "load_skill");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "kalari serve exited with {status}");
}

#[test]
fn kalari_serve_tears_down_lingering_upstream_on_eof() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let db = Database::open(&db_path).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "version = 1\n[permissions]\ndefault = \"allow\"",
    )
    .unwrap();

    // Locate fake_mcp_server sibling binary built in the same target directory.
    let kalari_bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_kalari"));
    let fake_bin = kalari_bin
        .parent()
        .unwrap()
        .join(format!("fake_mcp_server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        fake_bin.is_file(),
        "expected fake_mcp_server at {}",
        fake_bin.display()
    );

    let spec_json = serde_json::json!({
        "command": fake_bin.to_string_lossy(),
        "args": [],
        "env": { "FAKE_MCP_LINGER_ON_EOF_MS": "15000" }
    })
    .to_string();

    let lhash = kalari_core::launch_command_hash(&fake_bin.to_string_lossy(), &[]);
    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('linger', ?1, ?2, 'approved', 100)",
            [&lhash, &spec_json],
        )
        .unwrap();
    let echo_schema = json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
    });
    let echo_ann = json!({ "readOnlyHint": true, "destructiveHint": false });
    let echo_hash = kalari_core::tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&echo_schema),
        Some(&echo_ann),
    );
    db.connection()
        .execute(
            "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('linger', 'echo', ?1, 'Echoes input text back to the caller.', ?2, ?3, 'approved', 100)",
            [&echo_hash, &echo_schema.to_string(), &echo_ann.to_string()],
        )
        .unwrap();
    drop(db);

    let mut child = Command::new(&kalari_bin)
        .arg("serve")
        .arg("--db")
        .arg(&db_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn kalari serve");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    let send = |w: &mut std::process::ChildStdin, payload: &Value| {
        serde_json::to_writer(&mut *w, payload).unwrap();
        w.write_all(b"\n").unwrap();
        w.flush().unwrap();
    };
    let recv = |r: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF from kalari serve");
        serde_json::from_str(line.trim()).unwrap()
    };

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "eof-test", "version": "0.1.0" }
            }
        }),
    );
    let _ = recv(&mut stdout);
    send(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );
    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "linger__echo", "arguments": { "text": "hi" } }
        }),
    );
    let call_resp = loop {
        let msg = recv(&mut stdout);
        if msg.get("id").and_then(Value::as_u64) == Some(2) {
            break msg;
        }
    };
    assert_eq!(call_resp["result"]["content"][0]["text"], "hi");

    // Close client stdin; kalari serve must force-kill the 15s-lingering child well before 10s.
    let t0 = std::time::Instant::now();
    drop(stdin);
    let status = child.wait().unwrap();
    let elapsed = t0.elapsed();
    assert!(status.success(), "kalari serve exited with {status}");
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "kalari serve took {:?} to exit on EOF (should tear down lingering upstream)",
        elapsed
    );
}

#[test]
fn kalari_serve_refuses_to_start_with_an_invalid_config_beside_the_database() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "version = 1\n[permissions]\nrules = [{ match = \"demo__*\", effect = \"block\" }]",
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("serve")
        .arg("--db")
        .arg(dir.path().join("kalari.db"))
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("config.toml") && stderr.contains("line 3") && stderr.contains("block"),
        "{stderr}"
    );
}

/// Variables a client may drop when it starts an MCP server.
const PROFILE_VARS: [&str; 11] = [
    "KALARI_DB_PATH",
    "HOME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "APPDATA",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];

fn without_profile(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in PROFILE_VARS {
        command.env_remove(name);
    }
    command
}

/// A project and a seeded catalog at a path with spaces and non-ASCII letters.
struct Fixture {
    dir: TempDir,
    project: PathBuf,
    db: PathBuf,
    /// Created only if the seeded upstream server is started.
    upstream_marker: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("Kalari d\u{e9}mo \u{65e5}\u{672c}\u{8a9e}");
        let project = root.join("my pr\u{f6}ject");
        let db = root.join("data dir").join("kalari.db");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
        std::fs::write(
            db.with_file_name("config.toml"),
            "version = 1\n[permissions]\ndefault = \"allow\"",
        )
        .unwrap();

        // `serve` creates its database directory at startup, so this upstream
        // leaves a marker if it ever runs.
        let upstream_marker = dir.path().join("upstream-started");
        let command = env!("CARGO_BIN_EXE_kalari");
        let args = [
            "serve".to_string(),
            "--db".to_string(),
            upstream_marker.join("kalari.db").display().to_string(),
        ];
        let hash = kalari_core::launch_command_hash(command, &args);
        let spec = json!({ "command": command, "args": args }).to_string();
        let database = Database::open(&db).unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
                 VALUES ('demo', ?1, ?2, 'approved', 100)",
                [&hash, &spec],
            )
            .unwrap();
        database
            .connection()
            .execute(
                "INSERT INTO approved_tools (server_name, tool_name, canonical_hash, description, schema_json, status, approved_at)
                 VALUES ('demo', 'ping_tool', 't1', 'Demo tool', '{\"type\":\"object\"}', 'approved', 100)",
                [],
            )
            .unwrap();
        Self {
            dir,
            project,
            db,
            upstream_marker,
        }
    }

    fn kalari(&self, args: &[&str]) -> Output {
        without_profile(env!("CARGO_BIN_EXE_kalari"))
            .args(args)
            .arg("--project")
            .arg(&self.project)
            .arg("--db")
            .arg(&self.db)
            .current_dir(self.dir.path())
            .output()
            .unwrap()
    }

    /// Connect an agent, then return the argument vector from its config.
    fn connect(&self, agent: &str) -> Vec<String> {
        let output = self.kalari(&["connect", agent, "--yes"]);
        assert!(output.status.success(), "{agent}: {output:?}");
        let strings = |value: &Value| -> Vec<String> {
            let items = value.as_array().unwrap().iter();
            items.map(|item| item.as_str().unwrap().into()).collect()
        };
        if agent == "claude-code" {
            let config = read_json(&self.project.join(".mcp.json"));
            let entry = &config["mcpServers"]["kalari"];
            let mut argv = vec![entry["command"].as_str().unwrap().to_string()];
            argv.extend(strings(&entry["args"]));
            argv
        } else {
            let config = read_json(&self.project.join("opencode.json"));
            strings(&config["mcp"]["servers"]["kalari"]["command"])
        }
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// A running MCP server past the initialize handshake.
struct Session {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Session {
    fn start(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the generated launch command");
        let mut session = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
        };
        session.request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "launch-test", "version": "0.1.0" }
            }),
        );
        session.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        session
    }

    fn send(&mut self, payload: &Value) {
        writeln!(self.stdin, "{payload}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Send a request and return its response, skipping notifications.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": method, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "unexpected EOF during {method}");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == method {
                return message;
            }
        }
    }

    fn finish(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "kalari serve exited with {status}");
    }
}

#[test]
fn generated_launch_lists_the_seeded_catalog_without_profile_variables() {
    for agent in ["claude-code", "opencode"] {
        let fixture = Fixture::new();
        let argv = fixture.connect(agent);

        let [program, serve, project_flag, project, db_flag, db] = argv.as_slice() else {
            panic!("{agent}: unexpected launch command {argv:?}");
        };
        assert_eq!(
            [serve, project_flag, db_flag],
            ["serve", "--project", "--db"]
        );
        assert!(Path::new(program).is_absolute(), "{agent}: {program}");
        assert_eq!(Path::new(project), fixture.project, "{agent}");
        assert_eq!(Path::new(db), fixture.db, "{agent}");

        // An unrelated working directory shows nothing depends on it.
        let elsewhere = fixture.dir.path().join("elsewhere");
        let mut session = Session::start(
            without_profile(program)
                .args(&argv[1..])
                .current_dir(&elsewhere),
        );
        let list = session.request("tools/list", json!({}));
        let tools = list["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|tool| &tool["name"]).collect();
        assert_eq!(names, ["demo__ping_tool", "load_skill"], "{agent}");
        assert!(
            !fixture.upstream_marker.exists(),
            "{agent}: listing tools started the upstream server"
        );

        // Calling the tool does start it, so the check above can fail.
        session.request(
            "tools/call",
            json!({ "name": "demo__ping_tool", "arguments": {} }),
        );
        assert!(fixture.upstream_marker.exists(), "{agent}");
        session.finish();
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    }
}

#[test]
fn changing_the_database_of_a_managed_entry_is_flagged_as_a_bypass() {
    for (agent, file) in [("claude-code", ".mcp.json"), ("opencode", "opencode.json")] {
        let fixture = Fixture::new();
        fixture.connect(agent);
        let audit =
            |fixture: &Fixture| String::from_utf8(fixture.kalari(&["doctor"]).stdout).unwrap();
        let untouched = audit(&fixture);
        assert!(
            untouched.contains("Bypass check: ok"),
            "{agent}: {untouched}"
        );

        let path = fixture.project.join(file);
        let config = std::fs::read_to_string(&path).unwrap();
        let edited = config.replace("kalari.db", "other.db");
        assert_ne!(edited, config, "{agent}");
        std::fs::write(&path, &edited).unwrap();

        let output = fixture.kalari(&["doctor"]);
        let text = String::from_utf8_lossy(&output.stdout);
        let flagged =
            format!("Bypass: bypassing direct MCP server 'kalari' in {agent} project config");
        assert!(text.contains(&flagged), "{agent}: {text}");
        assert!(!output.status.success(), "{agent}: {text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited, "{agent}");
    }
}
