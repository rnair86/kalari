//! Gate 2 idle RSS budget for the real `kalari serve` binary (<= 20 MB).

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use tempfile::TempDir;

const MAX_IDLE_RSS_BYTES: u64 = 20 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn resident_set_bytes(pid: u32) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status
        .lines()
        .find(|line| line.starts_with("VmRSS:"))
        .expect("VmRSS line in /proc/<pid>/status");
    let kib: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kib * 1024
}

#[cfg(target_os = "macos")]
fn resident_set_bytes(pid: u32) -> u64 {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    assert!(output.status.success(), "ps failed");
    let kib: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("ps rss number");
    kib * 1024
}

#[cfg(windows)]
fn resident_set_bytes(pid: u32) -> u64 {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("(Get-Process -Id {pid}).WorkingSet64"),
        ])
        .output()
        .expect("run powershell");
    assert!(
        output.status.success(),
        "powershell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("WorkingSet64 number")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn resident_set_bytes(_pid: u32) -> u64 {
    panic!("unsupported platform for RSS measurement");
}

fn send(stdin: &mut impl Write, payload: &Value) {
    serde_json::to_writer(&mut *stdin, payload).unwrap();
    stdin.write_all(b"\n").unwrap();
    stdin.flush().unwrap();
}

fn recv(reader: &mut BufReader<impl std::io::Read>) -> Value {
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).unwrap();
        assert!(read > 0, "unexpected EOF from kalari serve");
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        if value.get("method").is_some() && value.get("id").is_none() {
            continue;
        }
        return value;
    }
}

#[test]
fn idle_kalari_serve_rss_stays_within_20mb() {
    let dir = TempDir::new().unwrap();
    let empty_home = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let mut child = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .arg("serve")
        .arg("--project")
        .arg(dir.path())
        .arg("--db")
        .arg(&db_path)
        .env("HOME", empty_home.path())
        .env("USERPROFILE", empty_home.path())
        .env("XDG_CONFIG_HOME", empty_home.path().join(".config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn kalari serve");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    send(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "rss-test", "version": "0.1.0" }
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
    assert!(list.get("result").is_some(), "{list:?}");

    let rss = resident_set_bytes(child.id());
    eprintln!(
        "kalari serve idle RSS: {rss} bytes ({:.2} MiB)",
        rss as f64 / (1024.0 * 1024.0)
    );
    assert!(
        rss <= MAX_IDLE_RSS_BYTES,
        "idle RSS {rss} bytes exceeds 20 MB budget"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "kalari serve exited with {status}");
}
