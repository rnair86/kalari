use kalari_core::{HistoryQuery, HistoryStore, InstalledSkill};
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

impl Session {
    async fn start(config: &str, skills: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("kalari.db");
        Database::open(&db_path).unwrap();
        for (name, description) in skills {
            install(dir.path(), name, description, &format!("Use {name}."));
        }
        std::fs::write(dir.path().join("secret.txt"), "outside").unwrap();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let server = KalariServer::from_store(
            Arc::new(SqliteCatalogStore::new(db_path.clone())),
            Arc::new(ConfigSource::open(dir.path().join("config.toml")).unwrap()),
        )
        .unwrap()
        .with_history_store(Arc::new(SqliteHistoryStore::new(db_path.clone())))
        .with_skills(
            Arc::new(SqliteSkillCatalog::new(db_path)),
            dir.path().join("skills"),
        );
        let (writer, server_rx) = tokio::io::duplex(64 * 1024);
        let (server_tx, reader) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = server.serve((server_rx, server_tx)).await.unwrap();
            let _ = running.waiting().await;
        });
        let mut session = Self {
            dir,
            writer,
            reader: BufReader::new(reader),
            next_id: 0,
        };
        let init = session
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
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
    assert!(catalog.contains("- skill-00"), "{catalog}");
    assert!(catalog.contains("more"), "{catalog}");
}
