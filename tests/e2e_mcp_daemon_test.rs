//! MCP monitor reads reuse verified observations without repeating provider work.
#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use caut::core::provider::Provider;
use caut::storage::cache::OfflineCacheEntry;
use caut::storage::{TokenAccount, TokenAccountStore};
use chrono::Utc;
use fs2::FileExt;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MONITOR_TOKEN: &str = "private-mcp-monitor-token";
const WORK_TOKEN: &str = "private-work-provider-token";
const TEAM_TOKEN: &str = "private-team-provider-token";
const REPLACEMENT_TOKEN: &str = "private-replacement-provider-token";
const WAIT: Duration = Duration::from_secs(15);

struct Fixture {
    home: tempfile::TempDir,
    provider: MockServer,
}

impl Fixture {
    async fn new(broken: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let provider = MockServer::start().await;
        for (token, percent) in [(WORK_TOKEN, 25), (TEAM_TOKEN, 70), (REPLACEMENT_TOKEN, 45)] {
            Mock::given(method("GET"))
                .and(path("/api/monitor/usage/quota/limit"))
                .and(header("authorization", token))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "limits": [{"type": "TOKENS_LIMIT", "percentage": percent}]
                })))
                .mount(&provider)
                .await;
        }
        Mock::given(method("GET"))
            .and(header("authorization", "invalid-provider-key"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&provider)
            .await;
        fs::create_dir_all(home.path().join("config")).unwrap();
        fs::create_dir_all(home.path().join("data")).unwrap();
        TokenAccountStore::update(&home.path().join("config/token-accounts.json"), |store| {
            store.add(Provider::Zai, TokenAccount::new("work", WORK_TOKEN))?;
            store.add(Provider::Zai, TokenAccount::new("team", TEAM_TOKEN))?;
            if broken {
                store.add(
                    Provider::Zai,
                    TokenAccount::new("broken", "invalid-provider-key"),
                )?;
            }
            Ok(())
        })
        .unwrap();
        let fixture = Self { home, provider };
        fixture.configure(&fixture.provider.uri());
        fixture
    }

    fn configure(&self, api_base: &str) {
        fs::write(
            self.home.path().join("config/config.toml"),
            format!(
                "[api.rate_limit]\nenabled = false\n\n[providers.zai]\napi_base = {api_base:?}\n"
            ),
        )
        .unwrap();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("PATH", self.home.path().join("bin"))
            .env("CAUT_CONFIG_DIR", self.home.path().join("config"))
            .env("CAUT_DATA_DIR", self.home.path().join("data"))
            .env("CAUT_CACHE_DIR", self.home.path().join("cache"))
            .env("CAUT_API_TOKEN", MONITOR_TOKEN)
            .env("NO_COLOR", "1")
            .kill_on_drop(true);
        command
    }

    async fn mcp(&self, arguments: Value) -> Value {
        self.mcp_with_proxy(arguments, false).await
    }

    async fn mcp_with_proxy(&self, arguments: Value, proxy: bool) -> Value {
        let mut command = self.command();
        command
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if proxy {
            command
                .env("HTTP_PROXY", "http://192.0.2.1:9")
                .env("ALL_PROXY", "http://192.0.2.1:9");
        }
        let mut child = command.spawn().unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "caut_usage_status", "arguments": arguments},
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let output = tokio::time::timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        for secret in [
            MONITOR_TOKEN,
            WORK_TOKEN,
            TEAM_TOKEN,
            REPLACEMENT_TOKEN,
            "invalid-provider-key",
        ] {
            assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(secret));
        }
        let reply: Value =
            serde_json::from_slice(&output.stdout).expect("stdout contains one JSON-RPC response");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        reply["result"]["structuredContent"].clone()
    }

    async fn seed(&self) -> Value {
        let output = tokio::time::timeout(
            WAIT,
            self.command()
                .args(["usage", "--provider", "zai", "--account", "work", "--json"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
        envelope["meta"]["runtime"] = json!("daemon");
        envelope
    }

    async fn start_monitor(&self, broken: bool) -> (Child, Value) {
        let log = File::create(self.home.path().join("monitor.log")).unwrap();
        let child = self
            .command()
            .args([
                "serve",
                "--provider",
                "zai",
                "--all-accounts",
                "--interval",
                "3600",
                "--port",
                "0",
            ])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let value = tokio::time::timeout(WAIT, async {
            loop {
                let discovery = fs::read(self.home.path().join("data/caut-server.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                if let Some(discovery) = discovery {
                    let origin = format!("http://127.0.0.1:{}", discovery["port"]);
                    if let Ok(response) = client
                        .get(format!("{origin}/usage/zai"))
                        .bearer_auth(MONITOR_TOKEN)
                        .send()
                        .await
                        && let Ok(value) = response.json::<Value>().await
                        && value["data"].as_array().is_some_and(|data| data.len() == 2)
                        && value["errors"]
                            .as_array()
                            .is_some_and(|errors| errors.is_empty() != broken)
                    {
                        break value;
                    }
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("monitor must finish its first provider observations");
        (child, value)
    }

    async fn provider_requests(&self) -> usize {
        self.provider.received_requests().await.unwrap().len()
    }

    fn history_count(&self) -> i64 {
        let connection = rusqlite::Connection::open_with_flags(
            self.home.path().join("data/usage-history.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        connection
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
            .unwrap()
    }
}

struct FakeMonitor {
    server: MockServer,
    _lock: File,
}

impl FakeMonitor {
    async fn new(home: &Path, response: ResponseTemplate) -> Self {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage/zai"))
            .and(header("authorization", format!("Bearer {MONITOR_TOKEN}")))
            .respond_with(response)
            .mount(&server)
            .await;
        let lock = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(home.join("data/caut-server.json.lock"))
            .unwrap();
        FileExt::lock_exclusive(&lock).unwrap();
        fs::write(
            home.join("data/caut-server.json"),
            json!({
                "pid": std::process::id(), "bind": "127.0.0.1",
                "port": server.address().port(), "startedAt": Utc::now(),
            })
            .to_string(),
        )
        .unwrap();
        Self {
            server,
            _lock: lock,
        }
    }
}

#[tokio::test]
async fn mcp_reuses_real_monitor_accounts_preserves_failures_and_does_not_record_samples() {
    let fixture = Fixture::new(true).await;
    let (mut monitor, observed) = fixture.start_monitor(true).await;
    let requests = fixture.provider_requests().await;
    let history = fixture.history_count();
    for _ in 0..2 {
        let result = fixture
            .mcp(json!({"provider": "zai", "all_accounts": true, "prefer_daemon": true}))
            .await;
        assert_eq!(result["retrieval"]["origin"], "daemon", "{result}");
        assert_eq!(result["providers"].as_array().unwrap().len(), 2);
        assert!(
            result["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|error| error.as_str().unwrap().contains("broken"))
        );
        for account in result["providers"].as_array().unwrap() {
            let original = observed["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|payload| payload["account"] == account["account"])
                .unwrap();
            assert_eq!(account["updatedAt"], original["usage"]["updatedAt"]);
            assert_eq!(account["cache"]["reason"], "daemon");
            assert_eq!(account["cache"]["stale"], false);
        }
    }
    let team = fixture
        .mcp_with_proxy(
            json!({"provider": "zai", "account": "team", "prefer_daemon": true}),
            true,
        )
        .await;
    assert_eq!(team["retrieval"]["origin"], "daemon");
    assert_eq!(team["providers"].as_array().unwrap().len(), 1);
    assert_eq!(team["providers"][0]["account"], "team");
    assert_eq!(team["providers"][0]["worstUsedPercent"], 70.0);
    assert_eq!(team["errors"], json!([]));
    let active = fixture
        .mcp(json!({"provider": "zai", "prefer_daemon": true}))
        .await;
    assert_eq!(active["providers"][0]["account"], "work");
    TokenAccountStore::update(
        &fixture.home.path().join("config/token-accounts.json"),
        |store| store.set_active(Provider::Zai, "team"),
    )
    .unwrap();
    let newly_active = fixture
        .mcp(json!({"provider": "zai", "prefer_daemon": true}))
        .await;
    assert_eq!(newly_active["retrieval"]["origin"], "daemon");
    assert_eq!(newly_active["providers"][0]["account"], "team");
    assert_eq!(newly_active["providers"][0]["worstUsedPercent"], 70.0);
    assert_eq!(fixture.provider_requests().await, requests);
    assert_eq!(fixture.history_count(), history);
    monitor.kill().await.unwrap();
    monitor.wait().await.unwrap();
}

#[tokio::test]
async fn absent_or_mismatched_monitor_observations_fall_back_to_the_exact_selection() {
    let fixture = Fixture::new(false).await;
    let absent = fixture
        .mcp(json!({"provider": "zai", "account": "work", "prefer_daemon": true}))
        .await;
    assert_eq!(absent["retrieval"]["origin"], "direct");
    assert_eq!(fixture.provider_requests().await, 1);
    let envelope = fixture.seed().await;
    let _monitor = FakeMonitor::new(
        fixture.home.path(),
        ResponseTemplate::new(200).set_body_json(envelope),
    )
    .await;

    TokenAccountStore::update(
        &fixture.home.path().join("config/token-accounts.json"),
        |store| {
            let mut account = store.remove(Provider::Zai, "work")?;
            account.token = REPLACEMENT_TOKEN.into();
            store.add(Provider::Zai, account)?;
            store.set_active(Provider::Zai, "work")
        },
    )
    .unwrap();
    let changed = fixture
        .mcp(json!({"provider": "zai", "account": "work", "prefer_daemon": true}))
        .await;
    assert_eq!(changed["retrieval"]["origin"], "direct");
    assert_eq!(changed["providers"][0]["worstUsedPercent"], 45.0);
    assert_eq!(fixture.provider_requests().await, 3);

    let uncovered = fixture
        .mcp(json!({"provider": "zai", "account": "team", "prefer_daemon": true}))
        .await;
    assert_eq!(uncovered["retrieval"]["origin"], "direct");
    assert_eq!(uncovered["providers"][0]["worstUsedPercent"], 70.0);
    assert_eq!(fixture.provider_requests().await, 4);

    let source = fixture
        .mcp(json!({"provider": "zai", "account": "work", "source": "api", "prefer_daemon": true}))
        .await;
    assert_eq!(source["retrieval"]["origin"], "direct");
    assert_eq!(fixture.provider_requests().await, 5);
}

#[tokio::test]
async fn identical_account_credentials_cannot_reuse_another_endpoint_or_source_policy() {
    for change_endpoint in [false, true] {
        let fixture = Fixture::new(false).await;
        let envelope = fixture.seed().await;
        let _monitor = FakeMonitor::new(
            fixture.home.path(),
            ResponseTemplate::new(200).set_body_json(envelope),
        )
        .await;
        let replacement = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/monitor/usage/quota/limit"))
            .and(header("authorization", WORK_TOKEN))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "limits": [{"type": "TOKENS_LIMIT", "percentage": 88}]
            })))
            .expect(u64::from(change_endpoint))
            .mount(&replacement)
            .await;
        let mut args = json!({"provider": "zai", "account": "work", "prefer_daemon": true});
        if change_endpoint {
            fixture.configure(&replacement.uri());
        } else {
            args["source"] = json!("api");
        }
        let result = fixture.mcp(args).await;
        assert_eq!(result["retrieval"]["origin"], "direct");
        assert_eq!(result["providers"][0]["account"], "work");
        assert_eq!(
            result["providers"][0]["worstUsedPercent"],
            if change_endpoint { 88.0 } else { 25.0 }
        );
        assert_eq!(
            fixture.provider_requests().await,
            if change_endpoint { 1 } else { 2 }
        );
        replacement.verify().await;
    }
}

#[tokio::test]
async fn stale_and_future_monitor_observations_do_not_become_current_usage() {
    for seconds in [-7200, 120] {
        let fixture = Fixture::new(false).await;
        let mut envelope = fixture.seed().await;
        let observed = Utc::now() + chrono::Duration::seconds(seconds);
        envelope["data"][0]["usage"]["updatedAt"] = json!(observed);
        for entry in fs::read_dir(fixture.home.path().join("cache/offline")).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let mut saved: OfflineCacheEntry =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                saved.payload.usage.updated_at = observed;
                saved.cached_at = observed;
                fs::write(path, serde_json::to_vec(&saved).unwrap()).unwrap();
            }
        }
        let _monitor = FakeMonitor::new(
            fixture.home.path(),
            ResponseTemplate::new(200).set_body_json(envelope),
        )
        .await;
        let result = fixture
            .mcp(json!({"provider": "zai", "account": "work", "prefer_daemon": true}))
            .await;
        assert_eq!(result["retrieval"]["origin"], "direct");
        assert_ne!(result["providers"][0]["updatedAt"], json!(observed));
        assert_eq!(fixture.provider_requests().await, 2);
    }
}

#[tokio::test]
async fn offline_mode_never_contacts_monitor_and_throttling_never_refetches_providers() {
    let fixture = Fixture::new(false).await;
    let envelope = fixture.seed().await;
    let monitor = FakeMonitor::new(
        fixture.home.path(),
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "137")
            .set_body_string(MONITOR_TOKEN),
    )
    .await;
    let offline = fixture
        .mcp(json!({"provider": "zai", "account": "work", "offline": true, "prefer_daemon": true}))
        .await;
    assert_eq!(offline["retrieval"]["origin"], "offline");
    assert_eq!(offline["providers"][0]["cache"]["reason"], "offline");
    assert!(monitor.server.received_requests().await.unwrap().is_empty());
    let limited = fixture
        .mcp(json!({"provider": "zai", "account": "work", "prefer_daemon": true}))
        .await;
    assert_eq!(limited["retrieval"]["origin"], "daemon");
    assert_eq!(
        limited["retrieval"]["providers"][0]["retryAfterSeconds"],
        137
    );
    assert_eq!(limited["providers"], json!([]));
    assert_eq!(fixture.provider_requests().await, 1);

    monitor.server.reset().await;
    let mut cooling = envelope;
    cooling["data"] = json!([]);
    cooling["errors"] = json!(["zai: provider refresh is in cooldown"]);
    Mock::given(path("/usage/zai"))
        .respond_with(ResponseTemplate::new(200).set_body_json(cooling))
        .mount(&monitor.server)
        .await;
    Mock::given(path("/health"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "circuits": [{"provider": "zai", "state": "open", "retryAfterSeconds": 90}]
        })))
        .mount(&monitor.server)
        .await;
    let cooling = fixture
        .mcp(json!({"provider": "zai", "account": "work", "prefer_daemon": true}))
        .await;
    assert_eq!(cooling["retrieval"]["origin"], "daemon");
    assert_eq!(
        cooling["retrieval"]["providers"][0]["retryAfterSeconds"],
        90
    );
    assert_ne!(
        cooling["errors"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
    assert_eq!(fixture.provider_requests().await, 1);
}
