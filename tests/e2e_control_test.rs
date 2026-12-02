//! Native authentication and HTTP refresh through the production CLI binary.
//! All provider credentials, processes, and HTTP endpoints belong to fixtures.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use reqwest::{Client, Method, RequestBuilder, StatusCode};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const API_TOKEN: &str = "private-monitor-token-0123456789";
const PROVIDER_TOKEN: &str = "private-zai-provider-key";
const BEFORE_TOKEN: &str = "private-before-access-token";
const AFTER_TOKEN: &str = "private-after-access-token";
const SECRET_DIAGNOSTIC: &str = "private-refresh-token-do-not-print";
const WAIT: Duration = Duration::from_secs(15);

fn isolated_command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", home.join("bin"))
        .env("CAUT_CONFIG_DIR", home.join("config"))
        .env("CAUT_DATA_DIR", home.join("data"))
        .env("CAUT_CACHE_DIR", home.join("cache"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("NO_COLOR", "1");
    command
}

const CODEX_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$PRIVATE_DIAGNOSTIC" >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$REQUEST_LOG"
  case "$line" in
    *'"method":"initialized"'*) ;;
    *'"id":1,'*)
      printf '%s\n' "$PRIVATE_DIAGNOSTIC"
      printf '%s\n' '{"id":1,"result":{}}' ;;
    *'"id":2,'*)
      if [ "$SCENARIO" = "apikey" ]; then mode=apikey; else mode=chatgpt; fi
      printf '{"id":2,"result":{"authMethod":"%s","authToken":null}}\n' "$mode" ;;
    *'"id":3,'*) printf '{"id":3,"result":%s}\n' "$ACCOUNT" ;;
    *'"id":4,'*)
      printf '{"id":4,"result":{"authMethod":"chatgpt","authToken":"%s"}}\n' "$TOKEN_BEFORE" ;;
    *'"id":5,'*)
      if [ "$SCENARIO" = "rpc-error" ]; then
        printf '{"id":5,"error":{"message":"authentication rejected: %s"}}\n' "$PRIVATE_DIAGNOSTIC"
      else
        printf '{"id":5,"result":%s}\n' "$ACCOUNT"
      fi ;;
    *'"id":6,'*)
      if [ "$SCENARIO" = "unchanged" ]; then token="$TOKEN_BEFORE"; else token="$TOKEN_AFTER"; fi
      printf '{"id":6,"result":{"authMethod":"chatgpt","authToken":"%s"}}\n' "$token" ;;
    *'"id":7,'*) printf '{"id":7,"result":%s}\n' "$ACCOUNT" ;;
    *) exit 8 ;;
  esac
done
"#;

fn assert_no_auth_secrets(output: &Output) {
    for secret in [BEFORE_TOKEN, AFTER_TOKEN, SECRET_DIAGNOSTIC] {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
    }
}

#[tokio::test]
async fn native_refresh_cli_confirms_rotation_and_sanitizes_failures() {
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    for scenario in ["rotated", "unchanged", "rpc-error", "apikey"] {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::create_dir(home.join("bin")).unwrap();
        let executable = home.join("bin/codex");
        fs::write(&executable, CODEX_STUB).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let requests = home.join("requests.jsonl");
        let mut command = isolated_command(home);
        command
            .args(["auth", "refresh", "codex", "--json"])
            .env("SCENARIO", scenario)
            .env("REQUEST_LOG", &requests)
            .env("PRIVATE_DIAGNOSTIC", SECRET_DIAGNOSTIC)
            .env("TOKEN_BEFORE", BEFORE_TOKEN)
            .env("TOKEN_AFTER", AFTER_TOKEN)
            .env(
                "ACCOUNT",
                json!({
                    "account": {"type": "chatgpt", "email": "native@example.test", "planType": "pro"},
                    "userId": "native-user", "workspaceRouting": {"chatgptAccountId": "native-workspace"}
                })
                .to_string(),
            );
        let output = tokio::time::timeout(
            WAIT,
            tokio::process::Command::from(command)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .expect("stubbed native refresh must finish")
        .unwrap();
        assert_no_auth_secrets(&output);
        assert_eq!(output.status.success(), scenario == "rotated");
        let captured = fs::read_to_string(requests).unwrap();
        let calls: Vec<Value> = captured
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(calls.iter().all(|call| {
            !matches!(
                call["method"].as_str(),
                Some("account/login" | "account/logout" | "turn/start")
            )
        }));
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["params"]["refreshToken"] == true)
                .count(),
            usize::from(scenario != "apikey")
        );
        for secret in [BEFORE_TOKEN, AFTER_TOKEN, SECRET_DIAGNOSTIC] {
            assert!(!captured.contains(secret));
        }
        if scenario == "rotated" {
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(validator.is_valid(&report), "{report}");
            assert_eq!(report["command"], "auth");
            assert_eq!(report["errors"], json!([]));
            assert_eq!(report["data"][0]["status"], "refreshed");
            assert_eq!(
                report["data"][0]["account"]["accountEmail"],
                "native@example.test"
            );
        }
    }
}

struct Monitor {
    child: tokio::process::Child,
    _directory: TempDir,
    client: Client,
    origin: String,
    token: Option<&'static str>,
}

impl Monitor {
    async fn start(api_base: &str, token: Option<&'static str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let config = home.join("monitor.toml");
        let discovery = home.join("monitor.json");
        let log = home.join("monitor.log");
        fs::write(
            &config,
            format!(
                "[providers.zai]\napi_base = {api_base:?}\n\
                 [api.rate_limit]\nenabled = false\n\
                 [notifications]\nenabled = false\n"
            ),
        )
        .unwrap();
        let mut command = isolated_command(home);
        command
            .env("CAUT_CONFIG", config)
            .env("ZAI_API_KEY", PROVIDER_TOKEN)
            .args([
                "serve",
                "--provider",
                "zai",
                "--source",
                "api",
                "--interval",
                "3600",
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(&discovery)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).unwrap());
        if let Some(token) = token {
            command.env("CAUT_API_TOKEN", token);
        }
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let origin = tokio::time::timeout(WAIT, async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "monitor exited: {}",
                    fs::read_to_string(&log).unwrap_or_default()
                );
                if let Ok(bytes) = fs::read(&discovery)
                    && let Ok(info) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(port) = info["port"].as_u64()
                {
                    break format!("http://127.0.0.1:{port}");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "monitor discovery: {error}; {}",
                fs::read_to_string(log).unwrap_or_default()
            )
        });
        Self {
            child,
            _directory: directory,
            client: Client::builder()
                .no_proxy()
                .user_agent("coding_agent_usage_tracker-integration-test")
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
            origin,
            token,
        }
    }

    fn request(&self, method: Method, route: &str) -> RequestBuilder {
        let request = self
            .client
            .request(method, format!("{}{route}", self.origin));
        if let Some(token) = self.token {
            request.bearer_auth(token)
        } else {
            request
        }
    }

    async fn json(&self, route: &str) -> Value {
        let response = self.request(Method::GET, route).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{route}");
        response.json().await.unwrap()
    }

    async fn wait_usage(&self, used: u8) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                let value = self.json("/api/v1/usage/zai").await;
                if value["data"][0]["usage"]["primary"]["usedPercent"] == json!(f64::from(used)) {
                    break value;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("provider observation before the one-hour periodic refresh")
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
        self.child.wait().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_refresh_updates_cached_usage_and_status_aliases() {
    let api = MockServer::start().await;
    let used = Arc::new(AtomicU8::new(10));
    let observed = Arc::clone(&used);
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("authorization", PROVIDER_TOKEN))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(200).set_body_json(json!({
                "limits": [{"type": "TOKENS_LIMIT", "percentage": observed.load(Ordering::SeqCst)}]
            }))
        })
        .expect(2)
        .mount(&api)
        .await;
    let monitor = Monitor::start(&api.uri(), Some(API_TOKEN)).await;
    monitor.wait_usage(10).await;
    let denied = monitor
        .client
        .post(format!("{}/api/v1/usage/zai/refresh", monitor.origin))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(api.received_requests().await.unwrap().len(), 1);

    used.store(65, Ordering::SeqCst);
    let response = monitor
        .request(Method::POST, "/api/v1/usage/zai/refresh")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(response.headers()["location"], "/api/v1/usage/zai");
    let receipt: Value = response.json().await.unwrap();
    assert_eq!(receipt["command"], "refresh");
    assert_eq!(receipt["data"][0]["status"], "scheduled");
    assert_eq!(receipt["meta"]["runtime"], "daemon");
    monitor.wait_usage(65).await;

    for route in ["/usage/zai", "/api/v1/usage?provider=zai"] {
        let value = monitor.json(route).await;
        assert_eq!(value["fromCache"], true);
        assert_eq!(value["errors"], json!([]));
        assert_eq!(value["data"][0]["usage"]["primary"]["usedPercent"], 65.0);
        assert_eq!(value["meta"]["runtime"], "daemon");
        for secret in [API_TOKEN, PROVIDER_TOKEN] {
            assert!(!value.to_string().contains(secret));
        }
    }
    for route in ["/status/zai", "/api/v1/status?provider=zai"] {
        let value = monitor.json(route).await;
        assert_eq!(value["command"], "status");
        assert_eq!(value["data"].as_array().unwrap().len(), 1);
        assert_eq!(value["data"][0]["provider"], "zai");
        assert!(value["data"][0]["status"].is_null());
    }
    assert_eq!(api.received_requests().await.unwrap().len(), 2);
    monitor.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokenless_refresh_rejects_cross_origin_and_preserves_provider_cooldown() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("authorization", PROVIDER_TOKEN))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "3600")
                .set_body_string(SECRET_DIAGNOSTIC),
        )
        .expect(1)
        .mount(&api)
        .await;
    let monitor = Monitor::start(&api.uri(), None).await;
    tokio::time::timeout(WAIT, async {
        loop {
            let health = monitor.json("/health").await;
            if health["circuits"][0]["state"] == "open" {
                assert_eq!(health["circuits"][0]["lastFailureKind"], "rateLimited");
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("upstream quota rejection must open the provider circuit");

    let denied = monitor
        .request(Method::POST, "/usage/zai/refresh")
        .header("Origin", "https://untrusted.example")
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    for same_origin in [false, true] {
        let mut request = monitor.request(Method::POST, "/api/v1/usage/zai/refresh");
        if same_origin {
            request = request
                .header("Origin", &monitor.origin)
                .header("Sec-Fetch-Site", "same-origin");
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((3540..=3600).contains(&retry));
        let rejected: Value = response.json().await.unwrap();
        assert_eq!(rejected["provider"], "zai");
        assert_eq!(rejected["retryAfterSeconds"], retry);
        assert!(!rejected.to_string().contains(SECRET_DIAGNOSTIC));
    }
    let usage = monitor.json("/api/v1/usage/zai").await;
    assert_eq!(usage["data"], json!([]));
    assert_ne!(
        usage["errors"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(api.received_requests().await.unwrap().len(), 1);
    monitor.stop().await;
}
