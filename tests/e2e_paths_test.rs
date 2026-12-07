//! Application paths and global output configuration through the production CLI.

use assert_cmd::Command;
use chrono::Utc;
use predicates::prelude::*;
use serde_json::Value;
use std::path::Path;

#[allow(deprecated)]
fn isolated_command(root: &Path) -> Command {
    let mut command = Command::cargo_bin("caut").expect("caut binary");
    command
        .env("CAUT_CONFIG_DIR", root.join("custom config"))
        .env("CAUT_CACHE_DIR", root.join("custom cache"))
        .env("CAUT_DATA_DIR", root.join("custom data"))
        .env("NO_COLOR", "1")
        .env("RUST_LOG", "off");
    for name in [
        "CAUT_CONFIG",
        "CAUT_FORMAT",
        "CAUT_PRETTY",
        "CAUT_NO_COLOR",
        "CAUT_PROVIDERS",
        "CAUT_TIMEOUT",
        "CAUT_VERBOSE",
        "CAUT_LOG_FILE",
    ] {
        command.env_remove(name);
    }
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

#[test]
fn report_commands_share_file_and_environment_output_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("selected.toml");
    std::fs::write(
        &selected,
        "[output]\nformat = 'json'\npretty = true\ncolor = false\n",
    )
    .unwrap();

    for args in [
        ["accounts", "list"],
        ["switch", "log"],
        ["history", "patterns"],
    ] {
        let output = isolated_command(temp.path())
            .env("CAUT_CONFIG", &selected)
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["schemaVersion"], "caut.v1", "{args:?}");
        assert!(String::from_utf8_lossy(&output).lines().count() > 1);
        assert!(!output.contains(&b'\x1b'));
    }

    for cli_pretty in [false, true] {
        let mut command = isolated_command(temp.path());
        command
            .env("CAUT_CONFIG", &selected)
            .env("CAUT_PRETTY", "false")
            .args(["switch", "log"]);
        if cli_pretty {
            command.arg("--pretty");
        }
        let output = command.assert().success().get_output().stdout.clone();
        serde_json::from_slice::<Value>(&output).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output).lines().count() > 1,
            cli_pretty
        );
    }
}

#[test]
fn explicit_global_formats_override_environment_and_file_defaults() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("selected.toml");
    std::fs::write(&selected, "[output]\nformat = 'json'\n").unwrap();

    isolated_command(temp.path())
        .env("CAUT_CONFIG", &selected)
        .env("CAUT_FORMAT", "md")
        .args(["switch", "log"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("# Account switch history"));

    for env_format in ["json", "md", "invalid"] {
        isolated_command(temp.path())
            .env("CAUT_CONFIG", &selected)
            .env("CAUT_FORMAT", env_format)
            .args(["switch", "log", "--format", "human"])
            .assert()
            .success()
            .stdout(predicate::str::starts_with("Account switch history"));
    }
    isolated_command(temp.path())
        .env("CAUT_CONFIG", &selected)
        .env("CAUT_FORMAT", "human")
        .args(["switch", "log", "--format", "md"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("# Account switch history"));

    for flags in [&["--format", "json"][..], &["--format", "human", "--json"]] {
        let output = isolated_command(temp.path())
            .env("CAUT_CONFIG", &selected)
            .env("CAUT_FORMAT", "invalid")
            .args(["switch", "log"])
            .args(flags)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap()["schemaVersion"],
            "caut.v1"
        );
    }
}

#[test]
fn errors_use_the_same_output_defaults_as_successful_reports() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("selected.toml");
    std::fs::write(&selected, "[output]\nformat = 'json'\n").unwrap();
    let output = isolated_command(temp.path())
        .env("CAUT_CONFIG", &selected)
        .args(["cost", "--provider", "zai"])
        .assert()
        .failure()
        .get_output()
        .clone();
    assert_eq!(output.stdout, [] as [u8; 0]);
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert!(error["message"].as_str().unwrap().contains("cost scanning"));

    // An invalid provider policy must still report its failure in the file's
    // selected format, without losing the formatting during validation.
    std::fs::write(
        &selected,
        "[providers]\ndefault_providers = ['invalid-provider']\n[output]\nformat = 'json'\n",
    )
    .unwrap();
    let output = isolated_command(temp.path())
        .env("CAUT_CONFIG", &selected)
        .args(["usage", "--offline"])
        .assert()
        .failure()
        .get_output()
        .stderr
        .clone();
    let error: Value = serde_json::from_slice(&output).unwrap();
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("invalid-provider")
    );
}

#[test]
fn tui_rejects_invalid_provider_selection_before_terminal_setup() {
    let temp = tempfile::tempdir().unwrap();
    for command in ["usage", "dashboard"] {
        for cli_selection in [true, false] {
            let mut invocation = isolated_command(temp.path());
            invocation
                .arg(command)
                .arg("--json")
                .timeout(std::time::Duration::from_secs(10));
            if command == "usage" {
                invocation.arg("--tui");
            }
            if cli_selection {
                invocation.args(["--provider", "invalid-provider"]);
            } else {
                invocation.env("CAUT_PROVIDERS", "invalid-provider");
            }
            let output = invocation.assert().failure().get_output().clone();
            assert_eq!(output.stdout, [] as [u8; 0]);
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert!(
                error["message"]
                    .as_str()
                    .unwrap()
                    .contains("invalid-provider"),
                "{command} must report the invalid selection before terminal initialization"
            );
        }
    }
}

#[test]
fn broken_output_configuration_keeps_recovery_and_protocol_commands_available() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("broken.toml");
    std::fs::write(&selected, "this is not valid TOML [[[").unwrap();
    let broken_config_command = || {
        let mut command = isolated_command(temp.path());
        command
            .env("CAUT_CONFIG", &selected)
            .env("CAUT_FORMAT", "invalid");
        command
    };

    broken_config_command().assert().success();
    broken_config_command()
        .args(["config", "path"])
        .assert()
        .success()
        .stdout(predicate::str::contains(selected.to_string_lossy()));
    broken_config_command()
        .args(["prompt", "--install", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("caut prompt"));

    broken_config_command()
        .args(["alerts", "export", "--export-format", "csv"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("id,recorded_at,observed_at,"));
    let output = broken_config_command()
        .args(["alerts", "export", "--export-format", "json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let exported: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(exported["command"], "alerts export");
    assert_eq!(exported["alerts"], serde_json::json!([]));

    let output = broken_config_command()
        .args(["doctor", "--local", "--json"])
        .output()
        .unwrap();
    let diagnostic: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        diagnostic
            .to_string()
            .contains("Failed to load or validate")
    );

    let output = broken_config_command()
        .arg("mcp")
        .write_stdin(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
        )
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let initialized: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");

    let budget_file = temp.path().join("separate-budget.toml");
    broken_config_command()
        .args(["budget", "init", "--json", "--config"])
        .arg(&budget_file)
        .assert()
        .success();
    assert!(budget_file.is_file());

    broken_config_command()
        .args(["config", "init", "--force"])
        .assert()
        .success();
    assert!(
        std::fs::read_to_string(selected)
            .unwrap()
            .contains("[output]")
    );
}
