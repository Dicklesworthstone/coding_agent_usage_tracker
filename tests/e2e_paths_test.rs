//! Application directory overrides work through the CLI on every platform.

use assert_cmd::Command;
use chrono::Utc;
use predicates::prelude::*;
use std::path::Path;

#[allow(deprecated)]
fn isolated_command(root: &Path) -> Command {
    let mut command = Command::cargo_bin("caut").expect("caut binary");
    command
        .env("CAUT_CONFIG_DIR", root.join("custom config"))
        .env("CAUT_CACHE_DIR", root.join("custom cache"))
        .env("CAUT_DATA_DIR", root.join("custom data"))
        .env_remove("CAUT_CONFIG");
    command
}

#[test]
fn directory_overrides_control_configuration_and_cached_prompt_data() {
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("custom config").join("config.toml");

    isolated_command(temp.path())
        .args(["config", "init"])
        .assert()
        .success();
    assert!(config_path.is_file());
    isolated_command(temp.path())
        .args(["config", "path"])
        .assert()
        .success()
        .stdout(predicate::str::contains(config_path.to_string_lossy()));

    let cache_dir = temp.path().join("custom cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join("prompt-cache.json"),
        serde_json::json!({
            "cached_at": Utc::now(),
            "providers": [{
                "provider": "claude",
                "primary_pct": 37.0,
                "secondary_pct": null,
                "credits_remaining": null,
                "cost_today_usd": null
            }]
        })
        .to_string(),
    )
    .unwrap();
    isolated_command(temp.path())
        .args(["prompt", "--no-color", "--provider", "claude"])
        .assert()
        .success()
        .stdout("cl:37%");

    // The existing explicit file override still takes precedence over a
    // directory override, so portable layouts can also select another config.
    let explicit_config = temp.path().join("explicit.toml");
    isolated_command(temp.path())
        .env("CAUT_CONFIG", &explicit_config)
        .args(["config", "path"])
        .assert()
        .success()
        .stdout(predicate::str::contains(explicit_config.to_string_lossy()));
}
