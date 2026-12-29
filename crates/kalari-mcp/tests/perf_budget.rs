//! Gate 2 performance budgets:
//! - real `kalari serve` process `initialize` + `tools/list` boot <= 100 ms with zero upstream spawns
//! - proxy p95 overhead <= 15 ms excluding upstream execution

use kalari_core::{ServerLaunchSpec, launch_command_hash, tool_canonical_hash};
use kalari_mcp::server::KalariServer;
use kalari_storage::{ConfigSource, Database, SqliteCatalogStore, SqliteHistoryStore};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};

const SAMPLE_COUNT: usize = 100;
const WARMUP_CALLS: usize = 5;

fn seed_db(db_path: &Path, marker_path: &Path) {
    let db = Database::open(db_path).unwrap();
    let fake_bin = env!("CARGO_BIN_EXE_fake_mcp_server");
    let mut env = std::collections::BTreeMap::new();
    env.insert(
        "FAKE_MCP_SPAWN_MARKER".to_string(),
        marker_path.to_string_lossy().into_owned(),
    );
    let spec = ServerLaunchSpec {
        command: fake_bin.to_string(),
        args: Vec::new(),
        env,
    };
    let spec_json = serde_json::to_string(&spec).unwrap();
    let lhash = launch_command_hash(&spec.command, &spec.args);
    let schema = json!({
        "type": "object",
        "properties": { "text": { "type": "string" } },
        "required": ["text"]
    });
    let annotations = json!({ "readOnlyHint": true, "destructiveHint": false });
    let hash = tool_canonical_hash(
        "echo",
        Some("Echoes input text back to the caller."),
        Some(&schema),
        Some(&annotations),
    );
    db.connection()
        .execute(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('fake-srv', ?1, ?2, 'approved', 100)",
            [&lhash, &spec_json],
        )
        .unwrap();
    db.connection()
        .execute(
            "INSERT INTO approved_tools
               (server_name, tool_name, canonical_hash, description, schema_json, annotations_json, status, approved_at)
             VALUES ('fake-srv', 'echo', ?1, 'Echoes input text back to the caller.', ?2, ?3, 'approved', 100)",
            [&hash, &schema.to_string(), &annotations.to_string()],
        )
        .unwrap();
}

fn allow_all(dir: &TempDir) -> Arc<ConfigSource> {
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "version = 1\n[permissions]\ndefault = \"allow\"\n").unwrap();
    Arc::new(ConfigSource::open(path).unwrap())
}

async fn send_json(writer: &mut (impl AsyncWriteExt + Unpin), message: &Value) {
    let mut line = serde_json::to_string(message).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_json(reader: &mut BufReader<impl AsyncRead + Unpin>) -> Value {
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).await.unwrap();
        assert!(read > 0, "unexpected EOF waiting for JSON-RPC message");
        let value: Value = serde_json::from_str(line.trim()).unwrap();
        if value.get("method") == Some(&json!("notifications/tools/list_changed")) {
            continue;
        }
        return value;
    }
}

async fn recv_response(reader: &mut BufReader<impl AsyncRead + Unpin>, id: u64) -> Value {
    loop {
        let message = recv_json(reader).await;
        if message.get("id").and_then(Value::as_u64) == Some(id) {
            return message;
        }
    }
}

async fn handshake(
    writer: &mut (impl AsyncWriteExt + Unpin),
    reader: &mut BufReader<impl AsyncRead + Unpin>,
) {
    send_json(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "perf-test", "version": "0.1.0" }
            }
        }),
    )
    .await;
    let init = recv_response(reader, 1).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    send_json(
        writer,
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )
    .await;
}

fn p95(samples: &mut [Duration]) -> Duration {
    samples.sort();
    let index = ((samples.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(samples.len() - 1);
    samples[index]
}

async fn boot_once(kalari: &Path, project: &Path, db_path: &Path, empty_home: &Path) -> Duration {
    let started = Instant::now();
    let mut child = tokio::process::Command::new(kalari)
        .arg("serve")
        .arg("--project")
        .arg(project)
        .arg("--db")
        .arg(db_path)
        .env("HOME", empty_home)
        .env("USERPROFILE", empty_home)
        .env("XDG_CONFIG_HOME", empty_home.join(".config"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    handshake(&mut writer, &mut reader).await;
    send_json(
        &mut writer,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    let list = recv_response(&mut reader, 2).await;
    let elapsed = started.elapsed();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(
        tools.iter().any(|tool| tool["name"] == "fake-srv__echo"),
        "{list:?}"
    );
    drop(writer);
    let status = child.wait().await.unwrap();
    assert!(status.success(), "kalari serve exited with {status}");
    elapsed
}

#[tokio::test]
async fn boot_initialize_and_tools_list_stays_within_100ms_without_spawning_upstreams() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);
    allow_all(&dir);
    let empty_home = TempDir::new().unwrap();
    let kalari = std::path::PathBuf::from(env!("CARGO_BIN_EXE_fake_mcp_server"))
        .with_file_name(format!("kalari{}", std::env::consts::EXE_SUFFIX));
    assert!(
        kalari.is_file(),
        "expected the kalari binary beside fake_mcp_server at {} (run cargo test --workspace)",
        kalari.display()
    );

    // Warm the filesystem cache with one process start, then measure three runs.
    let _warmup = boot_once(&kalari, dir.path(), &db_path, empty_home.path()).await;
    let mut samples = Vec::new();
    for _ in 0..3 {
        samples.push(boot_once(&kalari, dir.path(), &db_path, empty_home.path()).await);
    }
    let printed: Vec<String> = samples
        .iter()
        .map(|sample| format!("{:.2}", sample.as_secs_f64() * 1000.0))
        .collect();
    let mut sorted = samples.clone();
    sorted.sort();
    let median = sorted[sorted.len() / 2];
    assert!(
        !marker_path.exists(),
        "boot must not spawn any upstream server"
    );
    assert!(
        median <= Duration::from_millis(100),
        "real kalari serve initialize + tools/list median {:?} over {:?} ms (budget <= 100ms)",
        median,
        printed
    );
    eprintln!(
        "real kalari serve boot initialize+tools/list median: {:.2} ms (runs: {})",
        median.as_secs_f64() * 1000.0,
        printed.join(", ")
    );
}

async fn measure_direct_upstream() -> Vec<Duration> {
    use tokio::process::Command;
    let mut child = Command::new(env!("CARGO_BIN_EXE_fake_mcp_server"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    handshake(&mut writer, &mut reader).await;

    let mut next_id = 2u64;
    for index in 0..WARMUP_CALLS {
        let id = next_id;
        next_id += 1;
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "echo", "arguments": { "text": format!("warm-{index}") } }
            }),
        )
        .await;
        let response = recv_response(&mut reader, id).await;
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("warm-{index}")
        );
    }

    let mut samples = Vec::with_capacity(SAMPLE_COUNT);
    for index in 0..SAMPLE_COUNT {
        let id = next_id;
        next_id += 1;
        let started = Instant::now();
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "echo", "arguments": { "text": format!("direct-{index}") } }
            }),
        )
        .await;
        let response = recv_response(&mut reader, id).await;
        samples.push(started.elapsed());
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("direct-{index}")
        );
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
    samples
}

async fn measure_proxy() -> Vec<Duration> {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    let marker_path = dir.path().join("spawns.log");
    seed_db(&db_path, &marker_path);
    let config = allow_all(&dir);
    let (client_to_server, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, server_to_client) = tokio::io::duplex(64 * 1024);
    let server =
        KalariServer::from_store(Arc::new(SqliteCatalogStore::new(db_path.clone())), config)
            .unwrap()
            .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())));
    let server_task = tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });
    let mut writer = client_to_server;
    let mut reader = BufReader::new(server_to_client);
    handshake(&mut writer, &mut reader).await;

    let mut next_id = 2u64;
    for index in 0..WARMUP_CALLS {
        let id = next_id;
        next_id += 1;
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "fake-srv__echo", "arguments": { "text": format!("warm-{index}") } }
            }),
        )
        .await;
        let response = recv_response(&mut reader, id).await;
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("warm-{index}")
        );
    }

    let mut samples = Vec::with_capacity(SAMPLE_COUNT);
    for index in 0..SAMPLE_COUNT {
        let id = next_id;
        next_id += 1;
        let started = Instant::now();
        send_json(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": "fake-srv__echo", "arguments": { "text": format!("proxy-{index}") } }
            }),
        )
        .await;
        let response = recv_response(&mut reader, id).await;
        samples.push(started.elapsed());
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("proxy-{index}")
        );
    }
    drop(writer);
    let _ = server_task.await;
    samples
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_p95_overhead_stays_within_15ms() {
    let mut direct = measure_direct_upstream().await;
    let mut proxy = measure_proxy().await;
    let direct_p95 = p95(&mut direct);
    let proxy_p95 = p95(&mut proxy);
    let overhead = proxy_p95.saturating_sub(direct_p95);
    eprintln!(
        "proxy p95: {:.2} ms; direct p95: {:.2} ms; overhead p95: {:.2} ms",
        proxy_p95.as_secs_f64() * 1000.0,
        direct_p95.as_secs_f64() * 1000.0,
        overhead.as_secs_f64() * 1000.0,
    );
    let mut sorted = proxy.clone();
    sorted.sort();
    let at = |p: f64| {
        let idx = ((sorted.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        sorted[idx].as_secs_f64() * 1000.0
    };
    eprintln!(
        "proxy p50 {:.2} p90 {:.2} p95 {:.2} p99 {:.2} max {:.2} ms",
        at(0.50),
        at(0.90),
        at(0.95),
        at(0.99),
        sorted.last().unwrap().as_secs_f64() * 1000.0
    );
    assert!(
        overhead <= Duration::from_millis(15),
        "proxy p95 overhead {:?} exceeds 15ms (proxy p95 {:?}, direct p95 {:?})",
        overhead,
        proxy_p95,
        direct_p95
    );
}
