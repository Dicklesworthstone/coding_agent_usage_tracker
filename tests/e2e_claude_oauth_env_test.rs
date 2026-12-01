//! Headless Claude credentials must follow one account through every consumer.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ENV_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const TOKEN_A: &str = "sk-ant-oat01-environment-account-a";
const TOKEN_B: &str = "sk-ant-oat01-environment-account-b";

fn command(home: &Path, token: Option<&str>) -> Command {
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
    if let Some(token) = token {
        command.env(ENV_TOKEN, token);
    }
    command
}

fn setup(api_base: &str) -> TempDir {
    let temp = tempfile::tempdir().unwrap();
    for directory in ["claude", "config", "bin"] {
        std::fs::create_dir_all(temp.path().join(directory)).unwrap();
    }
    std::fs::write(
        temp.path().join("monitor.toml"),
        format!("[providers.claude]\napi_base = '{api_base}'\n"),
    )
    .unwrap();
    local_credentials(temp.path(), "sk-ant-oat01-local-account", 0);
    temp
}

fn local_credentials(home: &Path, token: &str, expires_at: i64) {
    std::fs::write(
        home.join("claude/.credentials.json"),
        json!({"claudeAiOauth": {
            "accessToken": token,
            "refreshToken": "sk-ant-ort01-local-refresh-must-stay-unused",
            "expiresAt": expires_at
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join("claude/.claude.json"),
        json!({"oauthAccount": {
            "emailAddress": "unrelated-local@example.com",
            "organizationName": "Unrelated local organization"
        }})
        .to_string(),
    )
    .unwrap();
}

async fn quota(server: &MockServer, token: &str, used: u8) {
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", format!("Bearer {token}")))
        .and(header("anthropic-beta", "oauth-2025-04-20"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "five_hour": {
                "utilization": used,
                "resets_at": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!("expected JSON: {}", String::from_utf8_lossy(&output.stderr));
    })
}

fn successful(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    document(output)
}

fn usage(home: &Path, token: Option<&str>, offline: bool) -> Output {
    let mut command = command(home, token);
    command.args(["usage", "--provider", "claude", "--json"]);
    if offline {
        command.arg("--offline");
    }
    command.output().unwrap()
}

fn prompt(home: &Path, token: Option<&str>) -> String {
    let output = command(home, token)
        .args([
            "prompt",
            "--provider",
            "claude",
            "--prompt-format",
            "minimal",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_token_controls_live_usage_offline_cache_and_prompt_without_local_identity() {
    let server = MockServer::start().await;
    let temp = setup(&server.uri());
    let home = temp.path();
    quota(&server, TOKEN_A, 25).await;
    quota(&server, TOKEN_B, 75).await;

    let live = successful(&usage(home, Some(&format!(" Bearer {TOKEN_A} ")), false));
    let row = &live["data"][0];
    assert_eq!(row["source"], "oauth");
    assert_eq!(row["usage"]["primary"]["usedPercent"], 25.0);
    assert!(row["usage"]["identity"]["accountEmail"].is_null());
    assert!(row["usage"]["identity"]["accountOrganization"].is_null());
    assert!(row.get("authWarning").is_none());
    assert!(prompt(home, Some(TOKEN_A)).contains("25%"));

    // An unrelated local login cannot invalidate or relabel this environment
    // observation, even when its metadata says the local credential is expired.
    local_credentials(home, "sk-ant-oat01-different-local-account", 1);
    let cached = successful(&usage(home, Some(TOKEN_A), true));
    assert_eq!(cached["data"][0]["cache"]["reason"], "offline");
    assert_eq!(cached["data"][0]["usage"], row["usage"]);

    for token in [Some(TOKEN_B), None] {
        let miss = usage(home, token, true);
        assert!(!miss.status.success());
        assert_eq!(document(&miss)["data"], json!([]));
        assert!(prompt(home, token).is_empty());
    }

    let second = successful(&usage(home, Some(TOKEN_B), false));
    assert_eq!(second["data"][0]["usage"]["primary"]["usedPercent"], 75.0);
    assert!(second["data"][0].get("authWarning").is_none());
    assert!(prompt(home, Some(TOKEN_B)).contains("75%"));
    assert!(prompt(home, Some(TOKEN_A)).contains("25%"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);

    let prompt_cache = std::fs::read_to_string(home.join("cache/prompt-cache.json")).unwrap();
    for secret in [TOKEN_A, TOKEN_B, "unrelated-local@example.com"] {
        assert!(!prompt_cache.contains(secret));
        assert!(!live.to_string().contains(secret));
        assert!(!cached.to_string().contains(secret));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_active_and_explicit_accounts_override_environment_credentials() {
    let server = MockServer::start().await;
    let temp = setup(&server.uri());
    let home = temp.path();
    quota(&server, "sk-ant-oat01-active-saved", 40).await;
    quota(&server, "sk-ant-oat01-explicit-saved", 60).await;
    std::fs::write(
        home.join("config/token-accounts.json"),
        json!({"version": 1, "providers": {"claude": {
            "version": 1,
            "activeIndex": 0,
            "accounts": [
                {"id": "active", "label": "work", "token": "sk-ant-oat01-active-saved", "addedAt": "2026-01-01T00:00:00Z"},
                {"id": "explicit", "label": "team", "token": "sk-ant-oat01-explicit-saved", "addedAt": "2026-01-01T00:00:00Z"}
            ]
        }}})
        .to_string(),
    )
    .unwrap();

    let active = successful(&usage(home, Some(TOKEN_A), false));
    assert_eq!(active["data"][0]["account"], "work");
    assert_eq!(active["data"][0]["usage"]["primary"]["usedPercent"], 40.0);
    let explicit = successful(
        &command(home, Some(TOKEN_A))
            .args([
                "usage",
                "--provider",
                "claude",
                "--account",
                "team",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(explicit["data"][0]["account"], "team");
    assert_eq!(explicit["data"][0]["usage"]["primary"]["usedPercent"], 60.0);
    assert!(prompt(home, Some(TOKEN_A)).contains("40%"));
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_or_malformed_environment_token_never_falls_back_to_the_local_cli() {
    use std::os::unix::fs::PermissionsExt;

    let server = MockServer::start().await;
    let temp = setup(&server.uri());
    let home = temp.path();
    Mock::given(method("GET"))
        .and(path("/api/oauth/usage"))
        .and(header("Authorization", format!("Bearer {TOKEN_A}")))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": "expired"})))
        .expect(1)
        .mount(&server)
        .await;
    let executable = home.join("bin/claude");
    std::fs::write(
        &executable,
        "#!/bin/sh\nprintf '%s\\n' called > \"$HOME/cli-called\"\nexit 97\n",
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();

    for token in [TOKEN_A, "Bearer", "sk-ant-oat01-bad token"] {
        let output = usage(home, Some(token), false);
        assert!(!output.status.success());
        assert_eq!(document(&output)["data"], json!([]));
        assert!(!home.join("cli-called").exists());
        for secret in [
            TOKEN_A,
            "sk-ant-oat01-bad token",
            "unrelated-local@example.com",
        ] {
            assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        }
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[test]
fn doctor_uses_environment_health_and_ignores_shadowed_credentials() {
    let temp = setup("http://127.0.0.1:1");
    let home = temp.path();
    local_credentials(home, "sk-ant-oat01-expired-local-account", 1);
    let output = command(home, Some(TOKEN_A))
        .env("CLAUDE_SESSION_KEY", "sk-ant-sid01-other-account-cookie")
        .args(["doctor", "--provider", "claude", "--json"])
        .output()
        .unwrap();
    let report = successful(&output);
    let provider = &report["providers"][0];
    assert_eq!(provider["authenticated"]["status"]["status"], "pass");
    assert!(
        provider["authenticated"]["status"]["details"]
            .as_str()
            .unwrap()
            .contains(ENV_TOKEN)
    );
    assert_eq!(provider["credentialHealth"]["status"]["status"], "pass");
    assert!(
        provider["credentialHealth"]["status"]["details"]
            .as_str()
            .unwrap()
            .contains(ENV_TOKEN)
    );
    assert!(!report.to_string().contains("unrelated-local@example.com"));
    assert!(!report.to_string().contains(TOKEN_A));

    let invalid = command(home, Some("Bearer"))
        .args(["doctor", "--provider", "claude", "--json"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    let report = document(&invalid);
    let source = &report["providers"][0]["authenticated"]["status"];
    assert_eq!(source["status"], "fail");
    assert!(source["suggestion"].as_str().unwrap().contains(ENV_TOKEN));
}
