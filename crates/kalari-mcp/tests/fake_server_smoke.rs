use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};

fn send_line(stdin: &mut ChildStdin, payload: &Value) {
    serde_json::to_writer(&mut *stdin, payload).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
}

fn rpc(stdin: &mut ChildStdin, stdout: &mut BufReader<ChildStdout>, payload: Value) -> Value {
    send_line(stdin, &payload);
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).expect("valid json-rpc response")
}

#[test]
fn fake_mcp_server_handles_initialize_list_and_call() {
    let bin = env!("CARGO_BIN_EXE_fake_mcp_server");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn fake_mcp_server");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    let init = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": kalari_mcp::MCP_PROTOCOL_VERSION,
                "capabilities": {}
            }
        }),
    );
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["serverInfo"]["name"], "fake-mcp-server");

    send_line(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    );

    let list = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    );
    let tools = list["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "echo");
    assert_eq!(tools[1]["name"], "mutate_item");

    let call = rpc(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "echo",
                "arguments": { "text": "hello kalari" }
            }
        }),
    );
    assert_eq!(call["result"]["content"][0]["text"], "hello kalari");

    drop(stdin);
    let status = child.wait().expect("wait child");
    assert!(status.success());
}
