//! Continuous receipt capture is independent of pricing, budgets and report reads.

#![cfg(target_os = "linux")]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStderr};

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

    fn start_watch(&self, provider: Option<&str>, offline: bool, bad_pricing: bool) -> Child {
        let mut command = self.command();
        command
            .args([
                "usage",
                "--watch",
                "--interval",
                "1",
                "--source",
                "cli",
                "--json",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(provider) = provider {
            command.args(["--provider", provider]);
        }
        if offline {
            command.arg("--offline");
        }
        if bad_pricing {
            std::fs::write(self.path("broken-pricing.toml"), "invalid = [").unwrap();
            command.env("CAUT_PRICING_PATH", self.path("broken-pricing.toml"));
        }
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn slow_claude(&self) {
        std::fs::create_dir_all(self.path("bin")).unwrap();
        let executable = self.path("bin/claude");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
printf started > "$HOME/quota-started"
while [ ! -e "$HOME/quota-release" ]; do /bin/sleep 0.02; done
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    async fn wait_receipts(&self, provider: &str, count: i64) {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if archive_responses(&self.path("data/usage-history.sqlite"), provider) == count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{provider} did not retain {count} receipts"));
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

    async fn ready_batches(&self, minimum: u64, input: i64) -> Value {
        self.wait_collection(|health| {
            health["status"] == "ready"
                && health["completedBatches"]
                    .as_u64()
                    .is_some_and(|count| count >= minimum)
                && archive_input_tokens(&self.path("data/usage-history.sqlite"), "claude")
                    == Some(input)
        })
        .await
    }

    fn replace_native_preserving_size_and_mtime(&self, path: &Path, contents: &str) {
        let before = path.metadata().unwrap();
        let replacement = self.path("replacement.jsonl");
        std::fs::write(&replacement, contents).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        assert_eq!(replacement.metadata().unwrap().len(), before.len());
        assert_eq!(
            replacement.metadata().unwrap().modified().unwrap(),
            before.modified().unwrap()
        );
        std::fs::rename(path, self.path("original-transcript.jsonl")).unwrap();
        std::fs::rename(replacement, path).unwrap();
    }

    fn replace_archive_document_without_revision_change(&self, document: &str) -> String {
        let connection =
            rusqlite::Connection::open(self.path("data/usage-history.sqlite")).unwrap();
        let before: (i64, String) = connection
            .query_row(
                "SELECT revision, revision_token FROM session_usage_scopes WHERE provider='claude'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let original: String = connection
            .query_row("SELECT usage_json FROM session_usage_archive", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            connection
                .execute("UPDATE session_usage_archive SET usage_json=?1", [document])
                .unwrap(),
            1
        );
        let after: (i64, String) = connection
            .query_row(
                "SELECT revision, revision_token FROM session_usage_scopes WHERE provider='claude'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            before, after,
            "this mutation must exercise archive metadata invalidation, not revision invalidation"
        );
        original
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

fn archive_responses(path: &Path, provider: &str) -> i64 {
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return 0;
    };
    connection
        .query_row(
            "SELECT COALESCE(SUM(json_array_length(usage_json, '$.responses')), 0)
             FROM session_usage_archive JOIN session_usage_scopes USING (scope_key)
             WHERE provider = ?1",
            [provider],
            |row| row.get(0),
        )
        // Opening the database may race with its initial schema migration.
        .unwrap_or_default()
}

fn archive_input_tokens(path: &Path, provider: &str) -> Option<i64> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    connection
        .query_row(
            "SELECT SUM(json_extract(response.value, '$.tokens.input'))
         FROM session_usage_archive AS archive
         JOIN session_usage_scopes AS scope USING(scope_key)
         JOIN json_each(archive.usage_json, '$.responses') AS response
         WHERE scope.provider=?1",
            [provider],
            |row| row.get(0),
        )
        .ok()
}

async fn next_collection_message(lines: &mut Lines<BufReader<ChildStderr>>) -> String {
    loop {
        let line = lines
            .next_line()
            .await
            .unwrap()
            .expect("watch exited before reporting collection health");
        if line.starts_with("[receipts]") {
            return line;
        }
    }
}

async fn stop_watch(mut child: Child) {
    let status = tokio::process::Command::new("/bin/kill")
        .args(["-s", "INT"])
        .arg(child.id().unwrap().to_string())
        .status()
        .await
        .unwrap();
    assert!(status.success());
    let exited = tokio::time::timeout(Duration::from_secs(3), child.wait())
        .await
        .expect("watch must stop without waiting for a quota request or native scan")
        .unwrap();
    assert!(exited.success());
}

async fn stop(mut child: Child) {
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_request_metadata_replays_count_once_in_costs_sessions_and_budgets() {
    let fixture = Fixture::new();
    let path = fixture.claude_log();
    let original = claude_response("msg_replayed", 1000, 100);
    let mut enriched: Value = serde_json::from_str(&original).unwrap();
    enriched["requestId"] = json!("req_shared");
    let mut separate: Value =
        serde_json::from_str(&claude_response("msg_distinct", 500, 50)).unwrap();
    separate["requestId"] = json!("req_shared");
    std::fs::write(&path, format!("{original}\n{enriched}\n{separate}\n")).unwrap();
    std::fs::write(
        fixture.path("config/budgets.toml"),
        "[settings]\ntimezone='utc'\n[claude]\ndaily_cost_usd=0.01\nalert_at_percent=[]\n",
    )
    .unwrap();
    for live in [true, false] {
        if !live {
            std::fs::rename(&path, fixture.path("rotated-transcript.jsonl")).unwrap();
        }
        let cost = fixture.report("cost", "claude").await;
        assert_eq!(cost["data"][0]["last30DaysTokens"], 1650);
        assert!((cost["data"][0]["last30DaysCostUsd"].as_f64().unwrap() - 0.00675).abs() < 1e-12);
        let sessions = fixture.report("session", "claude").await;
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(sessions["sessions"][0]["input_tokens"], 1500);
        assert_eq!(sessions["sessions"][0]["output_tokens"], 150);
        assert_eq!(sessions["coverageComplete"], live);
        let budget = fixture.report("budget", "claude").await;
        let daily = &budget["providers"][0]["budgets"][0];
        assert!((daily["knownCostUsd"].as_f64().unwrap() - 0.00675).abs() < 1e-12);
        if live {
            assert_eq!(daily["health"], "ok");
            assert!((daily["spentUsd"].as_f64().unwrap() - 0.00675).abs() < 1e-12);
        } else {
            assert!(daily["spentUsd"].is_null());
        }
        assert_eq!(
            archive_responses(&fixture.path("data/usage-history.sqlite"), "claude"),
            2
        );
    }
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
async fn warmed_collector_rechecks_native_replacement_archive_corruption_and_source_loss() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.path("config/config.toml"),
        "[api.rate_limit]\nenabled = false\n[storage]\nretention = 'unlimited'\n",
    )
    .unwrap();
    let path = fixture.claude_log();
    let first = claude_response("checkpoint-receipt", 1000, 100);
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let child = fixture.start("claude", false);
    // Ingest, quiet archive verification, then an unchanged production tick.
    let warmed = fixture.ready_batches(3, 1000).await;
    assert_eq!(warmed["providers"][0]["responses"], 1);

    let mut replacement: Value = serde_json::from_str(&first).unwrap();
    replacement["message"]["usage"]["input_tokens"] = json!(2000);
    fixture.replace_native_preserving_size_and_mtime(&path, &format!("{replacement}\n"));
    let updated = fixture
        .ready_batches(warmed["completedBatches"].as_u64().unwrap() + 1, 2000)
        .await;
    assert_eq!(updated["providers"][0]["responses"], 1);
    // The changed archive also needs a quiet verification before cache reuse.
    let warmed = fixture
        .ready_batches(updated["completedBatches"].as_u64().unwrap() + 2, 2000)
        .await;
    // Valid JSON passes the table constraint, but lacks the required receipt
    // document fields and must fail archive decoding on the next collection.
    let healthy_document = fixture.replace_archive_document_without_revision_change("{}");
    let failed = fixture
        .wait_collection(|health| {
            health["status"] == "failed"
                && health["completedBatches"]
                    .as_u64()
                    .is_some_and(|count| count > warmed["completedBatches"].as_u64().unwrap())
        })
        .await;
    assert!(
        failed["providers"][0]["problems"]
            .as_array()
            .unwrap()
            .contains(&json!("historyUnavailable"))
    );
    assert_eq!(failed["providers"][0]["sourceFiles"], 1);

    fixture.replace_archive_document_without_revision_change(&healthy_document);
    let repaired = fixture
        .ready_batches(failed["completedBatches"].as_u64().unwrap() + 1, 2000)
        .await;
    fixture
        .ready_batches(repaired["completedBatches"].as_u64().unwrap() + 1, 2000)
        .await;
    std::fs::rename(&path, fixture.path("rotated-transcript.jsonl")).unwrap();
    let retained = fixture
        .wait_collection(|health| {
            health["status"] == "partial"
                && health["providers"][0]["sourceFiles"] == 0
                && health["providers"][0]["responses"] == 1
        })
        .await;
    assert!(
        retained["providers"][0]["problems"]
            .as_array()
            .unwrap()
            .contains(&json!("incompleteCoverage"))
    );
    assert_eq!(
        archive_input_tokens(&fixture.path("data/usage-history.sqlite"), "claude"),
        Some(2000)
    );
    stop(child).await;
    let sessions = fixture.report("session", "claude").await;
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["input_tokens"], 2000);
    assert_eq!(sessions["sessions"][0]["output_tokens"], 100);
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
    assert_eq!(
        archive_providers(&fixture.path("data/usage-history.sqlite")),
        [] as [String; 0]
    );
    stop(child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_retains_receipts_without_budgets_despite_failed_quota_requests_and_bad_pricing() {
    let fixture = Fixture::new();
    let path = fixture.claude_log();
    let first = claude_response("watch-first", 1000, 100);
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let _unselected = fixture.gemini_log();
    let child = fixture.start_watch(Some("claude"), false, true);
    fixture.wait_receipts("claude", 1).await;
    assert!(!fixture.path("config/budgets.toml").exists());
    assert_eq!(
        archive_providers(&fixture.path("data/usage-history.sqlite")),
        ["claude"]
    );

    let second = claude_response("watch-second", 2000, 200);
    std::fs::write(&path, format!("{first}\n{first}\n{second}\n")).unwrap();
    fixture.wait_receipts("claude", 2).await;
    // The archive must already exist before any report request or log loss.
    std::fs::rename(path, fixture.path("rotated-transcript.jsonl")).unwrap();
    stop_watch(child).await;
    let sessions = fixture.report("session", "claude").await;
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["input_tokens"], 3000);
    assert_eq!(sessions["sessions"][0]["output_tokens"], 300);
    let cost = fixture.report("cost", "claude").await;
    assert_eq!(cost["data"][0]["last30DaysTokens"], 3300);
    assert!(cost["data"][0]["last30DaysCostUsd"].as_f64().unwrap() > 0.0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_collection_changes_provider_selection_while_quota_requests_are_blocked() {
    let fixture = Fixture::new();
    fixture.slow_claude();
    let path = fixture.claude_log();
    let first = claude_response("selected-first", 1000, 100);
    std::fs::write(&path, format!("{first}\n")).unwrap();
    let _gemini = fixture.gemini_log();
    std::fs::write(
        fixture.path("config/config.toml"),
        "[api.rate_limit]\nenabled = false\n[providers]\ndefault_providers = ['claude']\n",
    )
    .unwrap();
    let child = fixture.start_watch(None, false, false);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.path("quota-started").exists() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("the quota request must be in flight");
    fixture.wait_receipts("claude", 1).await;
    std::fs::write(
        fixture.path("config/config.toml"),
        "[api.rate_limit]\nenabled = false\n[providers]\ndefault_providers = ['gemini']\n",
    )
    .unwrap();
    fixture.wait_receipts("gemini", 1).await;

    let second = claude_response("no-longer-selected", 9000, 900);
    std::fs::write(path, format!("{first}\n{second}\n")).unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        archive_responses(&fixture.path("data/usage-history.sqlite"), "claude"),
        1,
        "a removed provider must not be collected again"
    );
    assert!(!fixture.path("quota-release").exists());
    stop_watch(child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_collection_failures_are_sanitized_nonrepeating_and_recover() {
    let fixture = Fixture::new();
    let _native = fixture.gemini_log();
    let history = fixture.path("data/usage-history.sqlite");
    std::fs::create_dir(&history).unwrap();
    let mut child = fixture.start_watch(Some("gemini"), false, false);
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let warning =
        tokio::time::timeout(Duration::from_secs(10), next_collection_message(&mut lines))
            .await
            .unwrap();
    assert!(warning.contains("history storage is unavailable"));
    assert!(!warning.contains(&fixture.directory.path().display().to_string()));
    assert!(!warning.contains("private-transcript-content"));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(2200),
            next_collection_message(&mut lines)
        )
        .await
        .is_err(),
        "repeated failed scans must not repeat the same warning"
    );

    std::fs::rename(history, fixture.path("blocked-history-directory")).unwrap();
    let recovered =
        tokio::time::timeout(Duration::from_secs(10), next_collection_message(&mut lines))
            .await
            .unwrap();
    assert_eq!(
        recovered,
        "[receipts] Local receipt capture warnings cleared"
    );
    fixture.wait_receipts("gemini", 1).await;
    stop_watch(child).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_watch_never_writes_history_even_with_budgets_and_notifications_enabled() {
    let fixture = Fixture::new();
    std::fs::write(fixture.claude_log(), claude_response("offline", 1000, 100)).unwrap();
    std::fs::write(
        fixture.path("config/budgets.toml"),
        "[settings]\ntimezone = 'utc'\n[claude]\ndaily_cost_usd = 1\n",
    )
    .unwrap();
    std::fs::write(
        fixture.path("config/config.toml"),
        "[api.rate_limit]\nenabled = false\n[notifications]\nenabled = true\n",
    )
    .unwrap();
    let mut child = fixture.start_watch(Some("claude"), true, false);
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(child.try_wait().unwrap().is_none());
    assert!(!fixture.path("data/usage-history.sqlite").exists());
    stop_watch(child).await;
}
