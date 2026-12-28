use kalari_cli::cmd_add::{AddRequest, run_add};
use kalari_core::{
    Effect, InMemorySecretStore, LockedSecretStore, SecretRef, SecretStore, ServerName,
    evaluate_rule,
};
use kalari_storage::{ConfigSource, Database};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const CANARY: &str = "canary-secret-value";

/// Built by `cargo test --workspace` beside the `kalari` binary.
fn fake_server() -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_kalari"))
        .with_file_name(format!("fake_mcp_server{}", std::env::consts::EXE_SUFFIX));
    assert!(
        path.exists(),
        "run `cargo test --workspace` to build {path:?}"
    );
    path
}

fn demo_json(env: serde_json::Value) -> String {
    json!({ "mcpServers": { "demo": { "command": fake_server(), "env": env } } }).to_string()
}

struct Run {
    result: Result<(), String>,
    output: String,
}

async fn add(
    dir: &TempDir,
    source: &str,
    alias: Option<&str>,
    input: &str,
    store: &dyn SecretStore,
) -> Run {
    let mut output = Vec::new();
    let result = run_add(
        &AddRequest {
            source,
            alias,
            assume_yes: false,
            db_path: &dir.path().join("kalari.db"),
        },
        store,
        &mut input.as_bytes(),
        &mut output,
    )
    .await;
    Run {
        result,
        output: String::from_utf8(output).unwrap(),
    }
}

fn stored(store: &InMemorySecretStore, account: &str) -> Option<String> {
    let reference = SecretRef::parse(&format!("keychain:{account}"))
        .unwrap()
        .unwrap();
    store.get(&reference).unwrap()
}

fn config_text(dir: &TempDir) -> String {
    std::fs::read_to_string(dir.path().join("config.toml")).unwrap_or_default()
}

fn approved(dir: &TempDir, name: &str) -> bool {
    Database::open(dir.path().join("kalari.db"))
        .unwrap()
        .get_approved_server(&ServerName::parse(name).unwrap())
        .unwrap()
        .is_some()
}

#[tokio::test]
async fn adds_a_server_with_its_secret_in_the_store_and_reviewed_rules() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = dir.path().join("servers.json");
    std::fs::write(&source, demo_json(json!({ "API_KEY": CANARY }))).unwrap();

    let run = add(&dir, source.to_str().unwrap(), None, "y\ny\n", &store).await;

    run.result.unwrap();
    assert!(!run.output.contains(CANARY), "{}", run.output);
    assert_eq!(stored(&store, "demo/API_KEY").as_deref(), Some(CANARY));
    let text = config_text(&dir);
    assert!(text.contains("keychain:demo/API_KEY"), "{text}");
    assert!(!text.contains(CANARY), "{text}");

    let config = ConfigSource::open(dir.path().join("config.toml")).unwrap();
    let permissions = &config.current().unwrap().permissions;
    assert_eq!(evaluate_rule("demo__echo", permissions), Effect::Allow);
    assert_eq!(evaluate_rule("demo__mutate_item", permissions), Effect::Ask);

    let db = Database::open(dir.path().join("kalari.db")).unwrap();
    let names: Vec<String> = db
        .list_approved_tools()
        .unwrap()
        .into_iter()
        .map(|t| t.tool_name)
        .collect();
    assert_eq!(names, ["echo", "mutate_item"]);
}

#[tokio::test]
async fn a_cli_argument_secret_is_saved_as_a_reference() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = json!({ "command": fake_server(), "args": [format!("--token={CANARY}")] });

    let run = add(&dir, &source.to_string(), Some("demo"), "y\ny\n", &store).await;

    run.result.unwrap();
    let kept = format!("--token={CANARY}");
    assert_eq!(stored(&store, "demo/TOKEN"), Some(kept));
    assert!(config_text(&dir).contains(r#"["keychain:demo/TOKEN"]"#));
}

#[tokio::test]
async fn a_batch_that_stops_partway_says_what_was_already_added() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let server = json!({ "command": fake_server() });
    let source = json!({ "mcpServers": { "first": server, "second": server } });

    let run = add(&dir, &source.to_string(), None, "y\ny\nn\n", &store).await;

    let error = run.result.unwrap_err();
    assert!(error.contains("'second' was not saved"), "{error}");
    assert!(error.contains("already added: first"), "{error}");

    let run = add(&dir, &source.to_string(), None, "", &store).await;
    let error = run.result.unwrap_err();
    assert!(error.contains("remove or rename"), "{error}");
}

#[tokio::test]
async fn warns_about_referenced_argument_secrets_and_ignored_settings_only_when_present() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let noisy =
        json!({ "command": "x", "args": ["--token", "keychain:demo/TOKEN"], "cwd": "/tmp" });
    let quiet = json!({ "command": "x", "args": ["--fast"] });

    let noisy = add(&dir, &noisy.to_string(), Some("demo"), "n\n", &store).await;
    let quiet = add(&dir, &quiet.to_string(), Some("demo"), "n\n", &store).await;

    for expected in ["process list", "are ignored", "cwd"] {
        assert!(noisy.output.contains(expected), "{}", noisy.output);
    }
    for absent in ["process list", "are ignored"] {
        assert!(!quiet.output.contains(absent), "{}", quiet.output);
    }
}

#[tokio::test]
async fn warns_about_a_placeholder_even_when_it_is_stored_as_a_secret() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = json!({ "command": "x", "env": { "API_KEY": "${API_KEY}" } });

    let run = add(&dir, &source.to_string(), Some("demo"), "n\n", &store).await;

    assert!(run.output.contains("placeholders"), "{}", run.output);
}

#[tokio::test]
async fn reads_a_source_file_whose_path_looks_like_json() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let path = dir.path().join("servers{1}.json");
    std::fs::write(&path, r#"{"mcpServers":{"demo":{"command":"x"}}}"#).unwrap();

    let run = add(&dir, path.to_str().unwrap(), None, "n\n", &store).await;

    assert!(run.output.contains("Add server: demo"), "{}", run.output);
}

#[tokio::test]
async fn an_existing_name_needs_an_alias() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = demo_json(json!({}));
    add(&dir, &source, None, "y\ny\n", &store)
        .await
        .result
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .args(["add", &source, "--db"])
        .arg(dir.path().join("kalari.db"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already exists"), "{stderr}");
    assert!(stderr.contains("--as <alias>"), "{stderr}");

    let output = Command::new(env!("CARGO_BIN_EXE_kalari"))
        .args(["add", &source, "--as", "demo-two", "--yes", "--db"])
        .arg(dir.path().join("kalari.db"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(approved(&dir, "demo-two"));
    assert!(config_text(&dir).contains("[servers.demo-two]"));
}

#[tokio::test]
async fn warns_about_unpinned_npx_and_cli_secrets_before_anything_runs() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = json!({ "command": "npx", "args": ["-y", "example-mcp", "--token=secret123"] });

    let run = add(&dir, &source.to_string(), Some("example"), "n\n", &store).await;

    assert!(run.result.is_err());
    for expected in [
        "unpinned",
        "example-mcp",
        "keychain:example/TOKEN",
        "process list",
    ] {
        assert!(run.output.contains(expected), "{}", run.output);
    }
    assert!(!run.output.contains("secret123"), "{}", run.output);
    assert_eq!(stored(&store, "example/TOKEN"), None);
    assert_eq!(config_text(&dir), "");
}

#[tokio::test]
async fn declining_the_rules_saves_nothing_and_restores_the_store() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let reference = SecretRef::parse("keychain:demo/API_KEY").unwrap().unwrap();
    store.set(&reference, "earlier").unwrap();

    let source = demo_json(json!({ "API_KEY": CANARY, "OTHER_TOKEN": "t-1234" }));
    let run = add(&dir, &source, None, "y\nn\n", &store).await;

    assert!(run.result.is_err());
    assert_eq!(stored(&store, "demo/API_KEY").as_deref(), Some("earlier"));
    assert_eq!(stored(&store, "demo/OTHER_TOKEN"), None);
    assert_eq!(config_text(&dir), "");
    assert!(!approved(&dir, "demo"));
}

#[tokio::test]
async fn a_server_that_fails_to_start_is_not_added_and_its_error_is_redacted() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    let source = demo_json(json!({ "API_KEY": CANARY, "FAKE_MCP_FAIL_INIT": "1" }));

    let run = add(&dir, &source, None, "y\ny\n", &store).await;

    let error = run.result.unwrap_err();
    assert!(error.contains("bad key"), "{error}");
    assert!(!error.contains(CANARY), "{error}");
    assert_eq!(stored(&store, "demo/API_KEY"), None);
    assert!(!approved(&dir, "demo"));
}

#[tokio::test]
async fn a_locked_keychain_fails_closed() {
    let dir = TempDir::new().unwrap();
    let source = demo_json(json!({ "API_KEY": CANARY }));

    let run = add(&dir, &source, None, "y\ny\n", &LockedSecretStore).await;

    assert!(run.result.unwrap_err().contains("KeychainUnavailable"));
    assert_eq!(config_text(&dir), "");
    assert!(!approved(&dir, "demo"));
}

#[tokio::test]
async fn rejects_unusable_input_without_echoing_it() {
    let dir = TempDir::new().unwrap();
    let store = InMemorySecretStore::default();
    for (source, alias, expected) in [
        (r#"{"command":"x"}"#, None, "--as"),
        (
            r#"{"mcpServers":{"Bad_Name":{"command":"x"}}}"#,
            None,
            "Bad_Name",
        ),
        (r#"{"mcpServers":{}}"#, None, "no servers"),
        (
            r#"{"mcpServers":{"a":{"command":"x"},"B":{"command":"y"}}}"#,
            None,
            "rename it in the input",
        ),
        (
            r#"{"mcpServers":{"a":{"command":"x"},"b":{"command":"y"}}}"#,
            Some("c"),
            "one server",
        ),
        (
            r#"{"mcpServers":{"a":{"url":"https://example.test"}}}"#,
            None,
            "stdio",
        ),
        (
            r#"{"mcpServers":{"a":{"command":"x","env":"canary-secret-value"}}}"#,
            None,
            "env",
        ),
        (r#"{"command": canary-secret-value}"#, Some("a"), "line 1"),
        (
            r#"{"command":"x","env":{"T":"keychain:other/TOKEN"}}"#,
            Some("a"),
            "another server",
        ),
        ("no-such-file.json", None, "no-such-file.json"),
        (
            r#""mcpServers": {"a": {"env": {"T": "canary-secret-value"}}}"#,
            None,
            "not valid JSON",
        ),
        (
            r#"'{"command":"canary-secret-value"}'"#,
            None,
            "not valid JSON",
        ),
    ] {
        let run = add(&dir, source, alias, "y\ny\n", &store).await;
        let error = run.result.unwrap_err();
        assert!(error.contains(expected), "{source}: {error}");
        assert!(!error.contains(CANARY), "{error}");
    }
    assert_eq!(config_text(&dir), "");
}
