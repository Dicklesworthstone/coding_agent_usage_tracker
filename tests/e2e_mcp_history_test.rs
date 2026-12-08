//! Exercise saved-history and period-report MCP calls through the real stdio binary.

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

fn command(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
    command
        .env_clear()
        .envs(std::env::var_os("SYSTEMROOT").map(|value| ("SYSTEMROOT", value)))
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CAUT_DATA_DIR", home.join("data"))
        .env("CAUT_CONFIG_DIR", home.join("config"))
        .env("CAUT_CACHE_DIR", home.join("cache"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("GEMINI_CLI_HOME", home.join("gemini"))
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off")
        .timeout(std::time::Duration::from_secs(15));
    command
}

fn run_mcp(home: &Path, requests: &[Value]) -> Vec<Value> {
    let input = requests
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let output = command(home)
        .arg("mcp")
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

fn analytics_request(id: u32, arguments: &Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "method":"tools/call",
           "params":{"name":"caut_account_analytics", "arguments":arguments}})
}

#[test]
fn stdio_account_analytics_compares_native_and_named_accounts_using_cli_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    seed_history(home);
    let now = Utc::now();
    let path = home.join("data/usage-history.sqlite");
    {
        let store = HistoryStore::open(&path).unwrap();
        let mut native = make_test_provider_payload("claude", "oauth");
        native.account = None;
        native.usage.identity.as_mut().unwrap().account_email = Some("native@example.org".into());
        native.usage.updated_at = now - Duration::seconds(15);
        native.usage.primary = Some(RateWindow::new(30.0));
        native.usage.secondary = None;
        store
            .record_fetch(&native, SnapshotTrigger::Periodic, None, None)
            .unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let since = (now - Duration::days(3)).to_rfc3339();
    let until = now.to_rfc3339();
    let args = json!({"provider":"claude", "since":since, "until":until, "min_remaining":60});
    let requests = [
        json!({"jsonrpc":"2.0", "id":1, "method":"tools/list"}),
        analytics_request(2, &args),
        analytics_request(3, &json!({"provider":"claude", "account":LABEL})),
    ];
    let replies = run_mcp(home, &requests);
    let tool = response(&replies, 1)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "caut_account_analytics")
        .unwrap();
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
    let result = response(&replies, 2);
    assert_eq!(result["isError"], false, "{result}");
    let report = &result["structuredContent"];
    assert!(
        jsonschema::validator_for(&tool["outputSchema"])
            .unwrap()
            .is_valid(report)
    );
    assert_eq!(report["accounts"].as_array().unwrap().len(), 3);
    let candidates = report["recommendations"].as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["label"], "native@example.org");
    assert_eq!(candidates[0]["tightestRemainingPercent"], 70.0);
    assert_eq!(candidates[0]["requiresLiveValidation"], true);
    let selected = &response(&replies, 3)["structuredContent"]["accounts"];
    assert_eq!(selected.as_array().unwrap().len(), 1);
    assert_eq!(selected[0]["label"], LABEL);
    assert_eq!(selected[0]["cohorts"][0]["observedConsumptionPoints"], 20.0);

    let cli = command(home)
        .args([
            "accounts",
            "analytics",
            "--provider",
            "claude",
            "--since",
            &since,
            "--until",
            &until,
            "--min-remaining",
            "60",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let mut cli: Value = serde_json::from_slice(&cli).unwrap();
    let mut actual = report.clone();
    cli.as_object_mut().unwrap().remove("generatedAt");
    actual.as_object_mut().unwrap().remove("generatedAt");
    assert_eq!(actual, cli);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn stdio_account_analytics_validates_filters_and_leaves_empty_history_untouched() {
    let temp = tempfile::tempdir().unwrap();
    let replies = run_mcp(
        temp.path(),
        &[
            analytics_request(1, &json!({})),
            analytics_request(2, &json!({"account":"absent"})),
            analytics_request(3, &json!({"days":0})),
            analytics_request(4, &json!({"scope":"model","window":"primary"})),
            analytics_request(5, &json!({"min_remaining":"30"})),
            analytics_request(6, &json!({"days":30,"since":"2025-01-01"})),
            analytics_request(7, &json!({"unknown":true})),
        ],
    );
    let empty = response(&replies, 1);
    assert_eq!(empty["isError"], false);
    assert_eq!(empty["structuredContent"]["accounts"], json!([]));
    assert_eq!(empty["structuredContent"]["recommendations"], json!([]));
    for id in 2..=7 {
        assert_eq!(response(&replies, id)["isError"], true, "id {id}");
    }
    assert!(!temp.path().join("data/usage-history.sqlite").exists());
}

#[test]
fn standalone_server_negotiates_and_reads_saved_history_over_stdio() {
    let temp = tempfile::tempdir().unwrap();
    seed_history(temp.path());
    let handshake = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": { "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "test", "version": "1" } }
    });
    let query = history_request(2, &json!({"provider":"claude", "account": LABEL}));
    let output = Command::new(env!("CARGO_BIN_EXE_caut-mcp"))
        .env("CAUT_DATA_DIR", temp.path().join("data"))
        .env("CAUT_CONFIG_DIR", temp.path().join("config"))
        .timeout(std::time::Duration::from_secs(10))
        .write_stdin(format!("{handshake}\n{query}\n"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let replies: Vec<Value> = std::str::from_utf8(&output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(response(&replies, 1)["protocolVersion"], "2025-06-18");
    let result = response(&replies, 2);
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["meta"]["runtime"], "mcp");
    let rows = result["structuredContent"]["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["accountLabel"] == LABEL));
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

fn seed_report_receipts(home: &Path) {
    let mut contents = String::new();
    for (id, timestamp, model, input) in [
        (
            "previous",
            "2025-01-01T12:00:00Z",
            "claude-sonnet-4-5",
            100_000,
        ),
        (
            "current",
            "2025-01-02T00:00:00Z",
            "claude-sonnet-4-5",
            200_000,
        ),
        ("unknown", "2025-01-02T12:00:00Z", "unknown-model", 1_000),
        (
            "excluded",
            "2025-01-03T00:00:00Z",
            "claude-sonnet-4-5",
            10_000,
        ),
    ] {
        contents.push_str(
            &json!({
                "sessionId": "resumed-session", "type": "assistant", "timestamp": timestamp,
                "message": {"id": id, "model": model,
                    "usage": {"input_tokens": input, "output_tokens": 0}}
            })
            .to_string(),
        );
        contents.push('\n');
    }
    let projects = home.join("claude").join("projects").join("fixture");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join("original.jsonl"), &contents).unwrap();
    std::fs::write(projects.join("replay.jsonl"), &contents).unwrap();
}

fn report_request(id: u32, arguments: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "caut_report", "arguments": arguments}})
}

fn report_arguments() -> Value {
    json!({"provider": "claude", "since": "2025-01-02", "until": "2025-01-02", "limit": 1})
}

#[test]
fn stdio_report_matches_cli_deduplicated_costs_and_advertised_schemas() {
    let temp = tempfile::tempdir().unwrap();
    seed_report_receipts(temp.path());
    let replies = run_mcp(
        temp.path(),
        &[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            report_request(2, &report_arguments()),
            json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}),
        ],
    );
    assert_eq!(replies.len(), 3);
    assert_eq!(response(&replies, 3), &json!({}));
    let definition = response(&replies, 1)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "caut_report")
        .unwrap();
    assert_eq!(definition["annotations"]["readOnlyHint"], true);
    let result = response(&replies, 2);
    assert_eq!(result["isError"], false, "{result}");
    let output = &result["structuredContent"];
    assert_eq!(output["command"], "report");
    assert_eq!(output["meta"]["runtime"], "mcp");
    assert_eq!(output["generatedAt"], output["data"][0]["asOf"]);
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, output);
    let native: Value =
        serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    for schema in [&definition["outputSchema"], &native] {
        let validator = jsonschema::validator_for(schema).unwrap();
        assert!(validator.is_valid(output), "{output}");
    }
    let report = &output["data"][0];
    assert_eq!(report["current"]["totals"]["responseCount"], 2);
    assert_eq!(report["current"]["totals"]["sessionCount"], 1);
    assert_eq!(report["current"]["totals"]["totalTokens"], 201_000);
    assert_eq!(report["current"]["totals"]["unpricedTokens"], 1_000);
    assert!(
        (report["current"]["totals"]["knownCostUsd"]
            .as_f64()
            .unwrap()
            - 0.60)
            .abs()
            < 1e-9
    );
    assert_eq!(report["current"]["omittedModels"], 1);
    assert_eq!(report["previous"]["totals"]["totalTokens"], 100_000);
    assert_eq!(report["comparison"]["totalTokens"]["delta"], 101_000);
    assert_eq!(report["comparison"]["costUsd"]["delta"], Value::Null);
    assert_eq!(report["comparison"]["costUsd"]["reason"], "unpricedUsage");
    let cli = command(temp.path())
        .args([
            "report",
            "--provider",
            "claude",
            "--since",
            "2025-01-02",
            "--until",
            "2025-01-02",
            "--limit",
            "1",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let cli: Value = serde_json::from_slice(&cli).unwrap();
    for key in [
        "current",
        "previous",
        "comparison",
        "providerComparisons",
        "coverage",
    ] {
        assert_eq!(report[key], cli["data"][0][key], "{key}");
    }
}

#[test]
fn stdio_report_retained_receipts_keep_subtotals_and_unknown_trends() {
    let temp = tempfile::tempdir().unwrap();
    seed_report_receipts(temp.path());
    let before = run_mcp(temp.path(), &[report_request(1, &report_arguments())]);
    assert_eq!(response(&before, 1)["isError"], false);
    std::fs::rename(
        temp.path().join("claude"),
        temp.path().join("archived-claude"),
    )
    .unwrap();
    let after = run_mcp(temp.path(), &[report_request(2, &report_arguments())]);
    let result = response(&after, 2);
    assert_eq!(result["isError"], false, "{result}");
    let output = &result["structuredContent"];
    let report = &output["data"][0];
    assert_eq!(report["current"]["totals"]["totalTokens"], 201_000);
    assert_eq!(report["current"]["totals"]["coverageComplete"], false);
    assert_eq!(report["comparison"]["totalTokens"]["delta"], Value::Null);
    assert_eq!(
        report["comparison"]["costUsd"]["reason"],
        "incompleteCoverage"
    );
    assert_ne!(
        output["errors"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
    assert_eq!(
        report["current"]["totals"]["knownCostUsd"],
        response(&before, 1)["structuredContent"]["data"][0]["current"]["totals"]["knownCostUsd"]
    );
}

#[test]
fn stdio_report_missing_sources_are_unknown_and_invalid_arguments_are_tool_errors() {
    let temp = tempfile::tempdir().unwrap();
    let replies = run_mcp(
        temp.path(),
        &[
            report_request(1, &json!({"since": "2025-01-02", "until": "2025-01-02"})),
            report_request(2, &json!({"provider": null})),
            report_request(3, &json!({"period": "week", "since": "2025-01-02"})),
            report_request(4, &json!({"path": "/other/receipts"})),
            json!({"jsonrpc": "2.0", "id": 5, "method": "ping"}),
        ],
    );
    assert_eq!(replies.len(), 5);
    assert_eq!(response(&replies, 5), &json!({}));
    let result = response(&replies, 1);
    assert_eq!(result["isError"], false, "{result}");
    let report = &result["structuredContent"]["data"][0];
    assert_eq!(report["coverage"].as_array().unwrap().len(), 2);
    assert_eq!(report["coverage"][0]["provider"], "claude");
    assert_eq!(report["coverage"][1]["provider"], "codex");
    assert_eq!(report["current"]["totals"]["totalTokens"], Value::Null);
    assert_eq!(report["current"]["totals"]["knownCostUsd"], Value::Null);
    assert_eq!(
        report["comparison"]["totalTokens"]["reason"],
        "incompleteCoverage"
    );
    for id in 2..=4 {
        assert_eq!(response(&replies, id)["isError"], true);
        assert!(response(&replies, id)["structuredContent"]["error"].is_string());
    }
}
