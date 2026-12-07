//! Daemon receipt capture is independent of pricing, budgets and report reads.

#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Child;

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        for name in ["config", "cache", "data"] {
            std::fs::create_dir(directory.path().join(name)).unwrap();
        }
        std::fs::write(
            directory.path().join("config/config.toml"),
            "[api.rate_limit]\nenabled = false\n",
        )
        .unwrap();
        Self { directory }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.directory.path().join(relative)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", self.directory.path())
            .env("PATH", self.path("bin"))
            .env("CAUT_CONFIG_DIR", self.path("config"))
            .env("CAUT_CACHE_DIR", self.path("cache"))
            .env("CAUT_DATA_DIR", self.path("data"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env("GEMINI_CLI_HOME", self.path("gemini"));
        command
    }

    fn start(&self, provider: &str, bad_pricing: bool) -> Child {
        let mut command = self.command();
        command
            .args([
                "serve",
                "--provider",
                provider,
                "--source",
                "cli",
                "--interval",
                "1",
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(self.path("monitor.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if bad_pricing {
            std::fs::write(self.path("broken-pricing.toml"), "invalid = [").unwrap();
            command.env("CAUT_PRICING_PATH", self.path("broken-pricing.toml"));
        }
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    async fn wait_collection(&self, accepts: impl Fn(&Value) -> bool) -> Value {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let mut last = Value::Null;
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(bytes) = std::fs::read(self.path("monitor.json"))
                    && let Ok(discovery) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(port) = discovery["port"].as_u64()
                    && let Ok(response) = client
                        .get(format!("http://127.0.0.1:{port}/health"))
                        .send()
                        .await
                    && let Ok(health) = response.json::<Value>().await
                {
                    self.assert_private_health(&health);
                    last = health["localCollection"].clone();
                    if accepts(&last) {
                        return last.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("collection did not reach the expected state: {last}"))
    }

    fn assert_private_health(&self, health: &Value) {
        let text = health["localCollection"].to_string();
        assert!(!text.contains(&self.directory.path().display().to_string()));
        assert!(!text.contains("private-transcript-content"));
        assert!(!text.contains("private-parser-fragment"));
    }

    async fn report(&self, command: &str, provider: &str) -> Value {
        let mut request = self.command();
        request.args([command, "--provider", provider, "--json"]);
        if command == "session" {
            request.arg("--list");
        }
        let output = tokio::process::Command::from(request)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn claude_log(&self) -> PathBuf {
        let path = self.path("claude/projects/private-project/session.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        path
    }

    fn gemini_log(&self) -> PathBuf {
        let path = self.path("gemini/.gemini/tmp/project/chats/session.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let header = json!({"sessionId": "gemini-collected"});
        let response = json!({
            "type": "gemini", "id": "gemini-collected-response",
            "timestamp": chrono::Utc::now(), "model": "gemini-2.5-flash",
            "content": "private-transcript-content",
            "tokens": {"input": 1000, "output": 100, "cached": 0,
                       "thoughts": 0, "tool": 0, "total": 1100}
        });
        std::fs::write(&path, format!("{header}\n{response}\n")).unwrap();
        path
    }
}

fn claude_response(id: &str, input: i64, output: i64) -> String {
    json!({
        "type": "assistant", "sessionId": "claude-collected",
        "timestamp": chrono::Utc::now(),
        "message": {"id": id, "model": "claude-sonnet-4-5",
                    "content": [{"type": "text", "text": "private-transcript-content"}],
                    "usage": {"input_tokens": input, "output_tokens": output}}
    })
    .to_string()
}

fn archive_providers(path: &Path) -> Vec<String> {
    if !path.exists() {
        return Vec::new();
    }
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let has_archive: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_usage_scopes')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    if !has_archive {
        return Vec::new();
    }
    connection
        .prepare("SELECT DISTINCT provider FROM session_usage_scopes ORDER BY provider")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<String>>>()
        .unwrap()
}

async fn stop(mut child: Child) {
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_retains_receipts_without_budgets_or_report_reads_despite_invalid_pricing() {
    let fixture = Fixture::new();
    let path = fixture.claude_log();
    let first = claude_response("first", 1000, 100);
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let _unselected = fixture.gemini_log();
    let child = fixture.start("claude", true);
    let collected = fixture
        .wait_collection(|c| c["status"] == "ready" && c["providers"][0]["responses"] == 1)
        .await;
    assert!(collected["lastSuccessAt"].is_string());
    assert_eq!(collected["providers"][0]["provider"], "claude");
    assert_eq!(collected["providers"].as_array().unwrap().len(), 1);
    assert!(!fixture.path("config/budgets.toml").exists());
    assert_eq!(
        archive_providers(&fixture.path("data/usage-history.sqlite")),
        ["claude"]
    );

    // Replaying a response while appending another must retain exactly two.
    let second = claude_response("second", 2000, 200);
    let complete = format!("{first}\n{first}\n{second}\n");
    std::fs::write(&path, &complete).unwrap();
    fixture
        .wait_collection(|c| c["status"] == "ready" && c["providers"][0]["responses"] == 2)
        .await;
    let mut append = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    writeln!(append, "{{ private-parser-fragment").unwrap();
    drop(append);
    let partial = fixture.wait_collection(|c| c["status"] == "partial").await;
    assert!(partial["lastSuccessAt"].is_string());
    assert_eq!(partial["providers"][0]["responses"], 2);
    assert!(partial["providers"][0]["coverageIssues"].as_u64().unwrap() > 0);
    std::fs::write(&path, &complete).unwrap();
    fixture.wait_collection(|c| c["status"] == "ready").await;

    // No cost or session read has happened before this native transcript loss.
    std::fs::rename(&path, fixture.path("rotated-transcript.jsonl")).unwrap();
    fixture
        .wait_collection(|c| {
            c["status"] == "partial"
                && c["providers"][0]["sourceFiles"] == 0
                && c["providers"][0]["responses"] == 2
        })
        .await;
    stop(child).await;
    let sessions = fixture.report("session", "claude").await;
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["input_tokens"], 3000);
    assert_eq!(sessions["sessions"][0]["output_tokens"], 300);
    let cost = fixture.report("cost", "claude").await;
    assert_eq!(cost["data"][0]["last30DaysTokens"], 3300);
    assert!(cost["data"][0]["last30DaysCostUsd"].as_f64().unwrap() > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_write_failure_is_visible_and_recovers_without_restarting_the_monitor() {
    let fixture = Fixture::new();
    let _native = fixture.gemini_log();
    let history = fixture.path("data/usage-history.sqlite");
    std::fs::create_dir(&history).unwrap();
    let child = fixture.start("gemini", false);
    let failed = fixture.wait_collection(|c| c["status"] == "failed").await;
    assert!(failed["lastSuccessAt"].is_null());
    assert!(failed["providers"][0]["lastSuccessAt"].is_null());
    assert!(
        failed["providers"][0]["problems"]
            .as_array()
            .unwrap()
            .contains(&json!("historyUnavailable"))
    );

    std::fs::rename(&history, fixture.path("blocked-history-directory")).unwrap();
    let recovered = fixture.wait_collection(|c| c["status"] == "ready").await;
    assert!(recovered["lastSuccessAt"].is_string());
    assert_eq!(recovered["providers"][0]["responses"], 1);
    assert_eq!(archive_providers(&history), ["gemini"]);
    stop(child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unused_local_sources_report_idle_without_claiming_saved_receipts() {
    let fixture = Fixture::new();
    let child = fixture.start("codex", false);
    let idle = fixture.wait_collection(|c| c["status"] == "idle").await;
    assert!(idle["lastSuccessAt"].is_null());
    assert!(idle["providers"][0]["lastSuccessAt"].is_null());
    assert_eq!(idle["providers"][0]["responses"], 0);
    assert_eq!(idle["providers"][0]["problems"], json!([]));
    assert!(archive_providers(&fixture.path("data/usage-history.sqlite")).is_empty());
    stop(child).await;
}
