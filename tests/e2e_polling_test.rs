//! Direct watch polling honors provider cooldowns without losing account scope.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use caut::core::provider::Provider;
use caut::storage::{TokenAccount, TokenAccountStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

struct Watch {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Watch {
    fn start(home: &Path, server: &MockServer, providers: &str, all_accounts: bool) -> Self {
        let config = home.join("config.toml");
        std::fs::write(&config, format!(
            "[storage]\nretention = 'unlimited'\n[providers.zai]\napi_base = {:?}\n[providers.kimik2]\napi_base = {:?}\n",
            server.uri(), format!("{}/api", server.uri()),
        )).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", home)
            .env("CAUT_CONFIG", config)
            .env("CAUT_CONFIG_DIR", home.join("config"))
            .env("CAUT_DATA_DIR", home.join("data"))
            .env("CAUT_CACHE_DIR", home.join("cache"))
            .env("CAUT_PROVIDERS", providers)
            .args([
                "usage",
                "--watch",
                "--interval",
                "1",
                "--source",
                "api",
                "--json",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if all_accounts {
            command.arg("--all-accounts");
        }
        let mut child = command.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Self { child, lines }
    }

    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("watch exited before publishing a frame");
                if !line.trim().is_empty() {
                    return serde_json::from_str(&line)
                        .unwrap_or_else(|error| panic!("Invalid watch JSON: {error}: {line}"));
                }
            }
        })
        .await
        .expect("watch did not publish a frame")
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
        self.child.wait().await.unwrap();
    }
}

fn accounts(home: &Path, entries: &[(Provider, &str, &str)]) {
    TokenAccountStore::update(&home.join("config/token-accounts.json"), |store| {
        for &(provider, label, token) in entries {
            store.add(provider, TokenAccount::new(label, token))?;
        }
        Ok(())
    })
    .unwrap();
}

fn replace_token(home: &Path, provider: Provider, label: &str, token: &str) {
    TokenAccountStore::update(&home.join("config/token-accounts.json"), |store| {
        let mut account = store.remove(provider, label)?;
        account.token = token.into();
        store.add(provider, account)
    })
    .unwrap();
}

fn quota(percent: u32) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "limits": [{ "type": "TOKENS_LIMIT", "percentage": percent }]
    }))
}

struct QuotaThenCooldown(Arc<AtomicUsize>);

impl Respond for QuotaThenCooldown {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            quota(12)
        } else {
            ResponseTemplate::new(429).insert_header("Retry-After", "120")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_preserves_accounts_and_healthy_progress_during_provider_cooldowns() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    accounts(
        home,
        &[
            (Provider::Zai, "work", "quota-original"),
            (Provider::KimiK2, "wallet-a", "wallet-a-key"),
            (Provider::KimiK2, "wallet-b", "wallet-b-key"),
        ],
    );
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .respond_with(QuotaThenCooldown(Arc::clone(&calls)))
        .mount(&server)
        .await;
    for (key, balance) in [("wallet-a-key", "500"), ("wallet-b-key", "600")] {
        Mock::given(method("GET"))
            .and(path("/api/user/credits"))
            .and(header("Authorization", format!("Bearer {key}")))
            .respond_with(ResponseTemplate::new(200).insert_header("X-Credits-Remaining", balance))
            .mount(&server)
            .await;
    }
    let mut watch = Watch::start(home, &server, "zai,kimik2", true);
    let first = watch.next().await;
    assert_eq!(first["data"].as_array().unwrap().len(), 3, "{first}");
    let observed = first["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "zai")
        .unwrap()["usage"]["updatedAt"]
        .clone();
    let failed = watch.next().await;
    assert!(
        failed["errors"].to_string().contains("cooldown"),
        "{failed}"
    );
    let later = watch.next().await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "429 must suppress later network calls"
    );
    let rows = later["data"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "{later}");
    let cached = rows.iter().find(|row| row["provider"] == "zai").unwrap();
    assert_eq!(cached["usage"]["updatedAt"], observed);
    assert_eq!(cached["cache"]["reason"], "fallback");
    assert!(cached["cache"]["ageSeconds"].as_u64().unwrap() >= 1);
    assert!(
        rows.iter()
            .filter(|row| row["provider"] == "kimik2")
            .all(|row| row["cache"].is_null())
    );

    replace_token(home, Provider::Zai, "work", "quota-replacement");
    let mut changed = watch.next().await;
    for _ in 0..4 {
        if changed["data"].as_array().unwrap().len() == 2 {
            break;
        }
        changed = watch.next().await;
    }
    assert_eq!(changed["data"].as_array().unwrap().len(), 2, "{changed}");
    {
        let changed = watch.next().await;
        assert_eq!(changed["data"].as_array().unwrap().len(), 2, "{changed}");
        assert!(
            changed["data"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["provider"] == "kimik2")
        );
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "token changes must preserve Retry-After"
    );
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/user/credits")
            .count()
            >= 8
    );
    watch.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_credentials_recovers_authentication_without_waiting_for_old_backoff() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    accounts(home, &[(Provider::Zai, "work", "bad-key")]);
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("Authorization", "bad-key"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("Authorization", "good-key"))
        .respond_with(quota(33))
        .mount(&server)
        .await;
    let mut watch = Watch::start(home, &server, "zai", false);
    for _ in 0..2 {
        let failed = watch.next().await;
        assert!(failed["data"].as_array().unwrap().is_empty(), "{failed}");
        assert!(failed["errors"].to_string().contains("cooldown"));
    }
    replace_token(home, Provider::Zai, "work", "good-key");
    let mut recovered = watch.next().await;
    for _ in 0..4 {
        if !recovered["data"].as_array().unwrap().is_empty() {
            break;
        }
        recovered = watch.next().await;
    }
    assert_eq!(
        recovered["data"][0]["usage"]["primary"]["usedPercent"], 33.0,
        "{recovered}"
    );
    assert!(recovered["data"][0]["cache"].is_null());
    assert_eq!(
        recovered["errors"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
    watch.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_credentials_cannot_publish_or_persist_an_in_flight_old_account() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    accounts(home, &[(Provider::Zai, "work", "old-key")]);
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("Authorization", "old-key"))
        .respond_with(quota(10).set_delay(Duration::from_secs(2)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("Authorization", "new-key"))
        .respond_with(quota(80))
        .mount(&server)
        .await;
    let mut watch = Watch::start(home, &server, "zai", false);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    replace_token(home, Provider::Zai, "work", "new-key");
    let superseded = watch.next().await;
    assert!(
        superseded["data"].as_array().unwrap().is_empty(),
        "{superseded}"
    );
    let current = watch.next().await;
    assert_eq!(
        current["data"][0]["usage"]["primary"]["usedPercent"], 80.0,
        "{current}"
    );
    let connection = rusqlite::Connection::open_with_flags(
        home.join("data/usage-history.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let obsolete: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM usage_snapshots WHERE primary_used_pct=10",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(obsolete, 0, "superseded live data must not reach history");
    let unexpected: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM usage_snapshots WHERE trigger_type<>'periodic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        unexpected, 0,
        "automatic watch polls must use periodic provenance"
    );
    watch.stop().await;
}
