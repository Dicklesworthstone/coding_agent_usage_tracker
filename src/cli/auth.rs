//! Explicit native credential maintenance through the provider's own CLI.

use std::path::Path;

use clap::{Subcommand, ValueEnum};
use serde::Serialize;

use crate::cli::args::OutputFormat;
use crate::core::models::RobotOutput;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::codex::{self, CodexProfile, NativeAuthRefresh};
use crate::storage::AppPaths;
use crate::storage::token_accounts::{AccountSelection, TokenAccountStore};

/// Native authentication commands.
#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Renew a native `ChatGPT` login using Codex, optionally selecting a linked home
    Refresh {
        /// Provider whose native login to refresh
        #[arg(value_enum)]
        provider: RefreshProvider,

        /// Saved linked account label; omit selection to honor `CODEX_HOME`
        #[arg(long, conflicts_with = "account_index")]
        account: Option<String>,

        /// Saved linked account index, starting at 1
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "account")]
        account_index: Option<u32>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_account: Option<String>,
    account: NativeAuthRefresh,
}

/// Execute an explicitly requested native token refresh.
///
/// # Errors
/// Returns an error when the CLI cannot safely refresh and confirm the native
/// account's credentials, or the result cannot be serialized.
pub async fn execute(command: &AuthCommand, format: OutputFormat, pretty: bool) -> Result<()> {
    let (selected_account, account) = match command {
        AuthCommand::Refresh {
            provider: RefreshProvider::Codex,
            account,
            account_index,
        } => {
            let selected = selected_profile(
                &AppPaths::new().token_accounts_file(),
                account.as_deref(),
                *account_index,
            )?;
            if let Some((label, profile)) = selected {
                (Some(label), profile.refresh_native_auth().await?)
            } else {
                (None, codex::refresh_native_auth().await?)
            }
        }
    };
    let output = AuthRefreshPayload {
        operation: "refresh",
        provider: "codex",
        source: "codex-cli",
        status: "refreshed",
        selected_account,
        account,
    };
    println!("{}", render(&output, format, pretty)?);
    Ok(())
}

fn selected_profile(
    path: &Path,
    label: Option<&str>,
    index: Option<u32>,
) -> Result<Option<(String, CodexProfile)>> {
    if label.is_none() && index.is_none() {
        return Ok(None);
    }
    if label.is_some_and(|value| value.trim().is_empty()) {
        return Err(CautError::Config("Account label cannot be empty".into()));
    }
    if label.is_some() && index.is_some() {
        return Err(CautError::Config(
            "Select one account by label or index, not both".into(),
        ));
    }
    let selection = AccountSelection {
        label: label.map(str::to_owned),
        index: index
            .map(|index| {
                index
                    .checked_sub(1)
                    .and_then(|index| usize::try_from(index).ok())
                    .ok_or_else(|| CautError::Config("Account index must start at 1".into()))
            })
            .transpose()?,
        all: false,
    };
    let store = TokenAccountStore::load(path)?;
    let selected = store.resolve(Provider::Codex, &selection)?;
    let account = selected
        .first()
        .ok_or_else(|| CautError::Config("No linked Codex account is selected".into()))?;
    let accounts = store.get_all(Provider::Codex);
    if account.id.trim().is_empty()
        || account.label.trim().is_empty()
        || accounts
            .iter()
            .filter(|other| other.id == account.id)
            .count()
            != 1
        || accounts
            .iter()
            .filter(|other| {
                other.label.trim().to_lowercase() == account.label.trim().to_lowercase()
            })
            .count()
            != 1
    {
        return Err(CautError::Config(
            "Saved account identifiers and labels must be nonempty and unique for native refresh"
                .into(),
        ));
    }
    let profile = account.fetch_context().codex_profile.ok_or_else(|| {
        CautError::Config(
            "Native refresh requires a linked Codex home; static token accounts must be renewed by their credential owner. Register a home with: caut token-accounts add --provider codex --label <name> --native-home <directory>".into(),
        )
    })?;
    Ok(Some((account.label.clone(), profile)))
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
            let selected = output
                .selected_account
                .as_ref()
                .map(|label| {
                    serde_json::to_string(label).map(|label| format!("Saved account: {label}\n"))
                })
                .transpose()?
                .unwrap_or_default();
            Ok(format!(
                "{heading}Codex authentication refreshed\n\n\
                 {selected}Account: {identity}\n\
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
                provider: RefreshProvider::Codex,
                account: None,
                account_index: None,
            }))
        ));
        for args in [
            vec!["caut", "auth", "refresh"],
            vec!["caut", "auth", "refresh", "claude"],
            vec!["caut", "auth", "refresh", "codex", "--account-index", "0"],
            vec![
                "caut",
                "auth",
                "refresh",
                "codex",
                "--account",
                "saved",
                "--account-index",
                "1",
            ],
            vec!["caut", "auth", "refresh", "--all"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
        for selection in [["--account", "saved"], ["--account-index", "2"]] {
            assert!(
                Cli::try_parse_from(
                    ["caut", "auth", "refresh", "codex"]
                        .into_iter()
                        .chain(selection)
                )
                .is_ok()
            );
        }
    }

    #[test]
    fn refresh_output_obeys_robot_schema_and_excludes_secret_fields() {
        let output = AuthRefreshPayload {
            operation: "refresh",
            provider: "codex",
            source: "codex-cli",
            status: "refreshed",
            selected_account: Some("work".into()),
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
            assert_eq!(value["data"][0]["selectedAccount"], "work");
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
            selected_account: Some(email.into()),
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

    #[test]
    fn native_default_does_not_read_a_broken_saved_registry() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("token-accounts.json");
        std::fs::write(&path, "invalid-json").unwrap();
        assert!(selected_profile(&path, None, None).unwrap().is_none());
        assert!(selected_profile(&path, Some("work"), None).is_err());
        assert!(selected_profile(&path, Some("   "), None).is_err());
        assert!(selected_profile(&path, None, Some(0)).is_err());
    }
}
