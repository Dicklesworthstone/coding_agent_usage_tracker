//! Explicit native credential maintenance through the provider's own CLI.

use clap::{Subcommand, ValueEnum};
use serde::Serialize;

use crate::cli::args::OutputFormat;
use crate::core::models::RobotOutput;
use crate::error::Result;
use crate::providers::codex::{self, NativeAuthRefresh};

/// Native authentication commands.
#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Renew an existing native `ChatGPT` login using the installed Codex CLI
    /// (honors `CODEX_HOME`; saved token accounts are managed separately)
    Refresh {
        /// Provider whose native login to refresh
        #[arg(value_enum)]
        provider: RefreshProvider,
    },
}

/// Providers with an explicit, noninteractive native refresh operation.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RefreshProvider {
    /// Codex CLI's managed `ChatGPT` login
    Codex,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthRefreshPayload {
    operation: &'static str,
    provider: &'static str,
    source: &'static str,
    status: &'static str,
    account: NativeAuthRefresh,
}

/// Execute an explicitly requested native token refresh.
///
/// # Errors
/// Returns an error when the CLI cannot safely refresh and confirm the native
/// account's credentials, or the result cannot be serialized.
pub async fn execute(command: &AuthCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    let account = match command {
        AuthCommand::Refresh {
            provider: RefreshProvider::Codex,
        } => codex::refresh_native_auth().await?,
    };
    let output = AuthRefreshPayload {
        operation: "refresh",
        provider: "codex",
        source: "codex-cli",
        status: "refreshed",
        account,
    };
    println!("{}", render(&output, format, pretty)?);
    Ok(())
}

fn render(output: &AuthRefreshPayload, format: OutputFormat, pretty: bool) -> Result<String> {
    match format {
        OutputFormat::Json => {
            let envelope = RobotOutput::new("auth", vec![output]);
            if pretty {
                Ok(serde_json::to_string_pretty(&envelope)?)
            } else {
                Ok(serde_json::to_string(&envelope)?)
            }
        }
        OutputFormat::Human | OutputFormat::Md => {
            let heading = if format == OutputFormat::Md { "# " } else { "" };
            let identity = output
                .account
                .account_email
                .as_deref()
                .or(output.account.user_id.as_deref())
                .or(output.account.workspace_id.as_deref())
                .unwrap_or("ChatGPT account");
            // JSON quoting keeps control characters in CLI metadata from
            // becoming terminal escapes or additional output lines.
            let identity = serde_json::to_string(identity)?;
            Ok(format!(
                "{heading}Codex authentication refreshed\n\n\
                 Account: {identity}\n\
                 The Codex CLI confirmed a changed native ChatGPT access token."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::{Value, json};

    use super::*;
    use crate::cli::{Cli, Commands};

    #[test]
    fn refresh_requires_supported_native_provider_and_accepts_output_flags() {
        let cli = Cli::try_parse_from(["caut", "auth", "refresh", "codex", "--json"]).unwrap();
        assert_eq!(cli.effective_format(), OutputFormat::Json);
        assert!(matches!(
            cli.command,
            Some(Commands::Auth(AuthCommand::Refresh {
                provider: RefreshProvider::Codex
            }))
        ));
        for args in [
            vec!["caut", "auth", "refresh"],
            vec!["caut", "auth", "refresh", "claude"],
            vec!["caut", "auth", "refresh", "codex", "--account", "saved"],
            vec!["caut", "auth", "refresh", "--all"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn refresh_output_obeys_robot_schema_and_excludes_secret_fields() {
        let output = AuthRefreshPayload {
            operation: "refresh",
            provider: "codex",
            source: "codex-cli",
            status: "refreshed",
            account: NativeAuthRefresh {
                account_email: Some("native@example.com".to_string()),
                user_id: Some("native-user".to_string()),
                workspace_id: None,
                plan: Some("pro".to_string()),
            },
        };
        let schema: Value =
            serde_json::from_str(include_str!("../../schemas/caut-v1.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        for pretty in [false, true] {
            let rendered = render(&output, OutputFormat::Json, pretty).unwrap();
            let value: Value = serde_json::from_str(&rendered).unwrap();
            assert!(validator.is_valid(&value));
            assert_eq!(value["command"], "auth");
            assert_eq!(value["errors"], json!([]));
            assert_eq!(value["data"][0]["operation"], "refresh");
            assert_eq!(value["meta"]["runtime"], "cli");
            for field in ["authToken", "accessToken", "refreshToken", "fingerprint"] {
                assert!(!rendered.contains(field));
                let mut leaked = value.clone();
                leaked["data"][0]["account"][field] = json!("private-credential");
                assert!(!validator.is_valid(&leaked));
            }
            let mut wrong_command = value;
            wrong_command["command"] = json!("usage");
            assert!(!validator.is_valid(&wrong_command));
        }
    }

    #[test]
    fn refresh_rendering_escapes_control_characters_in_account_metadata() {
        let email = "native\u{1b}[31m\n@example.com";
        let output = AuthRefreshPayload {
            operation: "refresh",
            provider: "codex",
            source: "codex-cli",
            status: "refreshed",
            account: NativeAuthRefresh {
                account_email: Some(email.to_string()),
                user_id: None,
                workspace_id: None,
                plan: None,
            },
        };
        for format in [OutputFormat::Human, OutputFormat::Md, OutputFormat::Json] {
            let rendered = render(&output, format, false).unwrap();
            assert!(!rendered.contains('\u{1b}'));
            assert!(!rendered.contains("\n@example.com"));
            if format == OutputFormat::Json {
                let value: Value = serde_json::from_str(&rendered).unwrap();
                assert_eq!(value["data"][0]["account"]["accountEmail"], email);
            }
        }
    }
}
