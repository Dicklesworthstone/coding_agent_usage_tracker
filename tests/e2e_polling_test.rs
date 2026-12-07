//! Direct watch polling honors provider cooldowns without losing account scope.

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use caut::core::provider::Provider;
use caut::storage::{TokenAccount, TokenAccountStore};
use chrono::{DateTime, Utc};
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
    fn start(
        home: &Path,
        server: &MockServer,
        providers: &str,
        all_accounts: bool,
        notifications: bool,
    ) -> Self {
        let config = home.join("config.toml");
        std::fs::write(&config, format!(
            "[storage]\nretention = 'unlimited'\n[notifications]\nenabled = {notifications}\n[providers.zai]\napi_base = {:?}\n[providers.kimik2]\napi_base = {:?}\n",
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

    fn start_native_kiro(home: &Path) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let executable = home.join("kiro-cli");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
if [ "$1" = "whoami" ]; then
  printf 'Logged in with Google\nEmail: fixture@example.com\n'
  exit 0
fi
if [ ! -e "$HOME/first-request" ]; then
  printf started > "$HOME/first-request"
  while [ ! -e "$HOME/release" ]; do /bin/sleep 0.02; done
  used=5
  percent=10
else
  used=40
  percent=80
fi
printf 'Estimated Usage | resets on 2026-06-01 | KIRO FREE\n'
printf 'Credits (%s of 50 covered in plan)\n' "$used"
printf '████████████████████ %s%%\n' "$percent"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_caut"))
            .env_clear()
            .env("HOME", home)
            .env("CAUT_CONFIG", home.join("config.toml"))
            .env("CAUT_CONFIG_DIR", home.join("config"))
            .env("CAUT_DATA_DIR", home.join("data"))
            .env("CAUT_CACHE_DIR", home.join("cache"))
            .env("KIRO_CLI_PATH", executable)
            .env("KIRO_DATA_DIR", home.join("no-native-api-credentials"))
            .args([
                "usage",
                "--watch",
                "--interval",
                "1",
                "--provider",
                "kiro",
                "--source",
                "cli",
                "--json",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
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

    async fn until(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let frame = self.next().await;
                if matches(&frame) {
                    return frame;
                }
            }
        })
        .await
        .expect("watch did not publish the expected provider state")
    }

    async fn stop(mut self) {
        self.child.kill().await.unwrap();
        self.child.wait().await.unwrap();
    }

    async fn interrupt(&mut self) {
        let signal = Command::new("/bin/kill")
            .arg("-INT")
            .arg(self.child.id().unwrap().to_string())
            .status()
            .await
            .unwrap();
        assert!(signal.success());
        let stopped = tokio::time::timeout(Duration::from_secs(3), self.child.wait())
            .await
            .expect(
                "Ctrl+C must stop watch without waiting for pending provider or notification work",
            )
            .unwrap();
        assert!(stopped.success());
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

struct HealthyQuota(Arc<AtomicUsize>);

impl Respond for HealthyQuota {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.fetch_add(1, Ordering::SeqCst);
        quota(90)
    }
}

struct TransientQuota(AtomicUsize);

impl Respond for TransientQuota {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        quota(if self.0.fetch_add(1, Ordering::SeqCst) == 1 {
            20
        } else {
            90
        })
    }
}

fn threshold_detections(history: &rusqlite::Connection) -> i64 {
    history
        .query_row(
            "SELECT COUNT(*) FROM quota_alert_events
             WHERE provider = 'zai' AND account = 'work' AND kind = 'threshold' AND origin = 'watch'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn checkpoint_observed_at(history: &rusqlite::Connection) -> DateTime<Utc> {
    let document: String = history
        .query_row(
            "SELECT state_json FROM quota_alert_checkpoints",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let checkpoint: Value = serde_json::from_str(&document).unwrap();
    checkpoint["states"][0][1]["observed_at"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transient_quota_crossings_survive_watch_restart_without_duplicate_alerts() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    accounts(home, &[(Provider::Zai, "work", "quota-key")]);
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .respond_with(TransientQuota(AtomicUsize::new(0)))
        .mount(&server)
        .await;
    let mut watch = Watch::start(home, &server, "zai", false, true);
    let mut diagnostics = BufReader::new(watch.child.stderr.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(8), async {
        for percent in [90.0, 20.0, 90.0] {
            watch
                .until(|frame| frame["data"][0]["usage"]["primary"]["usedPercent"] == percent)
                .await;
        }
        let mut detections = 0;
        while detections < 2 {
            let line = diagnostics.next_line().await.unwrap().unwrap();
            if line.contains("[quota] zai") && line.contains("85% threshold reached") {
                detections += 1;
            }
        }
    })
    .await
    .expect("the recovery between high observations must preserve both threshold crossings");
    let history = rusqlite::Connection::open_with_flags(
        home.join("data/usage-history.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(threshold_detections(&history), 2);
    watch.interrupt().await;

    let previous = checkpoint_observed_at(&history);
    let mut restarted = Watch::start(home, &server, "zai", false, true);
    let mut diagnostics = BufReader::new(restarted.child.stderr.take().unwrap()).lines();
    let fresh = restarted
        .until(|frame| {
            let usage = &frame["data"][0]["usage"];
            usage["primary"]["usedPercent"] == 90.0
                && usage["updatedAt"]
                    .as_str()
                    .is_some_and(|time| time.parse::<DateTime<Utc>>().unwrap() > previous)
        })
        .await;
    let observed_at: DateTime<Utc> = fresh["data"][0]["usage"]["updatedAt"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // A usage frame precedes alert processing. Wait for its durable checkpoint
    // so stopping the worker cannot hide an incorrectly repeated warning.
    tokio::time::timeout(Duration::from_secs(5), async {
        while checkpoint_observed_at(&history) < observed_at {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the restarted worker must process and checkpoint its fresh observation");
    assert_eq!(
        threshold_detections(&history),
        2,
        "restart must restore the cooldown from the second threshold crossing"
    );
    restarted.interrupt().await;
    while let Some(line) = diagnostics.next_line().await.unwrap() {
        assert!(
            !line.contains("85% threshold reached"),
            "restart repeated a delivered threshold warning: {line}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthy_provider_keeps_publishing_and_alerting_while_another_request_is_stalled() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    accounts(
        home,
        &[
            (Provider::Zai, "work", "healthy-key"),
            (Provider::KimiK2, "wallet", "stalled-key"),
        ],
    );
    let healthy_calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .respond_with(HealthyQuota(Arc::clone(&healthy_calls)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/user/credits"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-Credits-Remaining", "500")
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&server)
        .await;

    let mut watch = Watch::start(home, &server, "zai,kimik2", false, true);
    let mut diagnostics = BufReader::new(watch.child.stderr.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(8), async {
        let first = watch
            .until(|frame| {
                frame["data"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["provider"] == "zai"))
            })
            .await;
        let rows = first["data"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            1,
            "the other provider should still be pending: {first}"
        );
        assert_eq!(rows[0]["usage"]["primary"]["usedPercent"], 90.0);
        let first_observed = rows[0]["usage"]["updatedAt"].clone();
        watch
            .until(|frame| {
                let rows = frame["data"].as_array().unwrap();
                assert!(rows.iter().all(|row| row["provider"] == "zai"), "{frame}");
                rows.first()
                    .is_some_and(|row| row["usage"]["updatedAt"] != first_observed)
            })
            .await;
        loop {
            let line = diagnostics.next_line().await.unwrap().unwrap();
            if line.contains("[quota] zai") && line.contains("85% threshold reached") {
                break;
            }
        }
    })
    .await
    .expect(
        "healthy observations, a second poll and quota alerts must not await a stalled provider",
    );
    assert!(healthy_calls.load(Ordering::SeqCst) >= 2);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/user/credits")
            .count(),
        1,
        "a pending provider must not accumulate overlapping requests"
    );
    let history = rusqlite::Connection::open_with_flags(
        home.join("data/usage-history.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let detections: i64 = history
        .query_row("SELECT COUNT(*) FROM quota_alert_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        detections, 1,
        "progressive snapshots must preserve alert cooldowns"
    );
    watch.interrupt().await;
}

async fn cooldown_accounts(home: &Path, server: &MockServer) -> Arc<AtomicUsize> {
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
        .mount(server)
        .await;
    for (key, balance) in [("wallet-a-key", "500"), ("wallet-b-key", "600")] {
        Mock::given(method("GET"))
            .and(path("/api/user/credits"))
            .and(header("Authorization", format!("Bearer {key}")))
            .respond_with(ResponseTemplate::new(200).insert_header("X-Credits-Remaining", balance))
            .mount(server)
            .await;
    }
    calls
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watch_preserves_accounts_and_healthy_progress_during_provider_cooldowns() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let server = MockServer::start().await;
    let calls = cooldown_accounts(home, &server).await;
    let mut watch = Watch::start(home, &server, "zai,kimik2", true, false);
    let first = watch
        .until(|frame| frame["data"].as_array().is_some_and(|rows| rows.len() == 3))
        .await;
    assert_eq!(first["data"].as_array().unwrap().len(), 3, "{first}");
    let observed = first["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "zai")
        .unwrap()["usage"]["updatedAt"]
        .clone();
    let failed = watch
        .until(|frame| frame["errors"].to_string().contains("cooldown"))
        .await;
    assert!(
        failed["errors"].to_string().contains("cooldown"),
        "{failed}"
    );
    let later = watch
        .until(|frame| {
            frame["data"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["provider"] == "kimik2"
                        && row["usage"]["updatedAt"]
                            != first["data"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .find(|first| {
                                    first["provider"] == row["provider"]
                                        && first["account"] == row["account"]
                                })
                                .unwrap()["usage"]["updatedAt"]
                })
            })
        })
        .await;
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
    assert_wallet_accounts_keep_polling(&mut watch, &server).await;
    watch.stop().await;
}

async fn assert_wallet_accounts_keep_polling(watch: &mut Watch, server: &MockServer) {
    let requests = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let requests = server.received_requests().await.unwrap();
            if requests
                .iter()
                .filter(|request| request.url.path() == "/api/user/credits")
                .count()
                >= 8
            {
                break requests;
            }
            let frame = watch.next().await;
            assert_eq!(frame["data"].as_array().unwrap().len(), 2, "{frame}");
            assert!(
                frame["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["provider"] == "kimik2")
            );
        }
    })
    .await
    .expect("healthy accounts must continue polling through the other provider's cooldown");
    assert!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/api/user/credits")
            .count()
            >= 8
    );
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
    let mut watch = Watch::start(home, &server, "zai", false, false);
    for _ in 0..2 {
        let failed = watch
            .until(|frame| frame["errors"].to_string().contains("cooldown"))
            .await;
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
    let mut watch = Watch::start(home, &server, "zai", false, false);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    replace_token(home, Provider::Zai, "work", "new-key");
    // A latest-state stream can coalesce retirement with the fresh result.
    // Every visible frame must still exclude the retired account's data.
    let current = watch
        .until(|frame| {
            let rows = frame["data"].as_array().unwrap();
            assert!(
                rows.iter()
                    .all(|row| row["usage"]["primary"]["usedPercent"] != 10.0),
                "superseded data was published: {frame}"
            );
            rows.first()
                .is_some_and(|row| row["usage"]["primary"]["usedPercent"] == 80.0)
        })
        .await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_policy_changes_cannot_publish_or_persist_an_in_flight_uncacheable_observation() {
    for replacement in [
        "[providers.kiro]\nstrategies = ['kiro-cli', 'api']\n",
        "[providers.kiro]\nstrategies = ['cli']\napi_base = 'https://changed.example.invalid'\n",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let config = home.join("config.toml");
        std::fs::write(&config, "[providers.kiro]\nstrategies = ['cli']\n").unwrap();
        // Native Kiro credentials cannot be fingerprinted for offline cache
        // reuse. Configuration must still distinguish successive requests.
        let mut watch = Watch::start_native_kiro(home);
        tokio::time::timeout(Duration::from_secs(10), async {
            while !home.join("first-request").is_file() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        std::fs::write(&config, replacement).unwrap();
        std::fs::write(home.join("release"), "continue").unwrap();
        // Coalescing may skip an intermediate selection-change diagnostic,
        // but it must never publish or save the old policy's observation.
        let current = watch
            .until(|frame| {
                let rows = frame["data"].as_array().unwrap();
                assert!(
                    rows.iter()
                        .all(|row| row["usage"]["primary"]["usedPercent"] != 10.0),
                    "old policy data was published: {frame}"
                );
                rows.first()
                    .is_some_and(|row| row["usage"]["primary"]["usedPercent"] == 80.0)
            })
            .await;
        assert_eq!(
            current["data"][0]["usage"]["primary"]["usedPercent"], 80.0,
            "{current}"
        );
        let history = rusqlite::Connection::open_with_flags(
            home.join("data/usage-history.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let obsolete: i64 = history
            .query_row(
                "SELECT COUNT(*) FROM usage_snapshots WHERE primary_used_pct=10",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(obsolete, 0, "old policy data must not reach history");
        watch.stop().await;
    }
}
