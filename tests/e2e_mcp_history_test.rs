//! Exercise saved-history MCP calls through the real stdio binary.

use std::path::Path;

use assert_cmd::Command;
use caut::core::models::RateWindow;
use caut::storage::{HistoryStore, SnapshotTrigger};
use caut::test_utils::make_test_provider_payload;
use chrono::{Duration, Utc};
use serde_json::{Value, json};

const LABEL: &str = "Work / Alpha+Beta%2F";

fn seed_history(home: &Path) {
    let store = HistoryStore::open(&home.join("data").join("usage-history.sqlite")).unwrap();
    let day = Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        - Duration::days(1);
    for (provider, key, label, used, hour) in [
        ("claude", "work", LABEL, 10.0, 1),
        ("claude", "work", LABEL, 30.0, 2),
        ("claude", "personal", "Personal", 95.0, 2),
        ("codex", "elsewhere", LABEL, 99.0, 2),
    ] {
        let mut payload = make_test_provider_payload(provider, "oauth");
        payload.account = Some(label.into());
        payload.usage.updated_at = day + Duration::hours(hour);
        payload.usage.primary = Some(RateWindow::new(used));
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, Some(key), None)
            .unwrap();
    }
}

fn history_request(id: u32, args: &Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": "caut_history", "arguments": args },
    })
}

fn run_mcp(home: &Path, requests: &[Value]) -> Vec<Value> {
    let input = requests
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let output = Command::new(env!("CARGO_BIN_EXE_caut"))
        .arg("mcp")
        .env("CAUT_DATA_DIR", home.join("data"))
        .env("CAUT_CONFIG_DIR", home.join("config"))
        .env("CAUT_CACHE_DIR", home.join("cache"))
        .env_remove("CAUT_CONFIG")
        .timeout(std::time::Duration::from_secs(15))
        .write_stdin(format!("{input}\n"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("stdout contains only JSON-RPC"))
        .collect()
}

fn response(replies: &[Value], id: u32) -> &Value {
    &replies.iter().find(|value| value["id"] == id).unwrap()["result"]
}

#[test]
fn stdio_history_reads_exact_accounts_and_resumes_pages_across_processes() {
    let temp = tempfile::tempdir().unwrap();
    seed_history(temp.path());
    let replies = run_mcp(
        temp.path(),
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            history_request(
                2,
                &json!({"provider": "claude", "account": LABEL, "limit": 1}),
            ),
            history_request(
                3,
                &json!({"provider": "claude", "account": LABEL, "resolution": "daily"}),
            ),
            json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
        ],
    );
    assert_eq!(replies.len(), 4);
    assert_eq!(response(&replies, 4), &json!({}));
    let tools = response(&replies, 1)["tools"].as_array().unwrap();
    let history = tools
        .iter()
        .find(|tool| tool["name"] == "caut_history")
        .unwrap();
    assert_eq!(history["annotations"]["readOnlyHint"], true);
    let result = response(&replies, 2);
    assert_eq!(result["isError"], false, "{result}");
    let first = &result["structuredContent"];
    assert_eq!(first["meta"]["runtime"], "mcp");
    assert_eq!(first["live"], false);
    assert_eq!(first["data"].as_array().unwrap().len(), 1);
    assert_eq!(first["data"][0]["accountLabel"], LABEL);
    assert_eq!(first["data"][0]["usage"]["primary"]["usedPercent"], 30.0);
    assert_eq!(first["pagination"]["hasMore"], true);
    let daily = response(&replies, 3);
    assert_eq!(daily["isError"], false, "{daily}");
    assert_eq!(
        daily["structuredContent"]["data"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        daily["structuredContent"]["data"][0]["averagePrimaryUsedPercent"],
        20.0
    );
    assert_eq!(
        daily["structuredContent"]["data"][0]["costUsd"],
        Value::Null
    );

    let next = run_mcp(
        temp.path(),
        &[history_request(
            5,
            &json!({
                "provider": "claude", "account": LABEL, "limit": 1,
                "cursor": first["pagination"]["nextCursor"],
            }),
        )],
    );
    let second = response(&next, 5);
    assert_eq!(second["isError"], false, "{second}");
    let second = &second["structuredContent"];
    assert_eq!(second["period"], first["period"]);
    assert_eq!(second["data"][0]["usage"]["primary"]["usedPercent"], 10.0);
    assert_eq!(second["pagination"]["hasMore"], false);
    let connection =
        rusqlite::Connection::open(temp.path().join("data").join("usage-history.sqlite")).unwrap();
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 4);
    assert!(!temp.path().join("monitor.json").exists());
    assert!(
        !temp
            .path()
            .join("config")
            .join("token-accounts.json")
            .exists()
    );
}

#[test]
fn stdio_history_empty_and_invalid_calls_do_not_create_database() {
    let temp = tempfile::tempdir().unwrap();
    let replies = run_mcp(
        temp.path(),
        &[
            history_request(1, &json!({})),
            history_request(2, &json!({"account": "Work"})),
        ],
    );
    assert_eq!(response(&replies, 1)["isError"], false);
    assert_eq!(
        response(&replies, 1)["structuredContent"]["storageAvailable"],
        false
    );
    assert_eq!(response(&replies, 2)["isError"], true);
    assert!(
        !temp
            .path()
            .join("data")
            .join("usage-history.sqlite")
            .exists()
    );
}
