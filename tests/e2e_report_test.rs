//! Period comparisons use real native parsing, retention and pricing through the CLI.

use std::path::PathBuf;
use std::process::{Command, Output};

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
