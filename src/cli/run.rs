//! Execute Codex with a selected, identity-pinned native home.
//!
//! The selected profile supplies the login for this invocation. Native
//! credentials stay in Codex's store and caut's saved selection is unchanged.
//!
//! Native CLI contracts were checked against `openai/codex`:
//! - `codex-rs/login/src/auth/manager.rs` (environment precedence)
//! - `codex-rs/config/src/config_toml.rs` (login/store/workspace restrictions)
//! - `codex-rs/tui/src/cli.rs` (`--no-daemon`)

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use chrono::{DateTime, Utc};
use clap::{Args, ValueEnum};
use serde::Serialize;

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::core::models::RobotOutput;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use crate::storage::config::Config;
use crate::storage::token_accounts::{
    AccountSelection, ProviderTokenAccountData, TokenAccount, TokenAccountStore,
};

use super::rotation::{preferred_account, ranked_accounts};
use super::usage::{UsageResults, fetch_token_account_usage, saved_account_scopes};

/// Providers with verified native profile execution.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RunProvider {
    /// Run the installed Codex CLI with a linked `ChatGPT` login
    Codex,
}

/// Launch a coding CLI using one of caut's linked native accounts.
#[derive(Args)]
pub struct RunArgs {
    /// Provider whose linked native account to use
    #[arg(long, value_enum)]
    pub provider: RunProvider,

    /// Saved account label (defaults to this provider's active account)
    #[arg(long, conflicts_with = "account_index")]
    pub account: Option<String>,

    /// Saved account index, starting at 1
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "account")]
    pub account_index: Option<u32>,

    /// Require this much live headroom in every measured quota (0-100 percent).
    /// Keep a qualifying active linked home, otherwise choose the best linked home.
    /// Every linked home must be observed successfully; the saved default is unchanged.
    #[arg(long, value_name = "PERCENT", conflicts_with_all = ["account", "account_index"])]
    pub min_remaining: Option<f64>,

    /// Verify and show the launch destination without starting Codex
    #[arg(long)]
    pub dry_run: bool,

    /// Arguments passed verbatim to Codex after --; omit for an interactive session.
    /// Authentication, config-profile and remote-routing overrides are unsupported.
    /// Use separate short flags and values, and a second -- for literal prompts.
    #[arg(last = true, value_name = "CODEX_ARGS", allow_hyphen_values = true)]
    pub arguments: Vec<OsString>,
}

// Prompts and CLI arguments can carry private material. They are never included
// in caut diagnostics or a dry-run report.
impl std::fmt::Debug for RunArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunArgs")
            .field("provider", &self.provider)
            .field("account", &self.account)
            .field("account_index", &self.account_index)
            .field("min_remaining", &self.min_remaining)
            .field("dry_run", &self.dry_run)
            .field("argument_count", &self.arguments.len())
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchPlan {
    provider: &'static str,
    account: String,
    native_home: PathBuf,
    executable: PathBuf,
    scope: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    quota_selection: Option<LaunchQuota>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchQuota {
    minimum_remaining_percent: f64,
    remaining_percent: f64,
    selection_reason: &'static str,
    observed_at: DateTime<Utc>,
}

// Registry records and private observation scopes are admission evidence only;
// they must never be serialized, logged, or included in a dry-run report.
struct QuotaEvidence {
    before: ProviderTokenAccountData,
    scopes: HashMap<(Provider, String), String>,
    results: UsageResults,
    minimum: f64,
    selected_id: String,
}

struct SelectedLaunch {
    account: TokenAccount,
    quota: Option<LaunchQuota>,
    evidence: Option<QuotaEvidence>,
}

/// Run the selected native account, or render a verified dry-run plan.
///
/// On Unix the process is replaced with Codex, preserving terminal control,
/// signals and exit status. Other platforms wait and return the native process
/// status. Output format flags apply only to the dry-run plan or caut errors;
/// an actual invocation inherits stdin, stdout and stderr unchanged.
///
/// # Errors
/// Returns an error for an unsupported override, missing selection or CLI,
/// unavailable native profile, changed identity, or failed process launch.
pub async fn execute(args: &RunArgs, format: OutputFormat, pretty: bool) -> Result<ExitCode> {
    validate_arguments(&args.arguments)?;
    validate_selection(args)?;
    let path = AppPaths::new().token_accounts_file();
    let selection = select_account(args, &path).await?;
    let profile = selection.account.fetch_context().codex_profile.ok_or_else(|| {
        CautError::Config(
            "caut run requires a linked Codex home. Register one with: caut token-accounts add --provider codex --label <name> --native-home <directory>".into(),
        )
    })?;
    let (native_home, workspace) = profile.verified_launch_home()?;
    let executable =
        which::which("codex").map_err(|_| CautError::ProviderNotFound("codex".into()))?;
    let plan = LaunchPlan {
        provider: "codex",
        account: selection.account.label,
        native_home,
        executable,
        scope: "process",
        quota_selection: selection.quota,
    };
    let mut command = native_command(&plan, &workspace, &args.arguments);
    let verify_profile = || {
        let (home, identity) = profile.verified_launch_home()?;
        if home != plan.native_home || identity != workspace {
            return Err(CautError::AuthInvalid {
                provider: "codex".into(),
                reason: "the linked Codex home changed while preparing the launch".into(),
            });
        }
        Ok(())
    };
    if let Some(evidence) = selection.evidence {
        // Lock only while rechecking the decision. Release before handing off,
        // including on Windows where caut waits for the native child to exit.
        TokenAccountStore::try_with_locked_file(&path, |store, _| {
            evidence.verify(store)?;
            verify_profile()
        })?
        .ok_or_else(|| {
            CautError::Config("Token accounts are being updated; retry the native launch".into())
        })?;
    } else {
        // A renewed token for the same identity is fine for an ordinary launch;
        // a changed workspace/user or a replaced directory must not start a child.
        verify_profile()?;
    }
    if args.dry_run {
        println!("{}", render_plan(&plan, format, pretty)?);
        return Ok(ExitCode::SUCCESS);
    }
    handoff(&mut command)
}

fn validate_selection(args: &RunArgs) -> Result<()> {
    if args
        .account
        .as_deref()
        .is_some_and(|label| label.trim().is_empty())
    {
        return Err(CautError::Config("Account label cannot be empty".into()));
    }
    if args.account.is_some() && args.account_index.is_some() {
        return Err(CautError::Config(
            "Select one account by label or index, not both".into(),
        ));
    }
    if let Some(minimum) = args.min_remaining {
        if !(0.0..=100.0).contains(&minimum) {
            return Err(CautError::Config(
                "--min-remaining must be between 0 and 100".into(),
            ));
        }
        if args.account.is_some() || args.account_index.is_some() {
            return Err(CautError::Config(
                "--min-remaining cannot be combined with --account or --account-index".into(),
            ));
        }
    }
    Ok(())
}

async fn select_account(args: &RunArgs, path: &Path) -> Result<SelectedLaunch> {
    let store = TokenAccountStore::load(path)?;
    if let Some(minimum) = args.min_remaining {
        return select_with_headroom(&store, minimum).await;
    }
    let selection = AccountSelection {
        label: args.account.clone(),
        index: args
            .account_index
            .map(|index| {
                index
                    .checked_sub(1)
                    .and_then(|index| usize::try_from(index).ok())
                    .ok_or_else(|| CautError::Config("Account index must start at 1".into()))
            })
            .transpose()?,
        all: false,
    };
    let selected = store.resolve(Provider::Codex, &selection)?;
    let account = selected
        .first()
        .ok_or_else(|| CautError::Config("No active Codex token account is configured".into()))?;
    Ok(SelectedLaunch {
        account: (**account).clone(),
        quota: None,
        evidence: None,
    })
}

fn quota_args() -> UsageArgs {
    UsageArgs {
        provider: Some(Provider::Codex.cli_name().into()),
        all_accounts: true,
        ..UsageArgs::default()
    }
}

/// Static saved tokens cannot launch a native home and are deliberately not
/// fetched. A broken linked home is an error, rather than a silent exclusion.
fn linked_store(before: &ProviderTokenAccountData) -> Result<TokenAccountStore> {
    let mut ids = HashSet::new();
    let mut labels = HashSet::new();
    let mut linked = TokenAccountStore::empty();
    for account in &before.accounts {
        if account.id.trim().is_empty()
            || !ids.insert(account.id.as_str())
            || account.label.trim().is_empty()
            || !labels.insert(account.label.trim().to_lowercase())
        {
            return Err(CautError::Config(
                "Saved account identifiers and labels must be nonempty and unique for quota-aware launch"
                    .into(),
            ));
        }
        if let Some(profile) = account.fetch_context().codex_profile {
            profile.verified_launch_home()?;
            linked.add(Provider::Codex, account.clone())?;
        }
    }
    if linked.get_all(Provider::Codex).is_empty() {
        return Err(CautError::Config(
            "Quota-aware launch requires at least one linked Codex home; static token accounts cannot launch Codex"
                .into(),
        ));
    }
    Ok(linked)
}

async fn select_with_headroom(store: &TokenAccountStore, minimum: f64) -> Result<SelectedLaunch> {
    let before = store
        .get_provider(Provider::Codex)
        .ok_or_else(|| CautError::Config("No saved Codex accounts are configured".into()))?
        .clone();
    let scopes = saved_account_scopes(
        &quota_args(),
        &Config::load_for_invocation()?,
        linked_store(&before)?,
    )?;
    let results = fetch_token_account_usage(Provider::Codex, linked_store(&before)?).await?;
    verify_observations(&before, &scopes, &results)?;
    let active = before
        .accounts
        .get(before.clamped_active_index())
        .map(|account| account.label.as_str());
    let candidates = ranked_accounts(&results, active);
    let selected = preferred_account(&candidates, active, minimum).ok_or_else(|| {
        quota_error("No linked Codex home meets the requested minimum with current live quota data")
    })?;
    let account = before
        .accounts
        .iter()
        .find(|account| account.label == selected.account)
        .ok_or_else(|| quota_error("The measured native account is no longer configured"))?
        .clone();
    let observed_at = results
        .payloads
        .iter()
        .find(|payload| payload.selected_account_id.as_deref() == Some(account.id.as_str()))
        .ok_or_else(|| quota_error("The selected native account has no verified observation"))?
        .usage
        .updated_at;
    let quota = LaunchQuota {
        minimum_remaining_percent: minimum,
        remaining_percent: selected.remaining_percent,
        selection_reason: if Some(selected.account) == active {
            "active_has_headroom"
        } else {
            "selected_for_headroom"
        },
        observed_at,
    };
    let selected_id = account.id.clone();
    Ok(SelectedLaunch {
        account,
        quota: Some(quota),
        evidence: Some(QuotaEvidence {
            before,
            scopes,
            results,
            minimum,
            selected_id,
        }),
    })
}

fn quota_error(message: &str) -> CautError {
    CautError::ProviderUnavailable {
        provider: Provider::Codex.cli_name().into(),
        message: message.into(),
    }
}

fn verify_observations(
    before: &ProviderTokenAccountData,
    scopes: &HashMap<(Provider, String), String>,
    results: &UsageResults,
) -> Result<()> {
    if !results.errors.is_empty() {
        return Err(quota_error(&format!(
            "Quota-aware launch requires successful observations for every linked Codex home: {}",
            results.errors.join("; ")
        )));
    }
    let linked_count = before
        .accounts
        .iter()
        .filter(|account| account.fetch_context().codex_profile.is_some())
        .count();
    let mut seen = HashSet::new();
    if scopes.len() != linked_count
        || results.payloads.len() != linked_count
        || results.payloads.iter().any(|payload| {
            let Some(id) = payload.selected_account_id.as_ref() else {
                return true;
            };
            payload.cache.is_some()
                || payload.provider != Provider::Codex.cli_name()
                || !seen.insert(id)
                || scopes
                    .get(&(Provider::Codex, id.clone()))
                    .is_none_or(|scope| payload.observation_scope.as_ref() != Some(scope))
                || !before.accounts.iter().any(|account| {
                    account.id == *id && payload.account.as_deref() == Some(account.label.as_str())
                })
        })
    {
        return Err(quota_error(
            "Every linked Codex home must have a live observation bound to its exact saved identity and source; cached or incomplete results cannot authorize a launch",
        ));
    }
    Ok(())
}

impl QuotaEvidence {
    fn verify(&self, store: &TokenAccountStore) -> Result<()> {
        if store.get_provider(Provider::Codex) != Some(&self.before) {
            return Err(CautError::Config(
                "Saved Codex accounts changed during measurement; retry the native launch".into(),
            ));
        }
        let scopes = saved_account_scopes(
            &quota_args(),
            &Config::load_for_invocation()?,
            linked_store(&self.before)?,
        )?;
        if scopes != self.scopes {
            return Err(CautError::Config(
                "Codex credentials or source policy changed during measurement; retry the native launch"
                    .into(),
            ));
        }
        verify_observations(&self.before, &scopes, &self.results)?;
        let selected = self
            .before
            .accounts
            .iter()
            .find(|account| account.id == self.selected_id)
            .ok_or_else(|| quota_error("The selected native account is no longer configured"))?;
        if !ranked_accounts(&self.results, None)
            .iter()
            .any(|candidate| {
                candidate.account == selected.label && candidate.qualifies(self.minimum)
            })
        {
            return Err(quota_error(
                "The selected account's quota observation expired before launch; retry the measurement",
            ));
        }
        Ok(())
    }
}

fn native_command(plan: &LaunchPlan, workspace: &str, arguments: &[OsString]) -> Command {
    let mut command = Command::new(&plan.executable);
    // These are Codex's own supported config keys. A string is the supported
    // single-workspace representation, including on releases predating lists.
    // TOML escaping prevents a stored workspace identifier changing the option.
    let workspace = toml::Value::String(workspace.to_owned());
    command
        .arg("--no-daemon")
        .args(["-c", "cli_auth_credentials_store=\"file\""])
        .args(["-c", "forced_login_method=\"chatgpt\""])
        .args(["-c", "model_provider=\"openai\""])
        .arg("-c")
        .arg(format!("forced_chatgpt_workspace_id={workspace}"))
        .args(arguments)
        .env("CODEX_HOME", &plan.native_home)
        .env_remove("CODEX_API_KEY")
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_EXEC_SERVER_URL")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    command
}

/// Reject routes that do not use this invocation's selected file-backed login.
/// A second `--` belongs to Codex and makes subsequent values positional.
fn validate_arguments(arguments: &[OsString]) -> Result<()> {
    for argument in arguments {
        if argument == OsStr::new("--") {
            break;
        }
        // A combined short option can hide -c/-p after a different flag.
        // Require separate flag/value tokens rather than duplicating Codex's
        // evolving short-option parser. Inspect bytes before UTF-8 conversion.
        let bytes = argument.as_encoded_bytes();
        if bytes.len() > 2 && bytes[0] == b'-' && bytes[1] != b'-' {
            return Err(CautError::Config(
                "caut run requires separate short flags and values (for example, -m <model>); combined or attached short options are unsupported".into(),
            ));
        }
        let Some(argument) = argument.to_str() else {
            // Non-UTF-8 positional arguments are forwarded without conversion.
            continue;
        };
        let option = argument.split('=').next().unwrap_or(argument);
        let forbidden = matches!(
            option,
            "--config"
                | "--profile"
                | "--oss"
                | "--local-provider"
                | "--model-provider"
                | "--cloud"
                | "--env"
                | "--remote"
                | "--remote-auth-token-env"
                | "--ssh"
                | "--ssh-key"
                | "--api-key"
                | "--with-api-key"
                | "--with-access-token"
                | "login"
                | "logout"
                | "app"
                | "agents"
                | "app-server"
                | "remote-control"
                | "exec-server"
                | "tcp-tunnel"
                | "responses-api-proxy"
                | "git-credential"
        ) || argument.starts_with("-c")
            || argument.starts_with("-p");
        if forbidden {
            return Err(CautError::Config(
                "caut run does not accept Codex authentication, config/profile, alternate-provider or remote-routing overrides. Use the selected native home's configuration and ordinary local coding arguments.".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn handoff(command: &mut Command) -> Result<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    Err(command.exec().into())
}

#[cfg(not(unix))]
fn handoff(command: &mut Command) -> Result<ExitCode> {
    let status = command.status()?;
    // Windows native exit codes are 32 bits; converting through ExitCode::from
    // (u8) would lose the child's status. There is no caut output after launch.
    std::process::exit(status.code().unwrap_or(1));
}

fn render_plan(plan: &LaunchPlan, format: OutputFormat, pretty: bool) -> Result<String> {
    match format {
        OutputFormat::Json => {
            let output = RobotOutput::new("run", vec![plan]);
            Ok(if pretty {
                serde_json::to_string_pretty(&output)?
            } else {
                serde_json::to_string(&output)?
            })
        }
        OutputFormat::Human | OutputFormat::Md => {
            let heading = if format == OutputFormat::Md { "# " } else { "" };
            // Escape metadata so labels and paths cannot inject terminal control
            // sequences. Arguments and credentials never enter this view.
            let mut output = format!(
                "{heading}Codex launch preview\n\nAccount: {}\nNative home: {}\nExecutable: {}\nScope: this process\n",
                serde_json::to_string(&plan.account)?,
                serde_json::to_string(&plan.native_home)?,
                serde_json::to_string(&plan.executable)?,
            );
            if let Some(quota) = &plan.quota_selection {
                use std::fmt::Write as _;
                let reason = if quota.selection_reason == "active_has_headroom" {
                    "Keep active account: sufficient live headroom"
                } else {
                    "Select linked account with the most live headroom"
                };
                let _ = writeln!(
                    output,
                    "Selection: {reason}\nRemaining: {:.1}% in its tightest limit (minimum {:.1}%)\nObserved: {}",
                    quota.remaining_percent,
                    quota.minimum_remaining_percent,
                    quota.observed_at.to_rfc3339(),
                );
            }
            Ok(output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn arguments_require_a_supported_provider_and_unambiguous_selection() {
        use crate::cli::{Cli, Commands};
        let cli = Cli::try_parse_from([
            "caut",
            "run",
            "--provider",
            "codex",
            "--account",
            "work",
            "--",
            "exec",
            "--json",
        ])
        .unwrap();
        assert!(!cli.json);
        let Some(Commands::Run(args)) = cli.command else {
            panic!("expected run command");
        };
        assert_eq!(args.arguments, ["exec", "--json"].map(OsString::from));
        for args in [
            vec!["caut", "run"],
            vec!["caut", "run", "--provider", "claude"],
            vec!["caut", "run", "--provider", "codex", "--account-index", "0"],
            vec![
                "caut",
                "run",
                "--provider",
                "codex",
                "--account",
                "work",
                "--account-index",
                "1",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn launch_rejects_identity_overrides_without_echoing_arguments() {
        for argument in [
            "-c",
            "-cmodel_provider=private-secret",
            "--config=private-secret",
            "-pprivate-secret",
            "--profile=private-secret",
            "--remote=private-secret",
            "--remote-auth-token-env",
            "--cloud",
            "--oss",
            "--local-provider",
            "-hpcustom-profile",
            "-Vcmodel_provider=private-secret",
            "-mattached-value",
            "login",
            "logout",
            "app-server",
            "remote-control",
            "exec-server",
        ] {
            let error = validate_arguments(&[OsString::from(argument)]).unwrap_err();
            assert!(!error.to_string().contains("private-secret"));
        }
        validate_arguments(
            &["exec", "--model", "model-name", "a private prompt"].map(OsString::from),
        )
        .unwrap();
        validate_arguments(&["exec", "-m", "model-name"].map(OsString::from)).unwrap();
        validate_arguments(&["exec", "--", "--config=literal prompt"].map(OsString::from)).unwrap();
        validate_arguments(&["exec", "--", "login"].map(OsString::from)).unwrap();
    }

    #[test]
    fn run_diagnostics_do_not_include_prompts_or_arguments() {
        let args = RunArgs {
            provider: RunProvider::Codex,
            account: Some("work".into()),
            account_index: None,
            min_remaining: None,
            dry_run: true,
            arguments: vec!["private-prompt".into()],
        };
        assert!(!format!("{args:?}").contains("private-prompt"));
    }
}
