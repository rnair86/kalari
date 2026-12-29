//! Secret scrubbing and placeholder-preservation tests.

use crate::support::*;
use kalari_core::InMemorySecretStore;
use serde_json::{Value, json};
use tempfile::TempDir;

#[test]
fn mixed_literal_secret_with_placeholder_is_scrubbed_not_treated_as_placeholder() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let mixed_env = "real-secret-${SUFFIX}";
    let mixed_url = "postgres://${USER}:realpass@${HOST}/db";
    let mixed_arg = "--token=prefix-${VAR}";
    let mixed_arg2 = "--token=real-secret-${SUFFIX}";
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "args": [mixed_arg, mixed_arg2],
                "env": {
                    "API_KEY": mixed_env,
                    "DATABASE_URL": mixed_url,
                    "FALLBACK_KEY": "${API_KEY:-sk-live-secret}",
                    "DATABASE_URL_QUERY": "postgres://app:${PASS}@host/db?token=sk-live-secret",
                    "MODE": "fast"
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains("real-secret"), "{output}");
    assert!(!output.contains("realpass"), "{output}");
    assert!(!output.contains("sk-live-secret"), "{output}");
    let backup = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .map(std::fs::read_to_string)
        .unwrap()
        .unwrap();
    let sidecar = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    for text in [&backup, &sidecar] {
        assert!(!text.contains("real-secret"), "{text}");
        assert!(!text.contains("realpass"), "{text}");
        assert!(!text.contains("sk-live-secret"), "{text}");
    }
    assert_eq!(stored(&store, "demo/API_KEY").as_deref(), Some(mixed_env));
    assert_eq!(
        stored(&store, "demo/DATABASE_URL").as_deref(),
        Some(mixed_url)
    );
    assert_eq!(stored(&store, "demo/TOKEN").as_deref(), Some(mixed_arg));
    assert_eq!(stored(&store, "demo/TOKEN_2").as_deref(), Some(mixed_arg2));
    assert_eq!(
        stored(&store, "demo/FALLBACK_KEY").as_deref(),
        Some("${API_KEY:-sk-live-secret}")
    );
    assert_eq!(
        stored(&store, "demo/DATABASE_URL_QUERY").as_deref(),
        Some("postgres://app:${PASS}@host/db?token=sk-live-secret")
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn placeholders_are_preserved_in_backups_and_restores_for_both_agents() {
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let claude = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "args": [
                    "--header=Bearer ${TOKEN}",
                    "--header",
                    "Authorization: Bearer ${TOKEN}",
                    "--token",
                    "prefix-${VAR}",
                    "--config={file:./config.json}",
                    "--data=${DATA:-fallback}",
                    "--token=${API_TOKEN}"
                ],
                "env": {
                    "API_KEY": "${API_KEY}",
                    "CONFIG": "{env:CONFIG}",
                    "SECRET_FILE": "{file:./secret.txt}",
                    "AUTHORIZATION": "Authorization: Bearer ${TOKEN}",
                    "AUTH_HEADER": "Bearer ${TOKEN}",
                    "DATABASE_URL": "postgres://${USER}:${PASS}@host/db",
                    "DATABASE_URL_APP": "postgres://app:${PASS}@host/db",
                    "DATABASE_URL_DIGITS": "postgres://app1:${PASS}@host/db",
                    "REDIS_URL": "redis://:${PASS}@host:6379/0",
                    "LEGACY": "keychain:demo/EXISTING",
                    "MODE": "fast"
                }
            },
            "secret-srv": {
                "type": "stdio",
                "command": "secret-server",
                "env": { "API_KEY": CANARY_ENV }
            }
        }
    });
    let claude_path = project.path().join(".mcp.json");
    std::fs::write(&claude_path, serde_json::to_string_pretty(&claude).unwrap()).unwrap();
    let opencode = json!({
        "mcp": {
            "servers": {
                "demo": {
                    "type": "local",
                    "command": [
                        "demo-server",
                        "--api-key",
                        "{env:MCP_API_KEY}",
                        "--config={file:./config.json}",
                        "--data=${DATA:-fallback}"
                    ],
                    "environment": {
                        "API_KEY": "${API_KEY}",
                        "URL": "{env:API_URL}",
                        "TOKEN_FILE": "{file:./token.txt}",
                        "AUTH_HEADER": "Bearer ${TOKEN}",
                        "OC_AUTH_HEADER": "Bearer {env:TOKEN}",
                        "DATABASE_URL": "postgres://${USER}:${PASS}@host/db",
                        "DATABASE_URL_APP": "postgres://app:${PASS}@host/db",
                        "DATABASE_URL_DIGITS": "postgres://app1:${PASS}@host/db",
                        "REDIS_URL": "redis://:${PASS}@host:6379/0",
                        "LEGACY": "keychain:demo/EXISTING",
                        "MODE": "fast"
                    }
                }
            }
        }
    });
    let opencode_path = project.path().join("opencode.json");
    std::fs::write(
        &opencode_path,
        serde_json::to_string_pretty(&opencode).unwrap(),
    )
    .unwrap();

    let store = InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect claude failed: {err}\n{output}"));
    let (result, output) = run_connect_with_store(&project, &state, "opencode", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect opencode failed: {err}\n{output}"));

    assert_eq!(
        stored(&store, "secret-srv/API_KEY").as_deref(),
        Some(CANARY_ENV)
    );
    assert_eq!(stored(&store, "demo/API_KEY"), None);
    assert_eq!(stored(&store, "demo/TOKEN"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL_APP"), None);
    assert_eq!(stored(&store, "demo/DATABASE_URL_DIGITS"), None);
    assert_eq!(stored(&store, "demo/REDIS_URL"), None);

    let claude_placeholders = [
        "${API_KEY}",
        "{env:CONFIG}",
        "{file:./secret.txt}",
        "Authorization: Bearer ${TOKEN}",
        "Bearer ${TOKEN}",
        "postgres://${USER}:${PASS}@host/db",
        "postgres://app:${PASS}@host/db",
        "postgres://app1:${PASS}@host/db",
        "redis://:${PASS}@host:6379/0",
        "--header=Bearer ${TOKEN}",
        "prefix-${VAR}",
        "--config={file:./config.json}",
        "${DATA:-fallback}",
        "${API_TOKEN}",
        "keychain:demo/EXISTING",
    ];
    let opencode_placeholders = [
        "{env:MCP_API_KEY}",
        "{env:API_URL}",
        "{file:./token.txt}",
        "Bearer ${TOKEN}",
        "Bearer {env:TOKEN}",
        "postgres://${USER}:${PASS}@host/db",
        "postgres://app:${PASS}@host/db",
        "postgres://app1:${PASS}@host/db",
        "redis://:${PASS}@host:6379/0",
        "--config={file:./config.json}",
        "${DATA:-fallback}",
        "${API_KEY}",
        "keychain:demo/EXISTING",
    ];
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let sidecar: Value = serde_json::from_str(&sidecar_text).unwrap();
    for entry in sidecar["entries"].as_array().unwrap() {
        let backup = std::fs::read_to_string(entry["backup_path"].as_str().unwrap()).unwrap();
        let expected = if entry["agent"] == "claude-code" {
            &claude_placeholders[..]
        } else {
            &opencode_placeholders[..]
        };
        for placeholder in expected {
            assert!(
                backup.contains(placeholder),
                "backup missing {placeholder}: {backup}"
            );
            assert!(
                sidecar_text.contains(placeholder),
                "sidecar missing {placeholder}"
            );
        }
        assert!(!backup.contains("keychain:demo/API_KEY"), "{backup}");
    }

    // Connect stored secret-srv/API_KEY; restore refills it from the same test store.
    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect claude failed: {err}\n{output}"));
    let restored_claude: Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
    assert_eq!(restored_claude, claude);

    let (result, output) = run_disconnect_with(&project, &state, "opencode", &store, "n\n");
    result.unwrap_or_else(|err| panic!("disconnect opencode failed: {err}\n{output}"));
    let restored_opencode: Value =
        serde_json::from_str(&std::fs::read_to_string(&opencode_path).unwrap()).unwrap();
    assert_eq!(restored_opencode, opencode);
}

#[test]
fn opaque_placeholder_fallback_in_secret_field_is_scrubbed() {
    const OPAQUE_DEFAULT: &str = "OpaqueFallback9f2c1d";
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let fallback_value = format!("${{TOKEN:-{OPAQUE_DEFAULT}}}");
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": { "API_KEY": fallback_value }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains(OPAQUE_DEFAULT), "{output}");
    assert_eq!(
        stored(&store, "demo/API_KEY").as_deref(),
        Some(fallback_value.as_str())
    );

    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    assert!(!sidecar_text.contains(OPAQUE_DEFAULT), "{sidecar_text}");
    assert!(!backup_text.contains(OPAQUE_DEFAULT), "{backup_text}");

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn url_query_and_fragment_literal_values_are_scrubbed() {
    const OPAQUE_QUERY: &str = "OpaqueSignature7a4b3e";
    const OPAQUE_FRAGMENT: &str = "OpaqueFragment5d6e7f";
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let query_url = format!("postgres://app:${{PASS}}@host/db?sig={OPAQUE_QUERY}");
    let fragment_url = format!("postgres://app:${{PASS}}@host/db#{OPAQUE_FRAGMENT}");
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": {
                    "DATABASE_URL": query_url,
                    "DATABASE_URL_FRAGMENT": fragment_url
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();

    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    for canary in [OPAQUE_QUERY, OPAQUE_FRAGMENT] {
        assert!(!output.contains(canary), "{output}");
    }
    assert_eq!(
        stored(&store, "demo/DATABASE_URL").as_deref(),
        Some(query_url.as_str())
    );
    assert_eq!(
        stored(&store, "demo/DATABASE_URL_FRAGMENT").as_deref(),
        Some(fragment_url.as_str())
    );
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    for canary in [OPAQUE_QUERY, OPAQUE_FRAGMENT] {
        assert!(!sidecar_text.contains(canary), "{sidecar_text}");
        assert!(!backup_text.contains(canary), "{backup_text}");
    }

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}

#[test]
fn auth_header_with_embedded_literal_prefix_is_scrubbed() {
    const CANARY: &str = "ghp_AUTHHEADER7a4b3e";
    const SK_CANARY: &str = "sk-canary123";
    let mixed_header = format!("{CANARY}: Bearer ${{TOKEN}}");
    let sk_header = format!("{SK_CANARY}: Bearer ${{TOKEN}}");
    let project = TempDir::new().unwrap();
    let state = state_dir(&project);
    std::fs::create_dir_all(&state).unwrap();
    let config = json!({
        "mcpServers": {
            "demo": {
                "type": "stdio",
                "command": "demo-server",
                "env": {
                    "AUTHORIZATION": mixed_header,
                    "AUTHORIZATION_SK": sk_header,
                    "AUTH_HEADER": "Bearer ${TOKEN}",
                    "VALID_HEADER": "X-Api-Key: Bearer ${TOKEN}"
                }
            }
        }
    });
    let path = project.path().join(".mcp.json");
    std::fs::write(&path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    let store = InMemorySecretStore::default();
    let (result, output) =
        run_connect_with_store(&project, &state, "claude-code", true, "", &store);
    result.unwrap_or_else(|err| panic!("connect failed: {err}\n{output}"));
    assert!(!output.contains(CANARY), "{output}");
    assert!(!output.contains(SK_CANARY), "{output}");
    assert_eq!(
        stored(&store, "demo/AUTHORIZATION").as_deref(),
        Some(mixed_header.as_str())
    );
    assert_eq!(
        stored(&store, "demo/AUTHORIZATION_SK").as_deref(),
        Some(sk_header.as_str())
    );
    let sidecar_text = std::fs::read_to_string(sidecar_path(&state)).unwrap();
    let backup_path = read_sidecar(&state)["entries"][0]["backup_path"]
        .as_str()
        .unwrap()
        .to_string();
    let backup_text = std::fs::read_to_string(backup_path).unwrap();
    assert!(!sidecar_text.contains(CANARY), "{sidecar_text}");
    assert!(!backup_text.contains(CANARY), "{backup_text}");
    assert!(!sidecar_text.contains(SK_CANARY), "{sidecar_text}");
    assert!(!backup_text.contains(SK_CANARY), "{backup_text}");
    assert!(
        backup_text.contains("Bearer ${TOKEN}"),
        "bare-scheme placeholder should be preserved: {backup_text}"
    );
    assert!(
        backup_text.contains("X-Api-Key: Bearer ${TOKEN}"),
        "validated header placeholder should be preserved: {backup_text}"
    );

    let (result, output) = run_disconnect_with(&project, &state, "claude-code", &store, "y\n");
    result.unwrap_or_else(|err| panic!("disconnect failed: {err}\n{output}"));
    let restored: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(restored, config);
}
