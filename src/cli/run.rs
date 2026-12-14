//! Execute a coding CLI with a selected, identity-pinned native home.
//!
//! The selected profile supplies the login for this invocation. Native
//! credentials stay in the native store and caut's saved selection is unchanged.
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
use crate::providers::codex::CodexProfile;
use crate::providers::gemini::GeminiProfile;
use crate::storage::AppPaths;
use crate::storage::config::Config;
use crate::storage::token_accounts::{
    AccountSelection, ProviderTokenAccountData, TokenAccount, TokenAccountStore,
};

use super::rotation::{preferred_account, ranked_accounts, reload_unchanged_accounts};
use super::usage::{UsageResults, fetch_token_account_usage, saved_account_scopes};

#[path = "run_gemini.rs"]
mod gemini;

/// Providers with verified native profile execution.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum RunProvider {
    /// Run the installed Codex CLI with a linked `ChatGPT` login
    Codex,
    /// Run the installed Gemini CLI with a linked Google OAuth login
    Gemini,
}

impl RunProvider {
    const fn provider(self) -> Provider {
        match self {
            Self::Codex => Provider::Codex,
            Self::Gemini => Provider::Gemini,
        }
    }

    fn has_profile(self, account: &TokenAccount) -> bool {
        let context = account.fetch_context();
        match self {
            Self::Codex => context.codex_profile.is_some(),
            Self::Gemini => context.gemini_profile.is_some(),
        }
    }

    fn verify_profile(self, account: &TokenAccount) -> Result<()> {
        let context = account.fetch_context();
        match self {
            Self::Codex => context
                .codex_profile
                .map(|profile| profile.verified_launch_home().map(|_| ())),
            Self::Gemini => context
                .gemini_profile
                .map(|profile| profile.verified_launch_home().map(|_| ())),
        }
        .ok_or_else(|| self.missing_profile())?
    }

    fn missing_profile(self) -> CautError {
        let provider = self.provider();
        CautError::Config(format!(
            "caut run requires a linked {} home. Register one with: caut token-accounts add --provider {} --label <name> --native-home <directory>",
            provider.display_name(),
            provider.cli_name(),
        ))
    }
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

    /// Verify and show the launch destination without starting the native CLI
    #[arg(long)]
    pub dry_run: bool,

    /// Arguments passed verbatim to the native CLI after --; omit for an interactive session.
    /// Authentication, config-profile and remote-routing overrides are unsupported.
    /// Use separate short flags and values, and a second -- for literal prompts.
    #[arg(last = true, value_name = "NATIVE_ARGS", allow_hyphen_values = true)]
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
    provider: RunProvider,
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

enum NativeLaunch {
    Codex {
        profile: CodexProfile,
        home: PathBuf,
        workspace: String,
    },
    Gemini {
        profile: GeminiProfile,
        home: PathBuf,
        project: Option<String>,
        policy: gemini::LaunchPolicy,
    },
}

impl NativeLaunch {
    fn resolve(provider: RunProvider, account: &TokenAccount) -> Result<Self> {
        let context = account.fetch_context();
        match provider {
            RunProvider::Codex => {
                let profile = context
                    .codex_profile
                    .ok_or_else(|| provider.missing_profile())?;
                let (home, workspace) = profile.verified_launch_home()?;
                Ok(Self::Codex {
                    profile,
                    home,
                    workspace,
                })
            }
            RunProvider::Gemini => {
                let profile = context
                    .gemini_profile
                    .ok_or_else(|| provider.missing_profile())?;
                let (home, project) = profile.verified_launch_home()?;
                let policy = gemini::LaunchPolicy::load(&home)?;
                Ok(Self::Gemini {
                    profile,
                    home,
                    project,
                    policy,
                })
            }
        }
    }

    fn home(&self) -> &Path {
        match self {
            Self::Codex { home, .. } | Self::Gemini { home, .. } => home,
        }
    }

    fn command(&self, plan: &LaunchPlan, arguments: &[OsString]) -> Command {
        match self {
            Self::Codex { workspace, .. } => native_command(plan, workspace, arguments),
            Self::Gemini {
                project, policy, ..
            } => policy.command(
                &plan.executable,
                &plan.native_home,
                project.as_deref(),
                arguments,
            ),
        }
    }

    fn verify(&self) -> Result<()> {
        let unchanged = match self {
            Self::Codex {
                profile,
                home,
                workspace,
            } => {
                let current = profile.verified_launch_home()?;
                current.0 == *home && current.1 == *workspace
            }
            Self::Gemini {
                profile,
                home,
                project,
                policy,
            } => {
                let current = profile.verified_launch_home()?;
                policy.verify()?;
                current.0 == *home && current.1 == *project
            }
        };
        if !unchanged {
            return Err(CautError::Config(
                "The linked native home changed while preparing the launch; retry the native launch".into(),
            ));
        }
        Ok(())
    }
}

/// Run the selected native account, or render a verified dry-run plan.
///
/// On Unix the process is replaced with the native CLI, preserving terminal control,
/// signals and exit status. Other platforms wait and return the native process
/// status. Output format flags apply only to the dry-run plan or caut errors;
/// an actual invocation inherits stdin, stdout and stderr unchanged.
///
/// # Errors
/// Returns an error for an unsupported override, missing selection or CLI,
/// unavailable native profile, changed identity, or failed process launch.
pub async fn execute(args: &RunArgs, format: OutputFormat, pretty: bool) -> Result<ExitCode> {
    match args.provider {
        RunProvider::Codex => validate_arguments(&args.arguments)?,
        RunProvider::Gemini => gemini::validate_arguments(&args.arguments)?,
    }
    validate_selection(args)?;
    let path = AppPaths::new().token_accounts_file();
    let selection = select_account(args, &path).await?;
    let native = NativeLaunch::resolve(args.provider, &selection.account)?;
    let provider = args.provider.provider().cli_name();
    let executable =
        which::which(provider).map_err(|_| CautError::ProviderNotFound(provider.into()))?;
    let plan = LaunchPlan {
        provider,
        account: selection.account.label,
        native_home: native.home().to_path_buf(),
        executable,
        scope: "process",
        quota_selection: selection.quota,
    };
    let mut command = native.command(&plan, &args.arguments);
    if let Some(evidence) = selection.evidence {
        // Lock only while rechecking the decision. Release before handing off,
        // including on Windows where caut waits for the native child to exit.
        TokenAccountStore::try_with_locked_file(&path, |store, _| {
            evidence.verify(store)?;
            native.verify()
        })?
        .ok_or_else(|| {
            CautError::Config("Token accounts are being updated; retry the native launch".into())
        })?;
    } else {
        // A renewed token for the same identity is fine for an ordinary launch;
        // a changed workspace/user or a replaced directory must not start a child.
        native.verify()?;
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
        return select_with_headroom(args.provider, path, &store, minimum).await;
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
    let provider = args.provider.provider();
    let selected = store.resolve(provider, &selection)?;
    let account = selected.first().ok_or_else(|| {
        CautError::Config(format!(
            "No active {} token account is configured",
            provider.display_name(),
        ))
    })?;
    Ok(SelectedLaunch {
        account: (**account).clone(),
        quota: None,
        evidence: None,
    })
}

fn quota_args(provider: RunProvider) -> UsageArgs {
    UsageArgs {
        provider: Some(provider.provider().cli_name().into()),
        all_accounts: true,
        ..UsageArgs::default()
    }
}

/// Static saved tokens cannot launch a native home and are deliberately not
/// fetched. A broken linked home is an error, rather than a silent exclusion.
fn linked_store(
    provider: RunProvider,
    before: &ProviderTokenAccountData,
) -> Result<TokenAccountStore> {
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
        if provider.has_profile(account) {
            provider.verify_profile(account)?;
            linked.add(provider.provider(), account.clone())?;
        }
    }
    if linked.get_all(provider.provider()).is_empty() {
        let name = provider.provider().display_name();
        return Err(CautError::Config(format!(
            "Quota-aware launch requires at least one linked {name} home; static token accounts cannot launch {name}"
        )));
    }
    Ok(linked)
}

async fn select_with_headroom(
    provider: RunProvider,
    path: &Path,
    store: &TokenAccountStore,
    minimum: f64,
) -> Result<SelectedLaunch> {
    let name = provider.provider().display_name();
    let before = store
        .get_provider(provider.provider())
        .ok_or_else(|| CautError::Config(format!("No saved {name} accounts are configured")))?
        .clone();
    let results =
        fetch_token_account_usage(provider.provider(), linked_store(provider, &before)?).await?;
    let (before, _) = reload_unchanged_accounts(provider.provider(), path, &before)?;
    let scopes = saved_account_scopes(
        &quota_args(provider),
        &Config::load_for_invocation()?,
        linked_store(provider, &before)?,
    )?;
    verify_observations(provider, &before, &scopes, &results)?;
    let active = before
        .accounts
        .get(before.clamped_active_index())
        .map(|account| account.label.as_str());
    let candidates = ranked_accounts(&results, active);
    let selected = preferred_account(&candidates, active, minimum).ok_or_else(|| {
        quota_error(
            provider,
            &format!(
                "No linked {name} home meets the requested minimum with current live quota data"
            ),
        )
    })?;
    let account = before
        .accounts
        .iter()
        .find(|account| account.label == selected.account)
        .ok_or_else(|| {
            quota_error(
                provider,
                "The measured native account is no longer configured",
            )
        })?
        .clone();
    let observed_at = results
        .payloads
        .iter()
        .find(|payload| payload.selected_account_id.as_deref() == Some(account.id.as_str()))
        .ok_or_else(|| {
            quota_error(
                provider,
                "The selected native account has no verified observation",
            )
        })?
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
            provider,
            before,
            scopes,
            results,
            minimum,
            selected_id,
        }),
    })
}

fn quota_error(provider: RunProvider, message: &str) -> CautError {
    CautError::ProviderUnavailable {
        provider: provider.provider().cli_name().into(),
        message: message.into(),
    }
}

fn verify_observations(
    provider: RunProvider,
    before: &ProviderTokenAccountData,
    scopes: &HashMap<(Provider, String), String>,
    results: &UsageResults,
) -> Result<()> {
    if !results.errors.is_empty() {
        return Err(quota_error(
            provider,
            &format!(
                "Quota-aware launch requires successful observations for every linked {} home: {}",
                provider.provider().display_name(),
                results.errors.join("; ")
            ),
        ));
    }
    let linked_count = before
        .accounts
        .iter()
        .filter(|account| provider.has_profile(account))
        .count();
    let mut seen = HashSet::new();
    if scopes.len() != linked_count
        || results.payloads.len() != linked_count
        || results.payloads.iter().any(|payload| {
            let Some(id) = payload.selected_account_id.as_ref() else {
                return true;
            };
            payload.cache.is_some()
                || payload.provider != provider.provider().cli_name()
                || !seen.insert(id)
                || scopes
                    .get(&(provider.provider(), id.clone()))
                    .is_none_or(|scope| payload.observation_scope.as_ref() != Some(scope))
                || !before.accounts.iter().any(|account| {
                    account.id == *id && payload.account.as_deref() == Some(account.label.as_str())
                })
        })
    {
        return Err(quota_error(
            provider,
            &format!(
                "Every linked {} home must have a live observation bound to its exact saved identity and source; cached or incomplete results cannot authorize a launch",
                provider.provider().display_name(),
            ),
        ));
    }
    Ok(())
}

impl QuotaEvidence {
    fn verify(&self, store: &TokenAccountStore) -> Result<()> {
        let name = self.provider.provider().display_name();
        if store.get_provider(self.provider.provider()) != Some(&self.before) {
            return Err(CautError::Config(format!(
                "Saved {name} accounts changed during measurement; retry the native launch"
            )));
        }
        let scopes = saved_account_scopes(
            &quota_args(self.provider),
            &Config::load_for_invocation()?,
            linked_store(self.provider, &self.before)?,
        )?;
        if scopes != self.scopes {
            return Err(CautError::Config(format!(
                "{name} credentials or source policy changed during measurement; retry the native launch"
            )));
        }
        verify_observations(self.provider, &self.before, &scopes, &self.results)?;
        let selected = self
            .before
            .accounts
            .iter()
            .find(|account| account.id == self.selected_id)
            .ok_or_else(|| {
                quota_error(
                    self.provider,
                    "The selected native account is no longer configured",
                )
            })?;
        if !ranked_accounts(&self.results, None)
            .iter()
            .any(|candidate| {
                candidate.account == selected.label && candidate.qualifies(self.minimum)
            })
        {
            return Err(quota_error(
                self.provider,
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
            let provider_name = if plan.provider == "gemini" {
                "Gemini"
            } else {
                "Codex"
            };
            // Escape metadata so labels and paths cannot inject terminal control
            // sequences. Arguments and credentials never enter this view.
            let mut output = format!(
                "{heading}{provider_name} launch preview\n\nAccount: {}\nNative home: {}\nExecutable: {}\nScope: this process\n",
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
        let gemini = Cli::try_parse_from([
            "caut",
            "run",
            "--provider",
            "gemini",
            "--",
            "-p",
            "private prompt",
        ])
        .unwrap();
        let Some(Commands::Run(gemini_args)) = gemini.command else {
            panic!("expected Gemini run command");
        };
        assert_eq!(
            gemini_args.arguments,
            ["-p", "private prompt"].map(OsString::from)
        );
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
