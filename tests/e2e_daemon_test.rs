//! Exercise the detached process and discovery protocol with isolated XDG paths.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

fn isolated_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
    command
        .env_clear()
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"));
    command
}

fn query_monitor(
    home: &Path,
    discovery: &Path,
    token: Option<&str>,
    token_file: Option<&Path>,
) -> Output {
    let mut command = isolated_command(home);
    command
        .args(["query", "health", "--pid-file"])
        .arg(discovery);
    if let Some(token) = token {
        command.env("CAUT_API_TOKEN", token);
    }
    if let Some(path) = token_file {
        command.arg("--api-token-file").arg(path);
    }
    command.output().unwrap()
}

async fn saved_account_fixture(home: &Path) -> wiremock::MockServer {
    use caut::core::provider::Provider;
    use caut::storage::{TokenAccount, TokenAccountStore};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    for (token, used) in [("work-key", 10), ("team-key", 25), ("replacement-key", 40)] {
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .and(header("authorization", token))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "limits": [{"type": "TOKENS_LIMIT", "percentage": used}]
            })))
            .mount(&server)
            .await;
    }
    let accounts = home.join("token-accounts.json");
    TokenAccountStore::update(&accounts, |store| {
        store.add(Provider::Zai, TokenAccount::new("broken", "invalid token"))?;
        store.add(Provider::Zai, TokenAccount::new("work", "work-key"))?;
        store.add(Provider::Zai, TokenAccount::new("team", "team-key"))
    })
    .unwrap();
    let config = home.join("config.toml");
    std::fs::write(
        &config,
        format!("[providers.zai]\napi_base = {:?}\n", server.uri()),
    )
    .unwrap();
    server
}

fn write_monitor_policy(home: &Path, endpoint: &str, strategies: &[&str]) {
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[api.rate_limit]\nenabled = false\n\n[providers.codex]\napi_base = {endpoint:?}\nstrategies = {strategies:?}\n"
        ),
    )
    .unwrap();
}

fn write_monitor_claude_token(profile: &Path, token: &str) {
    std::fs::create_dir_all(profile).unwrap();
    std::fs::write(
        profile.join(".credentials.json"),
        serde_json::json!({"claudeAiOauth": {
            "accessToken": format!("sk-ant-oat01-{token}"),
            "refreshToken": format!("sk-ant-ort01-{token}"),
            "expiresAt": 4_102_444_800_000_i64,
            "scopes": ["user:profile", "user:inference"]
        }})
        .to_string(),
    )
    .unwrap();
}

fn write_monitor_claude_profile(profile: &Path, label: &str, token: &str) {
    write_monitor_claude_token(profile, token);
    std::fs::write(
        profile.join(".claude.json"),
        serde_json::json!({"oauthAccount": {
            "accountUuid": label,
            "organizationUuid": format!("{label}-org"),
            "emailAddress": format!("{label}@local.example")
        }})
        .to_string(),
    )
    .unwrap();
}

fn register_monitor_claude_profile(home: &Path, label: &str) {
    let output = isolated_command(home)
        .env("CAUT_CONFIG_DIR", home)
        .args([
            "token-accounts",
            "add",
            "--provider",
            "claude",
            "--label",
            label,
            "--native-home",
        ])
        .arg(home.join(label))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn linked_claude_monitor_fixture(home: &Path) -> wiremock::MockServer {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    for (token, label, utilization) in [
        ("initial", "work", Some(10)),
        ("renewed", "work", Some(65)),
        ("team", "team", Some(35)),
        ("team-renewed", "team", Some(70)),
        ("replacement", "other", None),
    ] {
        let authorization = format!("Bearer sk-ant-oat01-{token}");
        Mock::given(method("GET"))
            .and(path("/api/oauth/profile"))
            .and(header("Authorization", authorization.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "account": {"uuid": label, "email_address": format!("{label}@verified.example")},
                "organization": {"uuid": format!("{label}-org")}
            })))
            .mount(&api)
            .await;
        let quota = Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .and(header("Authorization", authorization))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "five_hour": {"utilization": utilization, "resets_at": "2100-01-01T00:00:00Z"}
            })));
        if utilization.is_some() {
            quota.mount(&api).await;
        } else {
            quota.expect(0).mount(&api).await;
        }
    }
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[api.rate_limit]\nenabled = false\n\n[providers.claude]\napi_base = {:?}\nstrategies = [\"oauth\"]\n",
            api.uri()
        ),
    )
    .unwrap();
    write_monitor_claude_profile(&home.join("work"), "work", "initial");
    write_monitor_claude_profile(&home.join("ambient"), "ambient", "unselected");
    register_monitor_claude_profile(home, "work");
    api
}

fn spawn_linked_claude_monitor(home: &Path) -> tokio::process::Child {
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG", home.join("config.toml"))
        .env("CAUT_CONFIG_DIR", home)
        .env("CLAUDE_CONFIG_DIR", home.join("ambient"))
        .env("PATH", home.join("bin"))
        .args([
            "serve",
            "--provider",
            "claude",
            "--all-accounts",
            "--source",
            "oauth",
            "--interval",
            "3600",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(home.join("monitor.json"));
    tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

async fn policy_monitor_fixture(
    home: &Path,
) -> (
    wiremock::MockServer,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use caut::core::provider::Provider;
    use caut::storage::{TokenAccount, TokenAccountStore};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let server = MockServer::start().await;
    let utilization = Arc::new(AtomicUsize::new(42));
    let reported = Arc::clone(&utilization);
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer policy-test-token"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "rate_limit": {"primary_window": {
                    "used_percent": reported.load(Ordering::Relaxed),
                    "limit_window_seconds": 18000
                }}
            }))
        })
        .mount(&server)
        .await;
    TokenAccountStore::update(&home.join("token-accounts.json"), |store| {
        store.add(
            Provider::Codex,
            TokenAccount::new("work", "policy-test-token"),
        )
    })
    .unwrap();
    write_monitor_policy(home, &server.uri(), &["oauth"]);
    (server, utilization)
}

async fn wait_for_monitor_usage(
    home: &Path,
    discovery: &Path,
    accept: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let mut query = isolated_command(home);
            query.args(["query", "usage", "--pid-file"]).arg(discovery);
            let output = tokio::process::Command::from(query).output().await.unwrap();
            if output.status.success()
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
                && accept(&value)
            {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the running monitor must apply its current source configuration")
}

async fn monitor_prompt(home: &Path) -> String {
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG_DIR", home)
        .args(["prompt", "--provider", "codex", "--no-color"]);
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_reloads_source_policy_without_retaining_disabled_observations() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let (server, utilization) = policy_monitor_fixture(home).await;
    let discovery = home.join("monitor.json");
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG", home.join("config.toml"))
        .env("CAUT_CONFIG_DIR", home)
        .env("PATH", home.join("bin"))
        .args([
            "serve",
            "--provider",
            "codex",
            "--all-accounts",
            "--source",
            "oauth",
            "--interval",
            "1",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(&discovery);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let first = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 42.0
    })
    .await;
    let observed = first["data"][0]["usage"]["updatedAt"].clone();
    assert_ne!(monitor_prompt(home).await, "");

    write_monitor_policy(home, &server.uri(), &["web"]);
    let disabled = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"] == serde_json::json!([])
            && value["errors"]
                .to_string()
                .contains("does not allow source")
    })
    .await;
    assert!(!disabled.to_string().contains("policy-test-token"));
    assert_eq!(monitor_prompt(home).await, "");
    let request_count = server.received_requests().await.unwrap().len();
    let history = rusqlite::Connection::open(home.join("data/caut/usage-history.sqlite")).unwrap();
    let history_count = || {
        history
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let retained_history = history_count();
    assert!(retained_history > 0);

    std::fs::write(home.join("config.toml"), "invalid TOML").unwrap();
    wait_for_monitor_usage(home, &discovery, |value| {
        value["data"] == serde_json::json!([])
            && value["errors"]
                .as_array()
                .is_some_and(|errors| !errors.is_empty())
            && !value["errors"]
                .to_string()
                .contains("does not allow source")
    })
    .await;
    assert_eq!(history_count(), retained_history);
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        request_count
    );

    utilization.store(75, std::sync::atomic::Ordering::Relaxed);
    write_monitor_policy(home, &server.uri(), &["codex-oauth"]);
    let recovered = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 75.0
    })
    .await;
    assert_eq!(recovered["data"][0]["account"], "work");
    assert!(recovered["data"][0]["cache"].is_null());
    assert_ne!(recovered["data"][0]["usage"]["updatedAt"], observed);
    assert!(history_count() > retained_history);
    assert_ne!(monitor_prompt(home).await, "");
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_saved_accounts_keeps_healthy_peers_and_reloads_the_registry() {
    use caut::core::provider::Provider;
    use caut::storage::TokenAccountStore;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = saved_account_fixture(home).await;
    let accounts = home.join("token-accounts.json");
    let config = home.join("config.toml");
    let discovery = home.join("monitor.json");
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG", &config)
        .env("CAUT_CONFIG_DIR", home)
        .env("ZAI_API_KEY", "unselected-local-key")
        .args([
            "serve",
            "--provider",
            "zai",
            "--all-accounts",
            "--source",
            "api",
            "--interval",
            "1",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(&discovery);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let query = |endpoint: &str| {
        let mut command = isolated_command(home);
        command
            .args(["query", endpoint, "--pid-file"])
            .arg(&discovery);
        tokio::process::Command::from(command)
    };
    let first = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let output = query("usage").output().await.unwrap();
            if output.status.success() {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                if value["data"].as_array().is_some_and(|rows| rows.len() == 2) {
                    break value;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert!(first["errors"].to_string().contains("broken"));
    assert!(
        first["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["cache"].is_null())
    );
    let stored = query("accounts").output().await.unwrap();
    let stored: serde_json::Value = serde_json::from_slice(&stored.stdout).unwrap();
    assert_eq!(stored["accounts"].as_array().unwrap().len(), 2);

    TokenAccountStore::update(&accounts, |store| {
        let mut account = store.remove(Provider::Zai, "team")?;
        account.token = "replacement-key".into();
        store.add(Provider::Zai, account)
    })
    .unwrap();
    let updated = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let output = query("usage").output().await.unwrap();
            let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if value["data"].as_array().unwrap().iter().any(|row| {
                row["account"] == "team" && row["usage"]["primary"]["usedPercent"] == 40.0
            }) {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(updated["data"].as_array().unwrap().len(), 2);
    assert!(updated["errors"].to_string().contains("broken"));
    for token in [
        "work-key",
        "team-key",
        "replacement-key",
        "unselected-local-key",
    ] {
        assert!(!updated.to_string().contains(token));
    }
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
    drop(server);
}

#[test]
fn authenticated_monitor_supports_files_and_environment_without_leaking_tokens() {
    let temp = tempfile::tempdir().unwrap();
    let discovery = temp.path().join("monitor.json");
    let token_file = temp.path().join("api-token");
    let token = "correct-api-token-0123456789abcdef";
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    let started = isolated_command(temp.path())
        .env("CAUT_API_TOKEN", "ignored-environment-token")
        .args([
            "--json",
            "daemon",
            "start",
            "--bind",
            "0.0.0.0",
            "--port",
            "0",
            "--interval",
            "900",
            "--provider",
            "codex",
            "--pid-file",
        ])
        .arg(&discovery)
        .arg("--api-token-file")
        .arg(&token_file)
        .output()
        .unwrap();
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );

    let unauthenticated = query_monitor(temp.path(), &discovery, None, None);
    let incorrect = query_monitor(temp.path(), &discovery, Some("wrong-token"), None);
    let from_env = query_monitor(temp.path(), &discovery, Some(token), None);
    let from_file = query_monitor(
        temp.path(),
        &discovery,
        Some("wrong-token"),
        Some(&token_file),
    );
    let empty_env = query_monitor(temp.path(), &discovery, Some(""), None);
    let missing_file = query_monitor(
        temp.path(),
        &discovery,
        Some(token),
        Some(&temp.path().join("missing-token")),
    );
    let saved_discovery = std::fs::read_to_string(&discovery).unwrap();
    let logs = isolated_command(temp.path())
        .args(["--json", "daemon", "logs", "--pid-file"])
        .arg(&discovery)
        .output()
        .unwrap();
    let stopped = isolated_command(temp.path())
        .args(["--json", "daemon", "stop", "--pid-file"])
        .arg(&discovery)
        .output()
        .unwrap();

    for output in [&from_env, &from_file, &logs, &stopped] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    for output in [&unauthenticated, &incorrect] {
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("401"));
        assert_eq!(output.stdout, [] as [u8; 0]);
    }
    for output in [&empty_env, &missing_file] {
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("API token"));
    }
    assert!(!saved_discovery.contains(token));
    for output in [&started, &from_env, &from_file, &logs, &stopped, &incorrect] {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(token));
    }
}

#[test]
fn remote_listeners_and_invalid_configured_tokens_fail_before_startup() {
    let temp = tempfile::tempdir().unwrap();
    for (bind, token) in [
        ("0.0.0.0", None),
        ("::", None),
        ("127.0.0.1", Some("")),
        ("127.0.0.1", Some("private token with spaces")),
    ] {
        let mut command = isolated_command(temp.path());
        command.args(["serve", "--bind", bind, "--port", "0"]);
        if let Some(token) = token {
            command.env("CAUT_API_TOKEN", token);
        }
        let mut command = assert_cmd::Command::from_std(command);
        let assertion = command.timeout(Duration::from_secs(10)).assert().failure();
        let stderr = String::from_utf8_lossy(&assertion.get_output().stderr);
        assert!(stderr.contains("API token") || stderr.contains("authentication"));
        assert!(!stderr.contains("private token with spaces"));
    }
}

async fn next_quota_warning<R>(messages: &mut tokio::io::Lines<R>) -> String
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let line = messages
                .next_line()
                .await
                .expect("read monitor stderr")
                .expect("quota warning before stderr closes");
            if line.starts_with("[quota]") {
                break line;
            }
        }
    })
    .await
    .expect("quota warning within timeout")
}

fn spawn_quota_watch(home: &Path, claude: &Path, config: &Path) -> tokio::process::Child {
    let mut command = isolated_command(home);
    command
        .env("CLAUDE_CONFIG_DIR", claude)
        .env("CAUT_CONFIG", config)
        .args([
            "usage",
            "--provider",
            "claude",
            "--source",
            "oauth",
            "--watch",
            "--interval",
            "1",
            "--json",
        ]);
    tokio::process::Command::from(command)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

fn saved_quota_alerts(home: &Path) -> serde_json::Value {
    let output = isolated_command(home)
        .args([
            "--json",
            "alerts",
            "list",
            "--provider",
            "claude",
            "--kind",
            "threshold",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture-token"));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schemaVersion"], "caut.v1");
    assert_eq!(result["count"], 2);
    assert_eq!(result["alerts"][0]["condition"]["percent"], 95);
    assert_eq!(result["alerts"][1]["condition"]["percent"], 85);
    assert_eq!(result["alerts"][0]["origin"], "watch");
    result
}

async fn assert_quota_alert_restart(home: &Path, claude: &Path, config: &Path) {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let before = saved_quota_alerts(home);
    let mut restarted = spawn_quota_watch(home, claude, config);
    let mut frames = BufReader::new(restarted.stdout.take().unwrap()).lines();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(15), frames.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("usage frame after restart");
        let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["data"][0]["usage"]["primary"]["usedPercent"], 96.0);
    }
    restarted.kill().await.unwrap();
    let output = restarted.wait_with_output().await.unwrap();
    assert!(
        !String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line.starts_with("[quota]") && line.contains("threshold reached")),
        "restarting must retain the existing threshold cooldown"
    );
    assert_eq!(saved_quota_alerts(home)["alerts"], before["alerts"]);

    let exported = isolated_command(home)
        .args([
            "alerts",
            "export",
            "--provider",
            "claude",
            "--kind",
            "threshold",
            "--export-format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(exported.status.success());
    let exported: serde_json::Value = serde_json::from_slice(&exported.stdout).unwrap();
    assert_eq!(exported["alerts"], before["alerts"]);
    assert_eq!(exported["count"], 2);
}

#[tokio::test]
async fn watch_quota_alerts_keep_json_clean_and_escalate_without_repeats() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncBufReadExt, BufReader};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let temp = tempfile::tempdir().unwrap();
    let claude = temp.path().join("claude");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        serde_json::json!({
            "claudeAiOauth": { "accessToken": "fixture-token", "expiresAt":
                (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp_millis() }
        })
        .to_string(),
    )
    .unwrap();
    let config = temp.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[providers.claude]\napi_base = {:?}\n[notifications]\nenabled = true\n\
         thresholds_percent = [70,85,95]\ncooldown_seconds = 900\n",
            server.uri(),
        ),
    )
    .unwrap();
    let utilization = Arc::new(AtomicU64::new(90));
    let response_utilization = Arc::clone(&utilization);
    let resets_at = (chrono::Utc::now() + chrono::Duration::hours(4)).to_rfc3339();
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", "Bearer fixture-token"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "five_hour": {
                "utilization": response_utilization.load(Ordering::SeqCst),
                "resets_at": resets_at,
            }}))
        })
        .mount(&server)
        .await;
    let mut child = spawn_quota_watch(temp.path(), &claude, &config);
    let mut frames = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut messages = BufReader::new(child.stderr.take().unwrap()).lines();
    for index in 0..2 {
        let frame = tokio::time::timeout(Duration::from_secs(15), frames.next_line())
            .await
            .unwrap()
            .unwrap()
            .expect("usage frame");
        let frame: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["schemaVersion"], "caut.v1");
        assert_eq!(
            frame["data"][0]["usage"]["primary"]["usedPercent"], 90.0,
            "{frame}"
        );
        if index == 0 {
            let warning = next_quota_warning(&mut messages).await;
            assert!(warning.contains("85% threshold reached"));
        }
    }
    // Keep one responder installed so an in-flight poll never sees a mock gap.
    // Stderr preserves warning order: a repeated 85% warning from either 90%
    // frame would be the next quota line and fail the escalation assertion.
    utilization.store(96, Ordering::SeqCst);
    let escalation = next_quota_warning(&mut messages).await;
    assert!(escalation.contains("95% threshold reached"), "{escalation}");
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    assert_quota_alert_restart(temp.path(), &claude, &config).await;
}

#[test]
fn manage_background_monitor_through_cli() {
    let temp = tempfile::tempdir().unwrap();
    let discovery = temp.path().join("monitor.json");
    let run = |action: &str, args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .env_clear()
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .args(["--json", "daemon", action, "--pid-file"])
            .arg(&discovery)
            .args(args)
            .output()
            .unwrap()
    };
    let args = ["--port", "0", "--interval", "900", "--provider", "codex"];
    let started = run("start", &args);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let status = run("status", &[]);
    let health = Command::new(env!("CARGO_BIN_EXE_caut"))
        .env_clear()
        .args(["query", "health", "--pid-file"])
        .arg(&discovery)
        .output()
        .unwrap();
    let duplicate = run("start", &args);
    let logs = run("logs", &["--lines", "5"]);
    let stopped = run("stop", &[]);
    let after_stop = run("status", &[]);
    for output in [&status, &health, &logs, &stopped, &after_stop] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let json =
        |output: &Output| -> serde_json::Value { serde_json::from_slice(&output.stdout).unwrap() };
    assert_eq!(json(&started), json(&status));
    assert!(json(&health)["uptimeSeconds"].as_u64().is_some());
    assert_eq!(json(&status)["status"], "running");
    assert!(json(&status)["server"]["port"].as_u64().unwrap() > 0);
    assert!(!duplicate.status.success());
    let lines = json(&logs);
    assert_ne!(
        lines.as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert!(lines.as_array().unwrap().len() <= 5);
    assert_eq!(json(&after_stop)["status"], "stopped");
    assert!(!discovery.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_observes_linked_claude_renewal_and_replacement_before_periodic_poll() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let api = linked_claude_monitor_fixture(home).await;
    let discovery = home.join("monitor.json");
    let profile = home.join("work");
    let mut daemon = spawn_linked_claude_monitor(home);
    let initial = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 10.0
    })
    .await;
    write_monitor_claude_token(&profile, "renewed");
    let renewed = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 65.0
    })
    .await;
    assert_eq!(renewed["data"][0]["account"], "work");
    assert!(renewed["data"][0]["cache"].is_null());
    assert_ne!(
        renewed["data"][0]["usage"]["updatedAt"],
        initial["data"][0]["usage"]["updatedAt"]
    );

    // The local account metadata still describes work, but the new token is
    // owned by somebody else. Retire the previous quota without publishing it.
    write_monitor_claude_token(&profile, "replacement");
    let replaced = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"] == serde_json::json!([]) && value["errors"].to_string().contains("work")
    })
    .await;
    assert!(!replaced.to_string().contains("sk-ant-oat01"));
    write_monitor_claude_token(&profile, "renewed");
    let recovered = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 65.0
    })
    .await;
    assert_eq!(recovered["errors"], serde_json::json!([]));
    assert_eq!(
        recovered["data"][0]["usage"]["identity"]["accountEmail"],
        "work@verified.example"
    );
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
    api.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_reconciles_linked_registry_without_polling_or_ambient_refreshes() {
    use caut::core::provider::Provider;
    use caut::storage::TokenAccountStore;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let api = linked_claude_monitor_fixture(home).await;
    let discovery = home.join("monitor.json");
    let mut daemon = spawn_linked_claude_monitor(home);
    wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 10.0
    })
    .await;
    let requests = api.received_requests().await.unwrap().len();
    write_monitor_claude_token(&home.join("ambient"), "unselected-renewal");
    let metadata_path = home.join("work/.claude.json");
    let mut metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&metadata_path).unwrap()).unwrap();
    metadata["numStartups"] = serde_json::json!(42);
    std::fs::write(metadata_path, metadata.to_string()).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        api.received_requests().await.unwrap().len(),
        requests,
        "unselected logins and unrelated native metadata must not trigger provider requests"
    );

    write_monitor_claude_profile(&home.join("team"), "team", "team");
    register_monitor_claude_profile(home, "team");
    wait_for_monitor_usage(home, &discovery, |value| {
        value["data"].as_array().is_some_and(|rows| {
            rows.len() == 2
                && rows.iter().any(|row| {
                    row["account"] == "team" && row["usage"]["primary"]["usedPercent"] == 35.0
                })
        })
    })
    .await;
    TokenAccountStore::update(&home.join("token-accounts.json"), |store| {
        store.remove(Provider::Claude, "work").map(|_| ())
    })
    .unwrap();
    wait_for_monitor_usage(home, &discovery, |value| {
        value["data"].as_array().is_some_and(|rows| rows.len() == 1)
            && value["data"][0]["account"] == "team"
            && value["errors"] == serde_json::json!([])
    })
    .await;
    // A profile enrolled after startup must acquire its own native watch.
    write_monitor_claude_token(&home.join("team"), "team-renewed");
    let updated = wait_for_monitor_usage(home, &discovery, |value| {
        value["data"][0]["usage"]["primary"]["usedPercent"] == 70.0
    })
    .await;
    assert_eq!(updated["data"][0]["account"], "team");
    assert!(!updated.to_string().contains("sk-ant-oat01"));
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
    api.verify().await;
}

#[tokio::test]
async fn daemon_captures_a_claude_identity_only_switch_before_the_next_poll() {
    use serde_json::{Value, json};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", "Bearer fixture-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "five_hour": { "utilization": 35.0 }
        })))
        .mount(&api)
        .await;
    let temp = tempfile::tempdir().unwrap();
    let claude = temp.path().join("claude");
    let config = temp.path().join("config.toml");
    let discovery = temp.path().join("monitor.json");
    std::fs::create_dir(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture-token"}}"#,
    )
    .unwrap();
    std::fs::write(
        &config,
        format!("[providers.claude]\napi_base = {:?}\n", api.uri()),
    )
    .unwrap();
    let set_identity = |email: &str| {
        std::fs::write(
            claude.join(".claude.json"),
            json!({"oauthAccount": {"emailAddress": email}}).to_string(),
        )
        .unwrap();
    };
    set_identity("first@example.test");
    let mut command = isolated_command(temp.path());
    command
        .env("CAUT_CONFIG", &config)
        .env("CLAUDE_CONFIG_DIR", &claude)
        .args([
            "serve",
            "--provider",
            "claude",
            "--source",
            "oauth",
            "--interval",
            "3600",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(&discovery);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let read_accounts = |expected: usize| {
        let discovery = &discovery;
        async move {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    if let Ok(contents) = std::fs::read(discovery)
                        && let Ok(info) = serde_json::from_slice::<Value>(&contents)
                        && let Some(port) = info["port"].as_u64()
                    {
                        let url = format!("http://127.0.0.1:{port}/accounts");
                        let response: Value =
                            reqwest::get(url).await.unwrap().json().await.unwrap();
                        if let Some(accounts) = response["accounts"].as_array()
                            && accounts.len() == expected
                        {
                            break accounts.clone();
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
            })
            .await
            .expect("account observation before periodic poll")
        }
    };
    let first = read_accounts(1).await;
    assert_eq!(first[0]["account_email"], "first@example.test");
    set_identity("second@example.test");
    let accounts = read_accounts(2).await;
    assert!(
        accounts
            .iter()
            .any(|account| account["account_email"] == "second@example.test"
                && account["trigger_type"] == "switch")
    );
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
}

#[tokio::test]
async fn daemon_delivers_one_native_summary_for_scoped_quota_alerts() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = home.join("config.toml");
    let receipt = home.join("native-alert");
    let helper = home.join("notify-send");
    std::fs::write(
        &config,
        "[notifications]\nenabled = true\n[notifications.channels]\ndesktop = true\n",
    )
    .unwrap();
    std::fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s\\n' '<call>' \"$@\" >> \"$CAPTURE\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut hook = isolated_command(home)
        .arg("antigravity-statusline")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin.take().unwrap().write_all(
        br#"{"product":"antigravity","email":"work@example.test","quota":{"first":{"remaining_fraction":0.25},"<critical>&$(id)":{"remaining_fraction":0.01}}}"#
    ).unwrap();
    assert!(hook.wait().unwrap().success());
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG", &config)
        .env("CAPTURE", &receipt)
        .env("PATH", home)
        .args([
            "serve",
            "--provider",
            "antigravity",
            "--interval",
            "1",
            "--port",
            "0",
        ]);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let body = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(body) = std::fs::read_to_string(&receipt)
                && body.contains("See caut alerts list.")
            {
                break body;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("desktop helper should receive the two detections together");
    assert!(body.contains("--urgency\ncritical\n--\n"));
    assert!(body.contains("&lt;critical&gt;&amp;$(id)"), "{body}");
    assert!(body.contains("+1 more."), "{body}");
    // The helper receives only fresh detections, even when the daemon polls
    // the same captured observation a second time.
    let history = isolated_command(home)
        .args(["alerts", "list", "--json"])
        .output()
        .unwrap();
    assert!(history.status.success());
    let report: serde_json::Value = serde_json::from_slice(&history.stdout).unwrap();
    assert_eq!(report["count"], 2);
    assert_eq!(body.lines().filter(|line| *line == "<call>").count(), 1);
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
}

#[tokio::test]
async fn daemon_queries_share_the_completed_budget_scan() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = home.join("budgets.toml");
    let discovery = home.join("monitor.json");
    let logs = home.join("claude/projects/work");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(&config, "[claude]\ndaily_cost_usd = 0\n").unwrap();
    let record = serde_json::json!({
        "type": "assistant", "timestamp": chrono::Utc::now(),
        "message": { "id": "msg_budget", "model": "claude-sonnet-4-5",
                     "usage": { "input_tokens": 100, "output_tokens": 100 } }
    });
    std::fs::write(logs.join("session.jsonl"), record.to_string()).unwrap();
    let mut command = isolated_command(home);
    command
        .env("CAUT_BUDGETS", &config)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .args([
            "serve",
            "--provider",
            "antigravity",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(&discovery);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let query = || {
        let mut query = isolated_command(home);
        query
            .args(["query", "budget", "--pid-file"])
            .arg(&discovery);
        tokio::process::Command::from(query)
    };
    let report = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let output = query().output().await.unwrap();
            if output.status.success() {
                let frame: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                if frame["status"] == "ready" {
                    break frame;
                }
                assert_eq!(frame["status"], "starting", "{frame}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("budget scan completed");
    assert_eq!(report["checkPasses"], false);
    assert_eq!(report["report"]["health"], "exceeded");
    assert!(report["checkedAt"].is_string());

    // GET must return the completed evaluation without rescanning transcripts.
    // Configuration edits separately trigger the monitor's live reload.
    std::fs::write(logs.join("session.jsonl"), "invalid JSON").unwrap();
    let cached = query().output().await.unwrap();
    assert!(cached.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&cached.stdout).unwrap(),
        report
    );
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
}

fn write_budget_notification_fixture(home: &Path, endpoint: &str, limit: f64, unknown: bool) {
    let logs = home.join("claude/projects/work");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        home.join("budgets.toml"),
        format!("[settings]\ntimezone='utc'\n[claude]\nmonthly_cost_usd={limit}\n"),
    )
    .unwrap();
    std::fs::write(
        home.join("notifications.toml"),
        format!(
            "[notifications]\nenabled=true\n[[notifications.channels.webhooks]]\nurl={endpoint:?}\nevents=['budget.threshold','budget.unknown']\n"
        ),
    )
    .unwrap();
    let response = |id: &str, model: &str| {
        serde_json::json!({
            "type": "assistant", "timestamp": chrono::Utc::now(),
            "message": { "id": id, "model": model,
                         "usage": { "input_tokens": 100, "output_tokens": 100 } }
        })
        .to_string()
    };
    let mut records = response("priced-budget-response", "claude-sonnet-4-5");
    if unknown {
        records.push('\n');
        records.push_str(&response(
            "unpriced-budget-response",
            "unknown-private-model",
        ));
    }
    std::fs::write(logs.join("session.jsonl"), records).unwrap();
}

async fn completed_budget_report(home: &Path, discovery: &Path) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let mut command = isolated_command(home);
            command
                .args(["query", "budget", "--pid-file"])
                .arg(discovery);
            let output = tokio::process::Command::from(command)
                .output()
                .await
                .unwrap();
            if output.status.success() {
                let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                if value["status"] == "ready" {
                    break value;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("background budget evaluation must finish")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_notifications_persist_across_restarts_and_preserve_unknown_spending() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let receiver = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/budget-alerts"))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&receiver)
        .await;
    let endpoint = format!("{}/budget-alerts", receiver.uri());
    let discovery = home.join("monitor.json");
    for (limit, unknown, health, event, expected_count) in [
        (0.0, false, "exceeded", "budget.threshold", 1),
        (0.0, false, "exceeded", "budget.threshold", 1),
        (1.0, true, "unknown", "budget.unknown", 2),
    ] {
        write_budget_notification_fixture(home, &endpoint, limit, unknown);
        let mut command = isolated_command(home);
        command
            .env("CAUT_CONFIG", home.join("notifications.toml"))
            .env("CAUT_BUDGETS", home.join("budgets.toml"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"))
            .args([
                "serve",
                "--provider",
                "antigravity",
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(&discovery);
        let mut daemon = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let report = completed_budget_report(home, &discovery).await;
        assert_eq!(report["report"]["health"], health);
        let mut query = isolated_command(home);
        query.args(["alerts", "budgets", "--json", "--provider", "claude"]);
        let output = tokio::process::Command::from(query).output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let saved: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(saved["count"], expected_count);
        assert_eq!(saved["alerts"][0]["health"], health);
        assert_eq!(saved["alerts"][0]["origin"], "daemon");
        let delivered = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let requests = receiver.received_requests().await.unwrap();
                if requests.len() >= expected_count {
                    break requests;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("budget notification must reach its explicitly configured receiver");
        assert_eq!(delivered.len(), expected_count);
        let last = delivered.last().unwrap();
        let body: serde_json::Value = serde_json::from_slice(&last.body).unwrap();
        assert_eq!(body["event"], event);
        assert_eq!(body["eventId"], saved["alerts"][0]["eventId"]);
        assert_eq!(body["data"]["health"], health);
        assert!(!String::from_utf8_lossy(&last.body).contains("unknown-private-model"));
        assert_eq!(
            last.headers.get("idempotency-key").unwrap(),
            body["eventId"].as_str().unwrap()
        );
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
    }
}

#[tokio::test]
async fn query_events_delivers_frames_before_disconnect_and_outlives_handshake_timeout() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let temp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release, finish) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = BufReader::new(socket);
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("GET /events?provider=claude "));
        loop {
            line.clear();
            assert!(socket.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
        }
        let socket = socket.get_mut();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: usage_updated\ndata: {}\n\n").await.unwrap();
        finish.await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        socket.write_all(b": keep-alive\n\n").await.unwrap();
    });
    let mut command = isolated_command(temp.path());
    command
        .args([
            "query",
            "events?provider=claude",
            "--port",
            &port.to_string(),
            "--timeout",
            "1",
        ])
        .stdout(std::process::Stdio::piped());
    let mut client = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(client.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(10), async {
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("event: usage_updated")
        );
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some("data: {}")
        );
        assert_eq!(lines.next_line().await.unwrap().as_deref(), Some(""));
        release.send(()).unwrap();
        assert_eq!(
            lines.next_line().await.unwrap().as_deref(),
            Some(": keep-alive")
        );
        assert!(client.wait().await.unwrap().success());
        server.await.unwrap();
    })
    .await
    .unwrap();
}

async fn quota_cooldown_fixture(home: &Path) -> wiremock::MockServer {
    use caut::core::provider::Provider;
    use caut::storage::{TokenAccount, TokenAccountStore};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer codex-cooldown"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_string("private-provider-diagnostic"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("authorization", "Bearer sk-ant-oat01-healthy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "five_hour": {"utilization": 25}
        })))
        .mount(&server)
        .await;
    TokenAccountStore::update(&home.join("token-accounts.json"), |store| {
        store.add(
            Provider::Codex,
            TokenAccount::new("throttled", "codex-cooldown"),
        )?;
        store.add(
            Provider::Claude,
            TokenAccount::new("healthy", "sk-ant-oat01-healthy"),
        )
    })
    .unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "[providers.codex]\napi_base = {:?}\n[providers.claude]\napi_base = {:?}\n",
            server.uri(),
            server.uri()
        ),
    )
    .unwrap();
    server
}

async fn monitor_health_after_healthy_polls(
    home: &Path,
    discovery: &Path,
    server: &wiremock::MockServer,
    minimum_polls: usize,
) -> serde_json::Value {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let requests = server.received_requests().await.unwrap();
            let healthy_polls = requests
                .iter()
                .filter(|request| request.url.path() == "/api/oauth/usage")
                .count();
            if healthy_polls >= minimum_polls {
                let mut query = isolated_command(home);
                query.args(["query", "health", "--pid-file"]).arg(discovery);
                let output = tokio::process::Command::from(query).output().await.unwrap();
                if output.status.success() {
                    break serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("a throttled provider must not stop healthy provider polling")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitor_honors_server_retry_after_while_healthy_providers_keep_polling() {
    use caut::core::provider::Provider;
    use caut::storage::{TokenAccount, TokenAccountStore};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = quota_cooldown_fixture(home).await;
    let discovery = home.join("monitor.json");
    let mut command = isolated_command(home);
    command
        .env("CAUT_CONFIG", home.join("config.toml"))
        .env("CAUT_CONFIG_DIR", home)
        .env("PATH", home.join("bin"))
        .args([
            "serve",
            "--provider",
            "both",
            "--all-accounts",
            "--source",
            "oauth",
            "--interval",
            "1",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(&discovery);
    let mut daemon = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let initial = monitor_health_after_healthy_polls(home, &discovery, &server, 3).await;
    assert!(
        initial["circuits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|circuit| { circuit["provider"] == "codex" && circuit["state"] == "open" })
    );
    // Replacing a saved credential wakes selection immediately but must keep
    // the provider-wide Retry-After already returned for the old credential.
    TokenAccountStore::update(&home.join("token-accounts.json"), |store| {
        store.remove(Provider::Codex, "throttled")?;
        store.add(
            Provider::Codex,
            TokenAccount::new("throttled", "codex-replacement"),
        )
    })
    .unwrap();
    let health = monitor_health_after_healthy_polls(home, &discovery, &server, 6).await;
    daemon.kill().await.unwrap();
    daemon.wait().await.unwrap();
    let circuits = health["circuits"].as_array().unwrap();
    let throttled = circuits
        .iter()
        .find(|circuit| circuit["provider"] == "codex")
        .unwrap();
    assert_eq!(throttled["state"], "open");
    assert_eq!(throttled["lastFailureKind"], "rateLimited");
    assert!(
        (3540..=3600).contains(&throttled["retryAfterSeconds"].as_u64().unwrap()),
        "the provider's one-hour delay must not become the default one-minute backoff: {health}"
    );
    let healthy = circuits
        .iter()
        .find(|circuit| circuit["provider"] == "claude")
        .unwrap();
    assert_eq!(healthy["state"], "closed");
    assert!(healthy["retryAfterSeconds"].is_null());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/codex/usage")
            .count(),
        1
    );
    assert!(!health.to_string().contains("private-provider-diagnostic"));
}
