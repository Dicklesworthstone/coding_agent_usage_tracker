//! Admission policy for a Gemini CLI process using an enrolled OAuth home.
//!
//! Native contract: google-gemini/gemini-cli at
//! `1ae374fd57f77d95d0860c506b7e0c235cc0e085`, `config/settings.ts`,
//! `config/sandboxConfig.ts`, `code_assist/oauth2.ts`, and `code_assist/server.ts`.
//! Settings remain native-owned. We require a normal Google login and refuse
//! incompatible policy instead of replacing a user's or administrator's settings.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{CautError, Result};

const MAX_SETTINGS_BYTES: u64 = 1_048_576;
const OAUTH_PERSONAL: &str = "oauth-personal";

// Gemini's dotenv loader fills only absent variables. Removing these variables
// would permit a project/home .env to restore a different login or provider.
const EMPTY_AUTH_ENV: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GEMINI_ACCESS_TOKEN",
    "GOOGLE_CLOUD_ACCESS_TOKEN",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_GENAI_USE_GCA",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GEMINI_CLI_USE_COMPUTE_ADC",
    "CLOUD_SHELL",
    "_GEMINI_USER_GCP_PROJECT",
    "GEMINI_CLI_AUTH_OVERRIDE",
    "GEMINI_FORCE_ENCRYPTED_FILE_STORAGE",
    "GEMINI_CLI_CUSTOM_HEADERS",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
];

pub(super) struct LaunchPolicy {
    cwd: PathBuf,
    system_settings: PathBuf,
    system_defaults: PathBuf,
    files: Vec<FileEvidence>,
}

// Settings and .env contents can contain secrets. Retain only their digests and
// resolved file paths for the final admission check, never their values.
#[derive(PartialEq, Eq)]
struct FileEvidence {
    source: PathBuf,
    target: Option<PathBuf>,
    digest: Option<[u8; 32]>,
}

impl LaunchPolicy {
    pub(super) fn load(home: &Path) -> Result<Self> {
        validate_sandbox_environment()?;
        let cwd = std::env::current_dir()?.canonicalize()?;
        let system_settings = environment_path(
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
            default_system_settings(),
            &cwd,
        );
        let system_defaults = environment_path(
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
            system_settings
                .parent()
                .unwrap_or(&cwd)
                .join("system-defaults.json"),
            &cwd,
        );
        let user_settings = home.join(".gemini/settings.json");
        let mut settings = vec![system_defaults.clone(), user_settings.clone()];
        if cwd != home {
            settings.push(cwd.join(".gemini/settings.json"));
        }
        settings.push(system_settings.clone());
        let mut files = Vec::new();
        for path in settings {
            let (evidence, content) = FileEvidence::read(&path)?;
            let is_user = path == user_settings;
            if let Some(content) = content {
                validate_settings(&parse_settings(&content)?, is_user)?;
            } else if is_user {
                return Err(policy_error(
                    "the linked home needs .gemini/settings.json with security.auth.selectedType set to oauth-personal; sign in with Gemini CLI in that home first",
                ));
            }
            files.push(evidence);
        }
        // --ignore-env still loads .gemini/.env and home .env. Check all possible
        // candidates, including untrusted workspace files, without loading them
        // into caut's environment or trying to reproduce Gemini's trust policy.
        let mut env_paths = Vec::new();
        for directory in cwd.ancestors().chain(std::iter::once(home)) {
            for name in [".gemini/.env", ".env"] {
                let path = directory.join(name);
                if !env_paths.contains(&path) {
                    env_paths.push(path);
                }
            }
        }
        for path in env_paths {
            let (evidence, content) = FileEvidence::read(&path)?;
            if content.as_deref().is_some_and(has_sandbox_definition) {
                return Err(policy_error(
                    "a native .env file configures a sandbox; account-bound launch currently requires a local Gemini process",
                ));
            }
            files.push(evidence);
        }
        Ok(Self {
            cwd,
            system_settings,
            system_defaults,
            files,
        })
    }

    pub(super) fn verify(&self) -> Result<()> {
        validate_sandbox_environment()?;
        if std::env::current_dir()?.canonicalize()? != self.cwd {
            return Err(policy_error(
                "the working directory changed; retry the launch",
            ));
        }
        for before in &self.files {
            if FileEvidence::read(&before.source)?.0 != *before {
                return Err(policy_error(
                    "native settings or environment files changed while preparing the launch; retry the launch",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn command(
        &self,
        executable: &Path,
        home: &Path,
        project: Option<&str>,
        arguments: &[OsString],
    ) -> Command {
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .current_dir(&self.cwd)
            .env("GEMINI_CLI_HOME", home)
            .env("GEMINI_CLI_SYSTEM_SETTINGS_PATH", &self.system_settings)
            .env("GEMINI_CLI_SYSTEM_DEFAULTS_PATH", &self.system_defaults)
            .env("GOOGLE_CLOUD_PROJECT", project.unwrap_or_default())
            .env("GOOGLE_CLOUD_PROJECT_ID", "")
            .env(
                "CODE_ASSIST_ENDPOINT",
                "https://cloudcode-pa.googleapis.com",
            )
            .env("CODE_ASSIST_API_VERSION", "v1internal")
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        for name in EMPTY_AUTH_ENV {
            command.env(name, "");
        }
        command
    }
}

fn policy_error(message: &str) -> CautError {
    CautError::Config(format!(
        "Cannot launch the selected Gemini account: {message}"
    ))
}

fn environment_path(name: &str, default: PathBuf, cwd: &Path) -> PathBuf {
    let path = std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map_or(default, PathBuf::from);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

fn default_system_settings() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/GeminiCli/settings.json")
    } else if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\gemini-cli\settings.json")
    } else {
        PathBuf::from("/etc/gemini-cli/settings.json")
    }
}

fn validate_sandbox_environment() -> Result<()> {
    let sandbox = std::env::var_os("SANDBOX").is_some_and(|value| !value.is_empty());
    let configured = std::env::var("GEMINI_SANDBOX")
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "false"
            )
        })
        .unwrap_or_else(|_| std::env::var_os("GEMINI_SANDBOX").is_some());
    if sandbox || configured {
        return Err(policy_error(
            "native sandbox routing is unsupported for account-bound launch; use a local Gemini process",
        ));
    }
    Ok(())
}

fn validate_settings(settings: &Value, is_user: bool) -> Result<()> {
    if !settings.is_object() {
        return Err(policy_error("native settings must be a JSON object"));
    }
    for pointer in ["/security", "/security/auth"] {
        if settings
            .pointer(pointer)
            .is_some_and(|value| !value.is_object())
        {
            return Err(policy_error(
                "native authentication settings must be JSON objects",
            ));
        }
    }
    if is_user
        && settings
            .pointer("/security/auth/selectedType")
            .and_then(Value::as_str)
            != Some(OAUTH_PERSONAL)
    {
        return Err(policy_error(
            "the linked home must already select security.auth.selectedType = oauth-personal; sign in with Gemini CLI in that home first",
        ));
    }
    for pointer in [
        "/security/auth/selectedType",
        "/security/auth/enforcedType",
        "/selectedAuthType",
    ] {
        if settings
            .pointer(pointer)
            .is_some_and(|value| value.as_str() != Some(OAUTH_PERSONAL))
        {
            return Err(policy_error(
                "native settings select or enforce a different authentication method; account-bound launch requires oauth-personal",
            ));
        }
    }
    for pointer in ["/security/auth/useExternal", "/useExternalAuth"] {
        if settings
            .pointer(pointer)
            .is_some_and(|value| !value.is_null() && value.as_bool() != Some(false))
        {
            return Err(policy_error(
                "native settings enable external authentication",
            ));
        }
    }
    for pointer in ["/tools/sandbox", "/sandbox"] {
        if settings.pointer(pointer).is_some_and(|value| {
            !value.is_null()
                && value.as_bool() != Some(false)
                && !matches!(value.as_str(), Some("" | "0" | "false"))
        }) {
            return Err(policy_error(
                "native settings require a sandbox; account-bound launch currently requires a local Gemini process",
            ));
        }
    }
    Ok(())
}

fn has_sandbox_definition(content: &[u8]) -> bool {
    // Match dotenv 17.1.0's CR normalization and JavaScript whitespace. In
    // particular, a UTF-8 BOM is whitespace in dotenv but not in Rust's trim.
    let normalized = String::from_utf8_lossy(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut offset = 0;
    normalized
        .split_inclusive(['\n', '\u{2028}', '\u{2029}'])
        .any(|original_line| {
            let start = offset;
            offset += original_line.len();
            let line = original_line.trim_start_matches(dotenv_whitespace);
            let line = line
                .strip_prefix("export")
                .filter(|suffix| suffix.starts_with(dotenv_whitespace))
                .unwrap_or(line)
                .trim_start_matches(dotenv_whitespace);
            ["SANDBOX", "GEMINI_SANDBOX"].iter().any(|name| {
                let Some(prefix) = line.get(..name.len()) else {
                    return false;
                };
                let matches = if cfg!(windows) {
                    prefix.eq_ignore_ascii_case(name)
                } else {
                    prefix == *name
                };
                // dotenv permits whitespace, including a newline, between a
                // key and '='. Inspect the original remainder after this key.
                let value_start = start + original_line.len() - line.len() + name.len();
                matches
                    && normalized.get(value_start..).is_some_and(|suffix| {
                        let suffix = suffix.trim_start_matches(dotenv_whitespace);
                        suffix.starts_with('=')
                            || suffix
                                .strip_prefix(':')
                                .is_some_and(|value| value.starts_with(dotenv_whitespace))
                    })
            })
        })
}

const fn dotenv_whitespace(value: char) -> bool {
    matches!(
        value,
        '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

impl FileEvidence {
    fn read(source: &Path) -> Result<(Self, Option<Vec<u8>>)> {
        let fail = || {
            policy_error(
                "a native settings or environment file is unreadable, nonregular, oversized, or changing",
            )
        };
        match fs::symlink_metadata(source) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((
                    Self {
                        source: source.to_path_buf(),
                        target: None,
                        digest: None,
                    },
                    None,
                ));
            }
            Err(_) => return Err(fail()),
            Ok(_) => {}
        }
        let target = source.canonicalize().map_err(|_| fail())?;
        let before = fs::metadata(&target).map_err(|_| fail())?;
        if !before.is_file() || before.len() > MAX_SETTINGS_BYTES {
            return Err(fail());
        }
        let mut file = fs::File::open(&target).map_err(|_| fail())?;
        if !file.metadata().map_err(|_| fail())?.is_file() {
            return Err(fail());
        }
        let mut content = Vec::new();
        (&mut file)
            .take(MAX_SETTINGS_BYTES + 1)
            .read_to_end(&mut content)
            .map_err(|_| fail())?;
        let after = file.metadata().map_err(|_| fail())?;
        if content.len() as u64 > MAX_SETTINGS_BYTES
            || before.len() != after.len()
            || before.modified().ok() != after.modified().ok()
            || source.canonicalize().map_err(|_| fail())? != target
        {
            return Err(fail());
        }
        let evidence = Self {
            source: source.to_path_buf(),
            target: Some(target),
            digest: Some(Sha256::digest(&content).into()),
        };
        Ok((evidence, Some(content)))
    }
}

/// Normalize JSON comments while preserving string bytes. Like native
/// JSON.parse(stripJsonComments(...)), trailing commas remain invalid.
/// Parse errors are deliberately discarded: native settings can contain secrets.
fn parse_settings(content: &[u8]) -> Result<Value> {
    let fail = || policy_error("native settings contain invalid JSON");
    let mut json = content.to_vec();
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < json.len() {
        let byte = json[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'/' && json.get(index + 1) == Some(&b'/') {
            while index < json.len() && json[index] != b'\n' {
                json[index] = b' ';
                index += 1;
            }
            continue;
        } else if byte == b'/' && json.get(index + 1) == Some(&b'*') {
            json[index] = b' ';
            json[index + 1] = b' ';
            index += 2;
            loop {
                if index + 1 >= json.len() {
                    return Err(fail());
                }
                if json[index] == b'*' && json[index + 1] == b'/' {
                    json[index] = b' ';
                    json[index + 1] = b' ';
                    index += 2;
                    break;
                }
                if json[index] != b'\n' && json[index] != b'\r' {
                    json[index] = b' ';
                }
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    serde_json::from_slice(&json).map_err(|_| fail())
}

/// Admit ordinary local coding arguments, without interpreting their contents.
/// Unknown routes fail closed so a new native remote/auth option cannot escape
/// account selection. A native `--` starts literal positional prompt arguments.
pub(super) fn validate_arguments(arguments: &[OsString]) -> Result<()> {
    let fail = || {
        policy_error(
            "unsupported native argument; use ordinary local coding options, separate short flags and values, and -- before literal positional prompts. Authentication, sandbox, worktree and remote-control overrides are unsupported",
        )
    };
    let mut expects_value = false;
    let mut optional_value = false;
    for argument in arguments {
        if argument == OsStr::new("--") {
            if expects_value && !optional_value {
                return Err(fail());
            }
            expects_value = false;
            break;
        }
        let bytes = argument.as_encoded_bytes();
        if expects_value {
            expects_value = false;
            if bytes.first() != Some(&b'-') {
                continue;
            }
            if !optional_value {
                return Err(fail());
            }
        }
        optional_value = false;
        if bytes.first() != Some(&b'-') {
            if matches!(
                argument.to_str(),
                Some(
                    "auth"
                        | "login"
                        | "logout"
                        | "mcp"
                        | "extensions"
                        | "skills"
                        | "hooks"
                        | "gemma"
                        | "models"
                        | "remote-control"
                )
            ) {
                return Err(fail());
            }
            continue;
        }
        let argument = argument.to_str().ok_or_else(fail)?;
        let (option, attached) = argument
            .split_once('=')
            .map_or((argument, false), |(key, _)| (key, true));
        if matches!(
            option,
            "-m" | "--model"
                | "-p"
                | "--prompt"
                | "-i"
                | "--prompt-interactive"
                | "--approval-mode"
                | "--policy"
                | "--admin-policy"
                | "--allowed-mcp-server-names"
                | "--allowed-tools"
                | "-e"
                | "--extensions"
                | "--session-id"
                | "--session-file"
                | "--include-directories"
                | "-o"
                | "--output-format"
        ) {
            expects_value = !attached;
        } else if matches!(option, "-r" | "--resume") {
            expects_value = !attached;
            optional_value = true;
        } else if !matches!(
            option,
            "-d" | "--debug"
                | "-y"
                | "--yolo"
                | "-h"
                | "--help"
                | "-v"
                | "--version"
                | "--skip-trust"
                | "--screen-reader"
                | "--raw-output"
                | "--accept-raw-output-risk"
                | "--list-sessions"
                | "-l"
                | "--list-extensions"
                | "--list-models"
                | "--ignore-env"
        ) {
            return Err(fail());
        }
    }
    if expects_value && !optional_value {
        return Err(fail());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_admission_rechecks_existing_and_previously_absent_settings() {
        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("settings.json");
        let absent = directory.path().join("system-defaults.json");
        fs::write(&existing, b"{}").unwrap();
        let policy = LaunchPolicy {
            cwd: std::env::current_dir().unwrap().canonicalize().unwrap(),
            system_settings: existing.clone(),
            system_defaults: absent.clone(),
            files: vec![
                FileEvidence::read(&existing).unwrap().0,
                FileEvidence::read(&absent).unwrap().0,
            ],
        };
        policy.verify().unwrap();
        fs::write(&existing, b"{\"private-secret\": true}").unwrap();
        assert!(
            !policy
                .verify()
                .unwrap_err()
                .to_string()
                .contains("private-secret")
        );
        fs::write(&existing, b"{}").unwrap();
        policy.verify().unwrap();
        fs::write(&absent, b"{}").unwrap();
        assert!(policy.verify().is_err());
    }

    #[test]
    fn native_settings_preserve_strings_and_match_native_json_comment_parsing() {
        let value = parse_settings(
            br#"{
            // Native user settings
            "security": {"auth": {"selectedType": "oauth-personal"}},
            "example": "https://host.test/*not a comment*/\\\"//still a string",
            "array": [1, /* comment */ 2]
        }"#,
        )
        .unwrap();
        validate_settings(&value, true).unwrap();
        assert_eq!(value["array"], serde_json::json!([1, 2]));
        assert!(
            value["example"]
                .as_str()
                .unwrap()
                .contains("/*not a comment*/")
        );
        assert!(
            parse_settings(br#"{"security": {"auth": {"selectedType": "oauth-personal",}}}"#)
                .is_err()
        );
        for invalid in [
            br#"{/* private-secret"#.as_slice(),
            br#"{"token": private-secret}"#.as_slice(),
        ] {
            assert!(
                !parse_settings(invalid)
                    .unwrap_err()
                    .to_string()
                    .contains("private-secret")
            );
        }
    }

    #[test]
    fn settings_conflicts_are_rejected_without_disclosing_values() {
        for settings in [
            serde_json::json!({"security": {"auth": {"selectedType": "private-secret"}}}),
            serde_json::json!({"security": {"auth": {"enforcedType": "private-secret"}}}),
            serde_json::json!({"security": {"auth": {"useExternal": true}}}),
            serde_json::json!({"security": {"auth": {"selectedType": null}}}),
            serde_json::json!({"security": {"auth": null}}),
            serde_json::json!({"tools": {"sandbox": "private-secret"}}),
        ] {
            assert!(
                !validate_settings(&settings, false)
                    .unwrap_err()
                    .to_string()
                    .contains("private-secret")
            );
        }
        assert!(has_sandbox_definition(b"export GEMINI_SANDBOX = 'true'\n"));
        assert!(has_sandbox_definition(b"export\tGEMINI_SANDBOX=true\n"));
        assert!(has_sandbox_definition(b"SANDBOX: docker\n"));
        assert!(!has_sandbox_definition(
            b"# GEMINI_SANDBOX=true\nGEMINI_API_KEY=private-secret\n"
        ));
    }

    #[test]
    fn dotenv_sandbox_definitions_match_native_bom_whitespace_and_line_endings() {
        for content in [
            "\u{feff}GEMINI_SANDBOX=true\n",
            "SAFE=value\rGEMINI_SANDBOX=true\r",
            "SAFE=value\r\n\u{feff}export\u{feff}SANDBOX\u{feff}=docker\r\n",
            "SAFE=value\u{2028}SANDBOX:\u{00a0}docker\u{2029}",
            "SANDBOX:\r\ndocker\n",
            "GEMINI_SANDBOX\n =true\n",
            "SANDBOX \r\n=\u{00a0}docker\n",
        ] {
            assert!(has_sandbox_definition(content.as_bytes()));
        }
        for content in [
            "\u{feff}# GEMINI_SANDBOX=true\rSAFE=value\n",
            "GEMINI_SANDBOX_IMAGE=container\rSANDBOX_OTHER=true\n",
            "SANDBOX:",
            "SANDBOX\nNOT_SANDBOX=true\n",
            "\u{0085}SANDBOX=docker\n",
        ] {
            assert!(!has_sandbox_definition(content.as_bytes()));
        }
    }

    #[test]
    fn dotenv_sandbox_names_follow_platform_environment_case_rules() {
        for content in ["gemini_sandbox=true\n", "export SandBox=docker\r\n"] {
            assert_eq!(has_sandbox_definition(content.as_bytes()), cfg!(windows));
        }
        assert!(has_sandbox_definition(b"GEMINI_SANDBOX=true\n"));
        assert!(!has_sandbox_definition(b"GEMINI_SANDBOX_IMAGE=container\n"));
    }

    #[test]
    fn arguments_keep_prompts_opaque_and_reject_alternate_routes() {
        for arguments in [
            vec!["-p", "login"],
            vec!["--prompt=--sandbox"],
            vec!["--model", "gemini-3.1-pro", "--output-format", "json"],
            vec!["--", "--acp", "mcp"],
            vec!["--resume"],
            vec!["--resume", "--model", "gemini-3.1-pro"],
        ] {
            validate_arguments(
                &arguments
                    .into_iter()
                    .map(OsString::from)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        }
        for argument in [
            "--acp",
            "--sandbox",
            "--worktree=private-secret",
            "-sw",
            "--isCommand",
            "--unknown-remote-route",
            "auth",
        ] {
            assert!(
                !validate_arguments(&[argument.into()])
                    .unwrap_err()
                    .to_string()
                    .contains("private-secret")
            );
        }
        assert!(validate_arguments(&["--prompt".into(), "--sandbox".into()]).is_err());
        assert!(validate_arguments(&["--prompt".into()]).is_err());
        assert!(validate_arguments(&["--prompt".into(), "--".into(), "literal".into()]).is_err());
    }
}
