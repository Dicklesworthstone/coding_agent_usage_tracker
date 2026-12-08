//! Durable detections have the same read-only, paginated contract over MCP and HTTP.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};

const ACCOUNT: &str = "Work / Alpha+Beta%2F";
const DAY: &str = "2025-11-01";

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.0.path().join(relative)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .envs(std::env::var_os("SYSTEMROOT").map(|value| ("SYSTEMROOT", value)))
            .env("HOME", self.0.path())
            .env("USERPROFILE", self.0.path())
            .env("CAUT_DATA_DIR", self.path("data"))
            .env("CAUT_CONFIG_DIR", self.path("config"))
            .env("CAUT_CACHE_DIR", self.path("cache"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "off");
        command
    }

    fn database(&self) -> Connection {
        let path = self.path("data/usage-history.sqlite");
        let _store = caut::storage::HistoryStore::open(&path).unwrap();
        Connection::open(path).unwrap()
    }

    fn mcp(&self, requests: &[Value]) -> Vec<Value> {
        use std::io::Write;
        let mut child = self
            .command()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for request in requests {
            writeln!(input, "{request}").unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn page(&self, arguments: Value) -> Value {
        let replies = self.mcp(&[call(1, arguments)]);
        let result = &replies[0]["result"];
        assert_eq!(result["isError"], false, "{result}");
        let page = result["structuredContent"].clone();
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, page);
        assert_schema(&page);
        page
    }

    async fn monitor(&self) -> (tokio::process::Child, String) {
        use tokio::io::AsyncReadExt;
        let discovery = self.path("monitor.json");
        let mut command = self.command();
        command
            .args([
                "serve",
                "--provider",
                "claude",
                "--source",
                "local",
                "--interval",
                "3600",
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(&discovery)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = tokio::process::Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let address = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    let mut error = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        stderr.read_to_string(&mut error).await.unwrap();
                    }
                    panic!("alert monitor exited: {status}\n{error}");
                }
                if let Ok(bytes) = std::fs::read(&discovery)
                    && let Ok(info) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(port) = info["port"].as_u64()
                {
                    break format!("http://127.0.0.1:{port}");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the monitor must publish its listener");
        (child, address)
    }
}

fn call(id: u32, arguments: Value) -> Value {
    let mut request = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "caut_alerts"}});
    request["params"]["arguments"] = arguments;
    request
}

fn assert_schema(page: &Value) {
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/alert-history-output.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(page), "{page}");
}

fn clock() -> DateTime<Utc> {
    "2025-11-01T12:00:00Z".parse().unwrap()
}

fn insert_quota(connection: &Connection, id: i64, provider: &str, account: &str) {
    let observed = clock() - chrono::Duration::minutes(2);
    let alert = json!({
        "provider": provider, "source": "oauth", "account": account,
        "quota": "primary", "observedAt": observed, "usedPercent": 90.0,
        "resetsAt": clock() + chrono::Duration::hours(1),
        "condition": {"kind": "threshold", "percent": 85}
    });
    connection.execute(
        "INSERT INTO quota_alert_events (id, event_key, recorded_at_ms, observed_at_ms, provider, source, account, quota, kind, origin, document_version, alert_json)
         VALUES (?1, ?2, ?3, ?4, ?5, 'oauth', ?6, 'primary', 'threshold', 'watch', 1, ?7)",
        params![id, format!("event-{id}"), clock().timestamp_millis(), observed.timestamp_millis(), provider, account, alert.to_string()],
    ).unwrap();
}

fn insert_budget(connection: &Connection, id: i64, nanos: u32) {
    let event_id = format!("{id:064x}");
    let alert = json!({
        "eventId": event_id, "provider": null, "providers": ["claude", "codex"],
        "account": null, "health": "warning", "details": {
            "kind": "cost", "period": "daily", "startInclusive": "2025-11-01T00:00:00Z",
            "resetsAt": "2025-11-02T00:00:00Z", "limitUsd": 100.0, "knownCostUsd": 90.0,
            "spentUsd": 90.0, "remainingUsd": 10.0, "percentUsed": 90.0, "knownPercentUsed": 90.0,
            "coverageComplete": true, "pricedResponses": 10, "unpricedResponses": 0,
            "undatedResponses": 0, "logFiles": 1, "reachedThresholdPercent": 80
        }
    });
    connection.execute(
        "INSERT INTO budget_alert_events (id, event_id, detected_at_s, detected_at_ns, provider, providers_json, account, health, origin, document_version, alert_json)
         VALUES (?1, ?2, ?3, ?4, NULL, '[\"claude\",\"codex\"]', NULL, 'warning', 'daemon', 1, ?5)",
        params![id, event_id, clock().timestamp(), nanos, alert.to_string()],
    ).unwrap();
}

fn quota_query() -> Value {
    json!({"provider": "claude", "account": ACCOUNT, "kind": "threshold", "since": DAY, "until": DAY, "limit": 1})
}

#[test]
fn mcp_pages_ties_excludes_new_inserts_and_preserves_detection_times() {
    let fixture = Fixture::new();
    let connection = fixture.database();
    insert_quota(&connection, 1, "claude", ACCOUNT);
    insert_quota(&connection, 2, "claude", ACCOUNT);
    insert_quota(&connection, 3, "claude", "Personal");
    insert_quota(&connection, 4, "codex", ACCOUNT);
    let first = fixture.page(quota_query());
    assert_eq!(first["data"][0]["id"], 2);
    assert_eq!(first["data"][0]["detectedAt"], "2025-11-01T12:00:00Z");
    assert_eq!(first["data"][0]["observedAt"], "2025-11-01T11:58:00Z");
    assert_eq!(first["data"][0]["account"], ACCOUNT);
    assert_eq!(first["data"][0]["scopeKey"], Value::Null);
    assert_eq!(first["meta"]["runtime"], "mcp");
    assert_eq!(first["pagination"]["hasMore"], true);
    assert_eq!(first["storageAvailable"], true);
    assert_eq!(first["tableAvailable"], true);
    insert_quota(&connection, 5, "claude", ACCOUNT);
    let mut next = quota_query();
    next["cursor"] = first["pagination"]["nextCursor"].clone();
    let second = fixture.page(next.clone());
    assert_eq!(second["data"][0]["id"], 1);
    assert_eq!(second["pagination"]["hasMore"], false);
    assert_eq!(second["asOf"], first["asOf"]);
    assert_eq!(second["since"], first["since"]);
    assert_eq!(fixture.page(quota_query())["data"][0]["id"], 5);
    next["account"] = json!("Personal");
    let rejected = fixture.mcp(&[call(1, next)]);
    assert_eq!(rejected[0]["result"]["isError"], true);
    assert!(
        rejected[0]["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("does not match")
    );
}

#[test]
fn budget_pages_preserve_nanoseconds_and_include_aggregate_provider_membership() {
    let fixture = Fixture::new();
    let connection = fixture.database();
    insert_budget(&connection, 1, 100);
    insert_budget(&connection, 2, 200);
    let mut query =
        json!({"family": "budget", "provider": "codex", "since": DAY, "until": DAY, "limit": 1});
    let first = fixture.page(query.clone());
    assert_eq!(first["data"][0]["id"], 2);
    assert_eq!(
        first["data"][0]["detectedAt"],
        "2025-11-01T12:00:00.000000200Z"
    );
    assert_eq!(first["data"][0]["providers"], json!(["claude", "codex"]));
    query["cursor"] = first["pagination"]["nextCursor"].clone();
    assert_eq!(fixture.page(query)["data"][0]["id"], 1);
    let exact = fixture.page(json!({"family": "budget", "since": "2025-11-01T12:00:00.000000101Z", "until": "2025-11-01T12:00:00.000000200Z"}));
    assert_eq!(exact["data"].as_array().unwrap().len(), 1);
    assert_eq!(exact["data"][0]["id"], 2);
    let excluded =
        fixture.page(json!({"family": "budget", "provider": "gemini", "since": DAY, "until": DAY}));
    assert_eq!(excluded["data"], json!([]));
}

#[test]
fn empty_and_legacy_storage_remain_read_only_and_unavailable_is_explicit() {
    let fixture = Fixture::new();
    for family in ["quota", "budget"] {
        let page = fixture.page(json!({"family": family}));
        assert_eq!(page["data"], json!([]));
        assert_eq!(page["storageAvailable"], false);
        assert_eq!(page["tableAvailable"], false);
        assert_eq!(page["live"], false);
    }
    assert!(!fixture.path("data").exists());
    assert!(!fixture.path("config").exists());
    std::fs::create_dir(fixture.path("data")).unwrap();
    let database = fixture.path("data/usage-history.sqlite");
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch("CREATE TABLE legacy (value TEXT); INSERT INTO legacy VALUES ('keep');")
        .unwrap();
    drop(connection);
    let before = std::fs::read(&database).unwrap();
    for family in ["quota", "budget"] {
        let page = fixture.page(json!({"family": family}));
        assert_eq!(page["storageAvailable"], true);
        assert_eq!(page["tableAvailable"], false);
    }
    assert_eq!(std::fs::read(database).unwrap(), before);
}

#[test]
fn malformed_storage_is_redacted_and_submillisecond_lower_bounds_are_exact() {
    let fixture = Fixture::new();
    let connection = fixture.database();
    insert_quota(&connection, 1, "claude", ACCOUNT);
    let excluded = fixture.page(json!({"since": "2025-11-01T12:00:00.000000001Z", "until": DAY}));
    assert_eq!(excluded["data"], json!([]));
    connection
        .execute(
            "UPDATE quota_alert_events SET alert_json = ?",
            ["private-broken-document-secret"],
        )
        .unwrap();
    let replies = fixture.mcp(&[
        call(1, json!({"since": DAY, "until": DAY})),
        json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
    ]);
    let failed = replies.iter().find(|reply| reply["id"] == 1).unwrap();
    assert_eq!(failed["result"]["isError"], true);
    let error = failed["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap();
    assert!(error.contains("unavailable or contains invalid saved data"));
    assert!(!error.contains("private-broken"));
    assert!(!error.contains(&fixture.0.path().to_string_lossy().to_string()));
    assert_eq!(
        replies.iter().find(|reply| reply["id"] == 2).unwrap()["result"],
        json!({})
    );
}

#[tokio::test]
async fn http_shares_cursor_contract_and_rejects_invalid_requests() {
    let fixture = Fixture::new();
    let connection = fixture.database();
    insert_quota(&connection, 1, "claude", ACCOUNT);
    insert_quota(&connection, 2, "claude", ACCOUNT);
    let (mut child, address) = fixture.monitor().await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let query = [
        ("provider", "claude"),
        ("account", ACCOUNT),
        ("kind", "threshold"),
        ("since", DAY),
        ("until", DAY),
        ("limit", "1"),
    ];
    let mut url = reqwest::Url::parse(&format!("{address}/api/v1/alerts")).unwrap();
    url.query_pairs_mut().extend_pairs(query);
    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let page: Value = response.json().await.unwrap();
    assert_schema(&page);
    assert_eq!(page["meta"]["runtime"], "daemon");
    assert_eq!(page["data"][0]["id"], 2);
    let mut continuation = quota_query();
    continuation["cursor"] = page["pagination"]["nextCursor"].clone();
    let second = fixture.page(continuation);
    assert_eq!(second["data"][0]["id"], 1);
    assert_eq!(second["asOf"], page["asOf"]);
    for query in [
        "limit=0",
        "limit=1001",
        "limit=no",
        "limit=1&limit=2",
        "provider=both",
        "family=budget&kind=threshold",
        "account=%ZZ",
        "since=bad",
        "cursor=no",
        "path=other",
    ] {
        let response = client
            .get(format!("{address}/alerts?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{query}"
        );
    }
    let rejected = client
        .post(format!("{address}/alerts"))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(rejected.headers()["allow"], "GET");
    let mut command = fixture.command();
    command
        .args([
            "query",
            "alerts?provider=claude&since=2025-11-01&until=2025-11-01",
            "--pid-file",
        ])
        .arg(fixture.path("monitor.json"));
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let queried: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(queried["data"].as_array().unwrap().len(), 2);
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}
