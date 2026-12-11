//! E2E tests for caut usage command.
//!
//! Tests the full CLI flow from invocation to output, verifying:
//! - Command execution and exit codes
//! - Output format correctness (human, JSON, markdown)
//! - Flag handling (--no-color, --verbose, --pretty)
//! - Error handling for invalid inputs
//!
//! These tests run against the compiled binary and verify real CLI behavior.

use assert_cmd::Command;
use caut::cli::args::{Cli, OutputFormat, UsageArgs};
use caut::core::provider::Provider;
use caut::storage::config::{
    Config, ConfigSource, ENV_CONFIG, ENV_FORMAT, ENV_NO_COLOR, ENV_PRETTY, ENV_PROVIDERS,
    ENV_TIMEOUT, ENV_VERBOSE, ResolvedConfig,
};
use predicates::prelude::*;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use tempfile::TempDir;

mod common;

use common::logger::TestLogger;

// =============================================================================
// Environment Helpers (Config Integration Tests)
// =============================================================================

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prior: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    #[allow(unsafe_code)]
    fn set(vars: &[(&str, Option<&str>)]) -> Self {
        // A failed assertion in the other env test must not poison this one.
        let lock = ENV_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut prior = Vec::new();

        for (key, value) in vars {
            let key_string = (*key).to_string();
            let existing = std::env::var(key).ok();
            prior.push((key_string, existing));

            unsafe {
                match value {
                    Some(val) => std::env::set_var(key, val),
                    None => std::env::remove_var(key),
                }
            }
        }

        Self { _lock: lock, prior }
    }
}

impl Drop for EnvGuard {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        for (key, value) in self.prior.drain(..) {
            unsafe {
                match value {
                    Some(val) => std::env::set_var(&key, val),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }
}

const fn make_test_cli() -> Cli {
    Cli {
        command: None,
        format: None,
        json: false,
        pretty: false,
        no_color: false,
        log_level: None,
        json_output: false,
        verbose: false,
        debug_rich: false,
    }
}

const fn make_test_usage_args() -> UsageArgs {
    UsageArgs {
        provider: None,
        account: None,
        account_index: None,
        all_accounts: false,
        no_credits: false,
        status: false,
        offline: false,
        source: None,
        web: false,
        timeout: None,
        web_timeout: None,
        web_debug_dump_html: false,
        watch: false,
        interval: 30,
        tui: false,
    }
}

// =============================================================================
// Test Helpers
// =============================================================================

/// Get the caut binary command.
///
/// The child never inherits the `CAUT_*` config overrides. The in-process
/// `resolved_config_*` tests set them on this test process (under `ENV_LOCK`)
/// while other tests spawn `caut` concurrently; an inherited `CAUT_CONFIG` or
/// `CAUT_FORMAT` would silently change those children's behavior.
#[allow(deprecated)]
fn caut_cmd() -> Command {
    // Try standard cargo_bin first
    let mut cmd = Command::cargo_bin("caut").unwrap_or_else(|_| {
        // Fallback to hardcoded path seen in environment
        let path = PathBuf::from("/tmp/cargo-target/debug/caut");
        assert!(path.exists(), "Could not find caut binary");
        Command::new(path)
    });

    for key in [
        ENV_CONFIG,
        ENV_PROVIDERS,
        ENV_FORMAT,
        ENV_TIMEOUT,
        ENV_NO_COLOR,
        ENV_VERBOSE,
        ENV_PRETTY,
        "CAUT_CONFIG_DIR",
        "CAUT_CACHE_DIR",
        "CAUT_DATA_DIR",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[cfg(target_os = "linux")]
async fn setup_offline_usage() -> (TempDir, wiremock::MockServer, PathBuf, PathBuf) {
    let temp = TempDir::new().unwrap();
    let server = wiremock::MockServer::start().await;
    let codex_home = temp.path().join("codex");
    fs::create_dir_all(&codex_home).unwrap();
    fs::write(
        codex_home.join("auth.json"),
        r#"{"tokens":{"access_token":"account-a-token","account_id":"account-a"}}"#,
    )
    .unwrap();
    fs::write(
        codex_home.join("config.toml"),
        "chatgpt_base_url = 'http://127.0.0.1:1'\n",
    )
    .unwrap();
    let config_path = temp.path().join("config.toml");
    fs::write(
        &config_path,
        format!(
            "[storage]\nretention = 'unlimited'\n[providers.codex]\napi_base = '{}'\n",
            server.uri()
        ),
    )
    .unwrap();
    (temp, server, codex_home, config_path)
}

#[cfg(target_os = "linux")]
fn offline_usage_command(
    temp: &TempDir,
    config_path: &std::path::Path,
    codex_home: &std::path::Path,
    offline: bool,
) -> Command {
    let mut command = caut_cmd();
    command
        .args([
            "usage",
            "--provider",
            "codex",
            "--source",
            "oauth",
            "--json",
        ])
        .env("CAUT_CONFIG", config_path)
        .env("CODEX_HOME", codex_home)
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_DATA_HOME", temp.path().join("data"))
        .env_remove("CODEX_COOKIE")
        .env_remove("CHATGPT_COOKIE");
    if offline {
        command.arg("--offline");
    }
    command
}

#[cfg(target_os = "linux")]
fn assert_successful_json(output: &std::process::Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(target_os = "linux")]
fn assert_codexbar_offline(compatibility: &std::process::Output, observed_at: &serde_json::Value) {
    assert!(String::from_utf8_lossy(&compatibility.stderr).contains("offline"));
    let compatibility = assert_successful_json(compatibility);
    assert_eq!(compatibility.as_array().unwrap().len(), 1);
    let row = &compatibility[0];
    assert_eq!(row["provider"], "codex");
    assert_eq!(row["usage"]["primary"]["usedPercent"], 42.0);
    assert_eq!(row["usage"].get("tertiary"), Some(&serde_json::Value::Null));
    assert_eq!(row["usage"]["loginMethod"], "pro");
    assert_eq!(row["usage"]["identity"]["loginMethod"], "pro");
    assert_eq!(&row["usage"]["updatedAt"], observed_at);
    assert_eq!(row["cache"]["reason"], "offline");
    assert!(row.get("forecasts").is_none());
}

#[cfg(target_os = "linux")]
fn assert_codexbar_fallback(failure: &std::process::Output) {
    assert!(!failure.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&failure.stdout).unwrap();
    assert_eq!(rows[0]["cache"]["reason"], "fallback");
    assert!(rows[0]["cache"].get("fetchError").is_none());
    assert!(String::from_utf8_lossy(&failure.stderr).contains("Error:"));
}

#[cfg(target_os = "linux")]
fn assert_no_cached_account(output: &std::process::Output) {
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["data"], serde_json::json!([]));
}

#[cfg(target_os = "linux")]
#[test]
fn linked_registration_rejects_an_aliased_home_or_the_same_workspace_and_user() {
    use base64::Engine as _;
    use serde_json::json;
    use sha2::Digest as _;
    use std::path::Path;

    let directory = TempDir::new().unwrap();
    let registry = directory.path().join("config/caut/token-accounts.json");
    let original = directory.path().join("original");
    let second = directory.path().join("second");
    let third = directory.path().join("third");
    for home in [&original, &second, &third] {
        fs::create_dir(home).unwrap();
    }
    let write = |home: &Path, workspace: &str, user: &str, email: &str| {
        let claims = json!({"email": email, "https://api.openai.com/auth": {
            "chatgpt_account_id": workspace, "chatgpt_user_id": user
        }});
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        let doc = json!({"tokens": {
            "id_token": format!("h.{encoded}.s"), "access_token": "private-access",
            "account_id": workspace,
        }});
        fs::write(home.join("auth.json"), doc.to_string()).unwrap();
    };
    let register = |label: &str, home: &Path| {
        caut_cmd()
            .args([
                "token-accounts",
                "add",
                "--provider",
                "codex",
                "--label",
                label,
                "--native-home",
            ])
            .arg(home)
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .env("XDG_DATA_HOME", directory.path().join("data"))
            .output()
            .unwrap()
    };
    write(&original, "workspace", "user", "native@example.com");
    assert!(register("saved", &original).status.success());
    let assert_duplicate = |home: &Path| {
        let unchanged = fs::read(&registry).unwrap();
        let output = register("alias", home);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(
            error.contains("already linked under the label 'saved'"),
            "{error}"
        );
        assert!(!error.contains("example.com"));
        assert!(!error.contains("private-access"));
        assert_eq!(fs::read(&registry).unwrap(), unchanged);
    };

    // A replacement login cannot register the same canonical directory twice.
    write(&original, "different", "replacement", "native@example.com");
    assert_duplicate(&second.join("../original"));
    let alias = directory.path().join("symlink");
    std::os::unix::fs::symlink(&original, &alias).unwrap();
    assert_duplicate(&alias);
    write(&second, "workspace", "user", "renamed@example.com");
    assert_duplicate(&second);

    // An older registry pinned both optional claims in a single digest.
    write(&original, "workspace", "user", "native@example.com");
    let mut stored: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    let profile = &mut stored["providers"]["codex"]["accounts"][0]["codexProfile"];
    profile.as_object_mut().unwrap().remove("pin");
    profile["principal"] = json!(hex::encode(sha2::Sha256::digest(
        br#"["workspace","user","native@example.com"]"#
    )));
    fs::write(&registry, stored.to_string()).unwrap();
    assert_duplicate(&second);

    // Distinct users in a workspace and a user's other workspace keep separate accounts.
    write(&second, "workspace", "other-user", "native@example.com");
    assert!(register("teammate", &second).status.success());
    write(&third, "other-workspace", "user", "native@example.com");
    assert!(register("another-workspace", &third).status.success());
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    assert_eq!(
        stored["providers"]["codex"]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_codex_profile_follows_renewal_and_rejects_another_login() {
    use base64::Engine as _;
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{header, path},
    };

    let (temp, server, ambient, config) = setup_offline_usage().await;
    let home = temp.path().join("second-codex-home");
    fs::create_dir(&home).unwrap();
    let write_login = |token: &str, workspace: &str| {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"email":"linked@example.com"}"#);
        fs::write(
            home.join("auth.json"),
            serde_json::json!({"tokens": {
                "access_token": token, "refresh_token": "private-refresh",
                "id_token": format!("h.{claims}.s"), "account_id": workspace,
            }})
            .to_string(),
        )
        .unwrap();
    };
    write_login("first-access", "linked-workspace");
    caut_cmd()
        .args([
            "token-accounts",
            "add",
            "--provider",
            "codex",
            "--label",
            "work",
            "--native-home",
        ])
        .arg(&home)
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_DATA_HOME", temp.path().join("data"))
        .assert()
        .success();
    let registry = fs::read_to_string(temp.path().join("config/caut/token-accounts.json")).unwrap();
    assert!(registry.contains("codexProfile"));
    for sensitive in ["first-access", "private-refresh", "linked@example.com"] {
        assert!(!registry.contains(sensitive));
    }

    let usage = |offline| {
        offline_usage_command(&temp, &config, &ambient, offline)
            .args(["--account", "work"])
            .output()
            .unwrap()
    };
    for (access, pct) in [("first-access", 16), ("renewed-access", 53)] {
        write_login(access, "linked-workspace");
        assert_no_cached_account(&usage(true));
        Mock::given(path("/api/codex/usage"))
            .and(header("authorization", format!("Bearer {access}")))
            .and(header("chatgpt-account-id", "linked-workspace"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "rate_limit": {"primary_window": {"used_percent": pct, "limit_window_seconds": 18000}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        for offline in [false, true] {
            let report = assert_successful_json(&usage(offline));
            assert_eq!(report["data"][0]["account"], "work");
            assert_eq!(
                report["data"][0]["usage"]["primary"]["usedPercent"].as_f64(),
                Some(f64::from(pct))
            );
        }
    }
    write_login("unrelated-secret", "different-workspace");
    assert_no_cached_account(&usage(true));
    let rejected = usage(false);
    assert!(!rejected.status.success());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("unrelated-secret"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

/// Exercise the real command and persistence boundary: saved observations are
/// visible during outages, but never become new history or prompt samples.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_offline_fallback_preserves_account_scope_and_observation_time() {
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{method, path},
    };
    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let command = |offline| offline_usage_command(&temp, &config_path, &codex_home, offline);
    let empty: &[serde_json::Value] = &[];
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {"primary_window": {"used_percent": 42, "limit_window_seconds": 18000}}
        })))
        .mount(&server)
        .await;
    let live = command(false).output().unwrap();
    let live = assert_successful_json(&live);
    assert_eq!(live["data"][0]["usage"]["primary"]["usedPercent"], 42.0);
    assert!(live["data"][0].get("cache").is_none());
    assert_eq!(
        live["data"][0]["forecasts"]["primaryForecast"]["status"],
        "insufficientData"
    );
    let observed_at = live["data"][0]["usage"]["updatedAt"].clone();
    let history =
        rusqlite::Connection::open(temp.path().join("data/caut/usage-history.sqlite")).unwrap();
    let count = || {
        history
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count(), 1);
    let prompt_path = temp.path().join("cache/caut/prompt-cache.json");
    let prompt_before = fs::read(&prompt_path).unwrap();

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let fallback = command(false).output().unwrap();
    assert!(
        !fallback.status.success(),
        "degraded data must retain the live error status"
    );
    let fallback: serde_json::Value = serde_json::from_slice(&fallback.stdout).unwrap();
    assert_eq!(fallback["data"][0]["cache"]["reason"], "fallback");
    assert_eq!(fallback["data"][0]["usage"]["updatedAt"], observed_at);
    assert!(fallback["data"][0].get("forecasts").is_none());
    assert_ne!(fallback["errors"].as_array().unwrap().as_slice(), empty);
    assert_eq!(count(), 1);
    assert_eq!(fs::read(&prompt_path).unwrap(), prompt_before);
    let requests_before = server.received_requests().await.unwrap().len();

    let offline = command(true).output().unwrap();
    let offline = assert_successful_json(&offline);
    assert_eq!(offline["data"][0]["cache"]["reason"], "offline");
    assert_eq!(offline["data"][0]["usage"]["updatedAt"], observed_at);
    assert!(offline["data"][0].get("forecasts").is_none());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        requests_before
    );
    assert_eq!(count(), 1);
    assert_eq!(fs::read(&prompt_path).unwrap(), prompt_before);

    let compatibility = command(true).arg("--codexbar").output().unwrap();
    assert_codexbar_offline(&compatibility, &observed_at);
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        requests_before
    );
    let failure = command(false).arg("--codexbar").output().unwrap();
    assert_codexbar_fallback(&failure);
    assert_eq!(count(), 1);

    // Changing either the login or the backend must never reveal saved data
    // from the previous scope, even when the provider name is identical.
    fs::write(
        codex_home.join("auth.json"),
        r#"{"tokens":{"access_token":"account-b-token","account_id":"account-b"}}"#,
    )
    .unwrap();
    assert_no_cached_account(&command(true).output().unwrap());
    fs::write(
        codex_home.join("auth.json"),
        r#"{"tokens":{"access_token":"account-a-token","account_id":"account-a"}}"#,
    )
    .unwrap();
    fs::write(
        &config_path,
        "[providers.codex]\napi_base = 'http://127.0.0.1:2'\n",
    )
    .unwrap();
    assert_no_cached_account(&command(true).output().unwrap());
    assert_eq!(count(), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_strategy_policy_is_enforced_before_live_and_offline_reads() {
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{method, path},
    };

    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let command = |offline| offline_usage_command(&temp, &config_path, &codex_home, offline);
    let configure = |strategies: &str| {
        fs::write(
            &config_path,
            format!(
                "[providers.codex]\napi_base = '{}'\nstrategies = {strategies}\n",
                server.uri()
            ),
        )
        .unwrap();
    };
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "rate_limit": {"primary_window": {"used_percent": 42, "limit_window_seconds": 18000}}
        })))
        .expect(2)
        .mount(&server)
        .await;

    assert_successful_json(&command(false).output().unwrap());
    configure("['oauth']");
    assert_no_cached_account(&command(true).output().unwrap());
    let live = assert_successful_json(&command(false).output().unwrap());
    let observed_at = &live["data"][0]["usage"]["updatedAt"];
    let cached = assert_successful_json(&command(true).output().unwrap());
    assert_eq!(&cached["data"][0]["usage"]["updatedAt"], observed_at);
    assert_eq!(cached["data"][0]["cache"]["reason"], "offline");

    // Equivalent selectors retain their cache identity after normalization.
    configure("['codex-oauth', 'oauth']");
    let cached = assert_successful_json(&command(true).output().unwrap());
    assert_eq!(&cached["data"][0]["usage"]["updatedAt"], observed_at);

    // Explicit source selection cannot override policy, even for offline data.
    configure("['web']");
    for offline in [false, true] {
        let output = command(offline).output().unwrap();
        assert_no_cached_account(&output);
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(
            report["errors"]
                .to_string()
                .contains("does not allow source")
        );
    }
    configure("['unknown-source']");
    let invalid = command(false).output().unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Valid strategies"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    server.verify().await;
}

#[cfg(target_os = "linux")]
fn ambient_api_usage_command(
    directory: &std::path::Path,
    provider: &str,
    variable: &str,
    token: &str,
) -> Command {
    let mut command = caut_cmd();
    command
        .env_clear()
        .args(["usage", "--provider", provider, "--source", "api", "--json"])
        .env("CAUT_CONFIG", directory.join("config.toml"))
        .env("CAUT_CONFIG_DIR", directory.join("config"))
        .env("CAUT_DATA_DIR", directory.join("data"))
        .env("CAUT_CACHE_DIR", directory.join("cache"))
        .env(variable, token);
    command
}

#[cfg(target_os = "linux")]
fn observed_record_counts(history: &rusqlite::Connection) -> (i64, i64) {
    history
        .query_row(
            "SELECT (SELECT COUNT(*) FROM usage_snapshots), (SELECT COUNT(*) FROM accounts)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambient_api_credentials_keep_offline_and_history_observations_scoped() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    for (provider, variable, endpoint, authorization, body) in [
        (
            "zai",
            "ZAI_API_KEY",
            "/api/monitor/usage/quota/limit",
            "account-a-secret",
            serde_json::json!({"limits": [{"type": "TOKENS_LIMIT", "percentage": 25}]}),
        ),
        (
            "copilot",
            "COPILOT_GITHUB_TOKEN",
            "/copilot_internal/user",
            "token account-a-secret",
            serde_json::json!({
                "login": "copilot-account-a",
                "quota_snapshots": {"premium_interactions": {"entitlement": 100, "remaining": 75}}
            }),
        ),
    ] {
        let directory = TempDir::new().unwrap();
        let server = MockServer::start().await;
        let config = directory.path().join("config.toml");
        let write_config = |base: &str| {
            fs::write(
                &config,
                format!("[storage]\nretention = 'unlimited'\n[providers.{provider}]\napi_base = '{base}'\n"),
            )
            .unwrap();
        };
        write_config(&server.uri());
        let command =
            |token| ambient_api_usage_command(directory.path(), provider, variable, token);
        Mock::given(method("GET"))
            .and(path(endpoint))
            .and(header("authorization", authorization))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let live = assert_successful_json(&command("account-a-secret").output().unwrap());
        assert_eq!(live["data"][0]["usage"]["primary"]["usedPercent"], 25.0);
        assert!(live["data"][0].get("cache").is_none());
        assert!(!live.to_string().contains("account-a-secret"));
        assert!(!live.to_string().contains("observationScope"));
        let observed = live["data"][0]["usage"]["updatedAt"].clone();
        let history =
            rusqlite::Connection::open(directory.path().join("data/usage-history.sqlite")).unwrap();
        let counts = || observed_record_counts(&history);
        assert_eq!(
            counts(),
            (1, 1),
            "{provider} must retain an identified observation"
        );

        let offline = assert_successful_json(
            &command("account-a-secret")
                .arg("--offline")
                .output()
                .unwrap(),
        );
        assert_eq!(offline["data"][0]["cache"]["reason"], "offline");
        assert_eq!(offline["data"][0]["usage"]["updatedAt"], observed);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_no_cached_account(
            &command("account-b-secret")
                .arg("--offline")
                .output()
                .unwrap(),
        );
        write_config(&format!("{}/another-scope", server.uri()));
        assert_no_cached_account(
            &command("account-a-secret")
                .arg("--offline")
                .output()
                .unwrap(),
        );
        write_config(&server.uri());
        assert_eq!(counts(), (1, 1));

        server.reset().await;
        Mock::given(method("GET"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let fallback = command("account-a-secret").output().unwrap();
        assert!(!fallback.status.success());
        let fallback: serde_json::Value = serde_json::from_slice(&fallback.stdout).unwrap();
        assert_eq!(fallback["data"][0]["cache"]["reason"], "fallback");
        assert_eq!(fallback["data"][0]["usage"]["updatedAt"], observed);
        assert!(fallback["data"][0].get("forecasts").is_none());
        assert_eq!(
            counts(),
            (1, 1),
            "fallback must not create a fresh history sample"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn factory_usage_preserves_standard_core_balance_and_scoped_offline_cache() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    let server = MockServer::start().await;
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[providers.factory]\napi_base = '{}/regional'\n",
            server.uri()
        ),
    )
    .unwrap();
    let reset = (chrono::Utc::now() + chrono::Duration::hours(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    Mock::given(method("GET"))
        .and(path("/regional/api/billing/limits"))
        .and(header("Authorization", "Bearer fk-account-a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(factory_billing_fixture(&reset)))
        .expect(1)
        .mount(&server)
        .await;
    let command = |key: &str| {
        let mut cmd = caut_cmd();
        cmd.args([
            "usage",
            "--provider",
            "factory",
            "--source",
            "api",
            "--json",
        ])
        .env("CAUT_CONFIG", &config)
        .env("CAUT_CONFIG_DIR", temp.path().join("config"))
        .env("CAUT_CACHE_DIR", temp.path().join("cache"))
        .env("CAUT_DATA_DIR", temp.path().join("data"))
        .env("FACTORY_API_KEY", key)
        .env_remove("FACTORY_BEARER_TOKEN");
        cmd
    };
    let live = assert_successful_json(&command("fk-account-a").output().unwrap());
    let payload = &live["data"][0];
    let usage = &payload["usage"];
    assert_eq!(payload["provider"], "factory");
    assert_eq!(payload["source"], "api");
    assert!(payload.get("cache").is_none());
    for (slot, used, minutes) in [
        ("primary", 25.0, 300),
        ("secondary", 50.0, 10_080),
        ("tertiary", 75.0, 43_200),
    ] {
        assert_eq!(usage[slot]["usedPercent"], used);
        assert_eq!(usage[slot]["windowMinutes"], minutes);
        assert_eq!(usage[slot]["resetsAt"], reset);
    }
    let core = usage["scoped"].as_array().unwrap();
    assert_eq!(core.len(), 3);
    for (window, (label, kind, used, minutes)) in core.iter().zip([
        ("Droid Core (5-hour)", "factory_core_5h", 10.0, 300),
        ("Droid Core (7-day)", "factory_core_7d", 20.0, 10_080),
        ("Droid Core (30-day)", "factory_core_30d", 30.0, 43_200),
    ]) {
        assert_eq!(window["label"], label);
        assert_eq!(window["kind"], kind);
        assert_eq!(window["window"]["usedPercent"], used);
        assert_eq!(window["window"]["windowMinutes"], minutes);
        assert_eq!(window["window"]["resetsAt"], reset);
    }
    assert_eq!(payload["credits"]["remaining"], 12.34);
    assert!(usage.get("providerCost").is_none());
    let observed_at = usage["updatedAt"].clone();
    let cached =
        assert_successful_json(&command("fk-account-a").arg("--offline").output().unwrap());
    assert_eq!(&cached["data"][0]["usage"], usage);
    assert_eq!(cached["data"][0]["usage"]["updatedAt"], observed_at);
    assert_eq!(cached["data"][0]["credits"], payload["credits"]);
    assert_eq!(cached["data"][0]["cache"]["reason"], "offline");
    assert!(cached["data"][0].get("forecasts").is_none());
    let miss = command("fk-account-b").arg("--offline").output().unwrap();
    assert!(!miss.status.success());
    let miss: serde_json::Value = serde_json::from_slice(&miss.stdout).unwrap();
    assert_eq!(miss["data"], serde_json::json!([]));
    assert_ne!(
        miss["errors"].as_array().unwrap().as_slice(),
        &[] as &[serde_json::Value]
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[cfg(target_os = "linux")]
fn factory_billing_fixture(reset: &str) -> serde_json::Value {
    let window = |used: u8| {
        serde_json::json!({
            "usedPercent": used,
            "windowEnd": reset,
            "secondsRemaining": 3600,
        })
    };
    serde_json::json!({
        "usesTokenRateLimitsBilling": true,
        "hasActiveSubscription": true,
        "limits": {
            "standard": {
                "fiveHour": window(25), "weekly": window(50), "monthly": window(75)
            },
            "core": {
                "fiveHour": window(10), "weekly": window(20), "monthly": window(30)
            },
        },
        "canManageOverage": true,
        "extraUsageBalanceCents": 1234,
        "overagePreference": "droidCore",
        "extraUsageAllowed": true,
    })
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opencode_go_usage_reports_all_meters_and_isolates_offline_credentials() {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    let server = MockServer::start().await;
    let temp = TempDir::new().unwrap();
    let config = temp.path().join("config.toml");
    fs::write(
        &config,
        format!(
            "[providers.opencode]\napi_base = '{}/go/v1'\n",
            server.uri()
        ),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/go/v1/usage"))
        .and(header("Authorization", "Bearer go-account-a"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-11-21T15:00:00.000Z"},
                "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2026-11-23T00:00:00.000Z"},
                "monthly": {"status": "ok", "percent": 50, "resetsAt": "2026-12-01T00:00:00.000Z"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let command = |key: &str| {
        let mut cmd = caut_cmd();
        cmd.args([
            "usage",
            "--provider",
            "opencode",
            "--source",
            "api",
            "--json",
        ])
        .env("CAUT_CONFIG", &config)
        .env("CAUT_CONFIG_DIR", temp.path().join("config"))
        .env("CAUT_CACHE_DIR", temp.path().join("cache"))
        .env("CAUT_DATA_DIR", temp.path().join("data"))
        .env("OPENCODE_GO_API_KEY", key);
        cmd
    };
    let live = assert_successful_json(&command("go-account-a").output().unwrap());
    let usage = &live["data"][0]["usage"];
    assert_eq!(usage["primary"]["usedPercent"], 30.0);
    assert_eq!(usage["primary"]["windowMinutes"], 300);
    assert_eq!(usage["secondary"]["usedPercent"], 100.0);
    assert_eq!(usage["secondary"]["windowMinutes"], 10080);
    assert!(live["data"][0]["forecasts"]["secondaryForecast"].is_object());
    assert_eq!(usage["tertiary"]["usedPercent"], 50.0);
    assert_eq!(usage["tertiary"]["resetsAt"], "2026-12-01T00:00:00Z");
    assert!(usage["tertiary"].get("windowMinutes").is_none());

    let cached =
        assert_successful_json(&command("go-account-a").arg("--offline").output().unwrap());
    assert_eq!(&cached["data"][0]["usage"], usage);
    let miss = command("go-account-b").arg("--offline").output().unwrap();
    assert!(!miss.status.success());
    let err: serde_json::Value = serde_json::from_slice(&miss.stdout).unwrap();
    assert_eq!(err["data"], serde_json::json!([]));
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kimrel_wallet_flows_through_usage_and_the_account_scoped_cache() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let temp = TempDir::new().unwrap();
    let server = MockServer::start().await;
    let config = temp.path().join("config.toml");
    fs::write(
        &config,
        format!("[providers.kimik2]\napi_base = '{}/api'\n", server.uri()),
    )
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/api/user/credits"))
        .and(header("Authorization", "Bearer wallet-a"))
        .respond_with(ResponseTemplate::new(200).insert_header("X-Credits-Remaining", "4523"))
        .expect(1)
        .mount(&server)
        .await;
    let command = |key: &str| {
        let mut cmd = caut_cmd();
        cmd.args(["usage", "--provider", "kimik2", "--source", "api", "--json"])
            .env("CAUT_CONFIG", &config)
            .env("CAUT_CONFIG_DIR", temp.path().join("config"))
            .env("CAUT_CACHE_DIR", temp.path().join("cache"))
            .env("CAUT_DATA_DIR", temp.path().join("data"))
            .env("KIMREL_API_KEY", key)
            .env("KIMI_API_KEY", "separate-moonshot-key");
        cmd
    };
    let live = assert_successful_json(&command("wallet-a").output().unwrap());
    let payload = &live["data"][0];
    assert_eq!(payload["provider"], "kimik2");
    assert_eq!(payload["credits"]["remaining"], 4523.0);
    assert!(payload["usage"]["primary"].is_null());
    let cached = assert_successful_json(&command("wallet-a").arg("--offline").output().unwrap());
    assert_eq!(cached["data"][0]["credits"], payload["credits"]);
    let miss = command("wallet-b").arg("--offline").output().unwrap();
    assert!(!miss.status.success());
}

#[cfg(unix)]
#[test]
fn amp_cli_separates_paid_pools_and_uses_the_selected_account_key() {
    use caut::core::provider::Provider;
    use caut::storage::token_accounts::{TokenAccount, TokenAccountStore};
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let config = temp.path().join("config");
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&config).unwrap();
    let executable = bin.join("amp");
    fs::write(
        &executable,
        "#!/bin/sh\n\
         [ \"$#\" = 1 ] && [ \"$1\" = usage ] && [ \"$NO_COLOR\" = 1 ] || exit 23\n\
         [ \"$AMP_API_KEY\" = amp-selected-test-token ] || exit 24\n\
         echo 'Signed in as member@example.test (member)'\n\
         echo 'Amp Free: 25% remaining today (resets daily)'\n\
         echo 'Individual credits: $0.42 remaining'\n\
         echo 'Workspace alpha: $25.00 remaining'\n",
    )
    .unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
    let mut accounts = TokenAccountStore::load(&config.join("token-accounts.json")).unwrap();
    accounts
        .add(
            Provider::Amp,
            TokenAccount::new("selected", "amp-selected-test-token"),
        )
        .unwrap();
    accounts.save().unwrap();

    let run = |extra: &[&str]| {
        let output = caut_cmd()
            .args([
                "usage",
                "--provider",
                "amp",
                "--source",
                "cli",
                "--account",
                "selected",
            ])
            .args(extra)
            .env("PATH", &bin)
            .env("AMP_API_KEY", "amp-different-account")
            .env("CAUT_CONFIG_DIR", &config)
            .env("CAUT_CACHE_DIR", temp.path().join("cache"))
            .env("CAUT_DATA_DIR", temp.path().join("data"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let output: serde_json::Value = serde_json::from_str(&run(&["--json"])).unwrap();
    let payload = &output["data"][0];
    assert_eq!(payload["source"], "cli");
    assert_eq!(payload["account"], "selected");
    let usage = &payload["usage"];
    assert_eq!(usage["primary"]["usedPercent"], 75.0);
    assert!(usage["primary"]["resetsAt"].is_null());
    assert!(usage["providerCost"].is_null());
    assert_eq!(usage["balances"][0]["remaining"], 0.42);
    assert_eq!(usage["balances"][1]["scope"], "Workspace alpha");
    assert_eq!(usage["balances"][1]["currencyCode"], "USD");
    let hidden = run(&["--no-credits", "--format", "md"]);
    assert!(hidden.contains("session_left: 25%"));
    assert!(!hidden.contains("Workspace alpha"));
    let md = run(&["--format", "md"]);
    assert!(md.contains("balance_remaining[Workspace alpha]: 25.00 USD"));
}

#[cfg(target_os = "linux")]
fn seed_codex_forecast_accounts(temp: &TempDir) -> chrono::DateTime<chrono::Utc> {
    use caut::core::models::{RateWindow, UsageSnapshot};
    use caut::storage::token_accounts::{TokenAccount, TokenAccountStore};
    use caut::storage::{HistoryStore, SnapshotTrigger};
    use chrono::{Duration, Utc};

    let mut tokens =
        TokenAccountStore::load(&temp.path().join("config/caut/token-accounts.json")).unwrap();
    let account = TokenAccount::new("work", "selected-bearer-token");
    let token_id = account.id.clone();
    tokens.add(Provider::Codex, account).unwrap();
    tokens.save().unwrap();

    let now = Utc::now();
    let reset = now + Duration::hours(2);
    let store = HistoryStore::open(&temp.path().join("data/caut/usage-history.sqlite")).unwrap();
    let mut previous = caut::test_utils::make_test_provider_payload_minimal("codex", "oauth");
    previous.account = Some("work".to_string());
    previous.usage = UsageSnapshot {
        primary: Some(RateWindow {
            used_percent: 40.0,
            window_minutes: Some(300),
            resets_at: Some(reset),
            reset_description: None,
        }),
        secondary: Some(RateWindow {
            used_percent: 40.0,
            window_minutes: Some(10_080),
            resets_at: Some(reset + Duration::days(1)),
            reset_description: None,
        }),
        updated_at: now - Duration::hours(1),
        ..UsageSnapshot::empty()
    };
    store
        .record_fetch(&previous, SnapshotTrigger::Manual, Some(&token_id), None)
        .unwrap();
    // Historical accounts can share display labels. Selecting this token must
    // not borrow a different account's substantially different consumption.
    previous.usage.primary.as_mut().unwrap().used_percent = 99.0;
    previous.usage.secondary.as_mut().unwrap().used_percent = 99.0;
    store
        .record_fetch(
            &previous,
            SnapshotTrigger::Manual,
            Some("other-account"),
            None,
        )
        .unwrap();
    reset
}

#[cfg(target_os = "linux")]
fn codex_forecast_fixture(reset: chrono::DateTime<chrono::Utc>) -> serde_json::Value {
    serde_json::json!({
            "rate_limit": {
                "primary_window": {
                    "used_percent": 80, "limit_window_seconds": 18000,
                    "reset_at": reset.timestamp()
                },
                "secondary_window": {
                    "used_percent": 90, "limit_window_seconds": 604_800,
                    "reset_at": (reset + chrono::Duration::days(1)).timestamp()
                }
            },
            "additional_rate_limits": [{
                "limit_name": "Codex Spark",
                "metered_feature": "codex-spark",
                "rate_limit": {"primary_window": {
                    "used_percent": 100, "limit_window_seconds": 18000,
                    "reset_at": reset.timestamp()
                }}
            }],
            "individual_limit": {"used": 100, "limit": 100, "reset_at": reset.timestamp()}
    })
}

/// Real CLI forecasts use the selected token's history in every output format.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_forecasts_reach_json_human_and_markdown_with_exact_account_history() {
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{header, method, path},
    };

    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let reset = seed_codex_forecast_accounts(&temp);

    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer selected-bearer-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(codex_forecast_fixture(reset)))
        .mount(&server)
        .await;

    let run = |format| {
        caut_cmd()
            .args([
                "usage",
                "--provider",
                "codex",
                "--source",
                "oauth",
                "--account",
                "work",
                "--format",
                format,
                "--no-color",
            ])
            .env("CAUT_CONFIG", &config_path)
            .env("CODEX_HOME", &codex_home)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .output()
            .unwrap()
    };
    let output = run("json");
    let document = assert_successful_json(&output);
    let forecasts = &document["data"][0]["forecasts"];
    assert!(forecasts.get("historyError").is_none());
    assert_eq!(forecasts["primaryForecast"]["method"], "recentHistory");
    assert_eq!(forecasts["primaryForecast"]["status"], "exhausting");
    assert_eq!(forecasts["primaryForecast"]["willLastToReset"], false);
    let velocity = forecasts["primaryForecast"]["velocityPercentPerHour"]
        .as_f64()
        .unwrap();
    assert!((39.0..=41.0).contains(&velocity));
    let eta = forecasts["primaryForecast"]["timeToLimitSeconds"]
        .as_f64()
        .unwrap();
    assert!((1700.0..=1900.0).contains(&eta));
    let weekly = &forecasts["secondaryForecast"];
    assert_eq!(weekly["method"], "recentHistory");
    assert_eq!(weekly["status"], "exhausting");
    assert_eq!(weekly["willLastToReset"], false);
    assert!((49.0..=51.0).contains(&weekly["velocityPercentPerHour"].as_f64().unwrap()));
    assert!((700.0..=740.0).contains(&weekly["timeToLimitSeconds"].as_f64().unwrap()));
    assert!(forecasts["tertiaryForecast"].is_null());
    assert_eq!(
        forecasts["scopedForecasts"][0]["forecast"]["status"],
        "limitReached"
    );
    assert_eq!(
        forecasts["providerCostForecast"]["forecast"]["status"],
        "limitReached"
    );
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&document)
        .unwrap();

    for format in ["human", "md"] {
        let output = run(format);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("until limit"), "{format}: {text}");
        assert!(text.contains("recent history"), "{format}: {text}");
        let weekly_label = if format == "human" {
            "Forecast Weekly"
        } else {
            "forecast_secondary"
        };
        assert!(text.contains(weekly_label), "{format}: {text}");
        assert!(text.contains("Codex Spark"), "{format}: {text}");
        assert!(text.contains("Limit reached"), "{format}: {text}");
        assert!(!text.contains('\u{1b}'));
    }
}

#[cfg(target_os = "linux")]
fn seed_codex_range_history(temp: &TempDir, reset: chrono::DateTime<chrono::Utc>) {
    use caut::core::models::{RateWindow, UsageSnapshot};
    use caut::storage::token_accounts::TokenAccountStore;
    use caut::storage::{HistoryStore, SnapshotTrigger};
    use chrono::{Duration, Utc};

    let tokens =
        TokenAccountStore::load(&temp.path().join("config/caut/token-accounts.json")).unwrap();
    let token = tokens.get_active(Provider::Codex).unwrap();
    let store = HistoryStore::open(&temp.path().join("data/caut/usage-history.sqlite")).unwrap();
    let now = Utc::now();
    for (minutes, used_percent) in [(120, 10.0), (90, 20.0), (30, 50.0)] {
        let mut previous = caut::test_utils::make_test_provider_payload_minimal("codex", "oauth");
        previous.account = Some("work".to_string());
        previous.usage = UsageSnapshot {
            primary: Some(RateWindow {
                used_percent,
                window_minutes: Some(300),
                resets_at: Some(reset),
                reset_description: None,
            }),
            updated_at: now - Duration::minutes(minutes),
            ..UsageSnapshot::empty()
        };
        store
            .record_fetch(&previous, SnapshotTrigger::Manual, Some(&token.id), None)
            .unwrap();
    }
}

/// The focused command uses the same exact-account history and refuses to
/// turn a saved fallback into a newly observed prediction.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forecast_command_reports_observed_rate_ranges_and_suppresses_fallbacks() {
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{header, method, path},
    };

    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let reset = seed_codex_forecast_accounts(&temp);
    seed_codex_range_history(&temp, reset);
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer selected-bearer-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(codex_forecast_fixture(reset)))
        .mount(&server)
        .await;

    let run = |format| {
        caut_cmd()
            .args([
                "forecast",
                "--provider",
                "codex",
                "--source",
                "oauth",
                "--account",
                "work",
                "--format",
                format,
                "--timeout",
                "2",
                "--no-color",
            ])
            .env("CAUT_CONFIG", &config_path)
            .env("CODEX_HOME", &codex_home)
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .output()
            .unwrap()
    };
    let output = run("json");
    let document = assert_successful_json(&output);
    assert_eq!(document["command"], "forecast");
    assert_eq!(document["data"][0]["account"], "work");
    let forecast = &document["data"][0]["forecasts"]["primaryForecast"];
    assert_eq!(forecast["method"], "recentHistory");
    let range = &forecast["historicalRange"];
    assert_eq!(range["method"], "observedIntervalRange");
    assert_eq!(range["sampleCount"], 5);
    assert!((19.0..21.0).contains(&range["velocityLowerPercentPerHour"].as_f64().unwrap()));
    assert!((59.0..61.0).contains(&range["velocityUpperPercentPerHour"].as_f64().unwrap()));
    assert!((1100.0..1300.0).contains(&range["timeToLimitLowerSeconds"].as_f64().unwrap()));
    assert!((3500.0..3700.0).contains(&range["timeToLimitUpperSeconds"].as_f64().unwrap()));
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    validator.validate(&document).unwrap();
    let mut invalid = document.clone();
    invalid["data"][0]["forecasts"]["primaryForecast"]["historicalRange"]["sampleCount"] =
        serde_json::json!(1);
    assert!(!validator.is_valid(&invalid));

    for format in ["human", "md"] {
        let output = run(format);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Observed rate scenarios:"), "{text}");
        assert!(text.contains("recent history"), "{text}");
        assert!(text.contains("Codex Spark"), "{text}");
        assert!(text.contains("Spend cap"), "{text}");
        assert!(!text.contains('\u{1b}'));
    }

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let output = run("json");
    assert!(!output.status.success());
    let fallback: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(fallback["command"], "forecast");
    assert_eq!(fallback["data"][0]["cache"]["reason"], "fallback");
    assert!(fallback["data"][0].get("forecasts").is_none());
    assert_ne!(
        fallback["errors"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0],
    );
}

#[cfg(target_os = "linux")]
fn history_failure_command(
    temp: &TempDir,
    config_path: &std::path::Path,
    codex_home: &std::path::Path,
    command: &str,
    format: &str,
) -> Command {
    let mut process = caut_cmd();
    process
        .args([
            command,
            "--provider",
            "codex",
            "--source",
            "oauth",
            "--account",
            "work",
            "--format",
            format,
            "--no-color",
        ])
        .env("CAUT_CONFIG", config_path)
        .env("CODEX_HOME", codex_home)
        .env("CAUT_DATA_DIR", temp.path().join("history-fixture"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"));
    process
}

#[cfg(target_os = "linux")]
fn assert_live_history_failure(output: &std::process::Output, command: &str, format: &str) {
    assert_eq!(output.status.code(), Some(1));
    if format == "json" {
        let document: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(document["command"], command);
        assert_eq!(document["errors"].as_array().unwrap().len(), 1);
        assert!(
            document["errors"][0]
                .as_str()
                .unwrap()
                .starts_with("codex [work]: history unavailable; live observation was not saved:")
        );
        let live = &document["data"][0];
        assert_eq!(live["account"], "work");
        assert_eq!(live["usage"]["primary"]["usedPercent"], 80.0);
        assert!(live.get("cache").is_none());
        assert_eq!(live["forecasts"]["primaryForecast"]["method"], "windowPace");
        assert!(
            live["forecasts"]["historyError"]
                .as_str()
                .unwrap()
                .contains("not saved")
        );
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        jsonschema::validator_for(&schema)
            .unwrap()
            .validate(&document)
            .unwrap();
    } else {
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(text.contains("work"));
        assert!(text.contains("history unavailable; live observation was not saved:"));
        assert!(text.contains("caut doctor"));
        assert!(!text.contains("provider(s) failed"));
    }
}

/// Unavailable history must be explicit without throwing away live provider
/// results, overwriting the damaged file, or breaking intentional offline reads.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_usage_reports_history_initialization_failure_and_recovers() {
    use wiremock::{
        Mock, ResponseTemplate,
        matchers::{header, method, path},
    };

    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let reset = seed_codex_forecast_accounts(&temp);
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("authorization", "Bearer selected-bearer-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(codex_forecast_fixture(reset)))
        .mount(&server)
        .await;
    let history_dir = temp.path().join("history-fixture");
    fs::create_dir_all(&history_dir).unwrap();
    let history_path = history_dir.join("usage-history.sqlite");
    let damaged = b"This is not a SQLite database; preserve it for diagnosis.";
    fs::write(&history_path, damaged).unwrap();
    for (command, format) in [
        ("usage", "json"),
        ("usage", "human"),
        ("usage", "md"),
        ("forecast", "json"),
        ("forecast", "md"),
    ] {
        let output = history_failure_command(&temp, &config_path, &codex_home, command, format)
            .output()
            .unwrap();
        assert_live_history_failure(&output, command, format);
    }
    assert_eq!(fs::read(&history_path).unwrap(), damaged);
    let offline = history_failure_command(&temp, &config_path, &codex_home, "usage", "json")
        .arg("--offline")
        .output()
        .unwrap();
    let offline = assert_successful_json(&offline);
    assert_eq!(offline["errors"], serde_json::json!([]));
    assert_eq!(offline["data"][0]["cache"]["reason"], "offline");
    assert!(offline["data"][0].get("forecasts").is_none());

    fs::rename(
        &history_path,
        history_dir.join("usage-history.invalid.sqlite"),
    )
    .unwrap();
    let recovered = history_failure_command(&temp, &config_path, &codex_home, "usage", "json")
        .output()
        .unwrap();
    let recovered = assert_successful_json(&recovered);
    assert_eq!(recovered["errors"], serde_json::json!([]));
    assert!(
        recovered["data"][0]["forecasts"]
            .get("historyError")
            .is_none()
    );
    assert_eq!(
        caut::storage::HistoryStore::open(&history_path)
            .unwrap()
            .count_rows("usage_snapshots")
            .unwrap(),
        1
    );
}

/// Setup a test environment with a temporary directory.
fn setup_env() -> (Command, TempDir) {
    let temp_dir = TempDir::new().expect("failed to create temp dir");
    let app_dir = temp_dir.path().join("caut");

    let mut cmd = caut_cmd();
    cmd.env("CAUT_DATA_DIR", &app_dir)
        .env("CAUT_CONFIG_DIR", &app_dir)
        .env("CAUT_CACHE_DIR", &app_dir);

    (cmd, temp_dir)
}

/// Get the path to the test artifacts directory.
fn artifacts_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-logs/artifacts");
    fs::create_dir_all(&dir).expect("Failed to create artifacts directory");
    dir
}

/// Save command output to an artifact file.
fn save_artifact(name: &str, content: &[u8]) {
    let path = artifacts_dir().join(name);
    fs::write(&path, content).expect("Failed to write artifact");
}

// =============================================================================
// Basic Invocation Tests
// =============================================================================

#[test]
fn usage_basic_invocation() {
    let log = TestLogger::new("usage_basic_invocation");
    log.phase("execute");

    let output = caut_cmd().arg("usage").output().expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_basic_stdout.txt", &output.stdout);
    save_artifact("e2e_usage_basic_stderr.txt", &output.stderr);

    // Note: exit code may be non-zero if no providers configured
    // We just verify the command runs without panic
    log.info(&format!("Exit status: {:?}", output.status));
    log.finish_ok();
}

#[test]
fn usage_help_displays_options() {
    let log = TestLogger::new("usage_help_displays_options");
    log.phase("execute");

    caut_cmd()
        .arg("usage")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage:"))
        .stdout(predicate::str::contains("--provider"))
        .stdout(predicate::str::contains("--format"))
        .stdout(predicate::str::contains("--json"))
        .stdout(predicate::str::contains("--no-color"));

    log.finish_ok();
}

#[test]
fn usage_version_works() {
    let log = TestLogger::new("usage_version_works");
    log.phase("execute");

    caut_cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"caut \d+\.\d+\.\d+").unwrap());

    log.finish_ok();
}

// =============================================================================
// Output Format Tests
// =============================================================================

#[test]
fn usage_json_output_is_valid() {
    let log = TestLogger::new("usage_json_output_is_valid");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_json_output.json", &output.stdout);

    // Parse as JSON
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value =
        serde_json::from_str(&stdout_str).expect("Output should be valid JSON");

    // Verify schema structure
    assert!(
        json.get("schemaVersion").is_some(),
        "Missing schemaVersion field"
    );
    assert_eq!(
        json.get("command").and_then(|v| v.as_str()),
        Some("usage"),
        "Command should be 'usage'"
    );
    assert!(
        json.get("generatedAt").is_some(),
        "Missing generatedAt timestamp"
    );
    assert!(json.get("data").is_some(), "Missing data field");
    assert!(json.get("errors").is_some(), "Missing errors field");

    log.finish_ok();
}

#[test]
fn usage_json_format_flag_works() {
    let log = TestLogger::new("usage_json_format_flag_works");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--format")
        .arg("json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Should be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(
        result.is_ok(),
        "Output should be valid JSON with --format json"
    );

    log.finish_ok();
}

#[test]
fn usage_markdown_output() {
    let log = TestLogger::new("usage_markdown_output");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--format")
        .arg("md")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_md_output.md", &output.stdout);

    // Markdown output may contain headers, bold, or bullet points
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    log.debug(&format!("Markdown output length: {}", stdout_str.len()));

    log.finish_ok();
}

#[test]
fn usage_pretty_json_is_formatted() {
    let log = TestLogger::new("usage_pretty_json_is_formatted");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .arg("--pretty")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_pretty_json.json", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Pretty JSON should have newlines
    let line_count = stdout_str.lines().count();
    assert!(
        line_count > 1,
        "Pretty JSON should have multiple lines, got {line_count}"
    );

    // Should still be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(result.is_ok(), "Pretty JSON should still be valid JSON");

    log.finish_ok();
}

// =============================================================================
// Flag Tests
// =============================================================================

#[test]
fn usage_no_color_removes_ansi_codes() {
    let log = TestLogger::new("usage_no_color_removes_ansi_codes");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--no-color")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_nocolor_stdout.txt", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Check for ANSI escape sequences (ESC[)
    assert!(
        !stdout_str.contains('\x1b'),
        "Output should not contain ANSI escape codes with --no-color"
    );

    log.finish_ok();
}

#[test]
fn usage_verbose_mode_runs() {
    let log = TestLogger::new("usage_verbose_mode_runs");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--verbose")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_verbose_stdout.txt", &output.stdout);
    save_artifact("e2e_usage_verbose_stderr.txt", &output.stderr);

    // Verbose mode should run without crashing
    // Debug output may go to stderr
    log.debug(&format!(
        "stdout: {} bytes, stderr: {} bytes",
        output.stdout.len(),
        output.stderr.len()
    ));

    log.finish_ok();
}

#[test]
fn usage_status_flag_runs() {
    let log = TestLogger::new("usage_status_flag_runs");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--status")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_status_stdout.txt", &output.stdout);

    // Should run without crashing
    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

// =============================================================================
// Provider Tests
// =============================================================================

/// An isolated Claude executable that records every invocation and rejects
/// inherited stdin. No real CLI, credentials, or provider endpoints are used.
#[cfg(target_os = "linux")]
fn claude_probe_command(script: &str) -> (Command, TempDir) {
    use std::os::unix::fs::PermissionsExt;

    let (mut command, temp) = setup_env();
    let bin = temp.path().join("bin");
    let config = temp.path().join("claude");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"local@example.com","organizationName":"Local Org"}}"#,
    )
    .unwrap();
    let caut_config = temp.path().join("caut.toml");
    fs::write(&caut_config, "").unwrap();
    let executable = bin.join("claude");
    let prelude = r#"#!/bin/sh
printf '%s\n' "$*" >> "${0%/*}/calls"
if IFS= read -r unexpected_input; then
    printf '%s\n' 'inherited input' > "${0%/*}/stdin-consumed"
    exit 97
fi
"#;
    fs::write(&executable, format!("{prelude}{script}")).unwrap();
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755)).unwrap();
    command
        .args(["usage", "--provider", "claude", "--source", "cli", "--json"])
        .env("PATH", bin)
        .env("CLAUDE_CONFIG_DIR", config)
        .env("CAUT_CONFIG", caut_config)
        .env_remove("CLAUDE_SESSION_KEY")
        .env_remove("CLAUDE_COOKIE")
        .write_stdin("unrelated upstream request\n");
    (command, temp)
}

#[cfg(target_os = "linux")]
#[test]
fn claude_cli_probe_uses_only_advertised_read_only_commands_and_no_stdin() {
    let (mut command, temp) = claude_probe_command(
        r#"case "$*" in
    '--help') printf 'Commands:\n  auth [command]  Authentication\n' ;;
    'auth --help') printf 'Commands:\n  status [options]  Authentication status\n' ;;
    'auth status') printf '%s\n' '{"loggedIn":true,"authMethod":"claude.ai","email":"cli@example.com","orgName":"CLI Org"}' ;;
    *) exit 98 ;;
esac
"#,
    );
    let output = command.output().unwrap();
    let response = assert_successful_json(&output);
    let usage = &response["data"][0]["usage"];
    assert_eq!(usage["identity"]["accountEmail"], "cli@example.com");
    assert_eq!(usage["identity"]["accountOrganization"], "CLI Org");
    assert_eq!(usage["identity"]["loginMethod"], "cli");
    assert!(usage.get("primary").is_none());
    assert!(usage.get("secondary").is_none());
    assert!(usage.get("tertiary").is_none());
    assert_eq!(
        fs::read_to_string(temp.path().join("bin/calls")).unwrap(),
        "--help\nauth --help\nauth status\n"
    );
    assert!(!temp.path().join("bin/stdin-consumed").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn claude_cli_probe_does_not_turn_unsupported_subcommands_into_prompts() {
    for (script, expected_calls) in [
        (
            r#"case "$*" in
    '--help') printf 'Commands:\n  update  Update Claude\nExamples:\n  auth status\n' ;;
    *) exit 98 ;;
esac
"#,
            "--help\n",
        ),
        (
            r#"case "$*" in
    '--help') printf 'Commands:\n  auth [command]  Authentication\n' ;;
    'auth --help') printf 'Commands:\n  login  Log in\n  logout  Log out\n' ;;
    *) exit 98 ;;
esac
"#,
            "--help\nauth --help\n",
        ),
    ] {
        let (mut command, temp) = claude_probe_command(script);
        let response = assert_successful_json(&command.output().unwrap());
        let usage = &response["data"][0]["usage"];
        assert_eq!(usage["identity"]["accountEmail"], "local@example.com");
        assert_eq!(usage["identity"]["loginMethod"], "cli-local");
        assert!(usage.get("primary").is_none());
        assert_eq!(
            fs::read_to_string(temp.path().join("bin/calls")).unwrap(),
            expected_calls
        );
        assert!(!temp.path().join("bin/stdin-consumed").exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn claude_cli_probe_does_not_hide_logout_or_invalid_status_with_local_identity() {
    for response in [
        "printf '%s\\n' '{\"loggedIn\":false,\"authMethod\":\"none\"}'; exit 1",
        "printf '%s\\n' '{\"email\":\"secret-marker\"}'",
        "printf '%s\\n' 'secret-marker is not JSON'",
    ] {
        let script = format!(
            r#"case "$*" in
    '--help') printf 'Commands:\n  auth [command]  Authentication\n' ;;
    'auth --help') printf 'Commands:\n  status [options]  Authentication status\n' ;;
    'auth status') {response} ;;
    *) exit 98 ;;
esac
"#
        );
        let (mut command, temp) = claude_probe_command(&script);
        let output = command.output().unwrap();
        assert!(!output.status.success());
        let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(result["data"][0].get("usage").is_none());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stdout.contains("local@example.com"));
        assert!(!stdout.contains("secret-marker"));
        assert!(!stderr.contains("secret-marker"));
        assert_eq!(
            fs::read_to_string(temp.path().join("bin/calls")).unwrap(),
            "--help\nauth --help\nauth status\n"
        );
    }
}

#[test]
fn usage_provider_filter_claude() {
    let log = TestLogger::new("usage_provider_filter_claude");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--provider=claude")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_claude_stdout.txt", &output.stdout);

    // Should run (may fail if claude not configured, which is OK)
    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn usage_provider_filter_codex() {
    let log = TestLogger::new("usage_provider_filter_codex");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--provider=codex")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_codex_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn usage_provider_all() {
    let log = TestLogger::new("usage_provider_all");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--provider=all")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_all_providers_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn usage_provider_both() {
    let log = TestLogger::new("usage_provider_both");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--provider=both")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_both_providers_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn usage_invalid_provider_handled() {
    let log = TestLogger::new("usage_invalid_provider_handled");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--provider=nonexistent_provider_xyz")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_invalid_provider_stdout.txt", &output.stdout);
    save_artifact("e2e_usage_invalid_provider_stderr.txt", &output.stderr);

    // Should handle gracefully (may have non-zero exit, but no panic)
    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

// =============================================================================
// Error Handling Tests
// =============================================================================

#[test]
fn usage_json_has_errors_array() {
    let log = TestLogger::new("usage_json_has_errors_array");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        // Errors should be an array (possibly empty)
        let errors = json.get("errors");
        assert!(errors.is_some(), "JSON output should have 'errors' field");
        assert!(errors.unwrap().is_array(), "'errors' should be an array");
    }

    log.finish_ok();
}

#[test]
fn usage_json_data_is_array() {
    let log = TestLogger::new("usage_json_data_is_array");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        // Data should be an array
        let data = json.get("data");
        assert!(data.is_some(), "JSON output should have 'data' field");
        assert!(data.unwrap().is_array(), "'data' should be an array");
    }

    log.finish_ok();
}

// =============================================================================
// Timeout Tests
// =============================================================================

#[test]
fn usage_timeout_parameter() {
    let log = TestLogger::new("usage_timeout_parameter");
    log.phase("execute");

    // Very short timeout - may timeout or succeed quickly
    let output = caut_cmd()
        .arg("usage")
        .arg("--web-timeout=1")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_usage_timeout_stdout.txt", &output.stdout);
    save_artifact("e2e_usage_timeout_stderr.txt", &output.stderr);

    // Should not panic regardless of outcome
    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

// =============================================================================
// Combined Flag Tests
// =============================================================================

#[test]
fn usage_json_no_color_combined() {
    let log = TestLogger::new("usage_json_no_color_combined");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .arg("--no-color")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Should be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(result.is_ok(), "Combined flags should produce valid JSON");

    // No ANSI codes
    assert!(!stdout_str.contains('\x1b'), "No ANSI codes in JSON output");

    log.finish_ok();
}

#[test]
fn usage_verbose_json_combined() {
    let log = TestLogger::new("usage_verbose_json_combined");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .arg("--verbose")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // stdout should still be valid JSON even with verbose
    // (verbose output should go to stderr)
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(
        result.is_ok(),
        "JSON output should be valid even with --verbose"
    );

    log.finish_ok();
}

// =============================================================================
// Schema Verification Tests
// =============================================================================

#[test]
fn usage_json_schema_version_correct() {
    let log = TestLogger::new("usage_json_schema_version_correct");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        let schema_version = json
            .get("schemaVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        assert_eq!(
            schema_version, "caut.v1",
            "Schema version should be 'caut.v1'"
        );
    }

    log.finish_ok();
}

#[test]
fn usage_json_meta_present() {
    let log = TestLogger::new("usage_json_meta_present");
    log.phase("execute");

    let output = caut_cmd()
        .arg("usage")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        // Meta object should exist
        let meta = json.get("meta");
        assert!(meta.is_some(), "JSON should have 'meta' object");

        if let Some(meta) = meta {
            // Meta should have format and runtime
            assert!(meta.get("format").is_some(), "meta should have 'format'");
            assert!(meta.get("runtime").is_some(), "meta should have 'runtime'");
        }
    }

    log.finish_ok();
}

#[test]
fn usage_creates_history_db() {
    let log = TestLogger::new("usage_creates_history_db");
    log.phase("setup");
    let (mut cmd, temp_dir) = setup_env();

    log.phase("execute");
    // Run usage (it might fail to fetch, but should init DB)
    let _ = cmd.arg("usage").output();

    log.phase("verify");
    let db_path = temp_dir.path().join("caut/usage-history.sqlite");
    assert!(db_path.exists(), "History database should be created");

    // Verify it's a valid SQLite DB (has tables)
    let conn = rusqlite::Connection::open(&db_path).expect("open db");
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='usage_snapshots'",
            [],
            |row| row.get(0),
        )
        .expect("query tables");
    assert_eq!(count, 1, "usage_snapshots table should exist");

    log.finish_ok();
}

// =============================================================================
// Config Integration Tests
// =============================================================================

#[test]
fn doctor_config_detects_config_directory_override() {
    let log = TestLogger::new("doctor_config_detects_config_directory_override");
    log.phase("setup");

    let temp_dir = TempDir::new().expect("failed to create temp dir");
    let config_dir = temp_dir.path().join("caut");
    fs::create_dir_all(&config_dir).expect("create config dir");
    let config_path = config_dir.join("config.toml");
    fs::write(&config_path, "[general]\ntimeout_seconds = 45\n").expect("write config");

    log.phase("execute");
    let output = caut_cmd()
        .arg("doctor")
        .arg("--json")
        .env("CAUT_CONFIG_DIR", &config_dir)
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_doctor_config_override_stdout.json", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout_str).expect("doctor json output");
    let config_status = &json["configStatus"];
    let status = config_status["status"]["status"].as_str().unwrap_or("");
    assert_eq!(status, "pass");

    let details = config_status["status"]["details"].as_str().unwrap_or("");
    assert!(
        details.contains(config_path.to_string_lossy().as_ref()),
        "config details should include config path"
    );

    log.finish_ok();
}

#[test]
fn doctor_config_invalid_toml_reports_failure() {
    let log = TestLogger::new("doctor_config_invalid_toml_reports_failure");
    log.phase("setup");

    let temp_dir = TempDir::new().expect("failed to create temp dir");
    let config_dir = temp_dir.path().join("caut");
    fs::create_dir_all(&config_dir).expect("create config dir");
    let config_path = config_dir.join("config.toml");
    fs::write(&config_path, "this is not valid toml {{{{").expect("write config");

    log.phase("execute");
    let output = caut_cmd()
        .arg("doctor")
        .arg("--json")
        .env("CAUT_CONFIG_DIR", &config_dir)
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_doctor_config_invalid_stdout.json", &output.stdout);
    save_artifact("e2e_doctor_config_invalid_stderr.txt", &output.stderr);

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout_str).expect("doctor json output");
    let config_status = &json["configStatus"];
    let status = config_status["status"]["status"].as_str().unwrap_or("");
    assert_eq!(status, "fail");

    let reason = config_status["status"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.to_lowercase().contains("invalid config file")
            || reason.to_lowercase().contains("failed to load"),
        "config failure should mention invalid config"
    );

    log.finish_ok();
}

#[test]
fn resolved_config_env_overrides_config_file() {
    let dir = TempDir::new().expect("temp dir");
    let config_path = dir.path().join("config.toml");
    fs::write(
        &config_path,
        r#"
[general]
timeout_seconds = 60

[output]
format = "md"
color = true
pretty = false

[providers]
default_providers = ["codex"]
"#,
    )
    .expect("write config");

    let _env = EnvGuard::set(&[
        (ENV_CONFIG, Some(config_path.to_str().expect("config path"))),
        (ENV_PROVIDERS, Some("claude")),
        (ENV_FORMAT, Some("json")),
        (ENV_TIMEOUT, Some("42")),
        (ENV_NO_COLOR, None),
        (ENV_VERBOSE, None),
        (ENV_PRETTY, None),
    ]);

    let cli = make_test_cli();
    let usage_args = make_test_usage_args();
    let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).expect("resolve config");

    assert_eq!(resolved.format, OutputFormat::Json);
    assert_eq!(resolved.timeout.as_secs(), 42);
    assert_eq!(resolved.providers, vec![Provider::Claude]);
    assert_eq!(resolved.sources.format, ConfigSource::Env);
    assert_eq!(resolved.sources.timeout, ConfigSource::Env);
    assert_eq!(resolved.sources.providers, ConfigSource::Env);
}

#[test]
fn resolved_config_cli_overrides_config_file() {
    let dir = TempDir::new().expect("temp dir");
    let config_path = dir.path().join("config.toml");
    fs::write(
        &config_path,
        r#"
[general]
timeout_seconds = 120

[output]
format = "md"
color = true
pretty = false

[providers]
default_providers = ["claude"]
"#,
    )
    .expect("write config");

    let _env = EnvGuard::set(&[
        (ENV_CONFIG, Some(config_path.to_str().expect("config path"))),
        (ENV_PROVIDERS, None),
        (ENV_FORMAT, None),
        (ENV_TIMEOUT, None),
        (ENV_NO_COLOR, None),
        (ENV_VERBOSE, None),
        (ENV_PRETTY, None),
    ]);

    let mut cli = make_test_cli();
    cli.json = true;
    let mut usage_args = make_test_usage_args();
    usage_args.provider = Some("codex".to_string());
    usage_args.web_timeout = Some(5);

    let resolved = ResolvedConfig::resolve(&cli, Some(&usage_args)).expect("resolve config");

    assert_eq!(resolved.format, OutputFormat::Json);
    assert_eq!(resolved.timeout.as_secs(), 5);
    assert_eq!(resolved.providers, vec![Provider::Codex]);
    assert_eq!(resolved.sources.format, ConfigSource::Cli);
    assert_eq!(resolved.sources.timeout, ConfigSource::Cli);
    assert_eq!(resolved.sources.providers, ConfigSource::Cli);
}

#[test]
fn config_load_parses_provider_settings() {
    let dir = TempDir::new().expect("temp dir");
    let config_path = dir.path().join("config.toml");
    fs::write(
        &config_path,
        r#"
[providers]
default_providers = ["claude", "codex"]

[providers.claude]
enabled = false
api_base = "https://claude.example.test"

[providers.codex]
enabled = true
api_base = "https://codex.example.test"
"#,
    )
    .expect("write config");

    let config = Config::load_from(&config_path).expect("load config");
    assert_eq!(config.providers.default_providers, vec!["claude", "codex"]);

    let claude_settings = config.providers.get_settings("claude");
    assert!(!claude_settings.enabled);
    assert_eq!(
        claude_settings.api_base.as_deref(),
        Some("https://claude.example.test")
    );

    let codex_settings = config.providers.get_settings("codex");
    assert!(codex_settings.enabled);
    assert_eq!(
        codex_settings.api_base.as_deref(),
        Some("https://codex.example.test")
    );
}

#[test]
fn mcp_stdio_handles_a_complete_session_without_polluting_stdout() {
    let (mut command, _dir) = setup_env();
    let input = [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"caut_forecast","arguments":{"provider":42}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"caut_recommend_account","arguments":{"provider":"zai","min_remaining_percent":101}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"caut://providers"}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#,
        "{not json",
    ]
    .join("\n")
        + "\n";

    // No request needs provider credentials or remote access.
    let output = command
        .args(["mcp", "--log-level", "info"])
        .timeout(std::time::Duration::from_secs(10))
        .write_stdin(input)
        .assert()
        .success()
        .get_output()
        .clone();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut messages: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).expect("stdout must contain only JSON-RPC"))
        .collect();
    assert_eq!(messages.len(), 7, "notifications must not receive replies");
    // Independent tools can finish in either order. Correlate by JSON-RPC ID.
    messages.sort_by_key(|message| message["id"].as_u64().unwrap_or(u64::MAX));
    for (index, message) in messages.iter().take(6).enumerate() {
        assert_eq!(message["jsonrpc"], "2.0");
        assert_eq!(message["id"].as_u64(), Some(index as u64 + 1));
    }
    assert_eq!(messages[0]["result"]["protocolVersion"], "2024-11-05");
    let tools = messages[1]["result"]["tools"].as_array().unwrap();
    let forecast = tools
        .iter()
        .find(|tool| tool["name"] == "caut_forecast")
        .unwrap();
    assert_eq!(
        forecast["inputSchema"]["properties"]["account"]["type"],
        "string"
    );
    assert_eq!(messages[2]["result"]["isError"], true);
    assert_eq!(messages[3]["result"]["isError"], true);
    let providers: serde_json::Value = serde_json::from_str(
        messages[4]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(providers.as_array().unwrap().len(), Provider::ALL.len());
    assert_eq!(messages[5]["result"], serde_json::json!({}));
    assert_eq!(messages[6]["error"]["code"], -32700);
    assert!(messages[6]["id"].is_null());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mcp_can_ping_and_cancel_while_a_provider_request_is_in_flight() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::{Duration, timeout};
    use wiremock::{Mock, ResponseTemplate, matchers::method};

    let (temp, server, codex_home, config_path) = setup_offline_usage().await;
    let received = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = std::sync::Arc::clone(&received);
    Mock::given(method("GET"))
        .respond_with(move |_request: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(60))
        })
        .mount(&server)
        .await;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_caut"))
        .arg("mcp")
        .env("CAUT_CONFIG", config_path)
        .env("CODEX_HOME", codex_home)
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_CACHE_HOME", temp.path().join("cache"))
        .env("XDG_DATA_HOME", temp.path().join("data"))
        .env_remove("CAUT_TIMEOUT")
        .env_remove("CODEX_COOKIE")
        .env_remove("CHATGPT_COOKIE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let slow = serde_json::json!({
        "jsonrpc": "2.0", "id": "slow", "method": "tools/call",
        "params": {"name": "caut_usage_status", "arguments": {"provider": "codex", "source": "oauth"}}
    });
    let ping = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
    let batch = serde_json::json!([slow, ping]);
    timeout(Duration::from_secs(10), async {
        input
            .write_all(format!("{batch}\n").as_bytes())
            .await
            .unwrap();
        received.notified().await;
        input
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let response = output.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response).unwrap()["id"],
            2
        );
        let cancel = serde_json::json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "slow"}
        });
        input
            .write_all(format!("{cancel}\n").as_bytes())
            .await
            .unwrap();
        drop(input);
        let response = output.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
            serde_json::json!([{"jsonrpc": "2.0", "id": 1, "result": {}}])
        );
        assert!(output.next_line().await.unwrap().is_none());
        assert!(child.wait().await.unwrap().success());
    })
    .await
    .expect("MCP control messages must not wait for the stalled provider");
}

#[test]
fn antigravity_statusline_reaches_local_usage_without_a_provider_process() {
    let temp = tempfile::tempdir().unwrap();
    let command = || {
        let mut cmd = caut_cmd();
        cmd.env("CAUT_CACHE_DIR", temp.path().join("cache"))
            .env("CAUT_DATA_DIR", temp.path().join("data"))
            .env("CAUT_CONFIG_DIR", temp.path().join("config"));
        cmd
    };
    let frame = serde_json::json!({
        "product": "antigravity",
        "email": "local@example.test",
        "quota": {"gemini-weekly": {"remaining_fraction": 0.25, "reset_in_seconds": 120}}
    });
    command()
        .arg("antigravity-statusline")
        .write_stdin(frame.to_string())
        .assert()
        .success()
        .stdout("");
    let output = command()
        .args([
            "usage",
            "--provider",
            "antigravity",
            "--source",
            "local",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let data = &report["data"][0];
    assert_eq!(data["source"], "local");
    assert_eq!(
        data["usage"]["identity"]["accountEmail"],
        "local@example.test"
    );
    assert_eq!(data["usage"]["scoped"][0]["label"], "gemini-weekly");
    assert_eq!(data["usage"]["scoped"][0]["window"]["usedPercent"], 75.0);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_rotation_previews_applies_and_excludes_cached_candidates() {
    use caut::storage::{TokenAccount, TokenAccountStore};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, ResponseTemplate};

    let (temp, server, codex_home, config) = setup_offline_usage().await;
    let accounts = temp.path().join("token-accounts.json");
    TokenAccountStore::update(&accounts, |store| {
        store.add(Provider::Codex, TokenAccount::new("work", "work-key"))?;
        store.add(Provider::Codex, TokenAccount::new("team", "team-key"))?;
        store.add(Provider::Codex, TokenAccount::new("blocked", "blocked-key"))
    })
    .unwrap();
    for (token, used, allowed) in [
        ("work-key", 96, true),
        ("team-key", 15, true),
        ("blocked-key", 0, false),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/codex/usage"))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "rate_limit": {"allowed": allowed, "primary_window": {"used_percent": used, "limit_window_seconds": 18000}}
            })))
            .mount(&server)
            .await;
    }
    let configured_command = || {
        let mut command = caut_cmd();
        command
            .env("CAUT_CONFIG", &config)
            .env("CAUT_CONFIG_DIR", temp.path())
            .env("CAUT_DATA_DIR", temp.path().join("data"))
            .env("CAUT_CACHE_DIR", temp.path().join("cache"))
            .env("CODEX_HOME", &codex_home);
        command
    };
    let run = |apply: bool| {
        let mut command = configured_command();
        command.args(["token-accounts", "rotate", "--provider", "codex", "--json"]);
        if apply {
            command.arg("--apply");
        }
        command.output().unwrap()
    };
    let active = || {
        TokenAccountStore::load(&accounts)
            .unwrap()
            .get_active(Provider::Codex)
            .unwrap()
            .label
            .clone()
    };
    let prompt_path = temp.path().join("cache/prompt-cache.json");
    fs::create_dir_all(prompt_path.parent().unwrap()).unwrap();
    let original_prompt = serde_json::to_vec(&serde_json::json!({
        "cached_at": chrono::Utc::now(),
        "providers": [
            {"provider":"codex","primary_pct":44.0},
            {"provider":"claude","primary_pct":71.0}
        ]
    }))
    .unwrap();
    fs::write(&prompt_path, &original_prompt).unwrap();
    let preview = assert_successful_json(&run(false));
    assert_eq!(fs::read(&prompt_path).unwrap(), original_prompt);
    assert_eq!(preview["selectedAccount"], "team");
    assert_eq!(preview["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(preview["applied"], false);
    assert_eq!(active(), "work");
    let applied = assert_successful_json(&run(true));
    assert_eq!(applied["applied"], true);
    assert_eq!(active(), "team");
    let applied_prompt = fs::read(&prompt_path).unwrap();
    let prompt: serde_json::Value = serde_json::from_slice(&applied_prompt).unwrap();
    let entries = prompt["providers"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["provider"], "codex");
    assert_eq!(entries[0]["primary_pct"], 15.0);
    assert_eq!(entries[1]["provider"], "claude");
    assert_eq!(entries[1]["primary_pct"], 71.0);
    assert_eq!(assert_successful_json(&run(true))["applied"], false);
    assert_eq!(fs::read(&prompt_path).unwrap(), applied_prompt);

    assert_explicit_query_preserves_active_prompt(configured_command);
    let applied_prompt = fs::read(&prompt_path).unwrap();

    server.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let unavailable = run(true);
    assert!(!unavailable.status.success());
    let report: serde_json::Value = serde_json::from_slice(&unavailable.stdout).unwrap();
    assert!(report["selectedAccount"].is_null());
    assert_eq!(report["candidates"], serde_json::json!([]));
    assert_eq!(active(), "team");
    assert_eq!(fs::read(&prompt_path).unwrap(), applied_prompt);
}

#[cfg(target_os = "linux")]
fn assert_explicit_query_preserves_active_prompt(command: impl Fn() -> Command) {
    let prompt = || {
        let output = command()
            .args(["prompt", "--prompt-format", "minimal", "--no-color"])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(prompt(), "15%");
    let explicit = command()
        .args([
            "usage",
            "--provider",
            "codex",
            "--account",
            "blocked",
            "--source",
            "oauth",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        assert_successful_json(&explicit)["data"][0]["usage"]["ordinaryUsageAllowed"],
        false
    );
    assert_eq!(prompt(), "15%");
    for (account, expected) in [("blocked", "blocked"), ("team", "15%")] {
        command()
            .args([
                "token-accounts",
                "use",
                "--provider",
                "codex",
                "--label",
                account,
            ])
            .assert()
            .success();
        assert_eq!(prompt(), expected);
    }
}
