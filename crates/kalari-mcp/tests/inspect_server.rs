use kalari_core::{ServerLaunchSpec, ServerName};
use kalari_mcp::inspect::inspect_server;
use std::collections::BTreeMap;
use std::time::Duration;

async fn inspect(
    env: &[(&str, &str)],
    secrets: &[String],
    timeout: Duration,
) -> Result<usize, String> {
    let spec = ServerLaunchSpec {
        command: env!("CARGO_BIN_EXE_fake_mcp_server").to_string(),
        args: Vec::new(),
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect::<BTreeMap<_, _>>(),
    };
    let name = ServerName::parse("demo").unwrap();
    inspect_server(&name, &spec, secrets, timeout)
        .await
        .map(|tools| tools.len())
}

#[tokio::test]
async fn gives_up_on_a_server_that_never_initializes() {
    let error = inspect(
        &[("FAKE_MCP_HANG_INIT", "1")],
        &[],
        Duration::from_millis(500),
    )
    .await
    .unwrap_err();
    assert!(error.contains("ERR_SERVER_STARTUP_TIMEOUT"), "{error}");
}

#[tokio::test]
async fn refuses_tool_definitions_that_repeat_a_secret() {
    let secret = "Echoes input".to_string();
    let error = inspect(&[], std::slice::from_ref(&secret), Duration::from_secs(20))
        .await
        .unwrap_err();
    assert!(error.contains("repeats a secret"), "{error}");
    assert!(!error.contains(&secret), "{error}");
}
