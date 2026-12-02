//! Native Claude rotations are observed without consuming refresh credentials.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const BEFORE: &str = "sk-ant-oat01-native-before";
const AFTER: &str = "sk-ant-oat01-native-after";
const LATER: &str = "sk-ant-oat01-native-later";
const SELECTED: &str = "sk-ant-oat01-selected-account";
const SECRET: &str = "native-refresh-token-must-never-be-used-or-rendered";

// This stub makes an identity-only fallback observable. It never starts a
// model, browser, real CLI, or external authentication request.
const CLI: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/cli-invocations"
case "$*" in
  '--help') printf 'Commands:\n  auth  Manage authentication\n' ;;
  'auth --help') printf 'Commands:\n  status  Show authentication status\n' ;;
  'auth status') printf '{"loggedIn":true,"email":"native@example.com","orgName":"Native"}\n' ;;
  *) exit 91 ;;
esac
"#;

fn credentials(token: &str, expiration: i64) -> Value {
    json!({"claudeAiOauth": {
        "accessToken": token,
        "expiresAt": expiration,
        "refreshToken": SECRET,
        "unchangedMetadata": {"subscriptionType": "max"}
    }})
}

fn write_credentials(home: &Path, token: &str) {
    fs::write(
        home.join("claude/.credentials.json"),
        credentials(token, 4_102_444_800_000).to_string(),
    )
    .unwrap();
}

fn write_identity(home: &Path, account: &str, organization: &str) {
    fs::write(
        home.join("claude/.claude.json"),
        json!({"oauthAccount": {
            "accountUuid": account,
            "organizationUuid": organization,
            "emailAddress": "native@example.com",
            "organizationName": "Native"
        }})
        .to_string(),
    )
    .unwrap();
}

struct Fixture {
    home: TempDir,
}

impl Fixture {
    fn new(api_base: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        for directory in ["claude", "config", "bin"] {
            fs::create_dir_all(home.path().join(directory)).unwrap();
        }
        fs::write(
            home.path().join("monitor.toml"),
            format!("[providers.claude]\napi_base = '{api_base}'\n"),
        )
        .unwrap();
        write_credentials(home.path(), BEFORE);
        write_identity(home.path(), "native-user", "native-org");
        let binary = home.path().join("bin/claude");
        fs::write(&binary, CLI).unwrap();
        fs::set_permissions(binary, fs::Permissions::from_mode(0o700)).unwrap();
        Self { home }
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", home)
            .env("PATH", home.join("bin"))
            .env("CAUT_CONFIG", home.join("monitor.toml"))
            .env("CAUT_CONFIG_DIR", home.join("config"))
            .env("CAUT_CACHE_DIR", home.join("cache"))
            .env("CAUT_DATA_DIR", home.join("data"))
            .env("CLAUDE_CONFIG_DIR", home.join("claude"));
        command
    }

    fn usage(&self) -> Command {
        let mut command = self.command();
        command.args(["usage", "--provider", "claude", "--json"]);
        command
    }

    fn history(&self) -> (i64, Option<f64>) {
        let path = self.home.path().join("data/usage-history.sqlite");
        if !path.exists() {
            return (0, None);
        }
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT COUNT(*), MAX(primary_used_pct) FROM usage_snapshots WHERE provider='claude'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn assert_no_cli_or_secrets(&self, output: &Output) {
        assert!(!self.home.path().join("cli-invocations").exists());
        let rendered = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in [SECRET, BEFORE, AFTER, LATER, SELECTED] {
            assert!(!rendered.contains(secret), "a credential reached output");
        }
    }

    fn assert_no_observation(&self, output: &Output) {
        assert!(!output.status.success());
        assert_eq!(document(output)["data"], json!([]));
        assert_eq!(self.history(), (0, None));
        self.assert_no_cli_or_secrets(output);
    }
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!("expected JSON: {}", String::from_utf8_lossy(&output.stderr));
    })
}

fn quota(used: usize) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "five_hour": {
            "utilization": used,
            "resets_at": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
        }
    }))
}

async fn replace_after_unauthorized(server: &MockServer, fixture: &Fixture) {
    let home = fixture.home.path().to_path_buf();
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", format!("Bearer {BEFORE}")))
        .respond_with(move |_: &wiremock::Request| {
            write_credentials(&home, AFTER);
            ResponseTemplate::new(401).set_body_string(SECRET)
        })
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_rotation_is_remeasured_before_history_and_offline_cache_are_written() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    replace_after_unauthorized(&server, &fixture).await;
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", format!("Bearer {AFTER}")))
        .and(header("anthropic-beta", "oauth-2025-04-20"))
        .respond_with(move |_: &wiremock::Request| quota(41 + calls.fetch_add(1, Ordering::SeqCst)))
        .expect(2)
        .mount(&server)
        .await;

    let output = fixture.usage().output().unwrap();
    assert!(output.status.success(), "{}", document(&output));
    let data = document(&output);
    assert_eq!(data["data"].as_array().unwrap().len(), 1);
    assert_eq!(data["data"][0]["source"], "oauth");
    assert_eq!(data["data"][0]["usage"]["primary"]["usedPercent"], 42.0);
    assert_eq!(fixture.history(), (1, Some(42.0)));
    let cached = fixture.usage().arg("--offline").output().unwrap();
    assert!(cached.status.success());
    assert_eq!(
        document(&cached)["data"][0]["usage"]["primary"]["usedPercent"],
        42.0
    );
    assert_eq!(fixture.history(), (1, Some(42.0)));
    let persisted: Value = serde_json::from_str(
        &fs::read_to_string(fixture.home.path().join("claude/.credentials.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(persisted, credentials(AFTER, 4_102_444_800_000));
    fixture.assert_no_cli_or_secrets(&output);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_oauth_cannot_turn_into_another_source_or_identity_only_success() {
    for status in [401, 403, 429, 503] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let home = fixture.home.path().to_path_buf();
        Mock::given(method("GET"))
            .and(path("/api/oauth/usage"))
            .and(header("Authorization", format!("Bearer {BEFORE}")))
            .respond_with(move |_: &wiremock::Request| {
                if status != 401 {
                    write_credentials(&home, AFTER);
                }
                ResponseTemplate::new(status)
                    .insert_header("Retry-After", "120")
                    .set_body_string(SECRET)
            })
            .expect(1)
            .mount(&server)
            .await;
        let output = fixture.usage().output().unwrap();
        fixture.assert_no_observation(&output);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_native_login_is_an_auth_failure_without_a_cli_probe() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    fs::write(
        fixture.home.path().join("claude/.credentials.json"),
        credentials(BEFORE, 1).to_string(),
    )
    .unwrap();
    let output = fixture.usage().output().unwrap();
    fixture.assert_no_observation(&output);
    assert!(document(&output)["errors"].to_string().contains("expired"));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_native_principal_or_file_source_cannot_be_retried() {
    for change in ["user", "organization", "credential-path", "identity-path"] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let home = fixture.home.path().to_path_buf();
        Mock::given(header("Authorization", format!("Bearer {BEFORE}")))
            .respond_with(move |_: &wiremock::Request| {
                write_credentials(&home, AFTER);
                match change {
                    "user" => write_identity(&home, "other-user", "native-org"),
                    "organization" => write_identity(&home, "native-user", "other-org"),
                    "credential-path" | "identity-path" => {
                        let name = if change == "credential-path" {
                            ".credentials.json"
                        } else {
                            ".claude.json"
                        };
                        let original = home.join("claude").join(name);
                        let moved = home.join("different-source.json");
                        fs::rename(&original, &moved).unwrap();
                        symlink(moved, original).unwrap();
                    }
                    _ => unreachable!(),
                }
                ResponseTemplate::new(401)
            })
            .expect(1)
            .mount(&server)
            .await;
        let output = fixture.usage().output().unwrap();
        fixture.assert_no_observation(&output);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_and_environment_tokens_never_retry_using_the_native_login() {
    for selected in [false, true] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri());
        let home = fixture.home.path().to_path_buf();
        Mock::given(header("Authorization", format!("Bearer {SELECTED}")))
            .respond_with(move |_: &wiremock::Request| {
                write_credentials(&home, AFTER);
                ResponseTemplate::new(401)
            })
            .expect(1)
            .mount(&server)
            .await;
        let mut command = fixture.usage();
        if selected {
            fs::write(
                fixture.home.path().join("config/token-accounts.json"),
                json!({"version":1,"providers":{"claude":{
                    "version":1,"activeIndex":0,"accounts":[{
                        "id":"saved","label":"work","token":SELECTED,
                        "addedAt":"2026-01-01T00:00:00Z"
                    }]
                }}})
                .to_string(),
            )
            .unwrap();
            command.args(["--account", "work"]);
        } else {
            command.env("CLAUDE_CODE_OAUTH_TOKEN", SELECTED);
        }
        let output = command.output().unwrap();
        fixture.assert_no_observation(&output);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_replacement_is_not_retried_again() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    replace_after_unauthorized(&server, &fixture).await;
    let home = fixture.home.path().to_path_buf();
    Mock::given(header("Authorization", format!("Bearer {AFTER}")))
        .respond_with(move |_: &wiremock::Request| {
            write_credentials(&home, LATER);
            ResponseTemplate::new(401)
        })
        .expect(1)
        .mount(&server)
        .await;
    let output = fixture.usage().output().unwrap();
    fixture.assert_no_observation(&output);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_generation_verification_cannot_start_another_native_reread() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    replace_after_unauthorized(&server, &fixture).await;
    let home = fixture.home.path().to_path_buf();
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(header("Authorization", format!("Bearer {AFTER}")))
        .respond_with(move |_: &wiremock::Request| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                quota(41)
            } else {
                write_credentials(&home, LATER);
                ResponseTemplate::new(401)
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let output = fixture.usage().output().unwrap();
    fixture.assert_no_observation(&output);
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_reread_shares_the_original_provider_timeout() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let home = fixture.home.path().to_path_buf();
    Mock::given(header("Authorization", format!("Bearer {BEFORE}")))
        .respond_with(move |_: &wiremock::Request| {
            write_credentials(&home, AFTER);
            ResponseTemplate::new(401).set_delay(Duration::from_millis(700))
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(header("Authorization", format!("Bearer {AFTER}")))
        .respond_with(quota(42).set_delay(Duration::from_millis(700)))
        .expect(1)
        .mount(&server)
        .await;
    let started = Instant::now();
    let output = fixture.usage().args(["--timeout", "1"]).output().unwrap();
    fixture.assert_no_observation(&output);
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_cli_selection_remains_available_for_identity_reads() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri());
    let output = fixture.usage().args(["--source", "cli"]).output().unwrap();
    assert!(output.status.success(), "{}", document(&output));
    assert_eq!(document(&output)["data"][0]["source"], "cli");
    assert!(document(&output)["data"][0]["usage"]["primary"].is_null());
    assert_eq!(
        fs::read_to_string(fixture.home.path().join("cli-invocations")).unwrap(),
        "--help\nauth --help\nauth status\n"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
