//! Period comparisons use real native parsing, retention and pricing through the CLI.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::{Value, json};

struct Fixture {
    directory: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        for name in ["config", "cache", "data"] {
            std::fs::create_dir(directory.path().join(name)).unwrap();
        }
        Self { directory }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.directory.path().join(relative)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            // Windows socket initialization needs this even in an isolated environment.
            .envs(std::env::var_os("SYSTEMROOT").map(|value| ("SYSTEMROOT", value)))
            .env("HOME", self.directory.path())
            .env("USERPROFILE", self.directory.path())
            .env("CAUT_CONFIG_DIR", self.path("config"))
            .env("CAUT_CACHE_DIR", self.path("cache"))
            .env("CAUT_DATA_DIR", self.path("data"))
            .env("CLAUDE_CONFIG_DIR", self.path("claude"))
            .env("CODEX_HOME", self.path("codex"))
            .env("GEMINI_CLI_HOME", self.path("gemini"))
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "off");
        command
    }

    fn write(&self, relative: &str, records: &[Value]) {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut contents = String::new();
        for record in records {
            contents.push_str(&record.to_string());
            contents.push('\n');
        }
        std::fs::write(path, contents).unwrap();
    }

    fn report(&self, extra: &[&str]) -> Output {
        let output = self
            .command()
            .args([
                "report",
                "--provider",
                "claude",
                "--since",
                "2025-01-02",
                "--until",
                "2025-01-02",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn json(&self, extra: &[&str]) -> Value {
        let mut args = vec!["--json"];
        args.extend(extra);
        let output = self.report(&args);
        assert!(!output.stdout.contains(&b'\x1b'));
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn projects(&self) -> Value {
        let output = self
            .command()
            .args([
                "session",
                "--provider",
                "claude",
                "--by-project",
                "--json",
                "--since",
                "2025-01-02T00:00:00Z",
                "--until",
                "2025-01-03T00:00:00Z",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn monitor(&self) -> (tokio::process::Child, String) {
        use std::process::Stdio;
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
                    panic!("report monitor exited: {status}\n{error}");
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
        .expect("the report monitor must publish its listener");
        (child, address)
    }
}

fn comparison_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            receipt(
                "previous",
                Some("2025-01-01T12:00:00Z"),
                "claude-sonnet-4-5",
                100_000,
            ),
            receipt(
                "current",
                Some("2025-01-02T12:00:00Z"),
                "claude-sonnet-4-5",
                200_000,
            ),
            receipt(
                "unknown",
                Some("2025-01-02T13:00:00Z"),
                "unpriced-model",
                1_000,
            ),
        ],
    );
    fixture
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_reports_share_cli_evidence_without_reusing_another_requested_period() {
    let fixture = comparison_fixture();
    let cli = fixture.json(&[]);
    let (mut monitor, address) = fixture.monitor().await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let route = "/api/v1/report?since=2025-01-02&until=2025-01-02";
    let response = client
        .get(format!("{address}{route}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let first: Value = response.json().await.unwrap();
    assert_eq!(first["meta"]["runtime"], "daemon");
    assert_eq!(first["command"], "report");
    for field in [
        "current",
        "previous",
        "comparison",
        "coverage",
        "providerComparisons",
    ] {
        assert_eq!(first["data"][0][field], cli["data"][0][field], "{field}");
    }
    let repeated: Value = client
        .get(format!("{address}{route}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        repeated, first,
        "identical reads share the completed report and asOf"
    );

    let earlier: Value = client
        .get(format!(
            "{address}/report?since=2025-01-01&until=2025-01-01"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        earlier["data"][0]["current"]["totals"]["totalTokens"],
        100_000
    );
    assert_eq!(
        earlier["data"][0]["current"]["period"]["startInclusive"],
        "2025-01-01T00:00:00Z"
    );
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    let validator = jsonschema::validator_for(&schema).unwrap();
    assert!(validator.is_valid(&first));
    assert!(validator.is_valid(&earlier));

    assert_report_http_errors(&client, &address).await;
    let mut command = fixture.command();
    command
        .args([
            "query",
            "report?since=2025-01-02&until=2025-01-02",
            "--pid-file",
        ])
        .arg(fixture.path("monitor.json"));
    let queried = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    assert!(
        queried.status.success(),
        "{}",
        String::from_utf8_lossy(&queried.stderr)
    );
    let queried: Value = serde_json::from_slice(&queried.stdout).unwrap();
    assert_eq!(queried["data"][0]["current"], first["data"][0]["current"]);
    monitor.kill().await.unwrap();
    monitor.wait().await.unwrap();
}

async fn assert_report_http_errors(client: &reqwest::Client, address: &str) {
    for (query, status) in [
        ("period=week&period=month", reqwest::StatusCode::BAD_REQUEST),
        (
            "period=month&since=2025-01-01",
            reqwest::StatusCode::BAD_REQUEST,
        ),
        ("provider=codex", reqwest::StatusCode::NOT_FOUND),
        ("limit=1001", reqwest::StatusCode::BAD_REQUEST),
    ] {
        let response = client
            .get(format!("{address}/report?{query}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{query}");
    }
    let response = client
        .post(format!("{address}/api/v1/report"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()["allow"], "GET");
}

fn receipt(id: &str, timestamp: Option<&str>, model: &str, input: i64) -> Value {
    let mut value = json!({
        "sessionId": "resumed-session",
        "type": "assistant",
        "message": {
            "id": id,
            "model": model,
            "usage": { "input_tokens": input, "output_tokens": 0 }
        }
    });
    if let Some(timestamp) = timestamp {
        value["timestamp"] = json!(timestamp);
    }
    value
}

fn assert_dollars(actual: &Value, expected: f64) {
    assert!(
        (actual.as_f64().unwrap() - expected).abs() < 1e-9,
        "{actual} != {expected}"
    );
}

#[test]
fn projects_follow_response_context_across_resumed_sessions_periods_and_log_rotation() {
    let fixture = Fixture::new();
    let project_receipt = |id, timestamp, input, project| {
        let mut receipt = receipt(id, Some(timestamp), "claude-sonnet-4-5", input);
        receipt["cwd"] = json!(project);
        receipt
    };
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            project_receipt(
                "previous",
                "2025-01-01T12:00:00Z",
                100_000,
                "/work/previous",
            ),
            project_receipt("alpha", "2025-01-02T00:00:00Z", 200_000, "/work/alpha"),
            project_receipt("beta", "2025-01-02T12:00:00Z", 300_000, "/work/beta"),
            project_receipt("future", "2025-01-03T00:00:00Z", 9_000_000, "/work/future"),
        ],
    );
    // A copied receipt without context may fill counters, but cannot erase
    // the original response's observed working directory.
    fixture.write(
        "claude/projects/copy/partial.jsonl",
        &[receipt(
            "alpha",
            Some("2025-01-02T00:00:00Z"),
            "claude-sonnet-4-5",
            200_000,
        )],
    );
    for _ in 0..2 {
        let report = fixture.json(&[]);
        let current = &report["data"][0]["current"];
        assert_eq!(current["projectAttributionComplete"], true);
        assert_eq!(current["projects"].as_array().unwrap().len(), 2);
        assert_eq!(current["totals"]["sessionCount"], 1);
        assert_eq!(current["totals"]["responseCount"], 2);
        assert_dollars(&current["totals"]["knownCostUsd"], 1.5);
        assert_eq!(current["projects"][0]["projectPath"], "/work/beta");
        assert_dollars(&current["projects"][0]["totals"]["knownCostUsd"], 0.9);
        assert_eq!(current["projects"][1]["projectPath"], "/work/alpha");
        assert_dollars(&current["projects"][1]["totals"]["knownCostUsd"], 0.6);
        assert_eq!(
            report["data"][0]["previous"]["projects"][0]["projectPath"],
            "/work/previous"
        );
        let session = fixture.projects();
        assert_eq!(session["projectAttributionComplete"], true);
        assert_eq!(session["sessions"][0]["project_attribution"], "mixed");
        assert!(session["sessions"][0]["project_path"].is_null());
        assert_eq!(session["projects"].as_array().unwrap().len(), 2);
        assert_eq!(session["totals"]["sessionCount"], 1);
        for (index, tokens, dollars) in [(0, 300_000, 0.9), (1, 200_000, 0.6)] {
            assert_eq!(session["projects"][index]["sessionCount"], 1);
            assert_eq!(session["projects"][index]["totalInputTokens"], tokens);
            assert_dollars(&session["projects"][index]["totalCostUsd"], dollars);
            assert_eq!(session["projects"][index]["coverageComplete"], true);
        }
    }
    let limited = fixture.json(&["--limit", "1"]);
    assert_eq!(limited["data"][0]["current"]["omittedProjects"], 1);
    assert_dollars(
        &limited["data"][0]["current"]["totals"]["knownCostUsd"],
        1.5,
    );
    std::fs::rename(
        fixture.path("claude/projects"),
        fixture.path("rotated-projects"),
    )
    .unwrap();
    let retained = fixture.json(&[]);
    assert_eq!(
        retained["data"][0]["current"]["projects"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        retained["data"][0]["current"]["projectAttributionComplete"],
        true
    );
    assert_eq!(
        retained["data"][0]["current"]["projects"][0]["totals"]["coverageComplete"],
        false
    );
    assert_dollars(
        &retained["data"][0]["current"]["totals"]["knownCostUsd"],
        1.5,
    );
    assert_dollars(&fixture.projects()["projects"][0]["totalCostUsd"], 0.9);
}

#[test]
fn missing_and_conflicting_project_evidence_remains_unknown_without_losing_total_spending() {
    let fixture = Fixture::new();
    let mut conflict = receipt(
        "conflict",
        Some("2025-01-02T10:00:00Z"),
        "claude-sonnet-4-5",
        100_000,
    );
    conflict["cwd"] = json!("/work/alpha");
    let mut known = receipt(
        "known",
        Some("2025-01-02T11:00:00Z"),
        "claude-sonnet-4-5",
        200_000,
    );
    known["cwd"] = json!("/work/known|project\n\u{001b}[31m");
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            receipt(
                "unknown",
                Some("2025-01-02T09:00:00Z"),
                "claude-sonnet-4-5",
                70_000,
            ),
            conflict.clone(),
            known,
        ],
    );
    conflict["cwd"] = json!("/work/beta");
    fixture.write("claude/projects/copy/replay.jsonl", &[conflict]);
    let report = fixture.json(&[]);
    let current = &report["data"][0]["current"];
    assert_eq!(current["totals"]["coverageComplete"], true);
    assert_eq!(current["projectAttributionComplete"], false);
    assert_eq!(current["totals"]["responseCount"], 3);
    assert_eq!(current["totals"]["totalTokens"], 370_000);
    assert_dollars(&current["totals"]["knownCostUsd"], 1.11);
    let projects = current["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 3);
    assert_eq!(projects[0]["attribution"], "known");
    assert_eq!(projects[1]["attribution"], "ambiguous");
    assert_eq!(projects[2]["attribution"], "unknown");
    assert!(projects[1]["projectPath"].is_null());
    assert!(projects[2]["projectPath"].is_null());
    assert!(
        projects
            .iter()
            .all(|row| row["totals"]["coverageComplete"] == false)
    );
    let session = fixture.projects();
    assert_eq!(session["coverageComplete"], true);
    assert_eq!(session["projectAttributionComplete"], false);
    assert_eq!(session["sessions"][0]["project_attribution"], "ambiguous");
    assert_eq!(session["projects"].as_array().unwrap().len(), 3);
    assert_dollars(&session["totals"]["totalCostUsd"], 1.11);
    for format in ["human", "md"] {
        let output = fixture.report(&["--format", format]);
        let rendered = String::from_utf8(output.stdout).unwrap();
        assert!(rendered.contains("Projects in reported period"));
        assert!(rendered.contains("Unknown project (conflicting evidence)"));
        assert!(rendered.contains("≥$0.600000"));
        assert!(!rendered.contains('\x1b'));
        if format == "md" {
            assert!(rendered.contains("/work/known\\|project"));
        }
    }
    let limited = fixture.json(&["--limit", "1"]);
    assert_eq!(limited["data"][0]["current"]["omittedProjects"], 2);
    assert_dollars(
        &limited["data"][0]["current"]["totals"]["knownCostUsd"],
        1.11,
    );
}

#[test]
fn report_reconciles_replays_before_period_filtering_and_preserves_partial_prices() {
    let fixture = Fixture::new();
    let current = receipt(
        "current",
        Some("2025-01-02T00:00:00Z"),
        "claude-sonnet-4-5",
        200_000,
    );
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            receipt(
                "previous",
                Some("2025-01-01T23:59:59Z"),
                "claude-sonnet-4-5",
                100_000,
            ),
            current.clone(),
            receipt(
                "unpriced",
                Some("2025-01-02T12:00:00Z"),
                "future-model",
                1_000,
            ),
            receipt(
                "exclusive-end",
                Some("2025-01-03T00:00:00Z"),
                "claude-sonnet-4-5",
                9_000_000,
            ),
        ],
    );
    fixture.write("claude/projects/replayed/copy.jsonl", &[current]);

    for _ in 0..2 {
        let value = fixture.json(&["--limit", "1"]);
        assert_eq!(value["command"], "report");
        assert_eq!(value["data"].as_array().unwrap().len(), 1);
        let data = &value["data"][0];
        assert_eq!(data["asOf"], value["generatedAt"]);
        assert_eq!(
            data["current"]["period"]["startInclusive"],
            "2025-01-02T00:00:00Z"
        );
        assert_eq!(
            data["current"]["period"]["endExclusive"],
            "2025-01-03T00:00:00Z"
        );
        assert_eq!(
            data["previous"]["period"]["startInclusive"],
            "2025-01-01T00:00:00Z"
        );
        assert_eq!(data["current"]["totals"]["sessionCount"], 1);
        assert_eq!(data["current"]["totals"]["responseCount"], 2);
        assert_eq!(data["current"]["totals"]["totalTokens"], 201_000);
        assert_eq!(data["current"]["totals"]["unpricedTokens"], 1_000);
        assert_eq!(data["current"]["totals"]["coverageComplete"], true);
        assert_eq!(data["current"]["totals"]["pricingComplete"], false);
        assert_dollars(&data["current"]["totals"]["knownCostUsd"], 0.6);
        assert_dollars(&data["previous"]["totals"]["knownCostUsd"], 0.3);
        assert_eq!(data["comparison"]["totalTokens"]["delta"], 101_000);
        assert!(data["comparison"]["costUsd"]["delta"].is_null());
        assert_eq!(data["comparison"]["costUsd"]["reason"], "unpricedUsage");
        assert_eq!(data["current"]["omittedModels"], 1);
        assert_eq!(data["current"]["models"][0]["model"], "claude-sonnet-4-5");

        let schema: Value =
            serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        assert!(validator.is_valid(&value));
        let mut invalid = value.clone();
        invalid["data"][0]["current"]["totals"]["totalTokens"] = json!(-1);
        assert!(!validator.is_valid(&invalid));
    }

    for format in ["human", "md"] {
        let output = fixture.report(&["--format", format]);
        let rendered = String::from_utf8(output.stdout).unwrap();
        assert!(rendered.contains("Usage report"));
        assert!(rendered.contains("≥$0.600000"));
        assert!(rendered.contains("unpriced usage"));
        assert!(rendered.contains("future-model"));
        assert!(!rendered.contains('\x1b'));
        if format == "md" {
            assert!(rendered.starts_with("# Usage report\n"));
            assert!(rendered.contains("| Metric | Reported | Previous | Change |"));
        }
    }
}

#[test]
fn retained_receipts_survive_log_rotation_without_claiming_complete_comparisons() {
    let fixture = Fixture::new();
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            receipt(
                "previous",
                Some("2025-01-01T12:00:00Z"),
                "claude-sonnet-4-5",
                100_000,
            ),
            receipt(
                "current",
                Some("2025-01-02T12:00:00Z"),
                "claude-sonnet-4-5",
                200_000,
            ),
        ],
    );
    let first = fixture.json(&[]);
    assert_dollars(&first["data"][0]["comparison"]["costUsd"]["delta"], 0.3);
    std::fs::rename(
        fixture.path("claude/projects/project/session.jsonl"),
        fixture.path("retired-session.jsonl"),
    )
    .unwrap();
    let later = fixture.json(&[]);
    let data = &later["data"][0];
    assert_eq!(data["current"]["totals"]["totalTokens"], 200_000);
    assert_dollars(&data["current"]["totals"]["knownCostUsd"], 0.6);
    assert_eq!(data["current"]["totals"]["coverageComplete"], false);
    assert_eq!(data["previous"]["totals"]["coverageComplete"], false);
    assert!(data["comparison"]["totalTokens"]["delta"].is_null());
    assert!(data["comparison"]["costUsd"]["delta"].is_null());
    assert_ne!(
        later["errors"].as_array().unwrap().as_slice(),
        [] as [Value; 0]
    );
}

#[test]
fn absent_empty_and_unreadable_roots_remain_unknown_while_clean_empty_periods_are_zero() {
    let absent = Fixture::new();
    let empty = Fixture::new();
    std::fs::create_dir_all(empty.path("claude/projects")).unwrap();
    let unreadable = Fixture::new();
    std::fs::create_dir_all(unreadable.path("claude")).unwrap();
    std::fs::write(unreadable.path("claude/projects"), "not a directory").unwrap();
    for fixture in [&absent, &empty, &unreadable] {
        let value = fixture.json(&[]);
        let data = &value["data"][0];
        for period in ["current", "previous"] {
            assert!(data[period]["totals"]["totalTokens"].is_null());
            assert!(data[period]["totals"]["knownCostUsd"].is_null());
            assert_eq!(data[period]["totals"]["coverageComplete"], false);
        }
        assert_ne!(
            value["errors"].as_array().unwrap().as_slice(),
            [] as [Value; 0]
        );
    }

    let known = Fixture::new();
    known.write(
        "claude/projects/project/session.jsonl",
        &[receipt(
            "outside",
            Some("2024-12-31T12:00:00Z"),
            "claude-sonnet-4-5",
            1_000,
        )],
    );
    let value = known.json(&[]);
    assert_eq!(value["data"][0]["current"]["totals"]["totalTokens"], 0);
    assert_dollars(&value["data"][0]["current"]["totals"]["knownCostUsd"], 0.0);
    assert_eq!(
        value["data"][0]["comparison"]["costUsd"]["reason"],
        "previousZero"
    );
}

#[test]
fn undated_records_and_damaged_sources_preserve_subtotals_without_entering_either_period() {
    let fixture = Fixture::new();
    fixture.write(
        "claude/projects/project/session.jsonl",
        &[
            receipt(
                "dated",
                Some("2025-01-02T12:00:00Z"),
                "claude-sonnet-4-5",
                1_000,
            ),
            receipt("undated", None, "claude-sonnet-4-5", 2_000),
        ],
    );
    std::fs::write(
        fixture.path("claude/projects/project/broken.jsonl"),
        "{broken\n",
    )
    .unwrap();
    let value = fixture.json(&[]);
    let data = &value["data"][0];
    assert_eq!(data["current"]["totals"]["totalTokens"], 1_000);
    assert_eq!(data["coverage"][0]["undatedUsage"]["responseCount"], 1);
    assert_eq!(data["coverage"][0]["undatedUsage"]["totalTokens"], 2_000);
    assert_eq!(data["current"]["totals"]["coverageComplete"], false);
    assert!(data["previous"]["totals"]["totalTokens"].is_null());
    assert!(data["comparison"]["totalTokens"]["delta"].is_null());
    assert!(value["errors"].as_array().unwrap().len() >= 2);
}

#[test]
fn report_rejects_ambiguous_periods_unsupported_providers_and_invalid_dates() {
    let fixture = Fixture::new();
    for arguments in [
        vec!["--period", "month", "--since", "2025-01-01"],
        vec!["--until", "2025-01-02"],
        vec!["--since", "2025-01-03", "--until", "2025-01-01"],
        vec!["--since", "3000-01-01"],
        vec!["--since", "not-a-date"],
        vec!["--provider", "cursor"],
        vec!["--limit", "0"],
    ] {
        let output = fixture
            .command()
            .arg("report")
            .args(&arguments)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{arguments:?}");
    }
}
