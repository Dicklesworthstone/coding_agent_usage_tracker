//! Public service checks are independent of provider credentials and usage storage.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::tempdir;

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_caut"))
        .arg("status")
        .args(args)
        .env("CAUT_CACHE_DIR", root.join("cache"))
        .env("CAUT_CONFIG_DIR", root.join("config"))
        .env("CAUT_DATA_DIR", root.join("data"))
        .output()
        .unwrap()
}

fn seed(root: &Path, provider: &str, indicator: &str) {
    let directory = root.join("cache/status");
    fs::create_dir_all(&directory).unwrap();
    let payload = json!({
        "url": "https://example.org",
        "description": "Public incident | details",
        "updatedAt": "2026-01-01T00:00:00Z",
        "indicator": indicator,
    });
    fs::write(
        directory.join(format!("{provider}-v1.json")),
        payload.to_string(),
    )
    .unwrap();
}

#[test]
fn cached_status_drives_output_and_exit_codes_without_credentials() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    for (indicator, expected) in [
        ("none", 0),
        ("unknown", 3),
        ("maintenance", 1),
        ("minor", 1),
        ("major", 2),
        ("critical", 2),
    ] {
        seed(root, "claude", indicator);
        let out = run(root, &["claude", "--quiet"]);
        assert_eq!(out.status.code(), Some(expected));
        assert_eq!(out.stdout.as_slice(), b"");
    }
    seed(root, "codex", "unknown");
    let output = run(root, &["both", "--json"]);
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schemaVersion"], "caut.v1");
    assert_eq!(report["command"], "status");
    let rows = &report["data"];
    assert_eq!(rows[0]["provider"], "codex");
    assert_eq!(rows[1]["provider"], "claude");
    assert_eq!(rows[1]["status"]["indicator"], "critical");
    assert_eq!(rows[1]["status"]["updatedAt"], "2026-01-01T00:00:00Z");
    let md = run(root, &["claude", "--format", "md"]);
    assert!(
        String::from_utf8(md.stdout)
            .unwrap()
            .contains("incident \\| details")
    );
    assert!(!root.join("config").exists());
    assert!(!root.join("data").exists());
}

#[test]
fn provider_without_a_feed_is_explicitly_unknown() {
    let temp = tempdir().unwrap();
    let out = run(temp.path(), &["kimik2", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        rows["data"],
        json!([{"provider": "kimik2", "status": null}])
    );
    assert!(!temp.path().join("cache").exists());
}
