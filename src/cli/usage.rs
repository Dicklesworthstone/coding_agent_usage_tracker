//! Usage command implementation.

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::cli::prompt::{ProviderPromptData, update_cache as update_prompt_cache};
use crate::cli::watch;
use crate::core::credential_health::{AuthHealthAggregator, OverallHealth};
use crate::core::fetch_plan::{FetchContext, SourceMode};
use crate::core::models::{CreditsSnapshot, ProviderPayload, RobotOutput, UsageSnapshot};
use crate::core::pipeline::{FetchRequest, fetch_requests};
use crate::core::provider::{Provider, ProviderSelection};
use crate::core::status::StatusFetcher;
use crate::error::{CautError, Result};
use crate::render::{human, robot};
use crate::storage::config::{Config, ENV_CONFIG, ENV_PROVIDERS, ENV_TIMEOUT};
use crate::storage::token_accounts::{AccountSelection, TokenAccountStore};
use crate::storage::{AppPaths, HistoryStore, RetentionPolicy, SnapshotTrigger};
use std::path::Path;
use tokio::time::Duration;

/// The general timeout `Config::default()` writes; a config file that keeps
/// it has not asked for a global override.
const DEFAULT_CONFIG_TIMEOUT_SECS: u64 = 30;

/// Load and validate the config file, honoring `CAUT_CONFIG`.
///
/// # Errors
/// Returns an error if the file exists but is invalid.
fn load_config() -> Result<Config> {
    let config = match std::env::var(ENV_CONFIG) {
        Ok(path) if !path.trim().is_empty() => Config::load_from(Path::new(path.trim()))?,
        _ => Config::load()?,
    };
    config.validate()?;
    Ok(config)
}

/// Which providers to fetch.
///
/// `--provider` wins (`both`, `all` or a name), then `CAUT_PROVIDERS`, then
/// the config file's `default_providers`, then Codex + Claude. Providers the
/// config disables (`[providers.<name>] enabled = false`) are dropped from
/// the env and config lists, but an explicit `--provider` is honored.
///
/// # Errors
/// Returns an error for an unknown provider name or when every listed
/// provider is disabled.
fn resolve_providers(
    arg: Option<&str>,
    env: Option<&str>,
    config: &Config,
) -> Result<Vec<Provider>> {
    if let Some(arg) = arg {
        return Ok(ProviderSelection::from_arg(arg)?.providers());
    }
    let listed: Vec<Provider> = if let Some(env) = env.filter(|e| !e.trim().is_empty()) {
        env.split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(Provider::from_cli_name)
            .collect::<Result<_>>()?
    } else if config.providers.default_providers.is_empty() {
        ProviderSelection::default().providers()
    } else {
        config
            .providers
            .default_providers
            .iter()
            .map(|name| Provider::from_cli_name(name))
            .collect::<Result<_>>()?
    };
    let mut providers: Vec<Provider> = Vec::new();
    for provider in listed {
        if config.providers.is_enabled(provider.cli_name()) && !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    if providers.is_empty() {
        return Err(CautError::Config(
            "Every selected provider is disabled in the config file; pass --provider <name>"
                .to_string(),
        ));
    }
    Ok(providers)
}

/// Resolve daemon/watch subscriptions using the same provider selection as
/// an ordinary usage fetch, including environment and configuration values.
pub(crate) fn resolve_usage_providers(args: &UsageArgs) -> Result<Vec<Provider>> {
    let config = load_config()?;
    resolve_providers(
        args.provider.as_deref(),
        std::env::var(ENV_PROVIDERS).ok().as_deref(),
        &config,
    )
}

/// Timeout for one provider from configuration: its own
/// `timeout_seconds`, else `CAUT_TIMEOUT`, else a non-default
/// `general.timeout_seconds`; `None` keeps the provider's built-in default.
fn configured_timeout(
    provider: Provider,
    config: &Config,
    env_timeout: Option<u64>,
) -> Option<Duration> {
    config
        .providers
        .settings
        .get(provider.cli_name())
        .and_then(|s| s.timeout_seconds)
        .or(env_timeout)
        .or_else(|| {
            (config.general.timeout_seconds != DEFAULT_CONFIG_TIMEOUT_SECS)
                .then_some(config.general.timeout_seconds)
        })
        .map(Duration::from_secs)
}

/// Turn providers plus an account selection into fetch requests.
///
/// Without a selection every provider is fetched once using its configured
/// active token account, or local credentials when none exists. A selection
/// (`--account`, `--account-index`,
/// `--all-accounts`) needs exactly one provider that supports token accounts
/// and yields one request per chosen account, as in `CodexBar`.
///
/// # Errors
/// Returns an error for a selection over several providers, a provider
/// without token-account support, or a selection that matches nothing.
fn build_requests(
    providers: &[Provider],
    selection: &AccountSelection,
    load_store: impl FnOnce() -> Result<TokenAccountStore>,
) -> Result<Vec<FetchRequest>> {
    if !selection.is_explicit() {
        let store = if providers.iter().any(|p| p.supports_token_accounts()) {
            Some(load_store()?)
        } else {
            None
        };
        return Ok(providers
            .iter()
            .map(|&provider| {
                let mut request = FetchRequest::new(provider);
                if provider.supports_token_accounts()
                    && let Some(account) = store.as_ref().and_then(|s| s.get_active(provider))
                {
                    request.ctx = FetchContext::with_account(&account.label, &account.token)
                        .with_account_id(&account.id);
                }
                request
            })
            .collect());
    }
    let [provider] = providers else {
        return Err(CautError::Config(
            "Account selection (--account, --account-index, --all-accounts) needs a single provider: add --provider <name>".to_string(),
        ));
    };
    if !provider.supports_token_accounts() {
        return Err(CautError::Config(format!(
            "{} does not support token accounts",
            provider.display_name()
        )));
    }
    let store = load_store()?;
    let accounts = store.resolve(*provider, selection)?;
    Ok(accounts
        .into_iter()
        .map(|account| FetchRequest {
            provider: *provider,
            ctx: FetchContext::with_account(&account.label, &account.token)
                .with_account_id(&account.id),
            timeout: None,
        })
        .collect())
}

#[derive(Debug, Clone)]
pub(crate) struct UsageResults {
    pub payloads: Vec<ProviderPayload>,
    pub errors: Vec<String>,
}

/// Execute the usage command.
///
/// # Errors
/// Returns an error if argument validation fails, provider fetching fails,
/// or output rendering encounters an error.
pub async fn execute(
    args: &UsageArgs,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    // Validate arguments
    args.validate()?;

    // Prune history on startup
    let paths = AppPaths::new();
    if let Ok(store) = HistoryStore::open(&paths.history_db_file())
        && let Err(e) = store.maybe_prune(&RetentionPolicy::default())
    {
        tracing::warn!("Failed to prune history: {}", e);
    }

    // TUI mode implies watch mode
    if args.tui {
        let interval = args.interval;
        if interval == 0 {
            return Err(CautError::Config(
                "Watch interval must be greater than 0 seconds".to_string(),
            ));
        }
        return crate::tui::run_dashboard(args, interval).await;
    }

    if args.watch {
        let interval = Duration::from_secs(args.interval);
        if interval.is_zero() {
            return Err(CautError::Config(
                "Watch interval must be greater than 0 seconds".to_string(),
            ));
        }
        return watch::run_watch(args, format, pretty, no_color, interval).await;
    }

    let results = fetch_usage(args).await?;
    render_usage_results(&results, format, pretty, no_color)?;

    if !results.errors.is_empty() {
        return Err(CautError::PartialFailure {
            failed: results.errors.len(),
        });
    }

    Ok(())
}

pub(crate) async fn fetch_usage(args: &UsageArgs) -> Result<UsageResults> {
    fetch_usage_with_trigger(args, SnapshotTrigger::Manual).await
}

/// Fetch through the shared pipeline and attribute persisted snapshots to
/// the action that triggered them (manual, periodic, or credential switch).
pub(crate) async fn fetch_usage_with_trigger(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
) -> Result<UsageResults> {
    fetch_usage_context(args, trigger, true).await
}

/// Observe the currently installed provider login. The credential daemon
/// uses this path so saved token accounts cannot mask a local login switch.
/// Explicit account selectors, if supplied, keep their ordinary meaning.
pub(crate) async fn fetch_local_usage_with_trigger(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
) -> Result<UsageResults> {
    fetch_usage_context(args, trigger, false).await
}

async fn fetch_usage_context(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
    use_active_account: bool,
) -> Result<UsageResults> {
    let config = load_config()?;
    let providers = resolve_providers(
        args.provider.as_deref(),
        std::env::var(ENV_PROVIDERS).ok().as_deref(),
        &config,
    )?;
    let source_mode = args.effective_source();

    tracing::debug!(?providers, ?source_mode, "Starting usage fetch");

    let account_selection = AccountSelection {
        label: args.account.clone(),
        index: args.account_index.map(|i| i.saturating_sub(1)),
        all: args.all_accounts,
    };
    // A CLI/local source observes the installed login, not a saved token.
    // An explicit account selector still takes precedence and receives the
    // provider's normal unsupported-strategy error when it cannot be used.
    let select_active =
        use_active_account && !matches!(source_mode, SourceMode::Cli | SourceMode::Local);
    let mut requests = if select_active || account_selection.is_explicit() {
        build_requests(&providers, &account_selection, || {
            TokenAccountStore::load(&AppPaths::new().token_accounts_file())
        })?
    } else {
        providers
            .iter()
            .map(|&provider| FetchRequest::new(provider))
            .collect()
    };
    let env_timeout = std::env::var(ENV_TIMEOUT)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0);
    for request in &mut requests {
        request.timeout = configured_timeout(request.provider, &config, env_timeout);
    }

    // Fetch usage data from providers (CLI --timeout beats configured ones)
    let timeout_override = args.effective_timeout_override().map(Duration::from_secs);
    let outcomes = fetch_requests(&requests, source_mode, timeout_override).await;

    // Optionally fetch status
    let status_fetcher = if args.status || config.general.include_status {
        Some(StatusFetcher::new())
    } else {
        None
    };

    // Build payloads
    let mut payloads = Vec::new();
    let mut errors = Vec::new();

    let history = HistoryStore::open(&AppPaths::new().history_db_file())
        .map_err(|e| tracing::warn!("History unavailable: {}", e))
        .ok();
    let auth_checker = AuthHealthAggregator::new();

    for (request, outcome) in requests.iter().zip(outcomes) {
        let duration_ms = outcome
            .attempts
            .iter()
            .try_fold(0_u64, |total, attempt| {
                total.checked_add(attempt.duration_ms)
            })
            .and_then(|total| i64::try_from(total).ok());
        match outcome.result {
            Ok(snapshot) => {
                let payload = build_payload(
                    request,
                    snapshot,
                    outcome.source_label,
                    outcome.credits,
                    status_fetcher.as_ref(),
                    &auth_checker,
                )
                .await;
                if let Some(store) = &history
                    && let Err(e) = store.record_fetch(
                        &payload,
                        trigger,
                        request.ctx.account_id.as_deref(),
                        duration_ms,
                    )
                {
                    tracing::warn!("Failed to record snapshot: {}", e);
                }
                payloads.push(payload);
            }
            Err(e) => {
                let name = request.ctx.account_label.as_ref().map_or_else(
                    || outcome.provider.cli_name().to_string(),
                    |label| format!("{} [{label}]", outcome.provider.cli_name()),
                );
                errors.push(format!("{name}: {e}"));
            }
        }
    }

    refresh_prompt_cache(&payloads);
    Ok(UsageResults { payloads, errors })
}

/// Construct the result once for rendering, history, the daemon and MCP.
async fn build_payload(
    request: &FetchRequest,
    snapshot: UsageSnapshot,
    source: String,
    credits: Option<CreditsSnapshot>,
    status_fetcher: Option<&StatusFetcher>,
    auth_checker: &AuthHealthAggregator,
) -> ProviderPayload {
    let status = if let Some(fetcher) = status_fetcher
        && let Some(url) = request.provider.status_page_url()
    {
        fetcher.fetch(url).await.ok()
    } else {
        None
    };

    // A successful fetch demonstrates that the credential actually used
    // works; a missing local credential file is not an actionable warning.
    let auth_health = auth_checker.check_provider(request.provider);
    let auth_warning = (auth_health.overall == OverallHealth::ExpiringSoon)
        .then(|| auth_health.warning_message())
        .flatten();

    ProviderPayload {
        provider: request.provider.cli_name().to_string(),
        account: request.ctx.account_label.clone().or_else(|| {
            snapshot
                .identity
                .as_ref()
                .and_then(|identity| identity.account_email.clone())
        }),
        version: None,
        source,
        status,
        usage: snapshot,
        credits,
        antigravity_plan_info: None,
        openai_dashboard: None,
        auth_warning,
    }
}

/// Update the shell-prompt cache with successful results.
fn refresh_prompt_cache(payloads: &[ProviderPayload]) {
    if payloads.is_empty() {
        return;
    }
    let prompt_data: Vec<ProviderPromptData> = payloads
        .iter()
        .map(|p| ProviderPromptData {
            provider: p.provider.clone(),
            primary_pct: p.usage.primary.as_ref().map(|w| w.used_percent),
            secondary_pct: p.usage.secondary.as_ref().map(|w| w.used_percent),
            credits_remaining: p.credits.as_ref().map(|c| c.remaining),
            cost_today_usd: None,
        })
        .collect();
    if let Err(e) = update_prompt_cache(&prompt_data) {
        tracing::warn!("Failed to update prompt cache: {}", e);
    }
}

pub(crate) fn render_usage_results(
    results: &UsageResults,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    match format {
        OutputFormat::Human => {
            let output = human::render_usage(&results.payloads, no_color)?;
            println!("{output}");

            for error in &results.errors {
                eprintln!("Error: {error}");
            }
        }
        OutputFormat::Json => {
            let robot_output = RobotOutput::usage(results.payloads.clone(), results.errors.clone());
            let output = if pretty {
                robot::render_json_pretty(&robot_output)?
            } else {
                robot::render_json(&robot_output)?
            };
            println!("{output}");
        }
        OutputFormat::Md => {
            let output = robot::render_markdown_usage(&results.payloads)?;
            println!("{output}");

            if !results.errors.is_empty() {
                println!("\n## Errors\n");
                for error in &results.errors {
                    println!("- {error}");
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::token_accounts::TokenAccount;

    fn store_with_zai_accounts() -> Result<TokenAccountStore> {
        let mut store = TokenAccountStore::empty();
        store.add(Provider::Zai, TokenAccount::new("personal", "tok-1"))?;
        store.add(Provider::Zai, TokenAccount::new("team", "tok-2"))?;
        Ok(store)
    }

    #[test]
    fn no_saved_accounts_keep_local_credential_discovery() {
        let requests = build_requests(
            &[Provider::Codex, Provider::Claude],
            &AccountSelection::default(),
            || Ok(TokenAccountStore::empty()),
        )
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.ctx.account_token().is_none()));
    }

    #[test]
    fn active_account_is_used_without_an_explicit_selection() {
        let mut store = store_with_zai_accounts().unwrap();
        store.set_active(Provider::Zai, "team").unwrap();
        let active_id = store.get_active(Provider::Zai).unwrap().id.clone();
        let requests = build_requests(
            &[Provider::Zai, Provider::Claude, Provider::JetBrainsAI],
            &AccountSelection::default(),
            || Ok(store),
        )
        .unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].ctx.account_label.as_deref(), Some("team"));
        assert_eq!(requests[0].ctx.account_token(), Some("tok-2"));
        assert_eq!(
            requests[0].ctx.account_id.as_deref(),
            Some(active_id.as_str())
        );
        assert!(requests[1].ctx.account_token().is_none());
        assert!(requests[2].ctx.account_token().is_none());
    }

    #[test]
    fn providers_without_token_accounts_do_not_load_the_store() {
        let requests = build_requests(
            &[Provider::JetBrainsAI, Provider::Gemini],
            &AccountSelection::default(),
            || panic!("local providers do not need the token store"),
        )
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.ctx.account_token().is_none()));
    }

    #[test]
    fn all_accounts_yields_one_request_per_account() {
        let selection = AccountSelection {
            all: true,
            ..Default::default()
        };
        let requests =
            build_requests(&[Provider::Zai], &selection, store_with_zai_accounts).unwrap();
        let labels: Vec<_> = requests
            .iter()
            .map(|r| r.ctx.account_label.as_deref().unwrap())
            .collect();
        assert_eq!(labels, ["personal", "team"]);
        assert_eq!(requests[1].ctx.account_token(), Some("tok-2"));
        assert!(requests.iter().all(|r| r.ctx.account_id.is_some()));
        assert_ne!(requests[0].ctx.account_id, requests[1].ctx.account_id);
    }

    #[test]
    fn label_and_index_select_one_account() {
        let by_label = AccountSelection {
            label: Some("TEAM".into()),
            ..Default::default()
        };
        let requests =
            build_requests(&[Provider::Zai], &by_label, store_with_zai_accounts).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].ctx.account_token(), Some("tok-2"));

        let by_index = AccountSelection {
            index: Some(0),
            ..Default::default()
        };
        let requests =
            build_requests(&[Provider::Zai], &by_index, store_with_zai_accounts).unwrap();
        assert_eq!(requests[0].ctx.account_token(), Some("tok-1"));
    }

    #[test]
    fn selection_needs_one_supporting_provider() {
        let selection = AccountSelection {
            all: true,
            ..Default::default()
        };
        let err = build_requests(
            &[Provider::Codex, Provider::Claude],
            &selection,
            store_with_zai_accounts,
        )
        .unwrap_err();
        assert!(err.to_string().contains("single provider"));

        let err = build_requests(
            &[Provider::JetBrainsAI],
            &selection,
            store_with_zai_accounts,
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not support token accounts"));
    }

    fn config_from(toml_text: &str) -> Config {
        let config: Config = toml::from_str(toml_text).unwrap();
        config.validate().unwrap();
        config
    }

    #[test]
    fn providers_flag_beats_env_and_config() {
        let config = config_from("[providers]\ndefault_providers = [\"zai\"]\n");
        assert_eq!(
            resolve_providers(Some("copilot"), Some("cursor"), &config).unwrap(),
            [Provider::Copilot]
        );
        assert_eq!(
            resolve_providers(None, Some("cursor, kiro"), &config).unwrap(),
            [Provider::Cursor, Provider::Kiro]
        );
        assert_eq!(
            resolve_providers(None, None, &config).unwrap(),
            [Provider::Zai]
        );
        assert!(resolve_providers(None, Some("nope"), &config).is_err());
    }

    #[test]
    fn disabled_providers_are_dropped_unless_named() {
        let config = config_from(
            "[providers]\ndefault_providers = [\"claude\", \"codex\", \"claude\"]\n[providers.codex]\nenabled = false\n",
        );
        assert_eq!(
            resolve_providers(None, None, &config).unwrap(),
            [Provider::Claude],
            "disabled dropped, duplicates collapsed"
        );
        assert_eq!(
            resolve_providers(Some("codex"), None, &config).unwrap(),
            [Provider::Codex]
        );
        let all_disabled = config_from(
            "[providers]\ndefault_providers = [\"codex\"]\n[providers.codex]\nenabled = false\n",
        );
        assert!(resolve_providers(None, None, &all_disabled).is_err());
    }

    #[test]
    fn default_providers_without_config() {
        let config = Config::default();
        let providers = resolve_providers(None, None, &config).unwrap();
        assert!(providers.contains(&Provider::Claude));
        assert!(providers.contains(&Provider::Codex));
    }

    #[test]
    fn configured_timeout_precedence() {
        let config = config_from(
            "[general]\ntimeout_seconds = 45\n[providers.cursor]\ntimeout_seconds = 7\n",
        );
        assert_eq!(
            configured_timeout(Provider::Cursor, &config, Some(12)),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            configured_timeout(Provider::Zai, &config, Some(12)),
            Some(Duration::from_secs(12))
        );
        assert_eq!(
            configured_timeout(Provider::Zai, &config, None),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            configured_timeout(Provider::Zai, &Config::default(), None),
            None,
            "the default general timeout keeps provider defaults"
        );
    }

    #[test]
    fn selection_errors_propagate_from_the_store() {
        let selection = AccountSelection {
            label: Some("missing".into()),
            ..Default::default()
        };
        assert!(build_requests(&[Provider::Zai], &selection, store_with_zai_accounts).is_err());
        let selection = AccountSelection {
            all: true,
            ..Default::default()
        };
        assert!(
            build_requests(&[Provider::Zai], &selection, || Ok(
                TokenAccountStore::empty()
            ))
            .is_err()
        );
    }
}
