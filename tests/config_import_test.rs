//! Exercise `CodexBar` preference import through the production configuration commands.

use assert_cmd::Command;
use serde_json::{Value, json};
use std::path::Path;
use tempfile::tempdir;

fn caut(config: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("caut"));
    cmd.env("CAUT_CONFIG", config);
    cmd
}

#[test]
fn import_merges_ordered_defaults_preserves_config_and_excludes_source_secrets() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("codexbar.json");
    let destination = dir.path().join("caut.toml");
    let fixture = json!({
        "version": 1,
        "providers": [
            {"id":"cursor","enabled":true,"apiKey":"unused-source-secret"},
            {"id":"opencode","enabled":true},
            {"id":"claude","cookieHeader":"unused-source-secret"},
            {"id":"opencodego","enabled":true},
            {"id":"moonshot","enabled":true}
        ],
        "hooks":{"executable":"unused-source-secret"}
    });
    std::fs::write(&source, fixture.to_string()).unwrap();
    std::fs::write(&destination, "# Settings for this host\n[providers.cursor]\ntimeout_seconds = 17\n[output]\ncolor = false\n[extra]\ncustom = true\n").unwrap();
    let run = || {
        caut(&destination)
            .args(["config", "import", "codexbar", "--json", "--file"])
            .arg(&source)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone()
    };
    let initial: Value = serde_json::from_slice(&run()).unwrap();
    assert_eq!(initial["enabled"], json!(["cursor", "opencode", "codex"]));
    assert_eq!(initial["disabled"], json!(["claude"]));
    assert_eq!(initial["skipped"], 2);
    assert_eq!(initial["changed"], true);
    let first = std::fs::read_to_string(&destination).unwrap();
    assert!(first.contains("# Settings for this host"));
    assert!(first.contains("[extra]\ncustom = true"));
    assert!(!first.contains("unused-source-secret"));
    let config = first.parse::<toml::Table>().unwrap();
    assert_eq!(
        config["providers"]["cursor"]["timeout_seconds"].as_integer(),
        Some(17)
    );
    assert_eq!(
        config["providers"]["default_providers"]
            .clone()
            .try_into::<Vec<String>>()
            .unwrap(),
        ["cursor", "claude", "opencode", "codex"]
    );
    assert_eq!(config["output"]["color"].as_bool(), Some(false));
    let repeated: Value = serde_json::from_slice(&run()).unwrap();
    assert_eq!(repeated["changed"], false);
    assert_eq!(std::fs::read_to_string(destination).unwrap(), first);
    assert_eq!(
        std::fs::read_to_string(source).unwrap(),
        fixture.to_string()
    );
}

#[test]
fn invalid_or_unsupported_input_leaves_the_destination_intact() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("source");
    let destination = dir.path().join("destination");
    let original = "[output]\ncolor = false\n";
    std::fs::write(&destination, original).unwrap();
    for invalid in [
        r#"{"version":2,"providers":[]}"#,
        r#"{"version":1,"providers":[{"id":"codex","enabled":"source-secret"}]}"#,
        r#"{"version":1,"providers":[{"id":"codex"},{"id":"codex"}]}"#,
    ] {
        std::fs::write(&source, invalid).unwrap();
        let output = caut(&destination)
            .env("CODEXBAR_CONFIG", &source)
            .args(["config", "import", "codexbar"])
            .assert()
            .failure()
            .get_output()
            .clone();
        assert!(!String::from_utf8_lossy(&output.stderr).contains("source-secret"));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), original);
    }
}

#[test]
fn an_all_disabled_import_does_not_fetch_builtin_providers() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("config.json");
    let destination = dir.path().join("caut.toml");
    std::fs::write(&source, r#"{"version":1,"providers":[{"id":"codex","enabled":false},{"id":"claude","enabled":false}]}"#).unwrap();
    caut(&destination)
        .env("CODEXBAR_CONFIG", source)
        .args(["config", "import", "codexbar"])
        .assert()
        .success();
    caut(&destination)
        .env_remove("CAUT_PROVIDERS")
        .args(["usage", "--offline"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "Every selected provider is disabled",
        ));
}
