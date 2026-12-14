//! Native renewal must complete a fresh, isolated CLI observation.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "native-refresh-material-must-never-be-rendered";

// Only this isolated stub writes its own temporary login. No installed CLI,
// browser, real login, or external OAuth endpoint is accessed by these tests.
const CLI: &str = r#"#!/bin/sh
if [ "$REQUIRE_LINKED_HOME" = 1 ]; then
  [ "$CODEX_HOME" = "$EXPECTED_CODEX_HOME" ] || exit 89
  [ -z "$CODEX_ACCESS_TOKEN$CODEX_API_KEY$OPENAI_API_KEY$CODEX_EXEC_SERVER_URL" ] || exit 88
fi
printf '%s\n' started >> "$HOME/cli-starts"
printf '%s\n' "$@" >> "$HOME/cli-arguments"
printf '%s\n' "$PRIVATE_DIAGNOSTIC" >&2
refreshed=0
persist() {
  if [ "$SKIP_PERSIST" != 1 ]; then
    /bin/cp "$HOME/next-auth.json" "$CODEX_HOME/auth.json" || exit 90
  fi
  refreshed=1
}
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$HOME/rpc-requests.jsonl"
  case "$line" in
    *'"method":"initialized"'*) continue ;;
  esac
  id=${line#*'"id":'}
  id=${id%%,*}
  case "$line" in
    *'"method":"initialize"'*)
      if [ "$IMPLICIT_REFRESH" = 1 ]; then persist; fi
      printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"method":"getAuthStatus"'*)
      token=null
      case "$line" in
        *'"includeToken":true'*)
          if [ "$refreshed" = 1 ]; then token="\"$TOKEN_AFTER\""; else token="\"$TOKEN_BEFORE\""; fi ;;
      esac
      printf '{"id":%s,"result":{"authMethod":"%s","authToken":%s}}\n' "$id" "$AUTH_MODE" "$token" ;;
    *'"method":"account/read"'*)
      case "$line" in
        *'"refreshToken":true'*)
          if [ "$STALL_REFRESH" = 1 ]; then continue; fi
          if [ "$FAIL_REFRESH" = 1 ]; then
            printf '{"id":%s,"error":{"message":"%s"}}\n' "$id" "$PRIVATE_DIAGNOSTIC"
            continue
          fi
          persist ;;
      esac
      if [ "$refreshed" = 1 ]; then account=$ACCOUNT_AFTER; else account=$ACCOUNT_BEFORE; fi
      printf '{"id":%s,"result":%s}\n' "$id" "$account" ;;
    *) exit 91 ;;
  esac
done
"#;

fn jwt(claims: &Value) -> String {
    format!(
        "header.{}.signature",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

fn token(expiration: i64, generation: u8, user: &str) -> String {
    jwt(&json!({
        "exp": expiration,
        "generation": generation,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "native-workspace",
            "chatgpt_user_id": user
        }
    }))
}

fn credentials(access_token: &str, user: &str) -> Value {
    json!({
        "auth_mode": "chatgpt",
        "tokens": {
            "access_token": access_token,
            "id_token": jwt(&json!({
                "email": "native@example.com",
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "native-workspace",
                    "chatgpt_user_id": user,
                    "chatgpt_plan_type": "pro"
                }
            })),
            "refresh_token": SECRET,
            "account_id": "native-workspace",
            "login_owner_id": "same-native-login",
            "oauth_provenance": {"issuer": "https://auth.openai.com", "client_id": "fixture-only-not-used"}
        }
    })
}

fn account(user: &str) -> Value {
    json!({
        "account": {"type": "chatgpt", "email": "native@example.com", "planType": "pro"},
        "userId": user,
        "workspaceRouting": {"chatgptAccountId": "native-workspace"}
    })
}

struct Fixture {
    home: TempDir,
    before: String,
    after: String,
}

impl Fixture {
    fn new(api_base: &str, expired: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        for name in ["bin", "config", "codex"] {
            fs::create_dir_all(home.path().join(name)).unwrap();
        }
        fs::write(
            home.path().join("monitor.toml"),
            format!("[providers.codex]\napi_base = '{api_base}'\n"),
        )
        .unwrap();
        let before = token(if expired { 1 } else { 4_102_444_800 }, 1, "native-user");
        let after = token(4_102_444_800, 2, "native-user");
        fs::write(
            home.path().join("codex/auth.json"),
            credentials(&before, "native-user").to_string(),
        )
        .unwrap();
        fs::write(
            home.path().join("next-auth.json"),
            credentials(&after, "native-user").to_string(),
        )
        .unwrap();
        let executable = home.path().join("bin/codex");
        fs::write(&executable, CLI).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            home,
            before,
            after,
        }
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", home)
            .env("PATH", home.join("bin"))
            .env("CODEX_HOME", home.join("codex"))
            .env(
                "EXPECTED_CODEX_HOME",
                home.join("codex").canonicalize().unwrap(),
            )
            .env("CAUT_CONFIG", home.join("monitor.toml"))
            .env("CAUT_CONFIG_DIR", home.join("config"))
            .env("CAUT_CACHE_DIR", home.join("cache"))
            .env("CAUT_DATA_DIR", home.join("data"))
            .env("AUTH_MODE", "chatgpt")
            .env("TOKEN_BEFORE", &self.before)
            .env("TOKEN_AFTER", &self.after)
            .env("ACCOUNT_BEFORE", account("native-user").to_string())
            .env("ACCOUNT_AFTER", account("native-user").to_string())
            .env("PRIVATE_DIAGNOSTIC", SECRET);
        command
    }

    fn usage(&self) -> Command {
        let mut command = self.command();
        command.args([
            "usage",
            "--provider",
            "codex",
            "--source",
            "oauth",
            "--json",
        ]);
        command
    }

    fn link(&self) -> Vec<u8> {
        let output = self
            .command()
            .args([
                "token-accounts",
                "add",
                "--provider",
                "codex",
                "--label",
                "linked",
                "--native-home",
            ])
            .arg(self.home.path().join("codex"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::read(self.home.path().join("config/token-accounts.json")).unwrap()
    }

    fn requests(&self) -> Vec<Value> {
        fs::read_to_string(self.home.path().join("rpc-requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn renewals(&self) -> usize {
        self.requests()
            .iter()
            .filter(|request| request["params"]["refreshToken"] == true)
            .count()
    }

    fn history(&self) -> (i64, Option<f64>) {
        let database = self.home.path().join("data/usage-history.sqlite");
        if !database.exists() {
            return (0, None);
        }
        Connection::open(database)
            .unwrap()
            .query_row(
                "SELECT COUNT(*), MAX(primary_used_pct) FROM usage_snapshots WHERE provider = 'codex'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    fn assert_no_secrets(&self, output: &Output) {
        let rendered = format!(
            "{}{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            serde_json::to_string(&self.requests()).unwrap()
        );
        for secret in [SECRET, self.before.as_str(), self.after.as_str()] {
            assert!(!rendered.contains(secret));
        }
        for forbidden in ["account/login", "account/logout", "turn/start"] {
            assert!(!rendered.contains(forbidden));
        }
    }
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "expected JSON output: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    })
}

fn usage_body(percent: usize) -> Value {
    json!({"rate_limit": {"primary_window": {
        "used_percent": percent,
        "limit_window_seconds": 18000,
        "reset_at": 4_102_444_800_i64
    }}})
}

async fn recovered_quota(server: &MockServer, fixture: &Fixture) {
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/codex/usage"))
        .and(header("Authorization", format!("Bearer {}", fixture.after)))
        .and(header("ChatGPT-Account-Id", "native-workspace"))
        .respond_with(move |_: &wiremock::Request| {
            ResponseTemplate::new(200)
                .set_body_json(usage_body(41 + calls.fetch_add(1, Ordering::SeqCst)))
        })
        .expect(2)
        .mount(server)
        .await;
}

fn verify_persisted_recovery(fixture: &Fixture, output: &Output) {
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result = document(output);
    assert_eq!(result["data"].as_array().unwrap().len(), 1);
    assert_eq!(result["data"][0]["source"], "oauth");
    assert_eq!(result["data"][0]["usage"]["primary"]["usedPercent"], 42.0);
    assert_eq!(fixture.history(), (1, Some(42.0)));
    let offline = fixture.usage().arg("--offline").output().unwrap();
    assert!(offline.status.success());
    assert_eq!(
        document(&offline)["data"][0]["usage"]["primary"]["usedPercent"],
        42.0
    );
    // Offline reads do not create a second history observation.
    assert_eq!(fixture.history(), (1, Some(42.0)));
    fixture.assert_no_secrets(output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_native_login_rotates_once_and_commits_a_fresh_observation() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    recovered_quota(&server, &fixture).await;
    let output = fixture.usage().output().unwrap();
    verify_persisted_recovery(&fixture, &output);
    assert_eq!(fixture.renewals(), 1);
    let arguments = fs::read_to_string(fixture.home.path().join("cli-arguments")).unwrap();
    assert!(arguments.contains("cli_auth_credentials_store=\"file\""));
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|request| request["method"] == "initialize")
            .count(),
        1
    );
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_native_homes_recover_expiry_and_401_without_touching_ambient_auth() {
    for expired in [true, false] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), expired);
        let registry = fixture.link();
        let ambient_home = fixture.home.path().join("ambient");
        fs::create_dir(&ambient_home).unwrap();
        let ambient_auth = ambient_home.join("auth.json");
        let ambient =
            credentials(&token(4_102_444_800, 3, "another-user"), "another-user").to_string();
        fs::write(&ambient_auth, &ambient).unwrap();
        if !expired {
            Mock::given(header(
                "Authorization",
                format!("Bearer {}", fixture.before),
            ))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        }
        recovered_quota(&server, &fixture).await;
        let output = fixture
            .usage()
            .args(["--account", "linked"])
            .env("CODEX_HOME", &ambient_home)
            .env("CODEX_ACCESS_TOKEN", "unrelated-access-token")
            .env("CODEX_API_KEY", "unrelated-codex-key")
            .env("OPENAI_API_KEY", "unrelated-api-key")
            .env("CODEX_EXEC_SERVER_URL", "http://127.0.0.1:1")
            .env("REQUIRE_LINKED_HOME", "1")
            .output()
            .unwrap();
        verify_persisted_recovery(&fixture, &output);
        assert_eq!(document(&output)["data"][0]["account"], "linked");
        assert_eq!(fixture.renewals(), 1);
        assert_eq!(fs::read_to_string(&ambient_auth).unwrap(), ambient);
        assert_eq!(
            fs::read(fixture.home.path().join("config/token-accounts.json")).unwrap(),
            registry
        );
        let arguments = fs::read_to_string(fixture.home.path().join("cli-arguments")).unwrap();
        for pinned in [
            "--no-daemon",
            "forced_login_method=\"chatgpt\"",
            "model_provider=\"openai\"",
            "forced_chatgpt_workspace_id=\"native-workspace\"",
        ] {
            assert!(arguments.contains(pinned), "missing {pinned}");
        }
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_refresh_requires_permitted_refreshable_unchanged_native_sources() {
    for scenario in [
        "oauth-only",
        "external",
        "no-refresh",
        "new-user",
        "keyring",
    ] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), true);
        fixture.link();
        let path = fixture.home.path().join("codex/auth.json");
        let mut native_document = credentials(&fixture.before, "native-user");
        match scenario {
            "oauth-only" => fs::write(
                fixture.home.path().join("monitor.toml"),
                format!(
                    "[providers.codex]\napi_base = '{}'\nstrategies = ['oauth']\n",
                    server.uri()
                ),
            )
            .unwrap(),
            "external" => native_document["auth_mode"] = json!("chatgptAuthTokens"),
            "no-refresh" => native_document["tokens"]["refresh_token"] = Value::Null,
            "new-user" => native_document = credentials(&token(1, 1, "other-user"), "other-user"),
            "keyring" => fs::write(
                fixture.home.path().join("codex/config.toml"),
                "cli_auth_credentials_store = 'keyring'\n",
            )
            .unwrap(),
            _ => unreachable!(),
        }
        fs::write(&path, native_document.to_string()).unwrap();
        let original = fs::read(&path).unwrap();
        let output = fixture
            .usage()
            .args(["--account", "linked"])
            .output()
            .unwrap();
        assert!(!output.status.success(), "accepted {scenario}");
        assert_eq!(document(&output)["data"], json!([]));
        assert!(!fixture.home.path().join("cli-starts").exists());
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fixture.history(), (0, None));
        assert_eq!(fs::read(&path).unwrap(), original);
        fixture.assert_no_secrets(&output);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linked_recovery_rejects_wrong_rpc_owner_and_unconfirmed_native_persistence() {
    for scenario in ["user", "unpersisted", "failed-verification"] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), true);
        let registry = fixture.link();
        let mut command = fixture.usage();
        command.args(["--account", "linked"]);
        match scenario {
            "user" => {
                command.env("ACCOUNT_AFTER", account("another-user").to_string());
            }
            "unpersisted" => {
                command.env("SKIP_PERSIST", "1");
            }
            "failed-verification" => {
                let calls = AtomicUsize::new(0);
                Mock::given(header("Authorization", format!("Bearer {}", fixture.after)))
                    .respond_with(move |_: &wiremock::Request| {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            ResponseTemplate::new(200).set_body_json(usage_body(41))
                        } else {
                            ResponseTemplate::new(401)
                        }
                    })
                    .expect(2)
                    .mount(&server)
                    .await;
            }
            _ => unreachable!(),
        }
        let output = command.output().unwrap();
        assert!(!output.status.success(), "accepted {scenario}");
        assert_eq!(document(&output)["data"], json!([]));
        assert_eq!(fixture.renewals(), 1);
        assert_eq!(fixture.history(), (0, None));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            if scenario == "failed-verification" {
                2
            } else {
                0
            }
        );
        assert_eq!(
            fs::read(fixture.home.path().join("config/token-accounts.json")).unwrap(),
            registry
        );
        fixture.assert_no_secrets(&output);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthorized_native_login_retries_once_after_managed_renewal() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), false);
    Mock::given(header(
        "Authorization",
        format!("Bearer {}", fixture.before),
    ))
    .respond_with(ResponseTemplate::new(401))
    .expect(1)
    .mount(&server)
    .await;
    recovered_quota(&server, &fixture).await;
    let output = fixture.usage().output().unwrap();
    verify_persisted_recovery(&fixture, &output);
    assert_eq!(fixture.renewals(), 1);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_cli_initialization_renewal_is_reused_without_another_exchange() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    recovered_quota(&server, &fixture).await;
    let output = fixture
        .usage()
        .env("IMPLICIT_REFRESH", "1")
        .output()
        .unwrap();
    verify_persisted_recovery(&fixture, &output);
    assert_eq!(fixture.renewals(), 0);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selected_expired_credentials_never_touch_the_ambient_login() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    fs::write(
        fixture.home.path().join("config/token-accounts.json"),
        json!({"version": 1, "providers": {"codex": {
            "version": 1, "activeIndex": 0,
            "accounts": [{"id": "saved", "label": "selected", "token": fixture.before, "addedAt": "2026-01-01T00:00:00Z"}]
        }}}).to_string(),
    ).unwrap();
    let output = fixture
        .usage()
        .args(["--account", "selected"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(document(&output)["data"], json!([]));
    assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(fixture.history(), (0, None));
    fixture.assert_no_secrets(&output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_oauth_only_policy_disables_implicit_native_cli_renewal() {
    for expired in [true, false] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), expired);
        fs::write(
            fixture.home.path().join("monitor.toml"),
            format!(
                "[providers.codex]\napi_base = '{}'\nstrategies = ['oauth']\n",
                server.uri()
            ),
        )
        .unwrap();
        if !expired {
            Mock::given(method("GET"))
                .and(path("/api/codex/usage"))
                .and(header(
                    "Authorization",
                    format!("Bearer {}", fixture.before),
                ))
                .respond_with(ResponseTemplate::new(401))
                .expect(1)
                .mount(&server)
                .await;
        }
        let credential_path = fixture.home.path().join("codex/auth.json");
        let original = fs::read(&credential_path).unwrap();
        let output = fixture.usage().output().unwrap();
        assert!(!output.status.success());
        assert_eq!(document(&output)["data"], json!([]));
        assert!(!fixture.home.path().join("cli-starts").exists());
        assert_eq!(fixture.requests(), Vec::<Value>::new());
        assert_eq!(fixture.history(), (0, None));
        assert_eq!(fs::read(credential_path).unwrap(), original);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            usize::from(!expired)
        );
        fixture.assert_no_secrets(&output);
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_rate_limit_and_server_failures_do_not_launch_renewal() {
    for status in [403, 429, 503] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), false);
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).insert_header("Retry-After", "120"))
            .expect(1)
            .mount(&server)
            .await;
        let output = fixture.usage().output().unwrap();
        assert!(!output.status.success());
        assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
        assert_eq!(fixture.history(), (0, None));
        server.verify().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_user_or_unpersisted_token_cannot_retry_or_publish_usage() {
    for scenario in [
        "user",
        "owner",
        "unpersisted",
        "apikey",
        "external",
        "rpc-error",
    ] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), true);
        let mut command = fixture.usage();
        match scenario {
            "user" => {
                command.env(
                    "ACCOUNT_AFTER",
                    account("another-user-in-same-workspace").to_string(),
                );
            }
            "owner" => {
                let mut changed = credentials(&fixture.after, "native-user");
                changed["tokens"]["login_owner_id"] = json!("another-login");
                fs::write(
                    fixture.home.path().join("next-auth.json"),
                    changed.to_string(),
                )
                .unwrap();
            }
            "unpersisted" => {
                command.env("SKIP_PERSIST", "1");
            }
            "apikey" => {
                command.env("AUTH_MODE", "apikey");
            }
            "external" => {
                command.env("AUTH_MODE", "chatgptAuthTokens");
            }
            "rpc-error" => {
                command.env("FAIL_REFRESH", "1");
            }
            _ => unreachable!(),
        }
        let output = command.output().unwrap();
        assert!(!output.status.success(), "accepted {scenario}");
        assert_eq!(document(&output)["data"], json!([]));
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fixture.history(), (0, None));
        assert!(fixture.renewals() <= 1);
        if matches!(scenario, "apikey" | "external") {
            assert_eq!(fixture.renewals(), 0);
        }
        fixture.assert_no_secrets(&output);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_replacement_does_not_fall_back_to_a_second_cli_exchange() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), false);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401))
        .expect(2)
        .mount(&server)
        .await;
    let output = fixture.usage().output().unwrap();
    assert!(!output.status.success());
    assert_eq!(fixture.renewals(), 1);
    assert_eq!(
        fixture
            .requests()
            .iter()
            .filter(|request| request["method"] == "initialize")
            .count(),
        1
    );
    assert_eq!(fixture.history(), (0, None));
    fixture.assert_no_secrets(&output);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_fresh_generation_verification_cannot_force_a_second_renewal() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    let calls = AtomicUsize::new(0);
    Mock::given(header("Authorization", format!("Bearer {}", fixture.after)))
        .respond_with(move |_: &wiremock::Request| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(200).set_body_json(usage_body(41))
            } else {
                ResponseTemplate::new(401)
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let output = fixture.usage().output().unwrap();
    assert!(!output.status.success());
    assert_eq!(document(&output)["data"], json!([]));
    assert_eq!(fixture.renewals(), 1);
    assert_eq!(fixture.history(), (0, None));
    fixture.assert_no_secrets(&output);
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_api_key_mode_never_queries_leftover_chatgpt_tokens() {
    for explicit in [false, true] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), false);
        let mut auth = credentials(&fixture.before, "native-user");
        auth["OPENAI_API_KEY"] = json!("inactive-test-api-key");
        if explicit {
            auth["auth_mode"] = json!("apikey");
        } else {
            auth.as_object_mut().unwrap().remove("auth_mode");
        }
        fs::write(
            fixture.home.path().join("codex/auth.json"),
            auth.to_string(),
        )
        .unwrap();
        let output = fixture.usage().output().unwrap();
        assert!(!output.status.success());
        assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fixture.history(), (0, None));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alternate_native_stores_are_rejected_before_any_cli_start_or_quota_read() {
    for content in [
        "cli_auth_credentials_store = 'keyring'\n",
        "cli_auth_credentials_store = 'auto'\n",
        "cli_auth_credentials_store = 'ephemeral'\n",
        "profile = 'secure'\n[profiles.secure]\ncli_auth_credentials_store = 'keyring'\n",
    ] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), true);
        fs::write(fixture.home.path().join("codex/config.toml"), content).unwrap();
        let output = fixture.usage().output().unwrap();
        assert!(!output.status.success());
        assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
        assert!(!fixture.home.path().join("cli-starts").exists());
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fixture.history(), (0, None));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_codex_environment_sources_cannot_renew_a_stale_native_file() {
    for name in ["CODEX_ACCESS_TOKEN", "CODEX_API_KEY"] {
        let server = MockServer::start().await;
        let fixture = Fixture::new(&server.uri(), true);
        let output = fixture
            .usage()
            .env(name, "external-test-credential")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
        assert!(!fixture.home.path().join("cli-starts").exists());
        assert!(server.received_requests().await.unwrap().is_empty());
        assert_eq!(fixture.history(), (0, None));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alternate_store_selection_cannot_reuse_a_native_file_offline_observation() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), false);
    Mock::given(header(
        "Authorization",
        format!("Bearer {}", fixture.before),
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(usage_body(27)))
    .expect(1)
    .mount(&server)
    .await;
    assert!(fixture.usage().output().unwrap().status.success());
    assert!(
        fixture
            .usage()
            .arg("--offline")
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(
        fixture.home.path().join("codex/config.toml"),
        "cli_auth_credentials_store = 'keyring'\n",
    )
    .unwrap();
    let output = fixture.usage().arg("--offline").output().unwrap();
    assert!(!output.status.success());
    assert_eq!(document(&output)["data"], json!([]));
    assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
    assert_eq!(fixture.history(), (1, Some(27.0)));
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_auth_refresh_still_uses_the_cli_selected_native_store() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    fs::write(
        fixture.home.path().join("codex/config.toml"),
        "cli_auth_credentials_store = 'keyring'\n",
    )
    .unwrap();
    let output = fixture
        .command()
        .args(["auth", "refresh", "codex", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(document(&output)["command"], "auth");
    assert_eq!(fixture.renewals(), 1);
    let arguments = fs::read_to_string(fixture.home.path().join("cli-arguments")).unwrap();
    assert!(!arguments.contains("cli_auth_credentials_store"));
    assert!(server.received_requests().await.unwrap().is_empty());
    fixture.assert_no_secrets(&output);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn externally_managed_chatgpt_tokens_still_support_direct_quota_reads() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), false);
    let mut auth = credentials(&fixture.before, "native-user");
    auth["auth_mode"] = json!("chatgptAuthTokens");
    auth["tokens"]["refresh_token"] = json!("");
    fs::write(
        fixture.home.path().join("codex/auth.json"),
        auth.to_string(),
    )
    .unwrap();
    Mock::given(header(
        "Authorization",
        format!("Bearer {}", fixture.before),
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(usage_body(27)))
    .expect(1)
    .mount(&server)
    .await;
    let output = fixture.usage().output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        document(&output)["data"][0]["usage"]["primary"]["usedPercent"],
        27.0
    );
    assert_eq!(fixture.requests().as_slice(), [] as [Value; 0]);
    assert_eq!(fixture.history(), (1, Some(27.0)));
    server.verify().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_native_refresh_obeys_the_original_provider_timeout() {
    let server = MockServer::start().await;
    let fixture = Fixture::new(&server.uri(), true);
    let started = Instant::now();
    let output = fixture
        .usage()
        .args(["--timeout", "1"])
        .env("STALL_REFRESH", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(fixture.renewals(), 1);
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(fixture.history(), (0, None));
    fixture.assert_no_secrets(&output);
}
