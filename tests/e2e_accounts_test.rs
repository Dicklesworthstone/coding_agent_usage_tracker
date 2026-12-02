//! Account registry commands through the actual CLI and persisted histories.
//!
//! Linux tests use XDG overrides to isolate the binary from real user data.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use caut::core::provider::Provider;
use caut::storage::token_accounts::{TokenAccount, TokenAccountStore};
use caut::storage::{HistoryStore, SnapshotTrigger};
use caut::test_utils::make_test_provider_payload;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct TestHome {
    root: TempDir,
}

impl TestHome {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
        }
    }

    fn history_path(&self) -> PathBuf {
        self.root.path().join("data/caut/usage-history.sqlite")
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(args)
            .env("HOME", self.root.path())
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.command(args);
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn record(&self, label: &str, token_id: &str) {
        let store = HistoryStore::open(&self.history_path()).unwrap();
        let mut payload = make_test_provider_payload("claude", "oauth");
        payload.account = Some(label.to_string());
        store
            .record_fetch(&payload, SnapshotTrigger::Periodic, Some(token_id), None)
            .unwrap();
    }
}

#[test]
fn account_registry_lifecycle_preserves_history_and_supports_all_formats() {
    let home = TestHome::new();
    let empty = home.json(&["accounts", "list", "--json"]);
    assert_eq!(empty["schemaVersion"], "caut.v1");
    assert_eq!(empty["accounts"], serde_json::json!([]));
    assert!(!home.history_path().exists());

    home.record("work", "private-token-id");
    let list = home.json(&["accounts", "list", "--provider", "claude", "--json"]);
    let account_id = list["accounts"][0]["accountId"].as_str().unwrap();
    assert_eq!(list["accounts"][0]["label"], "work");
    assert!(
        list["accounts"][0]["latest"]["usageComplete"]
            .as_bool()
            .unwrap()
    );
    assert!(!list.to_string().contains("token:private-token-id"));

    let labeled = home.json(&[
        "accounts", "label", account_id, "Research", "--pretty", "--json",
    ]);
    assert_eq!(labeled["accounts"][0]["label"], "Research");
    home.record("renamed-by-provider", "private-token-id");
    let shown = home.json(&["accounts", "show", "Research", "--limit", "1", "--json"]);
    assert_eq!(shown["accounts"][0]["snapshotCount"], 2);
    assert_eq!(shown["accounts"][0]["history"].as_array().unwrap().len(), 1);
    assert_eq!(shown["accounts"][0]["accountId"], account_id);

    for (format, expected) in [
        ("human", "Observed accounts"),
        ("md", "# Observed accounts"),
    ] {
        let output = home.command(&["accounts", "show", account_id, "--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(expected));
        assert!(text.contains("Research"));
        assert!(text.contains("Recent observations (2)"));
        assert!(!text.contains('\u{1b}'));
    }

    let deactivated = home.json(&["accounts", "deactivate", account_id, "--json"]);
    assert_eq!(deactivated["accounts"][0]["tracked"], false);
    assert_eq!(
        home.json(&["accounts", "list", "--json"])["accounts"],
        serde_json::json!([])
    );
    assert_eq!(
        home.json(&["accounts", "list", "--all", "--json"])["accounts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let preserved = home.json(&["accounts", "show", account_id, "--json"]);
    assert_eq!(preserved["accounts"][0]["snapshotCount"], 2);
    let reactivated = home.json(&["accounts", "reactivate", account_id, "--json"]);
    assert_eq!(reactivated["accounts"][0]["tracked"], true);
    assert_eq!(
        reactivated["accounts"][0]["lastSeenAt"],
        deactivated["accounts"][0]["lastSeenAt"]
    );
    let cleared = home.json(&["accounts", "label", account_id, "--clear", "--json"]);
    assert_eq!(cleared["accounts"][0]["label"], "renamed-by-provider");
}

#[test]
fn ambiguous_and_invalid_account_commands_make_no_changes() {
    let home = TestHome::new();
    home.record("shared", "first");
    home.record("shared", "second");
    for args in [
        vec!["accounts", "show", "shared"],
        vec!["accounts", "deactivate", "test@example.com"],
        vec!["accounts", "label", "shared", "different"],
    ] {
        let output = home.command(&args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("ambiguous"));
        assert_eq!(output.stdout, [] as [u8; 0]);
    }
    for args in [
        vec!["accounts", "show", "shared", "--limit", "0"],
        vec!["accounts", "show", "shared", "--limit", "1001"],
        vec!["accounts", "label", "shared"],
        vec!["accounts", "label", "shared", "new", "--clear"],
    ] {
        assert!(!home.command(&args).status.success());
    }
    let listed = home.json(&["accounts", "list", "--json"]);
    let accounts = listed["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(
        accounts
            .iter()
            .all(|account| account["label"] == "shared" && account["tracked"] == true)
    );
    assert!(accounts.iter().all(|account| account["snapshotCount"] == 1));
}

fn isolated_account_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", home.join("bin"))
        .env("CAUT_CONFIG", home.join("monitor.toml"))
        .env("CAUT_CONFIG_DIR", home.join("config"))
        .env("CAUT_CACHE_DIR", home.join("cache"))
        .env("CAUT_DATA_DIR", home.join("data"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("NO_COLOR", "1");
    command
}

fn multi_provider_home(api_base: &str) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    for directory in ["config", "bin", "codex", "claude"] {
        std::fs::create_dir_all(temp.path().join(directory)).unwrap();
    }
    std::fs::write(
        temp.path().join("monitor.toml"),
        format!(
            "[providers.codex]\napi_base = '{api_base}'\n\
             [providers.claude]\napi_base = '{api_base}'\n"
        ),
    )
    .unwrap();
    temp
}

fn account_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON: {error}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

async fn account_quota(server: &MockServer, provider: Provider, token: &str, used: u8, calls: u64) {
    let (endpoint, body) = match provider {
        Provider::Codex => (
            "/api/codex/usage",
            json!({"rate_limit": {"allowed": true, "primary_window": {
                "used_percent": used, "limit_window_seconds": 18000
            }}}),
        ),
        Provider::Claude => (
            "/api/oauth/usage",
            json!({"five_hour": {"utilization": used}}),
        ),
        _ => panic!("unsupported test provider"),
    };
    Mock::given(method("GET"))
        .and(path(endpoint))
        .and(header("Authorization", format!("Bearer {token}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(calls)
        .mount(server)
        .await;
}

fn account_history_fingerprints(home: &Path) -> Vec<Value> {
    let output = isolated_account_command(home)
        .args(["accounts", "list", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    account_output(&output)["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| {
            json!([
                account["accountId"],
                account["snapshotCount"],
                account["latest"]["snapshotId"],
                account["lastSeenAt"]
            ])
        })
        .collect()
}

fn offline_mcp_accounts(home: &Path) -> Value {
    let mut child = isolated_account_command(home)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut input = child.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "account-regression", "version": "1"}
            }}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "caut_usage_status",
                "arguments": {"provider": "both", "all_accounts": true, "offline": true}
            }}),
        ] {
            writeln!(input, "{message}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|response| response["id"] == 2)
        .unwrap();
    assert_eq!(response["result"]["isError"], false);
    response["result"]["structuredContent"].clone()
}

async fn multi_provider_accounts(server: &MockServer) -> TempDir {
    let temp = multi_provider_home(&server.uri());
    let home = temp.path();
    let store_path = home.join("config/token-accounts.json");
    let mut store = TokenAccountStore::load(&store_path).unwrap();
    for (provider, label, token, used, calls) in [
        (Provider::Codex, "personal", "codex-personal", 10, 1),
        (Provider::Codex, "team", "codex-team", 30, 1),
        (Provider::Claude, "personal", "sk-ant-oat01-personal", 20, 1),
        (Provider::Claude, "team", "sk-ant-oat01-team", 70, 2),
    ] {
        store
            .add(provider, TokenAccount::new(label, token))
            .unwrap();
        account_quota(server, provider, token, used, calls).await;
    }
    store
        .add(
            Provider::Claude,
            TokenAccount::new("broken", "sk-ant-oat01-broken"),
        )
        .unwrap();
    store.set_active(Provider::Codex, "team").unwrap();
    store.set_active(Provider::Claude, "team").unwrap();
    store.save().unwrap();
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", "Bearer sk-ant-oat01-broken"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "expired"})))
        .expect(1)
        .mount(server)
        .await;
    temp
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_accounts_across_providers_preserves_failures_cache_history_and_prompt() {
    let server = MockServer::start().await;
    let temp = multi_provider_accounts(&server).await;
    let home = temp.path();

    // Seed Claude as the default prompt provider before the Codex-first batch.
    let seed = isolated_account_command(home)
        .args(["usage", "--provider", "claude", "--json"])
        .output()
        .unwrap();
    assert!(seed.status.success());
    let prompt = || {
        let output = isolated_account_command(home)
            .args(["prompt", "--prompt-format", "minimal", "--no-color"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let previous_prompt = prompt();
    assert!(previous_prompt.contains("70%"));

    let live = isolated_account_command(home)
        .args(["usage", "--provider", "both", "--all-accounts", "--json"])
        .output()
        .unwrap();
    assert!(
        !live.status.success(),
        "the failed account must remain visible"
    );
    let live = account_output(&live);
    let rows = live["data"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for (provider, label, used) in [
        ("codex", "personal", 10.0),
        ("codex", "team", 30.0),
        ("claude", "personal", 20.0),
        ("claude", "team", 70.0),
    ] {
        let row = rows
            .iter()
            .find(|row| row["provider"] == provider && row["account"] == label)
            .unwrap();
        assert_eq!(row["usage"]["primary"]["usedPercent"], used);
        assert!(row["cache"].is_null());
    }
    assert_eq!(live["errors"].as_array().unwrap().len(), 1);
    assert!(live["errors"][0].as_str().unwrap().contains("broken"));
    assert_eq!(prompt(), previous_prompt);

    let before = account_history_fingerprints(home);
    assert_eq!(before.len(), 4);
    let offline = isolated_account_command(home)
        .args([
            "usage",
            "--provider",
            "both",
            "--all-accounts",
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!offline.status.success());
    let offline = account_output(&offline);
    assert_eq!(offline["data"].as_array().unwrap().len(), 4);
    assert!(
        offline["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["cache"]["reason"] == "offline")
    );
    assert_eq!(offline["errors"].as_array().unwrap().len(), 1);

    let mcp = offline_mcp_accounts(home);
    assert_eq!(mcp["providers"].as_array().unwrap().len(), 4);
    assert_eq!(mcp["errors"].as_array().unwrap().len(), 1);
    assert_eq!(
        account_history_fingerprints(home),
        before,
        "offline consumers must not add history"
    );
    assert_eq!(prompt(), previous_prompt);
    assert_eq!(server.received_requests().await.unwrap().len(), 6);
    for secret in [
        "codex-personal",
        "codex-team",
        "sk-ant-oat01-personal",
        "sk-ant-oat01-team",
        "sk-ant-oat01-broken",
    ] {
        assert!(!live.to_string().contains(secret));
        assert!(!offline.to_string().contains(secret));
        assert!(!mcp.to_string().contains(secret));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_accounts_uses_local_login_for_a_provider_without_saved_accounts() {
    let server = MockServer::start().await;
    let temp = multi_provider_home(&server.uri());
    let home = temp.path();
    let mut store = TokenAccountStore::load(&home.join("config/token-accounts.json")).unwrap();
    store
        .add(
            Provider::Claude,
            TokenAccount::new("saved", "sk-ant-oat01-saved"),
        )
        .unwrap();
    store.save().unwrap();
    std::fs::write(
        home.join("codex/auth.json"),
        json!({"tokens": {"access_token": "codex-local"}}).to_string(),
    )
    .unwrap();
    account_quota(&server, Provider::Codex, "codex-local", 15, 1).await;
    account_quota(&server, Provider::Claude, "sk-ant-oat01-saved", 45, 1).await;
    let output = isolated_account_command(home)
        .args(["usage", "--provider", "both", "--all-accounts", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = account_output(&output);
    assert_eq!(report["data"].as_array().unwrap().len(), 2);
    assert!(report["data"].as_array().unwrap().iter().any(|row| {
        row["provider"] == "codex" && row["usage"]["primary"]["usedPercent"] == 15.0
    }));
    assert!(report["data"].as_array().unwrap().iter().any(|row| {
        row["provider"] == "claude"
            && row["account"] == "saved"
            && row["usage"]["primary"]["usedPercent"] == 45.0
    }));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

async fn accounts_with_empty_credentials(server: &MockServer) -> TempDir {
    let temp = multi_provider_home(&server.uri());
    let home = temp.path();
    std::fs::write(
        home.join("codex/auth.json"),
        json!({"tokens": {"access_token": "codex-local"}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("claude/.credentials.json"),
        json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-local"}}).to_string(),
    )
    .unwrap();
    let mut providers = serde_json::Map::new();
    for (provider, local, saved, empty) in [
        (Provider::Codex, "codex-local", "codex-saved", ""),
        (
            Provider::Claude,
            "sk-ant-oat01-local",
            "sk-ant-oat01-saved",
            " \t\n",
        ),
    ] {
        providers.insert(
            provider.cli_name().to_string(),
            json!({"version": 1, "activeIndex": 0, "accounts": [
                {"id": "empty", "label": "empty", "token": empty, "addedAt": 0},
                {"id": "saved", "label": "saved", "token": saved, "addedAt": 0}
            ]}),
        );
        account_quota(server, provider, local, 99, 0).await;
        account_quota(server, provider, saved, 25, 1).await;
    }
    // Imported or manually edited stores can contain records that the add
    // command refuses. Their selected credentials must not use a local login.
    std::fs::write(
        home.join("config/token-accounts.json"),
        json!({"version": 1, "providers": providers}).to_string(),
    )
    .unwrap();
    temp
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_selected_credentials_fail_without_local_fallback_or_losing_valid_accounts() {
    let server = MockServer::start().await;
    let temp = accounts_with_empty_credentials(&server).await;
    let home = temp.path();
    for selection in [
        vec!["--provider", "both"],
        vec!["--provider", "codex", "--account", "empty"],
        vec!["--provider", "claude", "--account-index", "1"],
    ] {
        let output = isolated_account_command(home)
            .args(["usage", "--json"])
            .args(selection)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let report = account_output(&output);
        assert_eq!(report["data"], json!([]));
        assert!(report["errors"].as_array().unwrap().iter().all(|error| {
            let message = error.as_str().unwrap();
            message.contains("[empty]") && message.contains("empty credential")
        }));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(account_history_fingerprints(home), [] as [Value; 0]);

    for offline in [false, true] {
        let mut command = isolated_account_command(home);
        command.args(["usage", "--provider", "both", "--all-accounts", "--json"]);
        if offline {
            command.arg("--offline");
        }
        let output = command.output().unwrap();
        assert!(!output.status.success());
        let report = account_output(&output);
        let rows = report["data"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| {
            row["account"] == "saved" && row["usage"]["primary"]["usedPercent"] == 25.0
        }));
        assert_eq!(report["errors"].as_array().unwrap().len(), 2);
        assert!(report["errors"].as_array().unwrap().iter().all(|error| {
            let message = error.as_str().unwrap();
            message.contains("[empty]") && message.contains("empty credential")
        }));
        let history = account_history_fingerprints(home);
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|account| account[1] == 1));
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}
