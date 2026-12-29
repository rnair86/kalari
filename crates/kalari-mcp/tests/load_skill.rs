use kalari_core::{HistoryQuery, HistoryStore, InstalledSkill, KalariError, SkillCatalog};
use kalari_mcp::elicitation::APPROVAL_INPUT_REQUEST_ID;
use kalari_mcp::server::KalariServer;
use kalari_storage::{
    ConfigSource, Database, SqliteCatalogStore, SqliteHistoryStore, SqliteSkillCatalog,
};
use rmcp::ServiceExt;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

struct Session {
    dir: TempDir,
    writer: DuplexStream,
    reader: BufReader<DuplexStream>,
    next_id: u64,
}

fn digest_of(name: &str) -> String {
    let seed = name
        .bytes()
        .fold(1u64, |h, b| h.wrapping_mul(31) + u64::from(b));
    format!("{seed:064x}")
}

fn install(data_dir: &Path, name: &str, description: &str, body: &str) {
    let digest = digest_of(name);
    let folder = data_dir.join("skills").join(&digest);
    std::fs::create_dir_all(folder.join("scripts")).unwrap();
    std::fs::write(
        folder.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
    )
    .unwrap();
    std::fs::write(folder.join("scripts/a.py"), "print(1)\n").unwrap();
    Database::open(data_dir.join("kalari.db"))
        .unwrap()
        .insert_skill(&InstalledSkill {
            skill_name: name.to_string(),
            source_repo: "o/r".to_string(),
            source_path: name.to_string(),
            active_commit: "a".repeat(40),
            active_digest: digest,
        })
        .unwrap();
}

fn serve(data_dir: &Path) -> (DuplexStream, BufReader<DuplexStream>) {
    let db_path = data_dir.join("kalari.db");
    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path.clone())),
        Arc::new(ConfigSource::open(data_dir.join("config.toml")).unwrap()),
    )
    .unwrap()
    .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())))
    .with_skills(
        Arc::new(SqliteSkillCatalog::new(db_path)),
        data_dir.join("skills"),
    );
    connect(server)
}

fn connect(server: KalariServer) -> (DuplexStream, BufReader<DuplexStream>) {
    let (writer, server_rx) = tokio::io::duplex(64 * 1024);
    let (server_tx, reader) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve((server_rx, server_tx)).await.unwrap();
        let _ = running.waiting().await;
    });
    (writer, BufReader::new(reader))
}

impl Session {
    async fn start(config: &str, skills: &[(&str, &str)]) -> Self {
        Self::start_with(config, skills, json!({})).await
    }

    async fn start_with(config: &str, skills: &[(&str, &str)], capabilities: Value) -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        Database::open(&db_path).unwrap();
        for (name, description) in skills {
            install(dir.path(), name, description, &format!("Use {name}."));
        }
        std::fs::write(dir.path().join("secret.txt"), "outside").unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let (writer, reader) = serve(dir.path());
        let mut session = Self {
            dir,
            writer,
            reader,
            next_id: 0,
        };
        let init = session
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": capabilities,
                    "clientInfo": { "name": "skill-test", "version": "0.1.0" }
                }),
            )
            .await;
        assert!(init.get("result").is_some(), "{init}");
        session
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        session
    }

    /// A fresh connection that speaks only `2026-07-28`.
    async fn restart_stateless(self) -> Self {
        let (writer, reader) = serve(self.dir.path());
        let mut session = Self {
            dir: self.dir,
            writer,
            reader,
            next_id: 0,
        };
        let meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "skill-test", "version": "0.1.0" },
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        let found = session
            .request("server/discover", json!({ "_meta": meta }))
            .await;
        assert!(found.get("result").is_some(), "{found}");
        session
    }

    async fn send(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        self.receive().await
    }

    async fn receive(&mut self) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
            .await
            .expect("timed out waiting for server message")
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn load(&mut self, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": "load_skill", "arguments": arguments }),
        )
        .await
    }

    async fn catalog(&mut self) -> String {
        let listed = self.request("tools/list", json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        let tool = tools.iter().find(|t| t["name"] == "load_skill").unwrap();
        tool["description"].as_str().unwrap().to_string()
    }

    fn events(&self) -> Vec<kalari_core::ActivityEvent> {
        SqliteHistoryStore::new(self.dir.path().join("kalari.db"))
            .query_history(&HistoryQuery::default())
            .unwrap()
    }
}

fn text(response: &Value) -> String {
    response["result"]["content"]
        .as_array()
        .unwrap_or_else(|| panic!("{response}"))
        .iter()
        .map(|c| c["text"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn loads_skill_and_files_by_default_and_logs_each_load() {
    let mut session = Session::start("version = 1\n", &[("pdf", "Work with PDFs")]).await;
    assert!(session.catalog().await.contains("- pdf: Work with PDFs"));

    let skill = text(&session.load(json!({ "name": "pdf" })).await);
    assert!(
        skill.contains("Use pdf.") && skill.contains("scripts/a.py"),
        "{skill}"
    );
    let file = text(
        &session
            .load(json!({ "name": "pdf", "file": "scripts/a.py" }))
            .await,
    );
    assert_eq!(file, "print(1)\n");

    let events = session.events();
    assert_eq!(events.len(), 2);
    for event in events {
        assert_eq!(event.event_kind, "skill_load");
        assert_eq!(event.capability_name.as_deref(), Some("pdf"));
        assert_eq!(event.decision.as_deref(), Some("allow"));
        assert_eq!(event.outcome, kalari_core::ActivityOutcome::Ok);
    }
}

#[tokio::test]
async fn refuses_files_outside_the_skill_and_unknown_skills() {
    let mut session = Session::start("version = 1\n", &[("pdf", "PDFs")]).await;
    let absolute = session.dir.path().join("secret.txt");
    for file in [
        "../../secret.txt",
        "scripts/../../../secret.txt",
        "..\\..\\secret.txt",
        absolute.to_str().unwrap(),
        "",
        "missing.md",
        "scripts",
    ] {
        let response = session.load(json!({ "name": "pdf", "file": file })).await;
        assert!(response.get("error").is_some(), "{file}: {response}");
    }
    for arguments in [json!({ "name": "nope" }), json!({})] {
        let response = session.load(arguments).await;
        assert!(response.get("error").is_some(), "{response}");
    }
}

#[tokio::test]
async fn rules_named_for_load_skill_override_the_default_allow() {
    for (effect, code) in [
        ("deny", "ERR_TOOL_DENIED"),
        // The test client offers no elicitation, so `ask` fails closed.
        ("ask", "ERR_APPROVAL_REQUIRED"),
    ] {
        let config = format!(
            "version = 1\n[[permissions.rules]]\nmatch = \"kalari__load_skill\"\neffect = \"{effect}\"\n"
        );
        let mut session = Session::start(&config, &[("pdf", "PDFs")]).await;
        let response = session.load(json!({ "name": "pdf" })).await;
        assert_eq!(response["error"]["data"]["code"], code, "{response}");
        assert_eq!(
            session.events()[0].outcome,
            kalari_core::ActivityOutcome::Blocked
        );
    }
}

#[tokio::test]
async fn catalog_stays_within_2000_characters() {
    let long = "describes things ".repeat(40);
    let names: Vec<String> = (0..80).map(|i| format!("skill-{i:02}")).collect();
    let skills: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), long.as_str())).collect();
    let mut session = Session::start("version = 1\n", &skills).await;
    let catalog = session.catalog().await;
    assert!(catalog.chars().count() <= 2000, "{}", catalog.len());
    for name in &names {
        assert!(catalog.contains(name.as_str()), "{name} is not listed");
    }

    let names: Vec<String> = (0..300).map(|i| format!("skill-{i:03}")).collect();
    let skills: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), long.as_str())).collect();
    let mut session = Session::start("version = 1\n", &skills).await;
    let catalog = session.catalog().await;
    assert!(catalog.chars().count() <= 2000, "{}", catalog.len());
    assert!(catalog.contains("more"), "{catalog}");
}

const ASK: &str =
    "version = 1\n[[permissions.rules]]\nmatch = \"kalari__load_skill\"\neffect = \"ask\"\n";

/// Start a `load_skill` call, let `before_answer` run while the approval is open, then approve.
async fn approve(before_answer: impl FnOnce(&Path)) -> (Value, Session) {
    let capabilities = json!({ "elicitation": { "form": {} } });
    let mut session = Session::start_with(ASK, &[("pdf", "PDFs")], capabilities).await;
    let request = session.load(json!({ "name": "pdf" })).await;
    assert_eq!(request["method"], "elicitation/create", "{request}");
    before_answer(session.dir.path());
    session
        .send(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": { "action": "accept", "content": { "decision": "approve" } }
        }))
        .await;
    let response = session.receive().await;
    (response, session)
}

#[tokio::test]
async fn an_approved_ask_serves_the_skill() {
    let (response, session) = approve(|_| {}).await;
    assert!(text(&response).contains("Use pdf."));
    assert_eq!(session.events()[0].decision.as_deref(), Some("ask"));
}

#[tokio::test]
async fn a_deny_rule_added_during_approval_wins() {
    let (response, _session) = approve(|dir| {
        // A different length, so the reload is seen even within one mtime tick.
        std::fs::write(dir.join("config.toml"), ASK.replace("\"ask\"", "\"deny\"")).unwrap();
    })
    .await;
    assert_eq!(
        response["error"]["data"]["code"], "ERR_TOOL_DENIED",
        "{response}"
    );
}

#[tokio::test]
async fn a_stateless_client_approves_through_input_required() {
    let dir_session = Session::start(ASK, &[("pdf", "PDFs")]).await;
    let mut session = dir_session.restart_stateless().await;
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "skill-test", "version": "0.1.0" },
        "io.modelcontextprotocol/clientCapabilities": { "elicitation": { "form": {} } }
    });
    let call = json!({ "_meta": meta, "name": "load_skill", "arguments": { "name": "pdf" } });
    let first = session.request("tools/call", call.clone()).await;
    assert_eq!(first["result"]["resultType"], "input_required", "{first}");
    let mut retry = call;
    retry["requestState"] = first["result"]["requestState"].clone();
    retry["inputResponses"] = json!({
        APPROVAL_INPUT_REQUEST_ID: { "action": "accept", "content": { "decision": "approve" } }
    });
    let second = session.request("tools/call", retry).await;
    assert!(text(&second).contains("Use pdf."));
}

#[tokio::test]
async fn refuses_a_file_argument_that_is_not_a_string() {
    let mut session = Session::start("version = 1\n", &[("pdf", "PDFs")]).await;
    let response = session.load(json!({ "name": "pdf", "file": 5 })).await;
    assert!(response.get("error").is_some(), "{response}");
}

#[tokio::test]
async fn history_keeps_only_known_argument_names() {
    let mut session = Session::start("version = 1\n", &[("pdf", "PDFs")]).await;
    session
        .load(json!({ "name": "pdf", "sk-secret-value": 1 }))
        .await;
    assert_eq!(
        session.events()[0].arg_names_json.as_deref(),
        Some("[\"name\"]")
    );
}

struct BrokenCatalog;

impl SkillCatalog for BrokenCatalog {
    fn list_skills(&self) -> kalari_core::Result<Vec<InstalledSkill>> {
        Err(KalariError::Storage("skills are unreadable".to_string()))
    }
}

#[tokio::test]
async fn upstream_tools_stay_listed_when_the_skill_catalog_fails() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    Database::open(&db_path)
        .unwrap()
        .connection()
        .execute_batch(
            "INSERT INTO approved_servers (server_name, launch_hash, approved_command_json, status, approved_at)
             VALUES ('demo', 'h', '{}', 'approved', 1);
             INSERT INTO approved_tools (server_name, tool_name, status, approved_at)
             VALUES ('demo', 'ping', 'approved', 1);",
        )
        .unwrap();
    std::fs::write(dir.path().join("config.toml"), "version = 1\n").unwrap();
    let server = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(db_path)),
        Arc::new(ConfigSource::open(dir.path().join("config.toml")).unwrap()),
    )
    .unwrap()
    .with_skills(Arc::new(BrokenCatalog), dir.path().join("skills"));
    let (writer, reader) = connect(server);
    let mut session = Session {
        dir,
        writer,
        reader,
        next_id: 0,
    };
    let init = send_initialize(&mut session).await;
    assert!(init.get("result").is_some(), "{init}");
    assert!(
        init["result"].get("instructions").is_none(),
        "unreadable skill catalog must omit instructions: {init}"
    );
    session
        .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let listed = session.request("tools/list", json!({})).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("{listed}"))
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, ["demo__ping"]);
}

const INSTRUCTIONS_HEADER: &str =
    "Kalari has installed skills. When one fits the task, load it with Kalari's load_skill tool:";

async fn send_initialize(session: &mut Session) -> Value {
    session
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "skill-test", "version": "0.1.0" }
            }),
        )
        .await
}

#[tokio::test]
async fn initialize_and_discover_include_installed_skill_instructions() {
    let dir = TempDir::new().unwrap();
    Database::open(dir.path().join("kalari.db")).unwrap();
    install(dir.path(), "alpha", "First skill summary", "Use alpha.");
    install(dir.path(), "beta", "Second skill summary", "Use beta.");
    std::fs::write(dir.path().join("config.toml"), "version = 1\n").unwrap();

    let (writer, reader) = serve(dir.path());
    let mut session = Session {
        dir,
        writer,
        reader,
        next_id: 0,
    };
    let init = send_initialize(&mut session).await;
    let instructions = init["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("missing instructions: {init}"));
    assert!(
        instructions.starts_with(INSTRUCTIONS_HEADER),
        "{instructions}"
    );
    assert!(
        instructions.contains("\n- alpha: First skill summary"),
        "{instructions}"
    );
    assert!(
        instructions.contains("\n- beta: Second skill summary"),
        "{instructions}"
    );

    let (writer, reader) = serve(session.dir.path());
    let mut stateless = Session {
        dir: session.dir,
        writer,
        reader,
        next_id: 0,
    };
    let discover = stateless
        .request(
            "server/discover",
            json!({
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": "skill-test", "version": "0.1.0" },
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }),
        )
        .await;
    assert_eq!(
        discover["result"]["instructions"].as_str(),
        Some(instructions)
    );
}

#[tokio::test]
async fn initialize_instructions_cap_300_long_skills_at_2000_chars() {
    let dir = TempDir::new().unwrap();
    Database::open(dir.path().join("kalari.db")).unwrap();
    let long_desc = "x".repeat(300);
    for idx in 0..300 {
        let name = format!("skill-{idx:03}");
        install(dir.path(), &name, &long_desc, "Body");
    }
    std::fs::write(dir.path().join("config.toml"), "version = 1\n").unwrap();

    let (writer, reader) = serve(dir.path());
    let mut session = Session {
        dir,
        writer,
        reader,
        next_id: 0,
    };
    let init = send_initialize(&mut session).await;
    let instructions = init["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("missing instructions: {init}"));
    assert!(
        instructions.starts_with(INSTRUCTIONS_HEADER),
        "{instructions}"
    );
    assert!(
        instructions.chars().count() <= 2000,
        "instructions exceeded 2000 chars: {}",
        instructions.chars().count()
    );
    assert!(
        instructions.contains("\n- and ") && instructions.ends_with(" more"),
        "{instructions}"
    );
}

#[tokio::test]
async fn initialize_omits_instructions_when_empty_or_unconfigured() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("kalari.db");
    Database::open(&db_path).unwrap();
    std::fs::write(dir.path().join("config.toml"), "version = 1\n").unwrap();

    // Skill catalog configured, zero skills installed.
    let (writer, reader) = serve(dir.path());
    let mut empty_session = Session {
        dir,
        writer,
        reader,
        next_id: 0,
    };
    let init_empty = send_initialize(&mut empty_session).await;
    assert!(init_empty.get("result").is_some(), "{init_empty}");
    assert!(
        init_empty["result"].get("instructions").is_none(),
        "empty catalog must omit instructions: {init_empty}"
    );

    // No skill catalog configured on the server at all.
    let server_no_skills = KalariServer::from_store(
        Arc::new(SqliteCatalogStore::new(
            empty_session.dir.path().join("kalari.db"),
        )),
        Arc::new(ConfigSource::open(empty_session.dir.path().join("config.toml")).unwrap()),
    )
    .unwrap();
    let (writer, reader) = connect(server_no_skills);
    let mut unconfigured = Session {
        dir: empty_session.dir,
        writer,
        reader,
        next_id: 0,
    };
    let init_unconfigured = send_initialize(&mut unconfigured).await;
    assert!(
        init_unconfigured.get("result").is_some(),
        "{init_unconfigured}"
    );
    assert!(
        init_unconfigured["result"].get("instructions").is_none(),
        "unconfigured skills must omit instructions: {init_unconfigured}"
    );
}

#[tokio::test]
async fn get_info_reads_skills_fresh_without_caching() {
    let dir = TempDir::new().unwrap();
    Database::open(dir.path().join("kalari.db")).unwrap();
    std::fs::write(dir.path().join("config.toml"), "version = 1\n").unwrap();

    let (writer, reader) = serve(dir.path());
    let mut session = Session {
        dir,
        writer,
        reader,
        next_id: 0,
    };
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": { "name": "skill-test", "version": "0.1.0" },
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let before = session
        .request("server/discover", json!({ "_meta": meta }))
        .await;
    assert!(before["result"].get("instructions").is_none(), "{before}");

    install(session.dir.path(), "fresh", "Added later", "Use fresh.");
    let after = session
        .request("server/discover", json!({ "_meta": meta }))
        .await;
    let instructions = after["result"]["instructions"]
        .as_str()
        .unwrap_or_else(|| panic!("expected fresh instructions: {after}"));
    assert!(
        instructions.contains("\n- fresh: Added later"),
        "{instructions}"
    );
}
