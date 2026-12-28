use kalari_storage::Database;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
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
