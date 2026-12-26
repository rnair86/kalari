use kalari_core::Database;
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
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "demo__ping_tool");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "kalari serve exited with {status}");
}
