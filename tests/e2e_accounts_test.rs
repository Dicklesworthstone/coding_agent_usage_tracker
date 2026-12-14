//! Account registry commands through the actual CLI and persisted histories.
//!
//! Linux tests use XDG overrides to isolate the binary from real user data.
#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use caut::core::provider::Provider;
use caut::storage::token_accounts::{TokenAccount, TokenAccountStore, TokenAccountsFile, convert};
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

// A native launch fixture executes only this local shell script. It never
// accesses an installed coding CLI, a real login, or a provider endpoint.
const RUN_CODEX: &str = r#"#!/bin/sh
printf '%s\n' started >> "$HOME/run-starts"
printf '%s\0' "$@" > "$HOME/run-args"
printf '%s' "$CODEX_HOME" > "$HOME/run-home"
printf '%s\n' "${CODEX_API_KEY-unset}" "${CODEX_ACCESS_TOKEN-unset}" "${OPENAI_API_KEY-unset}" "${CODEX_EXEC_SERVER_URL-unset}" > "$HOME/run-env"
printf '%s' 'native stdout'
printf '%s' 'native stderr' >&2
if [ "$RUN_SIGNAL" = 1 ]; then kill -TERM $$; fi
/bin/cat
exit "${RUN_EXIT:-0}"
"#;

struct RunFixture {
    directory: TempDir,
}

impl RunFixture {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let directory = tempfile::tempdir().unwrap();
        for name in ["bin", "config", "codex", "work", "personal"] {
            std::fs::create_dir(directory.path().join(name)).unwrap();
        }
        std::fs::write(directory.path().join("monitor.toml"), "").unwrap();
        let executable = directory.path().join("bin/codex");
        std::fs::write(&executable, RUN_CODEX).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fixture = Self { directory };
        // A usable ambient login must never become the fallback for a missing
        // or unusable saved selection.
        fixture.write_login("codex", "ambient", "ambient-user", "ambient-access");
        fixture
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn command(&self) -> Command {
        let mut command = isolated_account_command(self.root());
        command
            .env("CODEX_API_KEY", "ambient-api-secret")
            .env("CODEX_ACCESS_TOKEN", "ambient-access-secret")
            .env("OPENAI_API_KEY", "ambient-openai-secret")
            .env("CODEX_EXEC_SERVER_URL", "http://ambient-server.invalid");
        command
    }

    fn run_command(&self, arguments: &[&str]) -> Command {
        let mut command = self.command();
        command.args(["run", "--provider", "codex"]).args(arguments);
        command
    }

    fn write_login(&self, directory: &str, workspace: &str, user: &str, access: &str) {
        use base64::Engine as _;
        let claims = json!({"email": "native@example.com", "https://api.openai.com/auth": {
            "chatgpt_account_id": workspace, "chatgpt_user_id": user,
        }});
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let document = json!({"auth_mode": "chatgpt", "tokens": {
            "access_token": access,
            "id_token": format!("header.{encoded}.signature"),
            "refresh_token": "private-native-refresh-secret",
            "account_id": workspace,
        }});
        std::fs::write(
            self.root().join(directory).join("auth.json"),
            document.to_string(),
        )
        .unwrap();
    }

    fn link(&self, directory: &str, label: &str) {
        let output = self
            .command()
            .args([
                "token-accounts",
                "add",
                "--provider",
                "codex",
                "--label",
                label,
                "--native-home",
            ])
            .arg(self.root().join(directory))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn registry(&self) -> Vec<u8> {
        std::fs::read(self.root().join("config/token-accounts.json")).unwrap()
    }

    fn assert_not_started(&self, output: &Output) {
        assert!(!output.status.success());
        assert!(!self.root().join("run-starts").exists());
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        for secret in [
            "private-native-refresh-secret",
            "work-access",
            "private-token",
            "ambient-api-secret",
        ] {
            assert!(
                !diagnostic.contains(secret),
                "credential appeared in an error"
            );
        }
    }
}

#[test]
fn native_run_uses_selected_home_exact_arguments_stdio_and_exit_status() {
    let fixture = RunFixture::new();
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.link("work", "Work");
    let registry_before = fixture.registry();
    let auth_before = std::fs::read(fixture.root().join("work/auth.json")).unwrap();
    let injection_marker = fixture.root().join("unexpected-shell-execution");
    let shell_text = format!("$(touch {})", injection_marker.display());
    let mut child = fixture
        .run_command(&[
            "--account",
            "work",
            "--json",
            "--",
            "exec",
            "--json",
            "prompt with spaces",
        ])
        .arg(&shell_text)
        .env("RUN_EXIT", "47")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\ninput\0bytes\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(47));
    assert_eq!(output.stdout, b"native stdout\ninput\0bytes\n");
    assert_eq!(output.stderr, b"native stderr");
    assert!(!injection_marker.exists());
    let arguments = std::fs::read(fixture.root().join("run-args")).unwrap();
    let arguments: Vec<_> = arguments
        .split(|byte| *byte == 0)
        .filter(|arg| !arg.is_empty())
        .collect();
    let mut expected = vec![
        "--no-daemon",
        "-c",
        "cli_auth_credentials_store=\"file\"",
        "-c",
        "forced_login_method=\"chatgpt\"",
        "-c",
        "model_provider=\"openai\"",
        "-c",
        "forced_chatgpt_workspace_id=\"work-space\"",
        "exec",
        "--json",
        "prompt with spaces",
    ];
    expected.push(&shell_text);
    assert_eq!(
        arguments,
        expected
            .iter()
            .map(|arg| arg.as_bytes())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-home")).unwrap(),
        fixture.root().join("work").display().to_string()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-env")).unwrap(),
        "unset\nunset\nunset\nunset\n"
    );
    assert_eq!(fixture.registry(), registry_before);
    assert_eq!(
        std::fs::read(fixture.root().join("work/auth.json")).unwrap(),
        auth_before
    );
}

#[test]
fn native_run_preview_resolves_active_label_and_index_without_launching() {
    let fixture = RunFixture::new();
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.write_login(
        "personal",
        "personal-space",
        "personal-user",
        "personal-access",
    );
    fixture.link("work", "work");
    fixture.link("personal", "personal");
    let activated = fixture
        .command()
        .args([
            "token-accounts",
            "use",
            "--provider",
            "codex",
            "--label",
            "personal",
        ])
        .output()
        .unwrap();
    assert!(activated.status.success());
    let registry_before = fixture.registry();
    for (selection, expected_label, expected_home) in [
        (vec![], "personal", "personal"),
        (vec!["--account", "WORK"], "work", "work"),
        (vec!["--account-index", "1"], "work", "work"),
    ] {
        let output = fixture
            .run_command(&["--dry-run", "--json"])
            .args(selection)
            .args(["--", "exec", "private-prompt-do-not-render"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = account_output(&output);
        let schema: Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&report)
            .unwrap();
        assert_eq!(report["schemaVersion"], "caut.v1");
        assert_eq!(report["command"], "run");
        assert_eq!(report["data"][0]["account"], expected_label);
        assert_eq!(
            report["data"][0]["nativeHome"],
            fixture.root().join(expected_home).display().to_string()
        );
        assert_eq!(report["data"][0]["scope"], "process");
        assert!(!report.to_string().contains("private-prompt"));
        assert!(!report.to_string().contains("access"));
        assert!(!report.to_string().contains("refresh"));
        assert!(!report.to_string().contains("native@example.com"));
        assert!(!fixture.root().join("run-starts").exists());
    }
    for format in ["human", "md"] {
        let output = fixture
            .run_command(&["--dry-run", "--format", format])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("Codex launch preview"));
    }
    assert_eq!(fixture.registry(), registry_before);
}

#[test]
fn native_run_fails_closed_for_missing_static_or_changed_linked_credentials() {
    let fixture = RunFixture::new();
    fixture.assert_not_started(&fixture.run_command(&[]).output().unwrap());
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.link("work", "work");
    for selection in [
        ["--account", "missing"],
        ["--account-index", "99"],
        ["--account", " "],
    ] {
        fixture.assert_not_started(&fixture.run_command(&selection).output().unwrap());
    }
    let added = fixture
        .command()
        .args([
            "token-accounts",
            "add",
            "--provider",
            "codex",
            "--label",
            "static",
            "--token",
            "private-token",
        ])
        .output()
        .unwrap();
    assert!(added.status.success());
    fixture.assert_not_started(
        &fixture
            .run_command(&["--account", "static"])
            .output()
            .unwrap(),
    );
    let registry_before = fixture.registry();
    for (workspace, user) in [
        ("another-space", "work-user"),
        ("work-space", "another-user"),
    ] {
        fixture.write_login("work", workspace, user, "work-access");
        fixture.assert_not_started(
            &fixture
                .run_command(&["--account", "work"])
                .output()
                .unwrap(),
        );
    }
    fixture.write_login("work", "work-space", "work-user", "renewed-access");
    let renewed = fixture
        .run_command(&["--account", "work", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(renewed.status.success());
    std::fs::write(
        fixture.root().join("work/config.toml"),
        "cli_auth_credentials_store = 'keyring'\n",
    )
    .unwrap();
    fixture.assert_not_started(
        &fixture
            .run_command(&["--account", "work"])
            .output()
            .unwrap(),
    );
    assert_eq!(fixture.registry(), registry_before);
}

#[test]
fn native_run_rejects_account_overrides_before_starting_a_child() {
    let fixture = RunFixture::new();
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.link("work", "work");
    for arguments in [
        vec!["-c", "forced_login_method=\"api\""],
        vec!["exec", "--config=cli_auth_credentials_store=\"keyring\""],
        vec!["--profile", "another"],
        vec!["-hpcustom-profile"],
        vec!["-Vcmodel_provider=api"],
        vec!["exec", "--remote=http://private-route.invalid"],
        vec!["--oss"],
        vec!["login"],
        vec!["logout"],
        vec!["app-server"],
        vec!["exec", "--cloud"],
    ] {
        fixture.assert_not_started(
            &fixture
                .run_command(&["--"])
                .args(arguments)
                .output()
                .unwrap(),
        );
    }
    let literal_prompt = fixture
        .run_command(&["--", "exec", "--", "login"])
        .output()
        .unwrap();
    assert!(literal_prompt.status.success());
    assert_eq!(literal_prompt.stdout, b"native stdout");
}

#[test]
fn native_run_preserves_native_signal_termination() {
    use std::os::unix::process::ExitStatusExt as _;
    let fixture = RunFixture::new();
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.link("work", "work");
    let output = fixture
        .run_command(&["--", "exec", "test prompt"])
        .env("RUN_SIGNAL", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(15));
}

// Renewal is performed by this isolated native stub, never an installed CLI.
// It records its selected home and protocol requests, but never token responses.
const REFRESH_LINKED_CODEX: &str = r#"#!/bin/sh
printf '%s' "$CODEX_HOME" > "$HOME/refresh-home"
printf '%s\n' "$@" > "$HOME/refresh-args"
if [ -n "$CODEX_API_KEY$CODEX_ACCESS_TOKEN$OPENAI_API_KEY$CODEX_EXEC_SERVER_URL" ]; then
  exit 92
fi
printf '%s\n' 'private-refresh-diagnostic' >&2
renewed=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$HOME/refresh-requests"
  case "$line" in
    *'"method":"initialized"'*) continue ;;
  esac
  id=${line#*'"id":'}
  id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"getAuthStatus"'*)
      token=null
      case "$line" in
        *'"includeToken":true'*)
          if [ "$renewed" = 1 ]; then
            token=$(/bin/cat "$HOME/renewed-access.json") || exit 95
          else
            token=$(/bin/cat "$HOME/original-access.json") || exit 96
          fi ;;
      esac
      printf '{"id":%s,"result":{"authMethod":"chatgpt","authToken":%s}}\n' "$id" "$token" ;;
    *'"method":"account/read"'*)
      case "$line" in
        *'"refreshToken":true'*)
          if [ "$SKIP_PERSIST" != 1 ]; then
            /bin/cp "$HOME/next-auth.json" "$CODEX_HOME/auth.json" || exit 93
          fi
          renewed=1 ;;
      esac
      printf '{"id":%s,"result":{"account":{"type":"chatgpt","email":"native@example.com","planType":"pro"},"userId":"work-user","workspaceRouting":{"chatgptAccountId":"work-space"}}}\n' "$id" ;;
    *) exit 94 ;;
  esac
done
"#;

fn linked_refresh_access_token(generation: u8) -> String {
    use base64::Engine as _;
    let claims = json!({
        "exp": 4_102_444_800_u64,
        "jti": generation,
        "email": "native@example.com",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "work-space",
            "chatgpt_user_id": "work-user",
        },
    });
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    format!("header.{encoded}.signature")
}

fn linked_refresh_fixture() -> RunFixture {
    let fixture = RunFixture::new();
    fixture.write_login(
        "personal",
        "personal-space",
        "personal-user",
        "personal-access",
    );
    let before_access = linked_refresh_access_token(1);
    let after_access = linked_refresh_access_token(2);
    fixture.write_login("work", "work-space", "work-user", &before_access);
    fixture.link("personal", "Personal");
    fixture.link("work", "Work");
    let mut renewed: Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("work/auth.json")).unwrap())
            .unwrap();
    renewed["tokens"]["access_token"] = json!(after_access);
    std::fs::write(fixture.root().join("next-auth.json"), renewed.to_string()).unwrap();
    for (name, access) in [
        ("original-access.json", before_access),
        ("renewed-access.json", after_access),
    ] {
        std::fs::write(
            fixture.root().join(name),
            serde_json::to_vec(&access).unwrap(),
        )
        .unwrap();
    }
    std::fs::write(fixture.root().join("bin/codex"), REFRESH_LINKED_CODEX).unwrap();
    fixture
}

#[test]
fn linked_native_refresh_selects_label_or_index_without_changing_other_accounts() {
    for selection in [["--account", "work"], ["--account-index", "2"]] {
        let fixture = linked_refresh_fixture();
        let registry = fixture.registry();
        let ambient = std::fs::read(fixture.root().join("codex/auth.json")).unwrap();
        let personal = std::fs::read(fixture.root().join("personal/auth.json")).unwrap();
        let output = fixture
            .command()
            .args(["auth", "refresh", "codex", "--json"])
            .args(selection)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = account_output(&output);
        assert_eq!(report["command"], "auth");
        assert_eq!(report["data"][0]["selectedAccount"], "Work");
        assert_eq!(report["data"][0]["status"], "refreshed");
        assert_eq!(report["data"][0]["account"]["userId"], "work-user");
        assert_eq!(report["data"][0]["account"]["workspaceId"], "work-space");
        let schema: Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .is_valid(&report)
        );
        assert_eq!(fixture.registry(), registry);
        assert_eq!(
            std::fs::read(fixture.root().join("codex/auth.json")).unwrap(),
            ambient
        );
        assert_eq!(
            std::fs::read(fixture.root().join("personal/auth.json")).unwrap(),
            personal
        );
        assert_eq!(
            std::fs::read(fixture.root().join("work/auth.json")).unwrap(),
            std::fs::read(fixture.root().join("next-auth.json")).unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(fixture.root().join("refresh-home")).unwrap(),
            fixture.root().join("work").to_string_lossy()
        );
        let arguments = std::fs::read_to_string(fixture.root().join("refresh-args")).unwrap();
        assert!(arguments.contains("cli_auth_credentials_store=\"file\""));
        let requests = std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
        assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let before_access = linked_refresh_access_token(1);
        let after_access = linked_refresh_access_token(2);
        for forbidden in [
            before_access.as_str(),
            after_access.as_str(),
            "private-native-refresh-secret",
            "private-refresh-diagnostic",
            "ambient-api-secret",
        ] {
            assert!(!rendered.contains(forbidden));
            assert!(!requests.contains(forbidden));
        }
        for forbidden in ["account/login", "account/logout", "turn/start"] {
            assert!(!requests.contains(forbidden));
        }
    }
}

#[test]
fn linked_native_refresh_rejects_unpersisted_rotation() {
    let fixture = linked_refresh_fixture();
    let registry = fixture.registry();
    let before = std::fs::read(fixture.root().join("work/auth.json")).unwrap();
    let output = fixture
        .command()
        .args(["auth", "refresh", "codex", "--account", "Work", "--json"])
        .env("SKIP_PERSIST", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(fixture.registry(), registry);
    assert_eq!(
        std::fs::read(fixture.root().join("work/auth.json")).unwrap(),
        before
    );
    let requests = std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
    assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(rendered.contains("did not persist the confirmed replacement"));
    let before_access = linked_refresh_access_token(1);
    let after_access = linked_refresh_access_token(2);
    for forbidden in [
        before_access.as_str(),
        after_access.as_str(),
        "private-native-refresh-secret",
        "private-refresh-diagnostic",
        "\"status\":\"refreshed\"",
    ] {
        assert!(!rendered.contains(forbidden));
        assert!(!requests.contains(forbidden));
    }
}

#[test]
fn linked_native_refresh_refuses_invalid_selection_before_launching_a_child() {
    for scenario in [
        "static",
        "replaced-user",
        "keyring",
        "duplicate-id",
        "duplicate-label",
        "missing",
        "blank",
    ] {
        let fixture = linked_refresh_fixture();
        let mut selection = "Work";
        match scenario {
            "static" => {
                let output = fixture
                    .command()
                    .args([
                        "token-accounts",
                        "add",
                        "--provider",
                        "codex",
                        "--label",
                        "Static",
                        "--token",
                        "private-token",
                    ])
                    .output()
                    .unwrap();
                assert!(output.status.success());
                selection = "Static";
            }
            "replaced-user" => {
                fixture.write_login("work", "work-space", "replacement-user", "work-access")
            }
            "keyring" => std::fs::write(
                fixture.root().join("work/config.toml"),
                "cli_auth_credentials_store = 'keyring'\n",
            )
            .unwrap(),
            "duplicate-id" | "duplicate-label" => {
                let mut store: Value = serde_json::from_slice(&fixture.registry()).unwrap();
                let field = if scenario == "duplicate-id" {
                    "id"
                } else {
                    "label"
                };
                store["providers"]["codex"]["accounts"][0][field] =
                    store["providers"]["codex"]["accounts"][1][field].clone();
                std::fs::write(
                    fixture.root().join("config/token-accounts.json"),
                    store.to_string(),
                )
                .unwrap();
            }
            "missing" => selection = "Missing",
            "blank" => selection = "   ",
            _ => unreachable!(),
        }
        let registry = fixture.registry();
        let output = fixture
            .command()
            .args(["auth", "refresh", "codex", "--account", selection])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{scenario}");
        assert!(!fixture.root().join("refresh-home").exists(), "{scenario}");
        assert_eq!(fixture.registry(), registry);
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(!diagnostic.contains("private-token"));
        assert!(!diagnostic.contains("work-access"));
        assert!(!diagnostic.contains(linked_refresh_access_token(1).as_str()));
        assert!(!diagnostic.contains(linked_refresh_access_token(2).as_str()));
    }
}

fn quota_run_fixture(api_base: &str, static_active: bool) -> RunFixture {
    let fixture = RunFixture::new();
    fixture.write_login("work", "work-space", "work-user", "work-access");
    fixture.write_login(
        "personal",
        "personal-space",
        "personal-user",
        "personal-access",
    );
    fixture.link("work", "work");
    fixture.link("personal", "personal");
    let mut add_static = fixture.command();
    add_static.args([
        "token-accounts",
        "add",
        "--provider",
        "codex",
        "--label",
        "static",
        "--token",
        "private-token",
    ]);
    if static_active {
        add_static.arg("--activate");
    }
    let output = add_static.output().unwrap();
    assert!(output.status.success());
    std::fs::write(
        fixture.root().join("monitor.toml"),
        format!("[providers.codex]\napi_base = '{api_base}'\nstrategies = ['oauth']\n"),
    )
    .unwrap();
    fixture
}

fn native_quota_body(used: f64, weekly: f64) -> Value {
    json!({"rate_limit": {
        "allowed": true,
        "primary_window": {"used_percent": used, "limit_window_seconds": 18000},
        "secondary_window": {"used_percent": weekly, "limit_window_seconds": 604_800}
    }})
}

async fn native_quota(server: &MockServer, home: &str, body: Value, calls: u64) {
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("Authorization", format!("Bearer {home}-access")))
        .and(header("ChatGPT-Account-Id", format!("{home}-space")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .expect(calls)
        .mount(server)
        .await;
}

fn renewing_quota_fixture(api_base: &str) -> RunFixture {
    let fixture = linked_refresh_fixture();
    std::fs::write(
        fixture.root().join("monitor.toml"),
        format!("[providers.codex]\napi_base = '{api_base}'\n"),
    )
    .unwrap();
    // The same isolated executable handles renewal and the eventual handoff.
    let executable = format!(
        "#!/bin/sh\nfor argument in \"$@\"; do\n\
         if [ \"$argument\" = app-server ]; then\n\
         {REFRESH_LINKED_CODEX}\nexit 0\nfi\ndone\n{RUN_CODEX}"
    );
    std::fs::write(fixture.root().join("bin/codex"), executable).unwrap();
    fixture
}

fn change_renewed_quota_evidence(root: &Path, mutation: &str) {
    if matches!(mutation, "credential" | "other-credential") {
        let (directory, access) = if mutation == "credential" {
            ("work", linked_refresh_access_token(3))
        } else {
            ("personal", "changed-personal-access".into())
        };
        let path = root.join(directory).join("auth.json");
        let mut auth: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        auth["tokens"]["access_token"] = json!(access);
        std::fs::write(path, auth.to_string()).unwrap();
    } else {
        change_native_launch_evidence(root, mutation);
    }
}

async fn native_quota_with_renewal(
    server: &MockServer,
    fixture: &RunFixture,
    mutation: Option<&'static str>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header(
            "Authorization",
            format!("Bearer {}", linked_refresh_access_token(1)),
        ))
        .and(header("ChatGPT-Account-Id", "work-space"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(server)
        .await;
    let calls = AtomicUsize::new(0);
    let root = fixture.root().to_path_buf();
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header(
            "Authorization",
            format!("Bearer {}", linked_refresh_access_token(2)),
        ))
        .and(header("ChatGPT-Account-Id", "work-space"))
        .respond_with(move |_: &wiremock::Request| {
            let used = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                10.0
            } else {
                if let Some(mutation) = mutation {
                    change_renewed_quota_evidence(&root, mutation);
                }
                20.0
            };
            ResponseTemplate::new(200).set_body_json(native_quota_body(used, used))
        })
        .expect(2)
        .mount(server)
        .await;
    native_quota(server, "personal", native_quota_body(100.0, 100.0), 1).await;
}

fn renewing_selection_command(fixture: &RunFixture, action: &str) -> Command {
    if action == "run" {
        fixture.run_command(&["--min-remaining", "20", "--", "exec", "private task"])
    } else {
        let mut command = fixture.command();
        command.args([
            "token-accounts",
            "rotate",
            "--provider",
            "codex",
            "--min-remaining",
            "20",
            "--apply",
            "--json",
        ]);
        command
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_renews_remeasures_and_launches_in_one_invocation() {
    let server = MockServer::start().await;
    let fixture = renewing_quota_fixture(&server.uri());
    let registry = fixture.registry();
    let ambient = std::fs::read(fixture.root().join("codex/auth.json")).unwrap();
    let personal = std::fs::read(fixture.root().join("personal/auth.json")).unwrap();
    native_quota_with_renewal(&server, &fixture, None).await;
    let output = renewing_selection_command(&fixture, "run")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"native stdout");
    assert_eq!(output.stderr, b"native stderr");
    assert_eq!(fixture.registry(), registry);
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-home")).unwrap(),
        fixture.root().join("work").to_string_lossy()
    );
    assert_eq!(
        std::fs::read(fixture.root().join("work/auth.json")).unwrap(),
        std::fs::read(fixture.root().join("next-auth.json")).unwrap()
    );
    assert_eq!(
        std::fs::read(fixture.root().join("codex/auth.json")).unwrap(),
        ambient
    );
    assert_eq!(
        std::fs::read(fixture.root().join("personal/auth.json")).unwrap(),
        personal
    );
    let requests = std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
    assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_rotation_renews_remeasures_and_activates_in_one_invocation() {
    let server = MockServer::start().await;
    let fixture = renewing_quota_fixture(&server.uri());
    let mut expected: Value = serde_json::from_slice(&fixture.registry()).unwrap();
    expected["providers"]["codex"]["activeIndex"] = json!(1);
    native_quota_with_renewal(&server, &fixture, None).await;
    let output = renewing_selection_command(&fixture, "rotate")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result = account_output(&output);
    assert_eq!(result["previousAccount"], "Personal");
    assert_eq!(result["selectedAccount"], "Work");
    assert_eq!(result["applied"], true);
    assert_eq!(
        serde_json::from_slice::<Value>(&fixture.registry()).unwrap(),
        expected
    );
    assert_eq!(
        std::fs::read(fixture.root().join("work/auth.json")).unwrap(),
        std::fs::read(fixture.root().join("next-auth.json")).unwrap()
    );
    assert!(!fixture.root().join("run-starts").exists());
    let requests = std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
    assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for generation in 1..=2 {
        assert!(!rendered.contains(linked_refresh_access_token(generation).as_str()));
    }
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_selection_rejects_changes_during_renewed_measurement() {
    for action in ["run", "rotate"] {
        for mutation in ["registry", "credential", "identity", "other-credential"] {
            let server = MockServer::start().await;
            let fixture = renewing_quota_fixture(&server.uri());
            let registry = fixture.registry();
            native_quota_with_renewal(&server, &fixture, Some(mutation)).await;
            let output = renewing_selection_command(&fixture, action)
                .output()
                .unwrap();
            fixture.assert_not_started(&output);
            let requests =
                std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
            assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
            assert_eq!(server.received_requests().await.unwrap().len(), 4);
            if mutation == "registry" {
                let saved: Value = serde_json::from_slice(&fixture.registry()).unwrap();
                assert_eq!(
                    saved["providers"]["codex"]["accounts"][0]["id"],
                    "replacement-saved-id"
                );
                assert_eq!(saved["providers"]["codex"]["activeIndex"], 0);
            } else {
                assert_eq!(fixture.registry(), registry);
            }
            let rendered = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            for generation in 1..=3 {
                assert!(!rendered.contains(linked_refresh_access_token(generation).as_str()));
            }
            server.verify().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_rotation_rejects_duplicate_ids_when_only_one_changed_account_has_live_quota() {
    let server = MockServer::start().await;
    let fixture = renewing_quota_fixture(&server.uri());
    let mut saved: Value = serde_json::from_slice(&fixture.registry()).unwrap();
    saved["providers"]["codex"]["accounts"][0]["id"] =
        saved["providers"]["codex"]["accounts"][1]["id"].clone();
    std::fs::write(
        fixture.root().join("config/token-accounts.json"),
        saved.to_string(),
    )
    .unwrap();
    let registry = fixture.registry();
    native_quota_with_renewal(&server, &fixture, Some("other-credential")).await;
    let output = renewing_selection_command(&fixture, "rotate")
        .output()
        .unwrap();
    fixture.assert_not_started(&output);
    assert_eq!(fixture.registry(), registry);
    assert_eq!(
        serde_json::from_slice::<Value>(&fixture.registry()).unwrap()["providers"]["codex"]["activeIndex"],
        0
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("identifiers must be nonempty and unique")
    );
    let requests = std::fs::read_to_string(fixture.root().join("refresh-requests")).unwrap();
    assert_eq!(requests.matches("\"refreshToken\":true").count(), 1);
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_preview_keeps_qualified_active_or_selects_linked_headroom() {
    for (active, used, weekly, minimum, expected, remaining) in [
        ("work", 30.0, 40.0, "20", "work", 60.0),
        ("work", 5.0, 95.0, "20", "personal", 90.0),
        ("static", 50.0, 10.0, "20", "personal", 90.0),
        ("work", 0.0, 0.0, "100", "work", 100.0),
    ] {
        let server = MockServer::start().await;
        let fixture = quota_run_fixture(&server.uri(), active == "static");
        let registry = fixture.registry();
        native_quota(&server, "work", native_quota_body(used, weekly), 1).await;
        native_quota(&server, "personal", native_quota_body(10.0, 0.0), 1).await;
        let output = fixture
            .run_command(&[
                "--min-remaining",
                minimum,
                "--dry-run",
                "--json",
                "--",
                "exec",
                "private-prompt-do-not-render",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = account_output(&output);
        let schema: Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&report)
            .unwrap();
        let plan = &report["data"][0];
        assert_eq!(plan["account"], expected);
        assert_eq!(
            plan["nativeHome"],
            fixture.root().join(expected).display().to_string()
        );
        assert_eq!(plan["quotaSelection"]["remainingPercent"], remaining);
        assert_eq!(
            plan["quotaSelection"]["minimumRemainingPercent"],
            minimum.parse::<f64>().unwrap()
        );
        assert_eq!(
            plan["quotaSelection"]["selectionReason"],
            if expected == active {
                "active_has_headroom"
            } else {
                "selected_for_headroom"
            }
        );
        for secret in [
            "private-prompt",
            "work-access",
            "personal-access",
            "refresh",
        ] {
            assert!(!report.to_string().contains(secret));
        }
        assert!(!fixture.root().join("run-starts").exists());
        assert_eq!(fixture.registry(), registry);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_launch_uses_selected_home_without_changing_the_default() {
    let server = MockServer::start().await;
    let fixture = quota_run_fixture(&server.uri(), false);
    let registry = fixture.registry();
    let auth = std::fs::read(fixture.root().join("personal/auth.json")).unwrap();
    native_quota(&server, "work", native_quota_body(95.0, 10.0), 1).await;
    native_quota(&server, "personal", native_quota_body(25.0, 50.0), 1).await;
    let mut child = fixture
        .run_command(&["--min-remaining", "20", "--", "exec", "private task"])
        .env("RUN_EXIT", "29")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"\ninput bytes\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(29));
    assert_eq!(output.stdout, b"native stdout\ninput bytes\n");
    assert_eq!(output.stderr, b"native stderr");
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-home")).unwrap(),
        fixture.root().join("personal").display().to_string()
    );
    let args = std::fs::read(fixture.root().join("run-args")).unwrap();
    assert!(
        args.split(|byte| *byte == 0)
            .any(|arg| arg == b"forced_chatgpt_workspace_id=\"personal-space\"")
    );
    assert_eq!(fixture.registry(), registry);
    assert_eq!(
        std::fs::read(fixture.root().join("personal/auth.json")).unwrap(),
        auth
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_rejects_partial_failure_even_with_cached_headroom() {
    let server = MockServer::start().await;
    let fixture = quota_run_fixture(&server.uri(), false);
    native_quota(&server, "work", native_quota_body(10.0, 10.0), 1).await;
    native_quota(&server, "personal", native_quota_body(10.0, 10.0), 1).await;
    let seed = fixture
        .run_command(&["--min-remaining", "20", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );
    server.verify().await;
    let registry = fixture.registry();
    for status in [401, 429] {
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .and(header("Authorization", "Bearer work-access"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(json!({"error": "unavailable"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        native_quota(&server, "personal", native_quota_body(0.0, 0.0), 1).await;
        let output = fixture
            .run_command(&["--min-remaining", "20", "--", "exec", "private task"])
            .output()
            .unwrap();
        fixture.assert_not_started(&output);
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("requires successful observations for every linked Codex home")
        );
        assert_eq!(fixture.registry(), registry);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_does_not_launch_exhausted_denied_or_elapsed_windows() {
    for kind in ["exhausted", "denied", "elapsed"] {
        let server = MockServer::start().await;
        let fixture = quota_run_fixture(&server.uri(), false);
        let mut body = native_quota_body(0.0, 0.0);
        match kind {
            "exhausted" => body["rate_limit"]["primary_window"]["used_percent"] = json!(100.0),
            "denied" => body["rate_limit"]["allowed"] = json!(false),
            "elapsed" => body["rate_limit"]["primary_window"]["reset_at"] = json!(1),
            _ => unreachable!(),
        }
        native_quota(&server, "work", body.clone(), 1).await;
        native_quota(&server, "personal", body, 1).await;
        let output = fixture
            .run_command(&["--min-remaining", "0", "--dry-run", "--json"])
            .output()
            .unwrap();
        fixture.assert_not_started(&output);
        assert!(String::from_utf8_lossy(&output.stderr).contains("current live quota data"));
    }
}

fn change_native_launch_evidence(root: &Path, mutation: &str) {
    match mutation {
        "registry" => {
            let path = root.join("config/token-accounts.json");
            let mut saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            saved["providers"]["codex"]["accounts"][0]["id"] = json!("replacement-saved-id");
            std::fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
        }
        "source" => {
            std::fs::write(
                root.join("monitor.toml"),
                "[providers.codex]\napi_base = 'http://127.0.0.1:1'\nstrategies = ['oauth']\n",
            )
            .unwrap();
        }
        "credential" | "identity" => {
            let path = root.join("work/auth.json");
            let mut auth: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            if mutation == "credential" {
                auth["tokens"]["access_token"] = json!("changed-access-token");
            } else {
                auth["tokens"]["account_id"] = json!("changed-workspace");
            }
            std::fs::write(path, serde_json::to_vec(&auth).unwrap()).unwrap();
        }
        "home" => {
            std::fs::rename(root.join("work"), root.join("original-work")).unwrap();
            std::os::unix::fs::symlink(root.join("personal"), root.join("work")).unwrap();
        }
        _ => unreachable!(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_rechecks_saved_id_source_and_native_profile_after_measurement() {
    for mutation in ["registry", "source", "credential", "identity", "home"] {
        let server = MockServer::start().await;
        let fixture = quota_run_fixture(&server.uri(), false);
        let registry = fixture.registry();
        let root = fixture.root().to_path_buf();
        if mutation == "credential" {
            // A replacement for the same pinned login gets one fresh measurement.
            // Rejected replacement quota must not authorize the native handoff.
            Mock::given(method("GET"))
                .and(path("/api/codex/usage"))
                .and(header("Authorization", "Bearer changed-access-token"))
                .and(header("ChatGPT-Account-Id", "work-space"))
                .respond_with(ResponseTemplate::new(401))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .and(header("Authorization", "Bearer work-access"))
            .respond_with(move |_: &wiremock::Request| {
                change_native_launch_evidence(&root, mutation);
                ResponseTemplate::new(200).set_body_json(native_quota_body(10.0, 10.0))
            })
            .expect(1)
            .mount(&server)
            .await;
        native_quota(&server, "personal", native_quota_body(0.0, 0.0), 1).await;
        let output = fixture
            .run_command(&["--min-remaining", "20", "--", "exec", "private task"])
            .output()
            .unwrap();
        fixture.assert_not_started(&output);
        if mutation == "credential" {
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("requires successful observations for every linked Codex home")
            );
        }
        if mutation == "registry" {
            let saved: Value = serde_json::from_slice(&fixture.registry()).unwrap();
            assert_eq!(
                saved["providers"]["codex"]["accounts"][0]["id"],
                "replacement-saved-id"
            );
        } else {
            assert_eq!(fixture.registry(), registry);
        }
        let expected_requests = if mutation == "credential" { 3 } else { 2 };
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            expected_requests,
            "{mutation}"
        );
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_run_quota_rejects_ambiguous_saved_accounts_before_fetching() {
    let server = MockServer::start().await;
    let fixture = quota_run_fixture(&server.uri(), false);
    let path = fixture.root().join("config/token-accounts.json");
    let original: Value = serde_json::from_slice(&fixture.registry()).unwrap();
    for field in ["id", "label"] {
        let mut saved = original.clone();
        saved["providers"]["codex"]["accounts"][1][field] =
            saved["providers"]["codex"]["accounts"][0][field].clone();
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let output = fixture
            .run_command(&["--min-remaining", "20", "--dry-run", "--json"])
            .output()
            .unwrap();
        fixture.assert_not_started(&output);
        assert!(String::from_utf8_lossy(&output.stderr).contains("nonempty and unique"));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn native_run_quota_validates_threshold_and_selection_before_launch() {
    let fixture = RunFixture::new();
    for arguments in [
        vec!["--min-remaining=-1"],
        vec!["--min-remaining", "100.1"],
        vec!["--min-remaining", "NaN"],
        vec!["--min-remaining", "inf"],
        vec!["--min-remaining", "20", "--account", "work"],
        vec!["--min-remaining", "20", "--account-index", "1"],
    ] {
        fixture.assert_not_started(&fixture.run_command(&arguments).output().unwrap());
    }
    let added = fixture
        .command()
        .args([
            "token-accounts",
            "add",
            "--provider",
            "codex",
            "--label",
            "static",
            "--token",
            "private-token",
        ])
        .output()
        .unwrap();
    assert!(added.status.success());
    let output = fixture
        .run_command(&["--min-remaining", "20", "--dry-run", "--json"])
        .output()
        .unwrap();
    fixture.assert_not_started(&output);
    assert!(String::from_utf8_lossy(&output.stderr).contains("at least one linked Codex home"));
}

fn write_gemini_profile(home: &Path, access: &str, refresh: &str, subject: &str) {
    use base64::Engine as _;

    std::fs::create_dir_all(home.join(".gemini")).unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        json!({
            "iss": "https://accounts.google.com", "sub": subject,
            "email": format!("{subject}@example.com")
        })
        .to_string(),
    );
    std::fs::write(
        home.join(".gemini/oauth_creds.json"),
        json!({
            "access_token": access,
            "refresh_token": refresh,
            "id_token": format!("e30.{claims}.sig"),
            "expiry_date": 4_102_444_800_000_i64,
            "project_id": format!("file-{subject}")
        })
        .to_string(),
    )
    .unwrap();
}

fn add_gemini_profile(root: &Path, label: &str, home: &Path, project: Option<&str>) -> Output {
    let mut command = isolated_account_command(root);
    command
        .args([
            "token-accounts",
            "add",
            "--provider",
            "gemini",
            "--label",
            label,
            "--native-home",
        ])
        .arg(home);
    if let Some(project) = project {
        command.args(["--native-project", project]);
    }
    command.output().unwrap()
}

const RUN_GEMINI: &str = r#"#!/bin/sh
printf started > "$HOME/run-starts"
printf '%s\000' "$@" > "$HOME/run-args"
printf '%s' "$GEMINI_CLI_HOME" > "$HOME/run-home"
printf '%s' "$GOOGLE_CLOUD_PROJECT" > "$HOME/run-project"
printf '%s\n' "$CODE_ASSIST_ENDPOINT" "$CODE_ASSIST_API_VERSION" > "$HOME/run-endpoint"
# Gemini dotenv fills absent variables, including in .gemini/.env. The shell's
# '=' default assignment has the same presence semantics: empty values stay empty.
: "${GEMINI_API_KEY=dotenv-api-secret}"
: "${GOOGLE_CLOUD_ACCESS_TOKEN=dotenv-access-secret}"
: "${GOOGLE_APPLICATION_CREDENTIALS=dotenv-other-account.json}"
: "${GEMINI_CLI_AUTH_OVERRIDE=gemini-api-key}"
printf '%s\n' "$GEMINI_API_KEY" "$GOOGLE_API_KEY" "$GEMINI_ACCESS_TOKEN" \
  "$GOOGLE_CLOUD_ACCESS_TOKEN" "$GOOGLE_APPLICATION_CREDENTIALS" \
  "$GOOGLE_GENAI_USE_GCA" "$GOOGLE_GENAI_USE_VERTEXAI" "$CLOUD_SHELL" \
  "$GEMINI_CLI_USE_COMPUTE_ADC" "$GEMINI_CLI_AUTH_OVERRIDE" \
  "$GEMINI_FORCE_ENCRYPTED_FILE_STORAGE" "$GEMINI_CLI_CUSTOM_HEADERS" \
  "$GOOGLE_GEMINI_BASE_URL" "$GOOGLE_VERTEX_BASE_URL" \
  "$GOOGLE_CLOUD_PROJECT_ID" "$_GEMINI_USER_GCP_PROJECT" "$GOOGLE_CLOUD_QUOTA_PROJECT" > "$HOME/run-env"
printf 'native stdout\n'
/bin/cat
printf 'native stderr' >&2
exit "${RUN_EXIT:-0}"
"#;

fn gemini_run_fixture() -> RunFixture {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = RunFixture::new();
    let executable = fixture.root().join("bin/gemini");
    std::fs::write(&executable, RUN_GEMINI).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    for label in ["work", "personal"] {
        let home = fixture.root().join(label);
        write_gemini_profile(
            &home,
            &format!("{label}-access"),
            &format!("{label}-refresh"),
            label,
        );
        std::fs::write(
            home.join(".gemini/settings.json"),
            r#"{
                // Generated by a normal native Google login.
                "security": {"auth": {"selectedType": "oauth-personal"}},
                "model": {"name": "gemini-3.1-pro"}
            }"#,
        )
        .unwrap();
        let output = add_gemini_profile(
            fixture.root(),
            label,
            &home,
            Some(&format!("selected-{label}")),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fixture
}

fn gemini_run_command(fixture: &RunFixture, arguments: &[&str]) -> Command {
    let mut command = fixture.command();
    command
        .args(["run", "--provider", "gemini"])
        .args(arguments)
        .current_dir(fixture.root())
        .env("GEMINI_CLI_HOME", fixture.root().join("wrong-home"))
        .env(
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
            fixture.root().join("system-settings.json"),
        )
        .env(
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
            fixture.root().join("system-defaults.json"),
        )
        .env("GOOGLE_CLOUD_PROJECT", "ambient-wrong-project")
        .env("GOOGLE_CLOUD_PROJECT_ID", "ambient-other-project")
        .env("CODE_ASSIST_ENDPOINT", "https://ambient-endpoint.invalid")
        .env("CODE_ASSIST_API_VERSION", "ambient-version");
    for name in [
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "GEMINI_ACCESS_TOKEN",
        "GOOGLE_CLOUD_ACCESS_TOKEN",
        "GOOGLE_APPLICATION_CREDENTIALS",
        "GOOGLE_GENAI_USE_GCA",
        "GOOGLE_GENAI_USE_VERTEXAI",
        "CLOUD_SHELL",
        "GEMINI_CLI_USE_COMPUTE_ADC",
        "GEMINI_CLI_AUTH_OVERRIDE",
        "GEMINI_CLI_CUSTOM_HEADERS",
        "GOOGLE_GEMINI_BASE_URL",
        "GOOGLE_VERTEX_BASE_URL",
        "_GEMINI_USER_GCP_PROJECT",
        "GOOGLE_CLOUD_QUOTA_PROJECT",
    ] {
        command.env(name, "ambient-private-secret");
    }
    command
}

#[test]
fn native_gemini_run_preserves_arguments_stdio_exit_and_native_refresh_store() {
    let fixture = gemini_run_fixture();
    let registry = fixture.registry();
    let native_path = fixture.root().join("work/.gemini/oauth_creds.json");
    // A token renewed by Gemini CLI still belongs to the enrolled account.
    write_gemini_profile(
        &fixture.root().join("work"),
        "renewed-access",
        "renewed-refresh",
        "work",
    );
    let native = std::fs::read(&native_path).unwrap();
    let marker = fixture.root().join("unexpected-shell-execution");
    let literal = format!("$(touch {})", marker.display());
    std::fs::create_dir(fixture.root().join(".gemini")).unwrap();
    std::fs::write(
        fixture.root().join(".gemini/.env"),
        "GEMINI_API_KEY=dotenv-api-secret\n",
    )
    .unwrap();
    let mut child = gemini_run_command(
        &fixture,
        &[
            "--account",
            "WORK",
            "--",
            "-p",
            "login",
            "--output-format",
            "json",
            "--",
        ],
    )
    .arg(&literal)
    .env("RUN_EXIT", "43")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"input\0bytes\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(43));
    assert_eq!(output.stdout, b"native stdout\ninput\0bytes\n");
    assert_eq!(output.stderr, b"native stderr");
    assert!(!marker.exists());
    let arguments = std::fs::read(fixture.root().join("run-args")).unwrap();
    let expected = [
        "-p",
        "login",
        "--output-format",
        "json",
        "--",
        literal.as_str(),
    ];
    assert_eq!(
        arguments
            .split(|byte| *byte == 0)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>(),
        expected
            .iter()
            .map(|value| value.as_bytes())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-home")).unwrap(),
        fixture.root().join("work").display().to_string()
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-project")).unwrap(),
        "selected-work"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-env")).unwrap(),
        "\n".repeat(17)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root().join("run-endpoint")).unwrap(),
        "https://cloudcode-pa.googleapis.com\nv1internal\n"
    );
    assert_eq!(fixture.registry(), registry);
    assert_eq!(std::fs::read(native_path).unwrap(), native);
}

#[test]
fn native_gemini_run_previews_saved_selection_and_refuses_replaced_login() {
    let fixture = gemini_run_fixture();
    let registry = fixture.registry();
    for (selection, label) in [
        (vec![], "work"),
        (vec!["--account", "PERSONAL"], "personal"),
        (vec!["--account-index", "2"], "personal"),
    ] {
        let output = gemini_run_command(&fixture, &["--dry-run", "--json"])
            .args(selection)
            .args(["--", "-p", "private-prompt-do-not-render"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = account_output(&output);
        let schema: Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&report)
            .unwrap();
        assert_eq!(report["data"][0]["provider"], "gemini");
        assert_eq!(report["data"][0]["account"], label);
        assert_eq!(
            report["data"][0]["nativeHome"],
            fixture.root().join(label).display().to_string()
        );
        for secret in ["private-prompt", "work-access", "refresh", "@example.com"] {
            assert!(!report.to_string().contains(secret));
        }
    }
    assert!(!fixture.root().join("run-starts").exists());
    for format in ["human", "md"] {
        let output = gemini_run_command(&fixture, &["--dry-run", "--format", format])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("Gemini launch preview"));
    }
    write_gemini_profile(
        &fixture.root().join("work"),
        "wrong-access",
        "wrong-refresh",
        "different-user",
    );
    fixture.assert_not_started(&gemini_run_command(&fixture, &[]).output().unwrap());
    assert_eq!(fixture.registry(), registry);
}

#[test]
fn native_gemini_run_refuses_conflicting_native_authentication_and_sandbox_policy() {
    for (path, settings) in [
        ("work/.gemini/settings.json", json!({})),
        (
            ".gemini/settings.json",
            json!({"security": {"auth": {"selectedType": "gemini-api-key"}}}),
        ),
        (
            "system-settings.json",
            json!({"security": {"auth": {"enforcedType": "vertex-ai"}}}),
        ),
        (
            "system-defaults.json",
            json!({"security": {"auth": {"useExternal": true}}}),
        ),
        (".gemini/settings.json", json!({"tools": {"sandbox": true}})),
    ] {
        let fixture = gemini_run_fixture();
        let path = fixture.root().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, settings.to_string()).unwrap();
        fixture.assert_not_started(&gemini_run_command(&fixture, &[]).output().unwrap());
    }
    for (name, value) in [
        ("SANDBOX", "docker"),
        ("GEMINI_SANDBOX", "true"),
        ("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE", "true"),
    ] {
        let fixture = gemini_run_fixture();
        fixture.assert_not_started(
            &gemini_run_command(&fixture, &[])
                .env(name, value)
                .output()
                .unwrap(),
        );
    }
    for contents in ["export\tGEMINI_SANDBOX=true\n", "SANDBOX: docker\n"] {
        let fixture = gemini_run_fixture();
        std::fs::write(fixture.root().join(".env"), contents).unwrap();
        fixture.assert_not_started(&gemini_run_command(&fixture, &[]).output().unwrap());
    }
    for argument in ["--acp", "--worktree", "--sandbox", "--isCommand", "auth"] {
        let fixture = gemini_run_fixture();
        fixture.assert_not_started(
            &gemini_run_command(&fixture, &["--", argument])
                .output()
                .unwrap(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_gemini_run_uses_live_headroom_without_changing_saved_default() {
    for (remaining, expected) in [(0.4, "work"), (0.05, "personal")] {
        let server = MockServer::start().await;
        let fixture = gemini_run_fixture();
        let registry = fixture.registry();
        std::fs::write(
            fixture.root().join("monitor.toml"),
            format!("[providers.gemini]\napi_base = '{}'\n", server.uri()),
        )
        .unwrap();
        linked_gemini_quota(&server, "work-access", "selected-work", remaining).await;
        linked_gemini_quota(&server, "personal-access", "selected-personal", 0.8).await;
        let output =
            gemini_run_command(&fixture, &["--min-remaining", "20", "--dry-run", "--json"])
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = account_output(&output);
        let plan = &report["data"][0];
        assert_eq!(plan["account"], expected);
        assert_eq!(plan["quotaSelection"]["minimumRemainingPercent"], 20.0);
        assert_eq!(
            plan["quotaSelection"]["selectionReason"],
            if expected == "work" {
                "active_has_headroom"
            } else {
                "selected_for_headroom"
            }
        );
        assert_eq!(fixture.registry(), registry);
        assert!(!fixture.root().join("run-starts").exists());
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_gemini_run_rejects_partial_quota_observations() {
    let server = MockServer::start().await;
    let fixture = gemini_run_fixture();
    std::fs::write(
        fixture.root().join("monitor.toml"),
        format!("[providers.gemini]\napi_base = '{}'\n", server.uri()),
    )
    .unwrap();
    linked_gemini_quota(&server, "work-access", "selected-work", 0.8).await;
    Mock::given(method("POST"))
        .and(path("/v1internal:loadCodeAssist"))
        .and(header("Authorization", "Bearer personal-access"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    fixture.assert_not_started(
        &gemini_run_command(&fixture, &["--min-remaining", "20"])
            .output()
            .unwrap(),
    );
    server.verify().await;
}

async fn linked_gemini_quota(server: &MockServer, token: &str, project: &str, remaining: f64) {
    Mock::given(method("POST"))
        .and(path("/v1internal:loadCodeAssist"))
        .and(header("Authorization", format!("Bearer {token}")))
        .and(wiremock::matchers::body_partial_json(json!({
            "cloudaicompanionProject": project,
            "metadata": {"duetProject": project}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cloudaicompanionProject": project,
            "currentTier": {"id": "standard-tier"}
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1internal:retrieveUserQuota"))
        .and(header("Authorization", format!("Bearer {token}")))
        .and(wiremock::matchers::body_json(json!({"project": project})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "buckets": [{"modelId": "gemini-3.1-pro", "tokenType": "REQUESTS",
                "remainingFraction": remaining, "resetTime": "2100-01-01T00:00:00Z"}]
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn assert_linked_gemini_usage(output: &Output, offline: bool, remaining: f64) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = account_output(output);
    let rows = output["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let work = rows.iter().find(|row| row["account"] == "work").unwrap();
    assert_eq!(
        work["usage"]["identity"]["accountEmail"],
        "work@example.com"
    );
    assert_eq!(
        work["usage"]["identity"]["accountOrganization"],
        "selected-work"
    );
    let expected_used = (1.0 - remaining) * 100.0;
    let actual_used = work["usage"]["primary"]["usedPercent"].as_f64().unwrap();
    assert!((actual_used - expected_used).abs() < 1e-9);
    assert_eq!(work["cache"].is_object(), offline);
    assert_eq!(
        output["errors"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_gemini_profiles_follow_native_renewal_and_isolate_quota_history_and_cache() {
    let server = MockServer::start().await;
    let temp = multi_provider_home(&server.uri());
    let root = temp.path();
    std::fs::write(
        root.join("monitor.toml"),
        format!("[providers.gemini]\napi_base = '{}'\n", server.uri()),
    )
    .unwrap();
    let work = root.join("work-home");
    let personal = root.join("personal-home");
    write_gemini_profile(&work, "first-access", "work-refresh", "work");
    write_gemini_profile(&personal, "personal-access", "personal-refresh", "personal");
    assert!(
        add_gemini_profile(root, "work", &work, Some("selected-work"))
            .status
            .success()
    );
    assert!(
        add_gemini_profile(root, "personal", &personal, None)
            .status
            .success()
    );
    let registry_path = root.join("config/token-accounts.json");
    let registry = std::fs::read(&registry_path).unwrap();
    let registry_text = std::str::from_utf8(&registry).unwrap();
    assert!(registry_text.contains("geminiProfile"));
    for private in [
        "first-access",
        "work-refresh",
        "personal-refresh",
        "work@example.com",
    ] {
        assert!(!registry_text.contains(private));
    }
    let usage = |offline: bool| {
        let mut command = isolated_account_command(root);
        command
            .args(["usage", "--provider", "gemini", "--all-accounts", "--json"])
            .env("GEMINI_ACCESS_TOKEN", "unrelated-environment-login")
            .env("GOOGLE_CLOUD_ACCESS_TOKEN", "another-unrelated-login")
            .env("GOOGLE_CLOUD_PROJECT", "unrelated-project")
            .env("GOOGLE_CLOUD_PROJECT_ID", "another-project")
            .env("GEMINI_CLI_HOME", root.join("unrelated-home"));
        if offline {
            command.arg("--offline");
        }
        command.output().unwrap()
    };
    let mut identities = Vec::new();
    for (revision, access, remaining) in [(1, "first-access", 0.8), (2, "renewed-access", 0.5)] {
        server.reset().await;
        write_gemini_profile(&work, access, "work-refresh", "work");
        let native_before = std::fs::read(work.join(".gemini/oauth_creds.json")).unwrap();
        linked_gemini_quota(&server, access, "selected-work", remaining).await;
        linked_gemini_quota(&server, "personal-access", "file-personal", 0.9).await;
        for offline in [false, true] {
            assert_linked_gemini_usage(&usage(offline), offline, remaining);
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        assert_eq!(
            std::fs::read(work.join(".gemini/oauth_creds.json")).unwrap(),
            native_before
        );
        let history = account_history_fingerprints(root);
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|account| account[1] == revision));
        let current: Vec<_> = history.iter().map(|account| account[0].clone()).collect();
        if identities.is_empty() {
            identities = current;
        } else {
            assert_eq!(current, identities);
        }
    }

    server.reset().await;
    write_gemini_profile(&work, "unrelated-secret", "different-refresh", "other-user");
    let old_history = account_history_fingerprints(root);
    let offline = usage(true);
    assert!(!offline.status.success());
    let offline = account_output(&offline);
    assert_eq!(offline["data"].as_array().unwrap().len(), 1);
    assert_eq!(offline["data"][0]["account"], "personal");
    assert!(
        offline["errors"][0]
            .as_str()
            .unwrap()
            .contains("linked Gemini profile")
    );
    assert_eq!(account_history_fingerprints(root), old_history);
    linked_gemini_quota(&server, "personal-access", "file-personal", 0.9).await;
    let live = usage(false);
    assert!(!live.status.success());
    let live = account_output(&live);
    assert_eq!(live["data"].as_array().unwrap().len(), 1);
    assert_eq!(live["data"][0]["account"], "personal");
    assert!(!live.to_string().contains("unrelated-secret"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry);
}

#[test]
fn linked_gemini_registration_rejects_duplicate_logins_and_invalid_options() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let work = root.join("work");
    let copy = root.join("copy");
    write_gemini_profile(&work, "one-access", "one-refresh", "user");
    write_gemini_profile(&copy, "another-access", "another-refresh", "user");
    assert!(
        add_gemini_profile(root, "work", &work, None)
            .status
            .success()
    );
    let registry_path = root.join("config/token-accounts.json");
    let registered = std::fs::read(&registry_path).unwrap();
    for home in [&work, &copy] {
        let output = add_gemini_profile(root, "duplicate", home, None);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("already linked"));
    }
    // A requested project does not prove independent quota: Code Assist can
    // resolve different requests to the same managed project for this login.
    assert_eq!(std::fs::read(&registry_path).unwrap(), registered);
    let same_login = add_gemini_profile(root, "other-project", &copy, Some("other-project"));
    assert!(!same_login.status.success());
    assert!(String::from_utf8_lossy(&same_login.stderr).contains("already linked"));
    assert_eq!(std::fs::read(&registry_path).unwrap(), registered);

    let independent = root.join("independent");
    write_gemini_profile(&independent, "other-access", "other-refresh", "other-user");
    let other_project =
        add_gemini_profile(root, "other-project", &independent, Some("other-project"));
    assert!(other_project.status.success());
    let registered = std::fs::read(&registry_path).unwrap();
    for args in [
        vec![
            "--provider",
            "codex",
            "--native-home",
            work.to_str().unwrap(),
            "--native-project",
            "project",
        ],
        vec![
            "--provider",
            "gemini",
            "--token",
            "private-token",
            "--native-project",
            "project",
        ],
        vec![
            "--provider",
            "gemini",
            "--native-home",
            work.to_str().unwrap(),
            "--native-project",
            " ",
        ],
    ] {
        let output = isolated_account_command(root)
            .args(["token-accounts", "add", "--label", "invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
    let converted = isolated_account_command(root)
        .args([
            "token-accounts",
            "convert",
            "--from",
            "caut",
            "--to",
            "codexbar",
        ])
        .output()
        .unwrap();
    assert!(!converted.status.success());
    assert!(
        String::from_utf8_lossy(&converted.stderr)
            .contains("CodexBar token accounts path not available (macOS only)")
    );
    let data: TokenAccountsFile = serde_json::from_slice(&registered).unwrap();
    let error = convert::to_codexbar(&data).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cannot represent linked native homes")
    );
    assert_eq!(std::fs::read(&registry_path).unwrap(), registered);
    let listing = isolated_account_command(root)
        .args(["token-accounts", "list", "--provider", "gemini"])
        .output()
        .unwrap();
    assert!(listing.status.success());
    assert!(String::from_utf8_lossy(&listing.stdout).contains("linked Gemini home"));
    assert!(!String::from_utf8_lossy(&listing.stdout).contains("one-refresh"));
}

#[test]
fn encrypted_gemini_selection_never_uses_a_stale_plaintext_native_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("profile");
    write_gemini_profile(&home, "stale-access", "stale-refresh", "stale-user");
    let rejected = isolated_account_command(root.path())
        .env("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE", "true")
        .args([
            "token-accounts",
            "add",
            "--provider",
            "gemini",
            "--label",
            "stale",
            "--native-home",
        ])
        .arg(&home)
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(!root.path().join("config/token-accounts.json").exists());
    assert!(
        add_gemini_profile(root.path(), "file-login", &home, None)
            .status
            .success()
    );
    let usage = isolated_account_command(root.path())
        .env("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE", "true")
        .env("GEMINI_ACCESS_TOKEN", "unrelated-ambient-token")
        .args([
            "usage",
            "--provider",
            "gemini",
            "--account",
            "file-login",
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!usage.status.success());
    let output = account_output(&usage);
    assert_eq!(
        output["data"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
    assert!(
        output["errors"][0]
            .as_str()
            .unwrap()
            .contains("linked Gemini profile")
    );
    assert!(!output.to_string().contains("stale-access"));
    assert!(!output.to_string().contains("unrelated-ambient-token"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_gemini_replacement_during_quota_fetch_cannot_publish_an_observation() {
    let server = MockServer::start().await;
    let temp = multi_provider_home(&server.uri());
    let root = temp.path();
    std::fs::write(
        root.join("monitor.toml"),
        format!("[providers.gemini]\napi_base = '{}'\n", server.uri()),
    )
    .unwrap();
    let profile = root.join("gemini-home");
    write_gemini_profile(&profile, "old-access", "same-refresh", "user");
    assert!(
        add_gemini_profile(root, "work", &profile, None)
            .status
            .success()
    );
    Mock::given(method("POST"))
        .and(path("/v1internal:loadCodeAssist"))
        .and(header("Authorization", "Bearer old-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "cloudaicompanionProject": "file-user"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1internal:retrieveUserQuota"))
        .and(header("Authorization", "Bearer old-access"))
        .respond_with(move |_: &wiremock::Request| {
            write_gemini_profile(&profile, "renewed-access", "same-refresh", "user");
            ResponseTemplate::new(200).set_body_json(json!({
                "buckets": [{"modelId":"gemini-3.1-pro", "remainingFraction": 0.5}]
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let before = account_history_fingerprints(root);
    let output = isolated_account_command(root)
        .args([
            "usage",
            "--provider",
            "gemini",
            "--account",
            "work",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report = account_output(&output);
    assert_eq!(
        report["data"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
    assert!(
        report["errors"][0]
            .as_str()
            .unwrap()
            .contains("credentials changed")
    );
    assert_eq!(account_history_fingerprints(root), before);
    let offline = isolated_account_command(root)
        .args([
            "usage",
            "--provider",
            "gemini",
            "--account",
            "work",
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!offline.status.success());
    assert_eq!(
        account_output(&offline)["data"]
            .as_array()
            .unwrap()
            .as_slice(),
        &[] as &[Value]
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

fn write_claude_profile(home: &Path, access: &str, refresh: &str, user: &str, org: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join(".credentials.json"),
        json!({"claudeAiOauth": {
            "accessToken": format!("sk-ant-oat01-{access}"),
            "refreshToken": format!("sk-ant-ort01-{refresh}"),
            "expiresAt": 4_102_444_800_000_i64,
            "scopes": ["user:profile", "user:inference"], "subscriptionType": "max"
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude.json"),
        json!({"oauthAccount": {
            "accountUuid": user, "organizationUuid": org,
            "emailAddress": format!("{user}@local.example")
        }})
        .to_string(),
    )
    .unwrap();
}

fn add_claude_profile(root: &Path, label: &str, home: &Path) -> Output {
    isolated_account_command(root)
        .args([
            "token-accounts",
            "add",
            "--provider",
            "claude",
            "--label",
            label,
            "--native-home",
        ])
        .arg(home)
        .output()
        .unwrap()
}

fn claude_profile_usage(root: &Path, account: Option<&str>, offline: bool) -> Output {
    let mut command = isolated_account_command(root);
    command
        .args(["usage", "--provider", "claude", "--json"])
        .env(
            "CLAUDE_CODE_OAUTH_TOKEN",
            "sk-ant-oat01-unrelated-environment-token",
        )
        .env("ANTHROPIC_AUTH_TOKEN", "unrelated-auth-token")
        .env("CLAUDE_CONFIG_DIR", root.join("unrelated-native-home"));
    if let Some(label) = account {
        command.args(["--account", label]);
    } else {
        command.arg("--all-accounts");
    }
    if offline {
        command.arg("--offline");
    }
    command.output().unwrap()
}

async fn linked_claude_identity(server: &MockServer, token: &str, user: &str, org: &str) {
    Mock::given(method("GET"))
        .and(path("/api/oauth/profile"))
        .and(header(
            "Authorization",
            format!("Bearer sk-ant-oat01-{token}"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "account": {"uuid": user, "email_address": format!("{user}@verified.example")},
            "organization": {"uuid": org}
        })))
        .expect(1)
        .mount(server)
        .await;
}

async fn linked_claude_quota(
    server: &MockServer,
    token: &str,
    user: &str,
    org: &str,
    utilization: f64,
) {
    linked_claude_identity(server, token, user, org).await;
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header(
            "Authorization",
            format!("Bearer sk-ant-oat01-{token}"),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "five_hour": {"utilization": utilization, "resets_at": "2100-01-01T00:00:00Z"}
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn linked_claude_home(api_base: &str) -> TempDir {
    let temp = multi_provider_home(api_base);
    for (label, token, refresh, org) in [
        (
            "work",
            "first-work-access",
            "first-work-refresh",
            "work-org",
        ),
        (
            "personal",
            "personal-access",
            "personal-refresh",
            "personal-org",
        ),
    ] {
        let home = temp.path().join(label);
        write_claude_profile(&home, token, refresh, label, org);
        let added = add_claude_profile(temp.path(), label, &home);
        assert!(added.status.success(), "{added:?}");
    }
    temp
}

fn assert_claude_profile_rows(output: &Output, offline: bool, used: f64) {
    assert!(output.status.success(), "{output:?}");
    let report = account_output(output);
    assert_eq!(report["data"].as_array().unwrap().len(), 2);
    let rows = report["data"].as_array().unwrap();
    let work = rows.iter().find(|row| row["account"] == "work").unwrap();
    assert_eq!(work["usage"]["primary"]["usedPercent"], used);
    assert_eq!(
        work["usage"]["identity"]["accountEmail"],
        "work@verified.example"
    );
    assert_eq!(work["usage"]["identity"]["accountOrganization"], "work-org");
    assert!(rows.iter().all(|row| row["cache"].is_object() == offline));
    assert_eq!(
        report["errors"].as_array().unwrap().as_slice(),
        &[] as &[Value]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_claude_profiles_follow_native_renewal_with_verified_identity_and_separate_cache() {
    let server = MockServer::start().await;
    let temp = linked_claude_home(&server.uri());
    let root = temp.path();
    let work = root.join("work");
    let registry_path = root.join("config/token-accounts.json");
    let registry = std::fs::read(&registry_path).unwrap();
    let text = std::str::from_utf8(&registry).unwrap();
    assert!(text.contains("claudeProfile"));
    for private in [
        "first-work-access",
        "first-work-refresh",
        "personal-refresh",
        "local.example",
    ] {
        assert!(!text.contains(private));
    }
    let mut identities = Vec::new();
    for (revision, token, refresh, used) in [
        (1, "first-work-access", "first-work-refresh", 20.0),
        (2, "renewed-work-access", "renewed-work-refresh", 50.0),
    ] {
        server.reset().await;
        write_claude_profile(&work, token, refresh, "work", "work-org");
        if revision > 1 {
            let stale = claude_profile_usage(root, Some("work"), true);
            assert!(!stale.status.success());
            assert_eq!(account_output(&stale)["data"], json!([]));
        }
        let native_before = std::fs::read(work.join(".credentials.json")).unwrap();
        linked_claude_quota(&server, token, "work", "work-org", used).await;
        linked_claude_quota(&server, "personal-access", "personal", "personal-org", 10.0).await;
        for offline in [false, true] {
            assert_claude_profile_rows(&claude_profile_usage(root, None, offline), offline, used);
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
        assert_eq!(
            std::fs::read(work.join(".credentials.json")).unwrap(),
            native_before
        );
        let history = account_history_fingerprints(root);
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|row| row[1] == revision));
        let current: Vec<_> = history.iter().map(|row| row[0].clone()).collect();
        if identities.is_empty() {
            identities = current;
        } else {
            assert_eq!(current, identities);
        }
    }
    assert_eq!(std::fs::read(&registry_path).unwrap(), registry);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_claude_rejects_replaced_tokens_even_when_native_metadata_still_names_old_login() {
    let server = MockServer::start().await;
    let temp = linked_claude_home(&server.uri());
    let root = temp.path();
    linked_claude_quota(&server, "first-work-access", "work", "work-org", 20.0).await;
    assert!(
        claude_profile_usage(root, Some("work"), false)
            .status
            .success()
    );
    let history = account_history_fingerprints(root);
    let work = root.join("work");
    write_claude_profile(
        &work,
        "replacement-access",
        "replacement-refresh",
        "work",
        "work-org",
    );
    for (user, org) in [
        ("different-user", "work-org"),
        ("work", "different-org"),
        ("", ""),
    ] {
        server.reset().await;
        linked_claude_identity(&server, "replacement-access", user, org).await;
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .and(header(
                "Authorization",
                "Bearer sk-ant-oat01-replacement-access",
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"five_hour": {"utilization": 99}})),
            )
            .expect(0)
            .mount(&server)
            .await;
        for offline in [false, true] {
            let output = claude_profile_usage(root, Some("work"), offline);
            assert!(!output.status.success());
            let report = account_output(&output);
            assert_eq!(report["data"], json!([]));
            assert!(!report.to_string().contains("replacement-access"));
            assert!(!report.to_string().contains("unrelated-environment-token"));
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(account_history_fingerprints(root), history);
    }
    server.reset().await;
    write_claude_profile(
        &work,
        "another-access",
        "another-refresh",
        "different-user",
        "work-org",
    );
    assert!(
        !claude_profile_usage(root, Some("work"), false)
            .status
            .success()
    );
    assert!(
        !claude_profile_usage(root, Some("work"), true)
            .status
            .success()
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "a replaced native identity must not make HTTP requests"
    );
    assert_eq!(account_history_fingerprints(root), history);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_claude_replacement_during_usage_cannot_publish_or_cache_an_observation() {
    let server = MockServer::start().await;
    let temp = linked_claude_home(&server.uri());
    let root = temp.path();
    let work = root.join("work");
    linked_claude_identity(&server, "first-work-access", "work", "work-org").await;
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header(
            "Authorization",
            "Bearer sk-ant-oat01-first-work-access",
        ))
        .respond_with(move |_: &wiremock::Request| {
            write_claude_profile(
                &work,
                "renewed-access",
                "renewed-refresh",
                "work",
                "work-org",
            );
            ResponseTemplate::new(200).set_body_json(json!({"five_hour": {"utilization": 50}}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let history = account_history_fingerprints(root);
    for offline in [false, true] {
        let output = claude_profile_usage(root, Some("work"), offline);
        assert!(!output.status.success());
        assert_eq!(account_output(&output)["data"], json!([]));
        assert_eq!(account_history_fingerprints(root), history);
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[test]
fn linked_claude_registration_deduplicates_logins_and_keeps_the_registry_secret_free() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let work = root.join("work");
    let copy = root.join("copy");
    write_claude_profile(&work, "one-access", "one-refresh", "user", "org");
    write_claude_profile(&copy, "other-access", "other-refresh", "user", "org");
    let added = add_claude_profile(root, "work", &work);
    assert!(added.status.success(), "{added:?}");
    let registry_path = root.join("config/token-accounts.json");
    let registered = std::fs::read(&registry_path).unwrap();
    for home in [&work, &copy] {
        let duplicate = add_claude_profile(root, "duplicate", home);
        assert!(!duplicate.status.success());
        assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already linked"));
        assert_eq!(std::fs::read(&registry_path).unwrap(), registered);
    }
    let data: TokenAccountsFile = serde_json::from_slice(&registered).unwrap();
    assert!(
        convert::to_codexbar(&data)
            .unwrap_err()
            .to_string()
            .contains("cannot represent linked native homes")
    );
    let listing = isolated_account_command(root)
        .args(["token-accounts", "list", "--provider", "claude"])
        .output()
        .unwrap();
    assert!(listing.status.success());
    let listing = String::from_utf8(listing.stdout).unwrap();
    assert!(listing.contains("linked Claude home"));
    for private in ["one-access", "one-refresh", "user@local.example"] {
        assert!(!listing.contains(private));
        assert!(!std::str::from_utf8(&registered).unwrap().contains(private));
    }
    let invalid = isolated_account_command(root)
        .args([
            "token-accounts",
            "add",
            "--provider",
            "claude",
            "--label",
            "invalid",
            "--native-project",
            "project",
            "--native-home",
        ])
        .arg(&copy)
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert_eq!(std::fs::read(&registry_path).unwrap(), registered);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_linked_claude_credentials_never_fall_back_to_environment_or_cached_quota() {
    let server = MockServer::start().await;
    let temp = linked_claude_home(&server.uri());
    let root = temp.path();
    linked_claude_quota(&server, "first-work-access", "work", "work-org", 20.0).await;
    assert!(
        claude_profile_usage(root, Some("work"), false)
            .status
            .success()
    );
    let history = account_history_fingerprints(root);
    server.reset().await;
    std::fs::rename(
        root.join("work/.credentials.json"),
        root.join("work/native-backup.json"),
    )
    .unwrap();
    for offline in [false, true] {
        let output = claude_profile_usage(root, Some("work"), offline);
        assert!(!output.status.success());
        let report = account_output(&output);
        assert_eq!(report["data"], json!([]));
        assert!(
            report["errors"][0]
                .as_str()
                .unwrap()
                .contains("linked Claude profile")
        );
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "missing linked credentials must not make HTTP requests"
    );
    assert_eq!(account_history_fingerprints(root), history);
}
