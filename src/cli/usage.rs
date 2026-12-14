//! Usage command implementation.

use crate::cli::args::{OutputFormat, UsageArgs};
use crate::cli::prompt::{ProviderPromptData, update_cache as update_prompt_cache};
use crate::cli::watch;
use crate::core::credential_health::AuthHealthAggregator;
use crate::core::fetch_plan::{FetchAttempt, FetchContext, FetchOutcome, SourceMode};
use crate::core::models::{
    CreditsSnapshot, ProviderPayload, RobotOutput, StatusIndicator, StatusPayload, UsageSnapshot,
};
use crate::core::pipeline::{FetchRequest, fetch_monitored_requests, fetch_requests};
use crate::core::prediction::forecast_from_store;
use crate::core::provider::{Provider, ProviderSelection};
use crate::core::status::StatusFetcher;
use crate::error::{CautError, Result};
use crate::render::{human, robot};
use crate::storage::cache::OfflineCache;
use crate::storage::config::{Config, ENV_PROVIDERS, ENV_TIMEOUT};
use crate::storage::token_accounts::{AccountSelection, TokenAccountStore};
use crate::storage::{AppPaths, HistoryStore, SnapshotTrigger};
use futures::FutureExt;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::sync::LazyLock;
use tokio::time::Duration;

/// The general timeout `Config::default()` writes; a config file that keeps
/// it has not asked for a global override.
const DEFAULT_CONFIG_TIMEOUT_SECS: u64 = 30;

/// Share the public feed cache across watch, daemon and MCP polling cycles.
static STATUS: LazyLock<StatusFetcher> = LazyLock::new(StatusFetcher::new);

/// Load and validate the config file, honoring `CAUT_CONFIG`.
///
/// # Errors
/// Returns an error if the file exists but is invalid.
fn load_config() -> Result<Config> {
    Config::load_for_invocation()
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
pub(super) fn resolve_providers(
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
/// active token account, or local credentials when none exists. All-account
/// selection expands each provider independently, preserving local discovery
/// for providers without saved accounts. A label or index selects exactly one
/// account of a single provider.
///
/// # Errors
/// Returns an error for a label/index selection over several providers, a
/// provider without token-account support, or a selection that matches nothing.
fn build_requests(
    providers: &[Provider],
    selection: &AccountSelection,
    load_store: impl FnOnce() -> Result<TokenAccountStore>,
) -> Result<Vec<FetchRequest>> {
    if !selection.is_explicit() || selection.all {
        let store = if providers.iter().any(|p| p.supports_token_accounts()) {
            Some(load_store()?)
        } else {
            None
        };
        return Ok(providers
            .iter()
            .flat_map(|&provider| {
                let accounts = store
                    .as_ref()
                    .filter(|_| provider.supports_token_accounts())
                    .map_or_else(Vec::new, |store| {
                        if selection.all {
                            store.get_all(provider)
                        } else {
                            store.get_active(provider).into_iter().collect()
                        }
                    });
                if accounts.is_empty() {
                    vec![FetchRequest::new(provider)]
                } else {
                    accounts
                        .into_iter()
                        .map(|account| FetchRequest {
                            provider,
                            ctx: account.fetch_context(),
                            timeout: None,
                        })
                        .collect()
                }
            })
            .collect());
    }
    let [provider] = providers else {
        return Err(CautError::Config(
            "Account selection (--account, --account-index) needs a single provider: add --provider <name>".to_string(),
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
            ctx: account.fetch_context(),
            timeout: None,
        })
        .collect())
}

#[derive(Debug, Clone)]
pub(crate) struct UsageResults {
    pub payloads: Vec<ProviderPayload>,
    pub errors: Vec<String>,
}

impl UsageResults {
    /// Apply text-only visibility after recording and caching the full observation.
    pub(super) fn apply_credit_visibility(&mut self, args: &UsageArgs, format: OutputFormat) {
        if args.no_credits && format != OutputFormat::Json {
            for payload in &mut self.payloads {
                payload.credits = None;
                payload.usage.balances.clear();
            }
        }
    }
}

/// Typed outcomes for the daemon's polling policy. Cached fallback payloads
/// still carry the failed live outcome, so they cannot close a circuit.
#[derive(Debug)]
pub(crate) struct ProviderFetchResult {
    pub provider: Provider,
    /// Row written by this live fetch. Cached results and failed writes have no ID.
    pub snapshot_id: Option<i64>,
    pub error: Option<CautError>,
}

#[derive(Debug)]
pub(crate) struct UsageFetchReport {
    pub results: UsageResults,
    pub outcomes: Vec<ProviderFetchResult>,
}

/// Write the selected observations in the `CodexBar` array format.
///
/// # Errors
/// Returns an error for invalid arguments or if any requested fetch failed.
pub async fn execute_codexbar(args: &UsageArgs, pretty: bool) -> Result<()> {
    args.validate()?;
    let results = fetch_usage(args).await?;
    let output = crate::render::codexbar::usage(&results.payloads, pretty)?;
    println!("{output}");
    for payload in &results.payloads {
        if let Some(cache) = &payload.cache {
            eprintln!(
                "{}: {} ({}, observed {})",
                payload.provider,
                cache.label(),
                cache.reason,
                payload.usage.updated_at,
            );
        }
        let has_ledger = payload
            .credits
            .as_ref()
            .is_some_and(|c| !c.events.is_empty());
        let has_dashboard_rows = payload.openai_dashboard.as_ref().is_some_and(|dashboard| {
            !dashboard.credit_events.is_empty() || !dashboard.daily_breakdown.is_empty()
        });
        if has_ledger || has_dashboard_rows {
            eprintln!(
                "{}: native ledger or dashboard rows lack service-level credit amounts. Use --json for these rows.",
                payload.provider,
            );
        }
        if let Some(warning) = &payload.auth_warning {
            eprintln!("{}: {warning}", payload.provider);
        }
    }
    for error in &results.errors {
        eprintln!("Error: {error}");
    }
    if !results.errors.is_empty() {
        return Err(CautError::PartialFailure {
            failed: results.errors.len(),
        });
    }
    Ok(())
}

/// A completed fetch with no observation writes yet. The daemon must verify
/// that its credential generation is current before committing this report.
pub(crate) struct PendingUsageReport {
    requests: Vec<FetchRequest>,
    cache_scopes: Vec<Option<String>>,
    source_mode: SourceMode,
    trigger: SnapshotTrigger,
    history: Option<HistoryStore>,
    history_error: Option<String>,
    fetched: Vec<FetchOutcome>,
    statuses: HashMap<&'static str, StatusPayload>,
    offline: bool,
    monitored_accounts: Option<(Provider, [u8; 32])>,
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

    let mut results = fetch_usage(args).await?;
    results.apply_credit_visibility(args, format);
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
    fetch_usage_context(args, trigger, true, None, false, load_token_accounts)
        .await
        .map(|report| report.commit().results)
}

/// Private credential-selection fingerprints for long-running direct monitors.
/// These identify the selected account/source without exporting credentials.
pub(crate) type PollingScopes = HashMap<Provider, ProviderPollingScope>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProviderPollingScope {
    /// Includes configuration even when native credentials cannot be fingerprinted.
    pub(crate) selection: Vec<String>,
    /// Only verified credential scopes may retain an account's prior observation.
    pub(crate) cache_scopes: Vec<Option<String>>,
}

pub(crate) fn polling_selection_scopes(args: &UsageArgs) -> Result<PollingScopes> {
    let config = load_config()?;
    let mode = args.effective_source();
    let requests = prepare_usage_requests(args, &config, mode, true, load_token_accounts)?;
    let scopes: Vec<_> = requests
        .iter()
        .map(|request| cache_scope(request, mode))
        .collect();
    Ok(polling_request_scopes(&requests, mode, &scopes))
}

/// The exact requests a usage read would make, without contacting a provider
/// or changing storage. Fingerprints stay private to local readers; labels
/// alone cannot prove which credential produced a saved observation.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct UsageReadSelection {
    pub(crate) provider: Provider,
    pub(crate) account_label: Option<String>,
    pub(crate) cache_scope: Option<String>,
    generation: MonitoredScopes,
}

pub(crate) fn usage_read_selections(args: &UsageArgs) -> Result<Vec<UsageReadSelection>> {
    let config = load_config()?;
    let mode = args.effective_source();
    let requests = prepare_usage_requests(args, &config, mode, true, load_token_accounts)?;
    Ok(requests
        .iter()
        .map(|request| {
            let cache_scope = cache_scope(request, mode);
            UsageReadSelection {
                provider: request.provider,
                account_label: request.ctx.account_label.clone(),
                generation: monitored_request_scopes(
                    std::slice::from_ref(request),
                    mode,
                    std::slice::from_ref(&cache_scope),
                ),
                cache_scope,
            }
        })
        .collect())
}

/// Reconstruct each saved credential's exact private observation fingerprint
/// without fetching or persisting anything. Automatic selection uses this with
/// the token store held under its writer lock before accepting quota evidence.
pub(crate) fn saved_account_scopes(
    args: &UsageArgs,
    config: &Config,
    store: TokenAccountStore,
) -> Result<HashMap<(Provider, String), String>> {
    let mode = args.effective_source();
    let requests = prepare_usage_requests(args, config, mode, true, || Ok(store))?;
    let mut scopes = HashMap::new();
    for request in requests {
        if let Some(id) = request.ctx.account_id.as_ref()
            && let Some(scope) = cache_scope(&request, mode)
            && scopes
                .insert((request.provider, id.clone()), scope)
                .is_some()
        {
            return Err(CautError::Config(
                "Saved account identifiers must be unique to authorize automatic selection".into(),
            ));
        }
    }
    Ok(scopes)
}

/// Daemon request generations include policy even when a provider cannot
/// fingerprint its native credentials. These are private admission markers,
/// never substitutes for a credential-verified observation cache scope.
pub(crate) type MonitoredScopes = HashMap<Provider, Vec<String>>;

#[derive(Default)]
pub(crate) struct MonitoredSelection {
    pub(crate) providers: Vec<Provider>,
    pub(crate) scopes: MonitoredScopes,
}

pub(crate) fn monitored_selection(args: &UsageArgs) -> Result<MonitoredSelection> {
    let config = load_config()?;
    let mode = args.effective_source();
    // Match fetch_monitored_usage: native logins are the default, while an
    // explicit all-account selection expands saved accounts with native fallback.
    let requests = prepare_usage_requests(args, &config, mode, false, load_token_accounts)?;
    let scopes: Vec<_> = requests
        .iter()
        .map(|request| cache_scope(request, mode))
        .collect();
    let mut providers = Vec::new();
    for request in &requests {
        if !providers.contains(&request.provider) {
            providers.push(request.provider);
        }
    }
    Ok(MonitoredSelection {
        providers,
        scopes: monitored_request_scopes(&requests, mode, &scopes),
    })
}

fn monitored_request_scopes(
    requests: &[FetchRequest],
    mode: SourceMode,
    credential_scopes: &[Option<String>],
) -> MonitoredScopes {
    let mut scopes = MonitoredScopes::new();
    for (request, credentials) in requests.iter().zip(credential_scopes) {
        // Request preparation canonicalizes aliases and ordering. Keep None
        // distinct from a configured allowlist because it changes native
        // credential discovery and recovery behavior for some providers.
        let selection = serde_json::json!([
            request.provider.cli_name(),
            format!("{mode:?}"),
            request.ctx.api_base,
            request.ctx.account_id,
            request.ctx.account_label,
            request.ctx.strategies,
            credentials,
        ]);
        scopes
            .entry(request.provider)
            .or_default()
            .push(hex::encode(Sha256::digest(
                selection.to_string().as_bytes(),
            )));
    }
    for selected in scopes.values_mut() {
        selected.sort();
    }
    scopes
}

fn polling_request_scopes(
    requests: &[FetchRequest],
    mode: SourceMode,
    credential_scopes: &[Option<String>],
) -> PollingScopes {
    let mut scopes: PollingScopes = monitored_request_scopes(requests, mode, credential_scopes)
        .into_iter()
        .map(|(provider, selection)| {
            (
                provider,
                ProviderPollingScope {
                    selection,
                    cache_scopes: Vec::new(),
                },
            )
        })
        .collect();
    for (request, scope) in requests.iter().zip(credential_scopes) {
        scopes
            .entry(request.provider)
            .or_default()
            .cache_scopes
            .push(scope.clone());
    }
    for selected in scopes.values_mut() {
        selected.cache_scopes.sort();
    }
    scopes
}

/// Preserve ordinary usage account selection while admitting only permitted
/// providers. Callers recheck selection before committing the pending report.
pub(crate) async fn fetch_polled_usage(
    args: &UsageArgs,
    permitted_providers: &[Provider],
) -> Result<PendingUsageReport> {
    fetch_usage_context(
        args,
        SnapshotTrigger::Periodic,
        true,
        Some(permitted_providers),
        true,
        load_token_accounts,
    )
    .await
}

/// Observe the currently installed provider login. The daemon supplies only
/// providers whose circuit permits a request; filtering happens before any
/// network or credential work. Explicit account selectors retain their meaning.
/// History and caches are written only when the caller commits the report.
pub(crate) async fn fetch_local_usage_with_trigger(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
    permitted_providers: &[Provider],
) -> Result<PendingUsageReport> {
    fetch_usage_context(
        args,
        trigger,
        false,
        Some(permitted_providers),
        false,
        load_token_accounts,
    )
    .await
}

/// The daemon can monitor the saved accounts of each admitted provider. Keep
/// the exact registry revision with the pending result so replaced credentials
/// cannot publish observations when the request completes.
pub(crate) async fn fetch_monitored_usage(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
    provider: Provider,
) -> Result<PendingUsageReport> {
    if !args.all_accounts || !provider.supports_token_accounts() {
        let mut args = args.clone();
        args.all_accounts = false;
        return fetch_local_usage_with_trigger(&args, trigger, &[provider]).await;
    }
    let store = load_token_accounts()?;
    let revision = token_account_revision(&store, provider)?;
    let registry = saved_account_records(&store, provider)?;
    let mut args = args.clone();
    args.all_accounts = !store.get_all(provider).is_empty();
    let mut pending =
        fetch_usage_context(&args, trigger, false, Some(&[provider]), true, || Ok(store)).await?;
    // A linked native renewal can replace only its credential generation.
    // Admit the new revision after a fresh measurement, while retaining the
    // original guard for registry edits or another native change.
    let revision = refreshed_account_revision(&pending, provider, &registry).unwrap_or(revision);
    pending.monitored_accounts = Some((provider, revision));
    Ok(pending)
}

fn saved_account_records(store: &TokenAccountStore, provider: Provider) -> Result<Vec<u8>> {
    let mut accounts = store.get_all(provider);
    accounts.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    Ok(serde_json::to_vec(&accounts)?)
}

fn token_account_revision(store: &TokenAccountStore, provider: Provider) -> Result<[u8; 32]> {
    let mut accounts = store.get_all(provider);
    accounts.sort_unstable_by(|left, right| left.id.cmp(&right.id));
    let mut digest = Sha256::new();
    // Preserve the configured native destination as well as its current token.
    // Active-index changes do not alter an all-account monitor's selection.
    digest.update(saved_account_records(store, provider)?);
    for account in accounts {
        for value in [
            account.id.as_str(),
            account.label.as_str(),
            account.credential(),
        ] {
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
    }
    Ok(digest.finalize().into())
}

fn refreshed_account_revision(
    pending: &PendingUsageReport,
    provider: Provider,
    registry: &[u8],
) -> Option<[u8; 32]> {
    if provider != Provider::Codex
        || !pending
            .requests
            .iter()
            .any(|request| request.provider == provider && request.ctx.codex_profile.is_some())
    {
        return None;
    }
    let current = load_token_accounts().ok()?;
    if saved_account_records(&current, provider).ok()?.as_slice() != registry {
        return None;
    }
    let accounts = current.get_all(provider);
    if accounts.len() != pending.requests.len()
        || accounts.iter().any(|account| {
            let matches: Vec<_> = pending
                .requests
                .iter()
                .filter(|request| request.ctx.account_id.as_deref() == Some(account.id.as_str()))
                .collect();
            let [request] = matches.as_slice() else {
                return true;
            };
            request.provider != provider
                || request.ctx.account_label.as_deref() != Some(account.label.as_str())
                || request.ctx.account_token.as_deref() != Some(account.credential())
        })
    {
        return None;
    }
    token_account_revision(&current, provider).ok()
}

pub(super) fn monitored_account_revisions(
    providers: &[Provider],
) -> Result<HashMap<Provider, [u8; 32]>> {
    if !providers
        .iter()
        .any(|provider| provider.supports_token_accounts())
    {
        return Ok(HashMap::new());
    }
    let store = load_token_accounts()?;
    providers
        .iter()
        .copied()
        .filter(|provider| provider.supports_token_accounts())
        .map(|provider| Ok((provider, token_account_revision(&store, provider)?)))
        .collect()
}

fn load_token_accounts() -> Result<TokenAccountStore> {
    TokenAccountStore::load(&AppPaths::new().token_accounts_file())
}

/// Associate each admitted live measurement with the exact saved credential
/// used for that request. Project names in Vertex history are not token labels.
pub(super) async fn fetch_token_account_usage(
    provider: Provider,
    store: TokenAccountStore,
) -> Result<UsageResults> {
    let args = UsageArgs {
        provider: Some(provider.cli_name().to_string()),
        all_accounts: true,
        ..UsageArgs::default()
    };
    let report = fetch_usage_context(&args, SnapshotTrigger::Manual, true, None, false, || {
        Ok(store)
    })
    .await?;
    let labels: HashMap<_, _> = report
        .requests
        .iter()
        .zip(&report.cache_scopes)
        .filter_map(|(request, scope)| Some((scope.clone()?, request.ctx.account_label.clone()?)))
        .collect();
    let mut results = report.commit_with_prompt(false).results;
    for payload in &mut results.payloads {
        payload.account = payload
            .observation_scope
            .as_ref()
            .and_then(|scope| labels.get(scope))
            .cloned();
    }
    Ok(results)
}

async fn fetch_usage_context(
    args: &UsageArgs,
    trigger: SnapshotTrigger,
    use_active_account: bool,
    permitted_providers: Option<&[Provider]>,
    stop_on_rate_limit: bool,
    load_store: impl FnOnce() -> Result<TokenAccountStore>,
) -> Result<PendingUsageReport> {
    let config = load_config()?;
    let source_mode = args.effective_source();
    let mut requests =
        prepare_usage_requests(args, &config, source_mode, use_active_account, load_store)?;
    if let Some(permitted) = permitted_providers {
        requests.retain(|request| permitted.contains(&request.provider));
    }
    let cache_scopes: Vec<_> = requests
        .iter()
        .map(|request| cache_scope(request, source_mode))
        .collect();
    let mut pending = PendingUsageReport {
        requests,
        cache_scopes,
        source_mode,
        trigger,
        history: None,
        history_error: None,
        fetched: Vec::new(),
        statuses: HashMap::new(),
        offline: args.offline,
        monitored_accounts: None,
    };
    if pending.requests.is_empty() || pending.offline {
        return Ok(pending);
    }

    // Invalid retention settings fail before collection. Runtime storage errors
    // accompany live results instead of preventing a usable provider refresh.
    (pending.history, pending.history_error) = maintained_usage_history(&config)?;
    let timeout_override = args.effective_timeout_override().map(Duration::from_secs);
    let fetch_started = tokio::time::Instant::now();
    let requests = &pending.requests;
    let (fetched, statuses) = fetch_with_status(
        async {
            if stop_on_rate_limit {
                fetch_monitored_requests(requests, source_mode, timeout_override).await
            } else {
                fetch_requests(requests, source_mode, timeout_override).await
            }
        },
        async {
            if args.status || config.general.include_status {
                STATUS
                    .fetch_many(
                        requests
                            .iter()
                            .filter_map(|r| r.provider.status_page_url())
                            .collect(),
                    )
                    .await
            } else {
                HashMap::default()
            }
        },
    )
    .await;
    pending.fetched = fetched;
    pending.statuses = statuses;
    refetch_changed_native_credentials(
        &mut pending,
        timeout_override,
        fetch_started,
        |request, mode, remaining| async move {
            fetch_requests(&[request], mode, Some(remaining))
                .await
                .pop()
                .expect("one request produces one outcome")
        },
    )
    .await;
    Ok(pending)
}

/// Native renewal or a concurrent login-owner update changes the credential
/// scope. Discard the first observation and measure once under the new scope,
/// rather than attributing old data to replacement credentials. The normal
/// commit guard still rejects a second change, and this retry shares the
/// original provider timeout budget.
async fn refetch_changed_native_credentials<F, Fut>(
    pending: &mut PendingUsageReport,
    timeout_override: Option<Duration>,
    started: tokio::time::Instant,
    mut fetch: F,
) where
    F: FnMut(FetchRequest, SourceMode, Duration) -> Fut,
    Fut: Future<Output = FetchOutcome>,
{
    // A received cooldown must reach the polling policy without waiting for
    // another provider request, even when native credentials changed as well.
    if pending.rate_limit_error().is_some() {
        return;
    }
    for (index, request) in pending.requests.iter_mut().enumerate() {
        let outcome = &pending.fetched[index];
        if !outcome.is_success() {
            continue;
        }
        let mut verification = request.clone();
        if request.provider == Provider::Codex
            && let Some(profile) = &request.ctx.codex_profile
        {
            verification.ctx.account_token = profile.credential();
        }
        let native_source = match request.provider {
            Provider::Codex => {
                matches!(outcome.source_label.as_str(), "oauth" | "cli")
                    && crate::providers::codex::native_managed_credentials_available(
                        &verification.ctx,
                    )
            }
            Provider::Claude => {
                outcome.source_label == crate::providers::claude::SOURCE_OAUTH
                    && crate::providers::claude::native_file_credentials_available(&request.ctx)
            }
            _ => false,
        };
        if !native_source {
            continue;
        }
        let current_scope = cache_scope(&verification, pending.source_mode);
        if current_scope.is_none() || current_scope == pending.cache_scopes[index] {
            continue;
        }
        let budget = timeout_override
            .or(request.timeout)
            .unwrap_or_else(|| request.provider.default_timeout());
        let Some(remaining) = budget
            .checked_sub(started.elapsed())
            .filter(|remaining| !remaining.is_zero())
        else {
            continue;
        };
        pending.cache_scopes[index] = current_scope;
        verification.ctx.auth_recovery_disabled = true;
        *request = verification.clone();
        let mut refreshed = fetch(verification, pending.source_mode, remaining).await;
        let mut attempts = std::mem::take(&mut pending.fetched[index].attempts);
        attempts.append(&mut refreshed.attempts);
        refreshed.attempts = attempts;
        pending.fetched[index] = refreshed;
        if received_rate_limit(&pending.fetched).is_some() {
            break;
        }
    }
}

/// Status enrichment must not hold a received cooldown inside a cancellable
/// fetch. Return throttling immediately, keeping any status already available.
async fn fetch_with_status(
    usage_request: impl Future<Output = Vec<FetchOutcome>>,
    status_request: impl Future<Output = HashMap<&'static str, StatusPayload>>,
) -> (Vec<FetchOutcome>, HashMap<&'static str, StatusPayload>) {
    tokio::pin!(usage_request, status_request);
    tokio::select! {
        outcomes = &mut usage_request => {
            let statuses = if received_rate_limit(&outcomes).is_some() {
                status_request.as_mut().now_or_never().unwrap_or_default()
            } else {
                status_request.await
            };
            (outcomes, statuses)
        }
        statuses = &mut status_request => (usage_request.await, statuses),
    }
}

fn received_rate_limit(outcomes: &[FetchOutcome]) -> Option<&CautError> {
    outcomes
        .iter()
        .filter_map(|outcome| {
            outcome.result.as_ref().err().filter(|error| {
                matches!(
                    error,
                    CautError::RateLimited { .. }
                        | CautError::ProviderApiError {
                            status_code: Some(429),
                            ..
                        }
                )
            })
        })
        .max_by_key(|error| error.retry_after())
}

impl PendingUsageReport {
    /// The configuration and credential generation actually used by this
    /// report, including a successfully verified native credential renewal.
    pub(crate) fn monitored_scopes(&self) -> MonitoredScopes {
        monitored_request_scopes(&self.requests, self.source_mode, &self.cache_scopes)
    }

    /// The actual request generation, including a verified native-login retry.
    pub(crate) fn polling_scopes(&self) -> PollingScopes {
        polling_request_scopes(&self.requests, self.source_mode, &self.cache_scopes)
    }

    pub(crate) fn changed_account_registry(&self) -> Option<Provider> {
        let (provider, revision) = self.monitored_accounts?;
        match load_token_accounts() {
            Ok(store) if token_account_revision(&store, provider).ok() == Some(revision) => None,
            _ => Some(provider),
        }
    }
    /// Detect changes even when the filesystem watcher's debounce is pending.
    pub(crate) fn changed_providers(&self) -> Vec<Provider> {
        self.requests
            .iter()
            .zip(&self.cache_scopes)
            .filter_map(|(request, before)| {
                (cache_scope(request, self.source_mode) != *before).then_some(request.provider)
            })
            .collect()
    }

    /// A response already received from the provider can establish a cooldown
    /// even if an account switch prevents publishing its observation.
    pub(crate) fn rate_limit_error(&self) -> Option<&CautError> {
        received_rate_limit(&self.fetched)
    }

    /// Assemble and persist an admitted observation without yielding between
    /// the caller's generation check and writes to history or either cache.
    pub(crate) fn commit(self) -> UsageFetchReport {
        if let Some(provider) = self.changed_account_registry() {
            return UsageFetchReport {
                results: UsageResults {
                    payloads: Vec::new(),
                    errors: vec![format!(
                        "{}: saved credentials changed during refresh; retry for the current accounts",
                        provider.cli_name()
                    )],
                },
                outcomes: Vec::new(),
            };
        }
        self.commit_with_prompt(true)
    }

    // A credential comparison keeps per-account history and offline caches. Its
    // multiple accounts cannot all represent the provider in the shell prompt.
    fn commit_with_prompt(self, update_prompt: bool) -> UsageFetchReport {
        let cache = OfflineCache::new();
        if self.offline || self.requests.is_empty() {
            // Offline reads never create history or renew prompt cache TTLs.
            return UsageFetchReport {
                results: cached_usage_results(
                    &cache,
                    &self.requests,
                    &self.cache_scopes,
                    self.source_mode,
                ),
                outcomes: Vec::new(),
            };
        }
        self.commit_live(&cache, update_prompt)
    }

    fn commit_live(self, cache: &OfflineCache, update_prompt: bool) -> UsageFetchReport {
        let Self {
            requests,
            cache_scopes,
            source_mode,
            trigger,
            history,
            history_error,
            fetched,
            statuses,
            ..
        } = self;
        let auth_checker = AuthHealthAggregator::new();
        let mut payloads = Vec::new();
        let mut errors = Vec::new();
        let mut outcomes = Vec::new();
        let mut prompt_data = Vec::new();

        for ((request, outcome), scope) in requests.iter().zip(fetched).zip(&cache_scopes) {
            let status = request
                .provider
                .status_page_url()
                .and_then(|url| statuses.get(url));
            if let Some(error) = capture_error(request, source_mode, &outcome, scope.as_deref()) {
                errors.push(error);
                continue;
            }
            match outcome.result {
                Ok(snapshot) => {
                    let mut payload = build_payload(
                        request,
                        snapshot,
                        outcome.source_label,
                        outcome.credits,
                        status.cloned(),
                        &auth_checker,
                    );
                    let current_scope = cache_scope(request, source_mode);
                    if current_scope != *scope
                        || (request.ctx.has_linked_profile() && current_scope.is_none())
                    {
                        errors.push(format!(
                        "{}: credentials changed during refresh; retry for the selected account",
                        request_name(request)
                    ));
                        continue;
                    }
                    let stable_scope = guard_observation_scope(
                        request,
                        &mut payload,
                        scope.as_deref(),
                        current_scope.as_deref(),
                    );
                    payload.observation_scope = stable_scope.map(str::to_string);
                    save_offline_observation(cache, stable_scope, &payload);
                    let (snapshot_id, storage_error) = record_observation_and_forecast(
                        &mut payload,
                        request,
                        history.as_ref(),
                        history_error.as_deref(),
                        trigger,
                        total_fetch_duration_ms(&outcome.attempts),
                    );
                    if let Some(error) = storage_error {
                        errors.push(format!("{}: {error}", request_name(request)));
                    }
                    if update_prompt && let Some(prompt) = prompt_observation(request, &payload) {
                        prompt_data.push(prompt);
                    }
                    payloads.push(payload);
                    outcomes.push(ProviderFetchResult {
                        provider: request.provider,
                        snapshot_id,
                        error: None,
                    });
                }
                Err(error) => {
                    // Preserve the original failure even when a saved observation
                    // is available, so automation can distinguish degraded data.
                    if let Some(payload) = fallback_observation(
                        cache,
                        request,
                        source_mode,
                        scope.as_deref(),
                        &error,
                        status,
                    ) {
                        payloads.push(payload);
                    }
                    errors.push(fetch_error_message(request, &error, status));
                    outcomes.push(ProviderFetchResult {
                        provider: request.provider,
                        snapshot_id: None,
                        error: Some(error),
                    });
                }
            }
        }

        refresh_prompt_cache(&prompt_data);
        UsageFetchReport {
            results: UsageResults { payloads, errors },
            outcomes,
        }
    }
}

/// Before/after file checks cannot detect A -> B -> A. Require the identity
/// read with the exact snapshot; absent identities never authorize persistence.
fn capture_error(
    request: &FetchRequest,
    mode: SourceMode,
    outcome: &FetchOutcome,
    prepared: Option<&str>,
) -> Option<String> {
    if !outcome.is_success()
        || request.provider != Provider::Claude
        || outcome.source_label != "local"
    {
        return None;
    }
    let captured_scope = outcome.captured_scope.as_deref().and_then(|captured| {
        scope_fingerprint(
            request,
            mode,
            &[("statusline".to_string(), captured.to_string())],
        )
    });
    (captured_scope.is_none() || captured_scope.as_deref() != prepared).then(|| {
        format!(
            "{}: captured session changed during refresh; retry for the reporting session",
            request_name(request)
        )
    })
}

fn prompt_observation(
    request: &FetchRequest,
    payload: &ProviderPayload,
) -> Option<ProviderPromptData> {
    // The prompt's active-login cache cannot verify a capture's session/profile.
    if request.provider == Provider::Claude && payload.source == "local" {
        return None;
    }
    let account = request
        .ctx
        .account_id
        .as_deref()
        .zip(request.ctx.account_token());
    Some(ProviderPromptData::from_observation(payload, account))
}

/// Reuse a failed request's observation only while its credentials still match.
fn fallback_observation(
    cache: &OfflineCache,
    request: &FetchRequest,
    source_mode: SourceMode,
    scope: Option<&str>,
    error: &CautError,
    status: Option<&StatusPayload>,
) -> Option<ProviderPayload> {
    if !permits_cache_fallback(error) {
        return None;
    }
    let scope = scope?;
    if cache_scope(request, source_mode).as_deref() != Some(scope) {
        return None;
    }
    let mut payload = cache.get_scoped(
        request.provider.cli_name(),
        scope,
        "fallback",
        Some(error.to_string()),
    )?;
    if let Some(status) = status {
        payload.status = Some(status.clone());
    }
    Some(payload)
}

fn save_offline_observation(cache: &OfflineCache, scope: Option<&str>, payload: &ProviderPayload) {
    if let Some(scope) = scope
        && let Err(error) = cache.set_scoped(scope, payload)
    {
        tracing::warn!("Failed to save offline observation: {error}");
    }
}

fn record_observation_and_forecast(
    payload: &mut ProviderPayload,
    request: &FetchRequest,
    history: Option<&HistoryStore>,
    history_error: Option<&str>,
    trigger: SnapshotTrigger,
    duration_ms: Option<i64>,
) -> (Option<i64>, Option<String>) {
    let token_account_id = observation_token_account_id(request);
    let recorded = history
        .map(|store| store.record_fetch(payload, trigger, token_account_id, duration_ms))
        .transpose();
    let (snapshot_id, error) = match recorded {
        Ok(snapshot_id) => (snapshot_id, history_error.map(str::to_string)),
        Err(error) => (
            None,
            Some(format!(
                "history observation was not saved: {error}; run `caut doctor` to inspect storage"
            )),
        ),
    };
    // Reuse persistence's stable token or provider identity, which survives
    // custom labels and separates shared-email logins.
    let account_key = crate::storage::history::observed_account_key(payload, token_account_id);
    // Vertex reports allocation and rate gauges, not cumulative spending
    // windows. These measurements can rise or fall without exhausting a quota.
    if request.provider != Provider::VertexAI {
        // An unsaved observation cannot extend durable history or authorize a
        // measured forecast alert. Reset-based window pace still uses live data.
        // Maintenance errors do not discard history when this write succeeded.
        payload.forecasts = forecast_from_store(
            payload,
            snapshot_id.and(history),
            account_key.as_deref(),
            chrono::Utc::now(),
        );
        if snapshot_id.is_none()
            && let Some(forecasts) = &mut payload.forecasts
        {
            forecasts.history_error.clone_from(&error);
        }
    }
    (snapshot_id, error)
}

/// Total attempt duration representable in history's signed integer column.
fn total_fetch_duration_ms(attempts: &[FetchAttempt]) -> Option<i64> {
    attempts
        .iter()
        .try_fold(0_u64, |total, attempt| {
            total.checked_add(attempt.duration_ms)
        })
        .and_then(|total| i64::try_from(total).ok())
}

fn prepare_usage_requests(
    args: &UsageArgs,
    config: &Config,
    source_mode: SourceMode,
    use_active_account: bool,
    load_store: impl FnOnce() -> Result<TokenAccountStore>,
) -> Result<Vec<FetchRequest>> {
    let providers = resolve_providers(
        args.provider.as_deref(),
        std::env::var(ENV_PROVIDERS).ok().as_deref(),
        config,
    )?;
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
        build_requests(&providers, &account_selection, load_store)?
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
        request.timeout = configured_timeout(request.provider, config, env_timeout);
        if let Some(settings) = config.providers.settings.get(request.provider.cli_name()) {
            request.ctx.api_base.clone_from(&settings.api_base);
            if let Some(configured) = &settings.strategies {
                request.ctx.strategies = Some(
                    crate::providers::fetch_plan(request.provider)
                        .configured_strategies(Some(configured))?
                        .iter()
                        .map(|strategy| strategy.id.to_string())
                        .collect(),
                );
            }
        }
    }
    Ok(requests)
}

fn cached_usage_results(
    cache: &OfflineCache,
    requests: &[FetchRequest],
    scopes: &[Option<String>],
    mode: SourceMode,
) -> UsageResults {
    let mut payloads = Vec::new();
    let mut errors = Vec::new();
    for (request, scope) in requests.iter().zip(scopes) {
        if let Err(error) = request.ctx.validate_account_token(request.provider) {
            errors.push(fetch_error_message(request, &error, None));
            continue;
        }
        if request.ctx.strategies.is_some()
            && let Err(error) =
                crate::providers::fetch_plan(request.provider).for_context(mode, &request.ctx)
        {
            errors.push(fetch_error_message(request, &error, None));
            continue;
        }
        let payload = scope.as_deref().and_then(|scope| {
            cache.get_scoped(request.provider.cli_name(), scope, "offline", None)
        });
        if let Some(payload) = payload {
            payloads.push(payload);
        } else {
            errors.push(format!(
                "{}: no cached observation for these credentials and source",
                request_name(request)
            ));
        }
    }
    UsageResults { payloads, errors }
}

fn maintained_usage_history(config: &Config) -> Result<(Option<HistoryStore>, Option<String>)> {
    // The same configured policy governs CLI, watch/TUI, MCP and the daemon.
    // Offline reads do not mutate history. Maintenance is limited to once/day
    // by the store, and the default policy preserves all observations.
    let retention = config.storage.retention_policy()?;
    let history = match HistoryStore::open(&AppPaths::new().history_db_file()) {
        Ok(history) => history,
        Err(error) => {
            return Ok((
                None,
                Some(format!(
                    "history unavailable; live observation was not saved: {error}; run `caut doctor` to inspect storage"
                )),
            ));
        }
    };
    let error = history.maybe_prune(&retention).err().map(|error| {
        format!("history maintenance failed: {error}; run `caut doctor` to inspect storage")
    });
    Ok((Some(history), error))
}

fn request_name(request: &FetchRequest) -> String {
    request.ctx.account_label.as_ref().map_or_else(
        || request.provider.cli_name().to_string(),
        |label| format!("{} [{label}]", request.provider.cli_name()),
    )
}

fn fetch_error_message(
    request: &FetchRequest,
    error: &CautError,
    status: Option<&StatusPayload>,
) -> String {
    let message = format!("{}: {error}", request_name(request));
    if let Some(status) = status
        && permits_cache_fallback(error)
        && matches!(
            status.indicator,
            StatusIndicator::Minor
                | StatusIndicator::Major
                | StatusIndicator::Critical
                | StatusIndicator::Maintenance
        )
    {
        let description = status
            .description
            .as_deref()
            .unwrap_or_else(|| status.indicator.label());
        return format!("{message} (provider status: {description}; {})", status.url);
    }
    message
}

/// Only transient transport/service failures can use stale fallback. Invalid
/// credentials, unsupported sources and malformed provider data remain errors.
const fn permits_cache_fallback(error: &CautError) -> bool {
    error.is_retryable()
        || matches!(
            error,
            CautError::ProviderApiError {
                status_code: Some(500..=599),
                ..
            }
        )
}

/// Only attach an observation to credentials that remained stable while it
/// was fetched. Local OAuth health is rediscovered after the request, so its
/// warning can belong to a different login when the credential scope changed.
fn guard_observation_scope<'a>(
    request: &FetchRequest,
    payload: &mut ProviderPayload,
    before: Option<&'a str>,
    after: Option<&str>,
) -> Option<&'a str> {
    let stable_scope = before.filter(|scope| Some(*scope) == after);
    if stable_scope.is_none() && request.ctx.account_token().is_none() && payload.source == "oauth"
    {
        payload.auth_warning = None;
    }
    stable_scope
}

/// Fingerprint the exact account credentials and fetch scope, without writing
/// secrets to disk. Unknown local credential mechanisms bypass the cache rather
/// than reusing another login's provider-wide observation.
fn cache_scope(request: &FetchRequest, mode: SourceMode) -> Option<String> {
    request.ctx.validate_account_token(request.provider).ok()?;
    if request.ctx.strategies.is_some() {
        crate::providers::fetch_plan(request.provider)
            .for_context(mode, &request.ctx)
            .ok()?;
    }
    let mut material = Vec::new();
    if request.provider == Provider::Cursor {
        material.push((
            "cookie".to_string(),
            crate::providers::cursor::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Kimi {
        material.push((
            "credentials".to_string(),
            crate::providers::kimi::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::MiniMax {
        material.push((
            "credentials".to_string(),
            crate::providers::minimax::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Factory {
        material.push((
            "credentials".to_string(),
            crate::providers::factory::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::VertexAI {
        material.push((
            "credentials".to_string(),
            crate::providers::vertexai::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Gemini && request.ctx.gemini_profile.is_some() {
        material.push((
            "credentials".to_string(),
            crate::providers::gemini::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Zai {
        material.push((
            "credentials".to_string(),
            crate::providers::zai::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Copilot {
        material.push((
            "credentials".to_string(),
            crate::providers::copilot::credential_fingerprint(&request.ctx)?,
        ));
    } else if request.provider == Provider::Amp {
        // Amp manages its active CLI login. Without an explicit key its
        // account can change independently between our observations.
        let key = request
            .ctx
            .account_token()
            .map(str::to_owned)
            .or_else(|| crate::providers::common::env_secret(&["AMP_API_KEY"]))?;
        material.push(("amp-api-key".to_string(), key));
        if let Ok(server) = std::env::var("AMP_URL") {
            material.push(("amp-server".to_string(), server));
        }
    } else if let Some(token) = request.ctx.account_token() {
        material.push(("selected-token".to_string(), token.to_string()));
    } else {
        material = implicit_account_cache_material(request, mode)?;
    }
    if material.is_empty() {
        return None;
    }
    if request.provider == Provider::Gemini && request.ctx.gemini_profile.is_none() {
        for name in ["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_PROJECT_ID"] {
            if let Some(value) = crate::providers::common::env_secret(&[name]) {
                material.push((name.to_string(), value));
            }
        }
    }
    if request.provider == Provider::Codex {
        material.push((
            "endpoint".to_string(),
            crate::providers::codex::usage_endpoint(&request.ctx),
        ));
    }
    scope_fingerprint(request, mode, &material)
}

/// Resolve local login material only when no token account was selected.
fn implicit_account_cache_material(
    request: &FetchRequest,
    mode: SourceMode,
) -> Option<Vec<(String, String)>> {
    let mut material = Vec::new();
    match request.provider {
        Provider::Claude => {
            material = if request.ctx.strategies.is_some() {
                claude_cache_material_for_policy(mode, &request.ctx)?
            } else {
                claude_cache_material(mode)
            };
        }
        Provider::Codex => {
            let configured = crate::providers::codex::fetch_plan();
            let selected = configured.for_context(mode, &request.ctx).ok()?;
            let native = mode != SourceMode::Web
                && (request.ctx.strategies.is_none()
                    || selected.iter().any(|strategy| {
                        matches!(
                            strategy.kind,
                            crate::core::fetch_plan::FetchKind::OAuth
                                | crate::core::fetch_plan::FetchKind::Cli
                        )
                    }));
            if native && !crate::providers::codex::native_file_source_available() {
                return None;
            }
            if native
                && let Some(path) = request.provider.resolved_credentials_path()
                && let Ok(content) = std::fs::read_to_string(&path)
            {
                material.push((path.to_string_lossy().into_owned(), content));
            }
            if request.ctx.strategies.is_none()
                || selected.iter().any(|strategy| strategy.id == "codex-web")
            {
                for name in ["CODEX_COOKIE", "CHATGPT_COOKIE"] {
                    if let Some(value) = crate::providers::common::env_secret(&[name]) {
                        material.push((name.to_string(), value));
                    }
                }
            }
        }
        Provider::Gemini => material.push((
            "credentials".to_string(),
            crate::providers::gemini::credential_fingerprint(&request.ctx)?,
        )),
        Provider::KimiK2 => material.push((
            "wallet-key".to_string(),
            crate::providers::kimik2::resolve_key(&request.ctx)?,
        )),
        Provider::OpenCode => material.push((
            "go-api-key".to_string(),
            crate::providers::opencode::resolve_key(&request.ctx)?,
        )),
        _ => return None,
    }
    Some(material)
}

/// A disabled OAuth strategy must not hide a configured cookie behind an
/// unrelated environment token. Hash every credential that an allowed
/// fallback can actually observe, without probing disabled credential stores.
fn claude_cache_material_for_policy(
    mode: SourceMode,
    ctx: &FetchContext,
) -> Option<Vec<(String, String)>> {
    use crate::core::fetch_plan::FetchKind;

    if mode == SourceMode::Local {
        return Some(claude_cache_material(mode));
    }
    let plan = crate::providers::claude::fetch_plan();
    let selected = plan.for_context(mode, ctx).ok()?;
    let oauth = selected
        .iter()
        .any(|strategy| strategy.kind == FetchKind::OAuth);
    let cli = selected
        .iter()
        .any(|strategy| strategy.kind == FetchKind::Cli);
    let web = selected
        .iter()
        .any(|strategy| strategy.kind == FetchKind::Web);
    let mut material = Vec::new();
    if (oauth || cli)
        && let Some(token) = crate::providers::claude::environment_oauth_token()
    {
        material.push((crate::providers::claude::OAUTH_TOKEN_ENV.to_string(), token));
        // OAuth is first and never falls back after selecting an account.
        if oauth || !web {
            return Some(material);
        }
    }
    if oauth || cli {
        if let Some((_, content)) = crate::providers::claude::read_credentials_payload() {
            material.push(("credentials".to_string(), content));
        }
        if let Ok(entry) = keyring::Entry::new("caut", "claude-oauth-token")
            && let Ok(token) = entry.get_password()
            && !token.is_empty()
        {
            material.push(("keyring".to_string(), token));
        }
        if !material.is_empty()
            && let Some(scope) = crate::providers::claude::local_account_scope()
        {
            material.push(("local-account".to_string(), scope));
        }
    }
    if web {
        for name in ["CLAUDE_SESSION_KEY", "CLAUDE_COOKIE"] {
            if let Some(value) = crate::providers::common::env_secret(&[name]) {
                material.push((name.to_string(), value));
            }
        }
    }
    Some(material)
}

fn claude_cache_material(mode: SourceMode) -> Vec<(String, String)> {
    if mode == SourceMode::Local {
        // Status-line frames identify their session, not the CLI's current
        // account. Bind local cache/history to that session and profile.
        return crate::providers::claude::statusline::fingerprint()
            .map(|scope| vec![("statusline".to_string(), scope)])
            .unwrap_or_default();
    }
    // In auto/OAuth mode the explicit environment token prevents fallback to
    // unrelated local logins. CLI status also inherits this token. An explicit
    // web selection instead uses its cookie and ignores the OAuth override.
    if mode != SourceMode::Web
        && let Some(token) = crate::providers::claude::environment_oauth_token()
    {
        return vec![(crate::providers::claude::OAUTH_TOKEN_ENV.to_string(), token)];
    }
    let mut material = Vec::new();
    if let Some((_, content)) = crate::providers::claude::read_credentials_payload() {
        material.push(("credentials".to_string(), content));
    }
    if let Ok(entry) = keyring::Entry::new("caut", "claude-oauth-token")
        && let Ok(token) = entry.get_password()
        && !token.is_empty()
    {
        material.push(("keyring".to_string(), token));
    }
    for name in ["CLAUDE_SESSION_KEY", "CLAUDE_COOKIE"] {
        if let Some(value) = crate::providers::common::env_secret(&[name]) {
            material.push((name.to_string(), value));
        }
    }
    if !material.is_empty()
        && let Some(scope) = crate::providers::claude::local_account_scope()
    {
        material.push(("local-account".to_string(), scope));
    }
    material
}

fn scope_fingerprint(
    request: &FetchRequest,
    mode: SourceMode,
    material: &[(String, String)],
) -> Option<String> {
    // JSON supplies unambiguous framing for variable-length components.
    let mut scope = vec![
        serde_json::json!(request.provider.cli_name()),
        serde_json::json!(format!("{mode:?}")),
        serde_json::json!(request.ctx.api_base),
        serde_json::json!(request.ctx.account_id),
        serde_json::json!(request.ctx.account_label),
        serde_json::json!(material),
    ];
    if request.ctx.strategies.is_some() {
        let plan = crate::providers::fetch_plan(request.provider);
        let selected = plan.for_context(mode, &request.ctx).ok()?;
        let strategies: Vec<_> = selected.iter().map(|strategy| strategy.id).collect();
        scope.push(serde_json::json!(strategies));
    }
    Some(hex::encode(Sha256::digest(
        serde_json::Value::Array(scope).to_string().as_bytes(),
    )))
}

/// Project quotas are shared resources. A saved credential reused for another
/// project must not make that project's observations inherit the first one's ID.
fn observation_token_account_id(request: &FetchRequest) -> Option<&str> {
    if request.provider == Provider::VertexAI {
        None
    } else {
        request.ctx.account_id.as_deref()
    }
}

fn observation_account_label(request: &FetchRequest, snapshot: &UsageSnapshot) -> Option<String> {
    if request.provider == Provider::VertexAI {
        return snapshot
            .identity
            .as_ref()
            .and_then(|identity| identity.account_organization.as_deref())
            .map(str::trim)
            .filter(|project| !project.is_empty())
            .map(|project| format!("project:{project}"));
    }
    request.ctx.account_label.clone().or_else(|| {
        snapshot
            .identity
            .as_ref()
            .and_then(|identity| identity.account_email.clone())
    })
}

/// Construct the result once for rendering, history, the daemon and MCP.
fn build_payload(
    request: &FetchRequest,
    snapshot: UsageSnapshot,
    source: String,
    credits: Option<CreditsSnapshot>,
    status: Option<StatusPayload>,
    auth_checker: &AuthHealthAggregator,
) -> ProviderPayload {
    let auth_warning = auth_checker.warning_for_fetch(request.provider, &request.ctx, &source);

    ProviderPayload {
        provider: request.provider.cli_name().to_string(),
        observation_scope: None,
        selected_account_id: observation_token_account_id(request).map(String::from),
        account: observation_account_label(request, &snapshot),
        version: None,
        source,
        cache: None,
        forecasts: None,
        status,
        usage: snapshot,
        credits,
        antigravity_plan_info: None,
        openai_dashboard: None,
        auth_warning,
    }
}

/// Update the shell-prompt cache with successful results.
pub(super) fn refresh_prompt_cache(prompt_data: &[ProviderPromptData]) {
    if prompt_data.is_empty() {
        return;
    }
    if let Err(e) = update_prompt_cache(prompt_data) {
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
            let reset_time = Config::load_for_invocation()?.display.reset_time;
            let output = human::render_usage_with_resets(&results.payloads, no_color, reset_time);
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
    use crate::storage::OfflineCacheConfig;
    use crate::storage::token_accounts::TokenAccount;

    fn incident_status() -> HashMap<&'static str, StatusPayload> {
        HashMap::from([(
            "https://status.example",
            StatusPayload {
                indicator: StatusIndicator::Major,
                description: Some("Elevated error rate".into()),
                updated_at: None,
                url: "https://status.example".into(),
            },
        )])
    }

    #[test]
    fn received_rate_limits_do_not_wait_for_pending_status() {
        for error in [
            CautError::RateLimited {
                provider: "claude".into(),
                retry_after: Some(Duration::from_secs(900)),
                message: "Wait before retrying".into(),
            },
            CautError::ProviderApiError {
                provider: "claude".into(),
                status_code: Some(429),
                message: "Too many requests".into(),
            },
        ] {
            let expected_retry = error.retry_after();
            let expected_message = error.to_string();
            let (release, waiting) = tokio::sync::oneshot::channel();
            let (outcomes, statuses) = fetch_with_status(
                std::future::ready(vec![FetchOutcome::failure(
                    Provider::Claude,
                    error,
                    Vec::new(),
                )]),
                async move { waiting.await.unwrap() },
            )
            .now_or_never()
            .expect("a received cooldown must be ready before the status feed");
            assert!(release.is_closed());
            assert!(statuses.is_empty());
            assert_eq!(outcomes.len(), 1);
            let error = received_rate_limit(&outcomes).unwrap();
            assert_eq!(error.retry_after(), expected_retry);
            assert_eq!(error.to_string(), expected_message);

            // The daemon can now record the original response before handling
            // a queued credential change; that change cannot erase its cooldown.
            let mut circuit = crate::core::circuit_breaker::CircuitBreaker::default();
            let now = std::time::Instant::now();
            circuit.record_failure(error, now, chrono::Utc::now());
            circuit.credentials_changed(now);
            assert!(!circuit.try_acquire(now));
        }
    }

    #[test]
    fn rate_limited_usage_retains_an_already_ready_status() {
        let (outcomes, statuses) = fetch_with_status(
            std::future::ready(vec![FetchOutcome::failure(
                Provider::Claude,
                CautError::RateLimited {
                    provider: "claude".into(),
                    retry_after: Some(Duration::from_secs(60)),
                    message: "Wait before retrying".into(),
                },
                Vec::new(),
            )]),
            std::future::ready(incident_status()),
        )
        .now_or_never()
        .expect("both responses are ready");
        assert!(received_rate_limit(&outcomes).is_some());
        assert_eq!(
            statuses["https://status.example"].description.as_deref(),
            Some("Elevated error rate")
        );
    }

    #[tokio::test]
    async fn ordinary_usage_results_still_wait_for_status_enrichment() {
        for outcome in [
            FetchOutcome::success(Provider::Claude, UsageSnapshot::empty(), "api", Vec::new()),
            FetchOutcome::failure(Provider::Claude, CautError::Timeout(5), Vec::new()),
        ] {
            let succeeded = outcome.is_success();
            let (release, waiting) = tokio::sync::oneshot::channel();
            let pending = fetch_with_status(std::future::ready(vec![outcome]), async move {
                waiting.await.unwrap()
            });
            tokio::pin!(pending);
            assert!(pending.as_mut().now_or_never().is_none());
            assert!(!release.is_closed());
            release.send(incident_status()).unwrap();
            let (outcomes, statuses) = pending.await;
            assert_eq!(outcomes.len(), 1);
            assert_eq!(outcomes[0].is_success(), succeeded);
            assert_eq!(
                statuses["https://status.example"].description.as_deref(),
                Some("Elevated error rate")
            );
        }
    }

    fn write_claude_capture_fixture(profile: &std::path::Path, session: &str, used: Option<f64>) {
        let profile = std::fs::canonicalize(profile).unwrap();
        let profile = hex::encode(Sha256::digest(profile.as_os_str().as_encoded_bytes()));
        let session = hex::encode(Sha256::digest(session.as_bytes()));
        let now = chrono::Utc::now();
        let frame = serde_json::json!({
            "version": 1,
            "profile": profile,
            "session": session,
            "observedAt": now,
            "quotas": {
                "fiveHour": used.map(|percent| serde_json::json!({
                    "usedPercentage": percent,
                    "resetsAt": now + chrono::TimeDelta::hours(2),
                })),
                "sevenDay": null,
                "spendLimit": null,
            },
        });
        let path = AppPaths::new()
            .cache
            .join("claude-statusline-v1")
            .join(format!("{profile}.json"));
        crate::storage::cache::write(&path, &frame).unwrap();
    }

    fn assert_claude_capture_persistence(
        report: &UsageFetchReport,
        history: &std::path::Path,
        scope: &str,
        should_persist: bool,
    ) {
        let store = HistoryStore::open(history).unwrap();
        let latest = store.get_latest_all().unwrap();
        let cached = OfflineCache::new().get_scoped("claude", scope, "offline", None);
        if should_persist {
            assert_eq!(report.results.errors, Vec::<String>::new());
            assert_eq!(report.results.payloads.len(), 1);
            let payload = &report.results.payloads[0];
            assert_eq!(payload.observation_scope.as_deref(), Some(scope));
            assert_eq!(payload.usage.primary.as_ref().unwrap().used_percent, 20.0);
            let public = serde_json::to_value(payload).unwrap();
            assert!(public.get("capturedScope").is_none());
            assert!(public.get("observationScope").is_none());
            assert_eq!(latest.len(), 1);
            assert_eq!(store.get_account_summaries().unwrap().len(), 1);
            assert_eq!(
                report.outcomes[0].snapshot_id,
                Some(latest[&Provider::Claude].id)
            );
            assert_eq!(
                cached.unwrap().usage.primary.as_ref().unwrap().used_percent,
                20.0
            );
        } else {
            assert!(report.results.payloads.is_empty());
            assert!(report.results.errors[0].contains("captured session changed"));
            assert!(report.outcomes.is_empty());
            assert!(latest.is_empty());
            assert!(store.get_account_summaries().unwrap().is_empty());
            assert!(cached.is_none());
        }
        assert!(!AppPaths::new().prompt_cache_file().exists());
    }

    #[tokio::test]
    async fn claude_local_persistence_requires_the_identity_from_the_actual_capture() {
        let _lock = crate::test_utils::lock_env();
        for scenario in [
            "matching",
            "aba",
            "missing-captured",
            "missing-prepared",
            "both-missing",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let _profile = CursorEnvGuard::set("CLAUDE_CONFIG_DIR", dir.path().to_str().unwrap());
            let cache_dir = dir.path().join("cache");
            let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", cache_dir.to_str().unwrap());
            let history_path = dir.path().join("history.sqlite");
            let request = FetchRequest::new(Provider::Claude);
            write_claude_capture_fixture(dir.path(), "session-a", Some(20.0));
            let prepared = cache_scope(&request, SourceMode::Local).unwrap();

            // The fetch reads B while both outer fingerprint checks see A.
            if scenario == "aba" {
                write_claude_capture_fixture(dir.path(), "session-b", Some(80.0));
            }
            let mut fetched = crate::core::pipeline::fetch_provider_with_context(
                Provider::Claude,
                SourceMode::Local,
                &request.ctx,
            )
            .await;
            assert!(fetched.is_success(), "{scenario}: {:?}", fetched.result);
            assert_eq!(
                fetched.captured_scope,
                crate::providers::claude::statusline::fingerprint()
            );
            assert!(fetched.captured_scope.is_some());
            if scenario == "aba" {
                assert_eq!(
                    fetched
                        .result
                        .as_ref()
                        .unwrap()
                        .primary
                        .as_ref()
                        .unwrap()
                        .used_percent,
                    80.0
                );
                write_claude_capture_fixture(dir.path(), "session-a", Some(20.0));
            }
            assert_eq!(
                cache_scope(&request, SourceMode::Local),
                Some(prepared.clone())
            );
            if matches!(scenario, "missing-captured" | "both-missing") {
                fetched.captured_scope = None;
            }
            if scenario == "both-missing" {
                // None before and after must never authorize unscoped history.
                write_claude_capture_fixture(dir.path(), "session-a", None);
                assert!(cache_scope(&request, SourceMode::Local).is_none());
            }
            let prepared_scope = (!matches!(scenario, "missing-prepared" | "both-missing"))
                .then(|| prepared.clone());
            let pending = PendingUsageReport {
                requests: vec![request],
                cache_scopes: vec![prepared_scope],
                source_mode: SourceMode::Local,
                trigger: SnapshotTrigger::Periodic,
                history: Some(HistoryStore::open(&history_path).unwrap()),
                history_error: None,
                fetched: vec![fetched],
                statuses: HashMap::new(),
                offline: false,
                monitored_accounts: None,
            };
            assert_claude_capture_persistence(
                &pending.commit(),
                &history_path,
                &prepared,
                scenario == "matching",
            );
        }
    }

    fn pending_codex_observation(history: HistoryStore, scope: String) -> PendingUsageReport {
        PendingUsageReport {
            requests: vec![FetchRequest::new(Provider::Codex)],
            cache_scopes: vec![Some(scope)],
            source_mode: SourceMode::OAuth,
            trigger: SnapshotTrigger::Periodic,
            history: Some(history),
            history_error: None,
            fetched: vec![FetchOutcome::success(
                Provider::Codex,
                UsageSnapshot {
                    primary: Some(crate::core::models::RateWindow::new(40.0)),
                    ..UsageSnapshot::empty()
                },
                "oauth",
                Vec::new(),
            )],
            statuses: HashMap::new(),
            offline: false,
            monitored_accounts: None,
        }
    }

    fn saved_history_observation(
        history: HistoryStore,
        usage: UsageSnapshot,
    ) -> PendingUsageReport {
        let request = FetchRequest {
            provider: Provider::Codex,
            ctx: FetchContext::with_account("work", "selected-token")
                .with_account_id("selected-id"),
            timeout: None,
        };
        PendingUsageReport {
            cache_scopes: vec![cache_scope(&request, SourceMode::OAuth)],
            requests: vec![request],
            source_mode: SourceMode::OAuth,
            trigger: SnapshotTrigger::Periodic,
            history: Some(history),
            history_error: None,
            fetched: vec![FetchOutcome::success(
                Provider::Codex,
                usage,
                "oauth",
                Vec::new(),
            )],
            statuses: HashMap::new(),
            offline: false,
            monitored_accounts: None,
        }
    }

    fn history_usage(at: chrono::DateTime<chrono::Utc>, used_percent: f64) -> UsageSnapshot {
        UsageSnapshot {
            primary: Some(crate::core::models::RateWindow {
                used_percent,
                window_minutes: Some(300),
                resets_at: Some(at + chrono::Duration::hours(2)),
                reset_description: None,
            }),
            updated_at: at,
            ..UsageSnapshot::empty()
        }
    }

    #[test]
    fn failed_history_write_preserves_live_results_and_recovers_without_transport_failure() {
        use crate::core::prediction::ForecastMethod;

        let directory = tempfile::tempdir().unwrap();
        let history_path = directory.path().join("history.sqlite");
        let cache = OfflineCache::with_dir(
            directory.path().join("offline"),
            OfflineCacheConfig::default(),
        );
        let history = HistoryStore::open(&history_path).unwrap();
        let now = chrono::Utc::now();
        let current = history_usage(now, 80.0);
        let mut prior = crate::test_utils::make_test_provider_payload_minimal("codex", "oauth");
        prior.account = Some("work".into());
        prior.usage = current.clone();
        prior.usage.updated_at = now - chrono::Duration::hours(1);
        prior.usage.primary.as_mut().unwrap().used_percent = 40.0;
        history
            .record_fetch(&prior, SnapshotTrigger::Periodic, Some("selected-id"), None)
            .unwrap();

        // A real concurrent writer prevents the snapshot transaction from
        // committing while reads and the offline observation remain available.
        let writer = rusqlite::Connection::open(&history_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let failed = saved_history_observation(history, current.clone()).commit_live(&cache, false);
        assert!(failed.outcomes[0].error.is_none());
        assert!(failed.outcomes[0].snapshot_id.is_none());
        assert_eq!(failed.results.errors.len(), 1);
        assert!(
            failed.results.errors[0]
                .starts_with("codex [work]: history observation was not saved:")
        );
        assert!(failed.results.errors[0].contains("locked"));
        assert_eq!(
            serde_json::to_value(&failed.results.payloads[0].usage).unwrap(),
            serde_json::to_value(&current).unwrap()
        );
        assert!(failed.results.payloads[0].cache.is_none());
        let forecast = failed.results.payloads[0].forecasts.as_ref().unwrap();
        assert!(
            forecast
                .history_error
                .as_ref()
                .unwrap()
                .contains("not saved")
        );
        assert_eq!(
            forecast.primary_forecast.unwrap().method,
            Some(ForecastMethod::WindowPace)
        );
        assert_eq!(
            writer
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );

        writer.execute_batch("ROLLBACK").unwrap();
        let recovered =
            saved_history_observation(HistoryStore::open(&history_path).unwrap(), current)
                .commit_live(&cache, false);
        assert!(recovered.outcomes[0].error.is_none());
        assert!(recovered.outcomes[0].snapshot_id.is_some());
        assert_eq!(recovered.results.errors, Vec::<String>::new());
        let forecast = recovered.results.payloads[0].forecasts.as_ref().unwrap();
        assert!(forecast.history_error.is_none());
        assert_eq!(
            forecast.primary_forecast.unwrap().method,
            Some(ForecastMethod::RecentHistory)
        );
        assert_eq!(
            writer
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn failed_retention_reports_degradation_without_discarding_saved_forecasts() {
        use crate::core::prediction::ForecastMethod;
        use crate::storage::config::DataRetention;

        let _lock = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        let _data = CursorEnvGuard::set("CAUT_DATA_DIR", directory.path().to_str().unwrap());
        let history_path = AppPaths::new().history_db_file();
        let cache = OfflineCache::with_dir(
            directory.path().join("offline"),
            OfflineCacheConfig::default(),
        );
        let history = HistoryStore::open(&history_path).unwrap();
        let now = chrono::Utc::now();
        let current = history_usage(now, 80.0);
        let mut prior = crate::test_utils::make_test_provider_payload_minimal("codex", "oauth");
        prior.account = Some("work".into());
        prior.usage = current.clone();
        prior.usage.primary.as_mut().unwrap().used_percent = 40.0;
        for observed_at in [
            now - chrono::Duration::days(2),
            now - chrono::Duration::hours(1),
        ] {
            prior.usage.updated_at = observed_at;
            history
                .record_fetch(&prior, SnapshotTrigger::Periodic, Some("selected-id"), None)
                .unwrap();
        }
        drop(history);
        let connection = rusqlite::Connection::open(&history_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER deny_retention BEFORE DELETE ON usage_snapshots
             BEGIN SELECT RAISE(ABORT, 'retention denied'); END;",
            )
            .unwrap();
        let mut config = Config::default();
        config.storage.retention = DataRetention::Days(1);
        let (history, history_error) = maintained_usage_history(&config).unwrap();
        let mut pending = saved_history_observation(history.unwrap(), current);
        pending.history_error = history_error;
        let report = pending.commit_live(&cache, false);
        assert!(report.outcomes[0].snapshot_id.is_some());
        assert!(report.outcomes[0].error.is_none());
        assert_eq!(report.results.errors.len(), 1);
        assert!(report.results.errors[0].starts_with("codex [work]: history maintenance failed:"));
        assert!(report.results.errors[0].contains("retention denied"));
        let forecast = report.results.payloads[0].forecasts.as_ref().unwrap();
        assert!(forecast.history_error.is_none());
        assert_eq!(
            forecast.primary_forecast.unwrap().method,
            Some(ForecastMethod::RecentHistory)
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            3
        );
    }

    fn write_native_login_fixture(path: &std::path::Path, revision: &str, workspace: &str) {
        use base64::Engine as _;

        let claims = serde_json::json!({
            "exp": 4_102_444_800_i64,
            "email": "native@example.com",
            "revision": revision,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": workspace,
                "chatgpt_user_id": "native-user"
            }
        });
        let token = format!(
            "e30.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        std::fs::write(
            path,
            serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": token, "id_token": token,
                    "refresh_token": format!("refresh-{revision}"),
                    "account_id": workspace, "login_owner_id": "native-login"
                }
            })
            .to_string(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn linked_profile_generation_must_match_before_fetch_cache_read_and_commit() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", dir.path().to_str().unwrap());
        let registry = dir.path().join("token-accounts.json");
        let auth = dir.path().join("auth.json");
        write_native_login_fixture(&auth, "first", "workspace");
        TokenAccountStore::update(&registry, |store| {
            store.add(
                Provider::Codex,
                TokenAccount::linked_codex("work", dir.path())?,
            )
        })
        .unwrap();
        let load = || {
            let store = TokenAccountStore::load(&registry).unwrap();
            store.get_active(Provider::Codex).unwrap().fetch_context()
        };
        let server = wiremock::MockServer::start().await;
        let mut request = FetchRequest::new(Provider::Codex);
        request.ctx = load();
        request.ctx.api_base = Some(server.uri());
        let mode = SourceMode::OAuth;
        let scope = cache_scope(&request, mode).unwrap();
        let history = dir.path().join("history.sqlite");
        let mut first =
            pending_codex_observation(HistoryStore::open(&history).unwrap(), scope.clone());
        first.requests[0] = request.clone();
        let first = first.commit();
        assert_eq!(first.results.payloads.len(), 1);
        let snapshot_id = first.outcomes[0].snapshot_id.unwrap();

        // The selected store still holds A when Codex renews to B before request preparation.
        write_native_login_fixture(&auth, "renewed", "workspace");
        let missing = cache_scope(&request, mode);
        assert!(missing.is_none());
        let outcome =
            crate::core::pipeline::fetch_provider_with_context(Provider::Codex, mode, &request.ctx)
                .await;
        assert!(matches!(outcome.result, Err(CautError::AuthInvalid { .. })));
        assert!(outcome.attempts.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());

        // A prepared offline read cannot reuse A's previously verified cache entry either.
        let offline = cached_usage_results(
            &OfflineCache::new(),
            std::slice::from_ref(&request),
            &[Some(scope.clone())],
            mode,
        );
        assert!(offline.payloads.is_empty());
        assert!(offline.errors[0].contains("linked Codex profile"));

        // Even an already-completed success with two missing scope checks must be discarded.
        let mut pending =
            pending_codex_observation(HistoryStore::open(&history).unwrap(), scope.clone());
        pending.requests[0] = request.clone();
        pending.cache_scopes[0] = missing;
        let rejected = pending.commit();
        assert!(rejected.results.payloads.is_empty());
        assert!(rejected.results.errors[0].contains("credentials changed"));
        assert_eq!(
            HistoryStore::open(&history)
                .unwrap()
                .get_latest_all()
                .unwrap()[&Provider::Codex]
                .id,
            snapshot_id
        );
        request.ctx = load();
        request.ctx.api_base = Some(server.uri());
        let renewed_scope = cache_scope(&request, mode).unwrap();
        assert_ne!(renewed_scope, scope);
    }

    #[tokio::test]
    async fn linked_gemini_generation_must_match_before_fetch_cache_read_and_commit() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", dir.path().to_str().unwrap());
        let _encrypted = CursorEnvGuard::set("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE", "false");
        let registry = dir.path().join("token-accounts.json");
        std::fs::create_dir(dir.path().join(".gemini")).unwrap();
        let auth = dir.path().join(".gemini/oauth_creds.json");
        let write_login = |access: &str| {
            std::fs::write(
                &auth,
                serde_json::json!({
                    "access_token": access, "refresh_token": "profile-refresh",
                    "expiry_date": 4_102_444_800_000_i64
                })
                .to_string(),
            )
            .unwrap();
        };
        write_login("first");
        TokenAccountStore::update(&registry, |store| {
            store.add(
                Provider::Gemini,
                TokenAccount::linked_gemini("work", dir.path(), Some("work-project"))?,
            )
        })
        .unwrap();
        let load = || {
            TokenAccountStore::load(&registry)
                .unwrap()
                .get_active(Provider::Gemini)
                .unwrap()
                .fetch_context()
        };
        let server = wiremock::MockServer::start().await;
        let mut request = FetchRequest::new(Provider::Gemini);
        request.ctx = load();
        request.ctx.api_base = Some(server.uri());
        let mode = SourceMode::OAuth;
        let scope = cache_scope(&request, mode).unwrap();
        let history = dir.path().join("history.sqlite");
        let observation = |scope: Option<String>| PendingUsageReport {
            requests: vec![request.clone()],
            cache_scopes: vec![scope],
            source_mode: mode,
            trigger: SnapshotTrigger::Periodic,
            history: Some(HistoryStore::open(&history).unwrap()),
            history_error: None,
            fetched: vec![FetchOutcome::success(
                Provider::Gemini,
                UsageSnapshot {
                    primary: Some(crate::core::models::RateWindow::new(40.0)),
                    ..UsageSnapshot::empty()
                },
                "oauth",
                Vec::new(),
            )],
            statuses: HashMap::new(),
            offline: false,
            monitored_accounts: None,
        };
        let first = observation(Some(scope.clone())).commit();
        assert_eq!(first.results.payloads.len(), 1);
        let snapshot_id = first.outcomes[0].snapshot_id.unwrap();
        write_login("renewed");
        assert!(cache_scope(&request, mode).is_none());
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Gemini,
            mode,
            &request.ctx,
        )
        .await;
        assert!(matches!(outcome.result, Err(CautError::AuthInvalid { .. })));
        assert!(outcome.attempts.is_empty());
        assert!(server.received_requests().await.unwrap().is_empty());
        let offline = cached_usage_results(
            &OfflineCache::new(),
            std::slice::from_ref(&request),
            &[Some(scope.clone())],
            mode,
        );
        assert!(offline.payloads.is_empty());
        assert!(offline.errors[0].contains("linked Gemini profile"));
        let rejected = observation(None).commit();
        assert!(rejected.results.payloads.is_empty());
        assert!(rejected.results.errors[0].contains("credentials changed"));
        assert_eq!(
            HistoryStore::open(&history)
                .unwrap()
                .get_latest_all()
                .unwrap()[&Provider::Gemini]
                .id,
            snapshot_id
        );
        request.ctx = load();
        request.ctx.api_base = Some(server.uri());
        assert_ne!(cache_scope(&request, mode).unwrap(), scope);
    }

    #[tokio::test]
    async fn linked_claude_generations_guard_native_tokens_and_account_metadata() {
        let _lock = crate::test_utils::lock_env();
        let root = tempfile::tempdir().unwrap();
        let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", root.path().to_str().unwrap());
        let _ambient = CursorEnvGuard::set("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat-ambient");
        let credentials = root.path().join(".credentials.json");
        let metadata = root.path().join(".claude.json");
        let write_login = |token: &str, expiry: i64, organization: &str| {
            std::fs::write(
                &credentials,
                serde_json::json!({
                    "claudeAiOauth": {"accessToken": token, "expiresAt": expiry}
                })
                .to_string(),
            )
            .unwrap();
            std::fs::write(
                &metadata,
                serde_json::json!({
                    "oauthAccount": {"accountUuid":"user", "organizationUuid":organization}
                })
                .to_string(),
            )
            .unwrap();
        };
        let server = wiremock::MockServer::start().await;
        for (token, expiry, organization) in [
            ("sk-ant-oat-renewed", 4_102_444_800_000_i64, "org"),
            ("sk-ant-oat-first", 4_102_444_800_001_i64, "org"),
            ("sk-ant-oat-first", 4_102_444_800_000_i64, "other-org"),
        ] {
            write_login("sk-ant-oat-first", 4_102_444_800_000_i64, "org");
            let mut request = FetchRequest::new(Provider::Claude);
            request.ctx = TokenAccount::linked_claude("work", root.path())
                .unwrap()
                .fetch_context();
            request.ctx.api_base = Some(server.uri());
            let scope = cache_scope(&request, SourceMode::OAuth).unwrap();
            write_login(token, expiry, organization);
            assert!(cache_scope(&request, SourceMode::OAuth).is_none());
            let outcome = crate::core::pipeline::fetch_provider_with_context(
                Provider::Claude,
                SourceMode::OAuth,
                &request.ctx,
            )
            .await;
            assert!(matches!(outcome.result, Err(CautError::AuthInvalid { .. })));
            assert_eq!(outcome.attempts.len(), 0);
            let offline = cached_usage_results(
                &OfflineCache::new(),
                std::slice::from_ref(&request),
                &[Some(scope)],
                SourceMode::OAuth,
            );
            assert_eq!(offline.payloads.len(), 0);
            assert!(offline.errors[0].contains("linked Claude profile"));
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn native_rotation_remeasures_before_persisting_and_still_rejects_a_second_change() {
        let _lock = crate::test_utils::lock_env();
        for changes_again in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let _home = CursorEnvGuard::set("CODEX_HOME", dir.path().to_str().unwrap());
            let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", dir.path().to_str().unwrap());
            let _cookie = CursorEnvGuard::set("CODEX_COOKIE", "");
            let _chatgpt_cookie = CursorEnvGuard::set("CHATGPT_COOKIE", "");
            let _access = CursorEnvGuard::set("CODEX_ACCESS_TOKEN", "");
            let _api_key = CursorEnvGuard::set("CODEX_API_KEY", "");
            let auth = dir.path().join("auth.json");
            let history = dir.path().join("history.sqlite");
            let request = FetchRequest::new(Provider::Codex);
            write_native_login_fixture(&auth, "before", "workspace");
            let scope = cache_scope(&request, SourceMode::OAuth).unwrap();
            let mut pending =
                pending_codex_observation(HistoryStore::open(&history).unwrap(), scope.clone());
            write_native_login_fixture(&auth, "renewed", "workspace");
            assert!(crate::providers::codex::native_managed_credentials_available(&request.ctx));
            let mut calls = 0;
            refetch_changed_native_credentials(
                &mut pending,
                Some(Duration::from_secs(30)),
                tokio::time::Instant::now() - Duration::from_secs(5),
                |request, mode, remaining| {
                    calls += 1;
                    assert_eq!(request.provider, Provider::Codex);
                    assert!(request.ctx.auth_recovery_disabled);
                    assert_eq!(mode, SourceMode::OAuth);
                    assert!(remaining <= Duration::from_secs(25) && !remaining.is_zero());
                    if changes_again {
                        write_native_login_fixture(&auth, "changed-again", "other-workspace");
                    }
                    let mut usage = UsageSnapshot::empty();
                    usage.primary = Some(crate::core::models::RateWindow::new(75.0));
                    std::future::ready(FetchOutcome::success(
                        Provider::Codex,
                        usage,
                        "oauth",
                        Vec::new(),
                    ))
                },
            )
            .await;
            assert_eq!(calls, 1);
            assert_ne!(pending.cache_scopes[0].as_deref(), Some(scope.as_str()));
            let current = monitored_request_scopes(
                std::slice::from_ref(&request),
                SourceMode::OAuth,
                &[cache_scope(&request, SourceMode::OAuth)],
            );
            assert_eq!(pending.monitored_scopes() == current, !changes_again);
            let current = polling_request_scopes(
                std::slice::from_ref(&request),
                SourceMode::OAuth,
                &[cache_scope(&request, SourceMode::OAuth)],
            );
            assert_eq!(pending.polling_scopes() == current, !changes_again);
            let committed = pending.commit();
            if changes_again {
                assert!(committed.results.payloads.is_empty());
                assert!(committed.results.errors[0].contains("credentials changed"));
            } else {
                assert_eq!(committed.results.errors, Vec::<String>::new());
                assert_eq!(committed.results.payloads.len(), 1);
                assert_eq!(
                    committed.results.payloads[0]
                        .usage
                        .primary
                        .as_ref()
                        .unwrap()
                        .used_percent,
                    75.0
                );
            }
            let conn = rusqlite::Connection::open(&history).unwrap();
            let rows: i64 = conn
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rows, i64::from(!changes_again));
        }
    }

    fn prepared_linked_native_observation(
        home: &std::path::Path,
    ) -> (PendingUsageReport, Vec<u8>, [u8; 32]) {
        write_native_login_fixture(&home.join("auth.json"), "before", "workspace");
        TokenAccountStore::update(&AppPaths::new().token_accounts_file(), |store| {
            store.add(Provider::Codex, TokenAccount::linked_codex("work", home)?)
        })
        .unwrap();
        let store = load_token_accounts().unwrap();
        let registry = saved_account_records(&store, Provider::Codex).unwrap();
        let revision = token_account_revision(&store, Provider::Codex).unwrap();
        let request = FetchRequest {
            provider: Provider::Codex,
            ctx: store.get_active(Provider::Codex).unwrap().fetch_context(),
            timeout: None,
        };
        let before = cache_scope(&request, SourceMode::OAuth).unwrap();
        let mut pending =
            pending_codex_observation(HistoryStore::open_in_memory().unwrap(), before);
        pending.requests[0] = request;
        pending.monitored_accounts = Some((Provider::Codex, revision));
        (pending, registry, revision)
    }

    #[tokio::test]
    async fn linked_native_renewal_remeasures_without_admitting_registry_or_later_token_changes() {
        let _lock = crate::test_utils::lock_env();
        for scenario in ["stable", "second-token", "registry-home"] {
            let dir = tempfile::tempdir().unwrap();
            let _config = CursorEnvGuard::set("CAUT_CONFIG_DIR", dir.path().to_str().unwrap());
            let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", dir.path().to_str().unwrap());
            let auth = dir.path().join("auth.json");
            let registry_path = AppPaths::new().token_accounts_file();
            let (mut pending, registry, revision) = prepared_linked_native_observation(dir.path());
            let before = pending.cache_scopes[0].clone();
            write_native_login_fixture(&auth, "renewed", "workspace");
            let renewed = load_token_accounts()
                .unwrap()
                .get_active(Provider::Codex)
                .unwrap()
                .fetch_context();
            let expected_token = renewed.account_token.clone();
            let mut calls = 0;
            refetch_changed_native_credentials(
                &mut pending,
                Some(Duration::from_secs(30)),
                tokio::time::Instant::now(),
                |request, mode, _| {
                    calls += 1;
                    assert_eq!(request.ctx.account_token, expected_token);
                    assert!(request.ctx.auth_recovery_disabled);
                    assert_eq!(mode, SourceMode::OAuth);
                    if scenario == "second-token" {
                        write_native_login_fixture(&auth, "third", "workspace");
                    }
                    std::future::ready(FetchOutcome::success(
                        Provider::Codex,
                        UsageSnapshot {
                            primary: Some(crate::core::models::RateWindow::new(75.0)),
                            ..UsageSnapshot::empty()
                        },
                        "oauth",
                        Vec::new(),
                    ))
                },
            )
            .await;
            assert_eq!(calls, 1);
            assert_ne!(pending.cache_scopes[0], before);
            if scenario == "registry-home" {
                let other = dir.path().join("other");
                std::fs::create_dir(&other).unwrap();
                write_native_login_fixture(&other.join("auth.json"), "renewed", "workspace");
                let mut changed: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&registry_path).unwrap()).unwrap();
                changed["providers"]["codex"]["accounts"][0]["codexProfile"]["home"] =
                    serde_json::json!(other.canonicalize().unwrap());
                std::fs::write(&registry_path, serde_json::to_vec(&changed).unwrap()).unwrap();
            }
            let updated = refreshed_account_revision(&pending, Provider::Codex, &registry);
            assert_eq!(updated.is_some(), scenario == "stable");
            pending.monitored_accounts = Some((Provider::Codex, updated.unwrap_or(revision)));
            let committed = pending.commit();
            if scenario == "stable" {
                assert!(committed.results.errors.is_empty());
                assert_eq!(committed.results.payloads.len(), 1);
                assert_eq!(
                    committed.results.payloads[0]
                        .usage
                        .primary
                        .as_ref()
                        .unwrap()
                        .used_percent,
                    75.0
                );
            } else {
                assert!(committed.results.payloads.is_empty());
                assert!(committed.results.errors[0].contains("saved credentials changed"));
            }
        }
    }

    #[tokio::test]
    async fn native_retry_respects_deadline_cooldown_and_explicit_account_boundaries() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _home = CursorEnvGuard::set("CODEX_HOME", dir.path().to_str().unwrap());
        let _access = CursorEnvGuard::set("CODEX_ACCESS_TOKEN", "");
        let _api_key = CursorEnvGuard::set("CODEX_API_KEY", "");
        let auth = dir.path().join("auth.json");
        write_native_login_fixture(&auth, "renewed", "workspace");
        assert!(
            crate::providers::codex::native_managed_credentials_available(&FetchContext::default())
        );
        for scenario in ["deadline", "cooldown", "selected"] {
            let mut pending = pending_codex_observation(
                HistoryStore::open_in_memory().unwrap(),
                "previous-scope".into(),
            );
            if scenario == "selected" {
                pending.requests[0].ctx = FetchContext::with_account("saved", "saved-access-token");
            }
            if scenario == "cooldown" {
                pending.requests.push(FetchRequest::new(Provider::Claude));
                pending.cache_scopes.push(None);
                pending.fetched.push(FetchOutcome::failure(
                    Provider::Claude,
                    CautError::RateLimited {
                        provider: "claude".into(),
                        retry_after: Some(Duration::from_secs(60)),
                        message: "wait".into(),
                    },
                    Vec::new(),
                ));
            }
            let elapsed = if scenario == "deadline" { 31 } else { 0 };
            let mut calls = 0;
            refetch_changed_native_credentials(
                &mut pending,
                Some(Duration::from_secs(30)),
                tokio::time::Instant::now() - Duration::from_secs(elapsed),
                |request, _, _| {
                    calls += 1;
                    std::future::ready(FetchOutcome::success(
                        request.provider,
                        UsageSnapshot::empty(),
                        "oauth",
                        Vec::new(),
                    ))
                },
            )
            .await;
            assert_eq!(calls, 0, "{scenario}");
            assert_eq!(pending.cache_scopes[0].as_deref(), Some("previous-scope"));
            if scenario == "cooldown" {
                assert!(pending.rate_limit_error().is_some());
            }
        }
    }

    #[test]
    fn changed_saved_accounts_discard_pending_history_and_cache_writes() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _config = CursorEnvGuard::set("CAUT_CONFIG_DIR", dir.path().to_str().unwrap());
        let path = AppPaths::new().token_accounts_file();
        TokenAccountStore::update(&path, |store| {
            store.add(
                Provider::Codex,
                crate::storage::TokenAccount::new("work", "old-token"),
            )?;
            store.add(
                Provider::Codex,
                crate::storage::TokenAccount::new("team", "team-token"),
            )
        })
        .unwrap();
        let original =
            token_account_revision(&load_token_accounts().unwrap(), Provider::Codex).unwrap();
        TokenAccountStore::update(&path, |store| store.set_active(Provider::Codex, "team"))
            .unwrap();
        assert_eq!(
            token_account_revision(&load_token_accounts().unwrap(), Provider::Codex).unwrap(),
            original
        );
        let history_path = dir.path().join("history.sqlite");
        let mut pending =
            pending_codex_observation(HistoryStore::open(&history_path).unwrap(), "unused".into());
        pending.monitored_accounts = Some((Provider::Codex, original));
        assert_eq!(pending.changed_account_registry(), None);
        TokenAccountStore::update(&path, |store| {
            let mut account = store.remove(Provider::Codex, "work")?;
            account.token = "replacement-token".into();
            store.add(Provider::Codex, account)
        })
        .unwrap();
        assert_eq!(pending.changed_account_registry(), Some(Provider::Codex));
        let discarded = pending.commit();
        assert!(discarded.results.payloads.is_empty());
        assert!(discarded.results.errors[0].contains("saved credentials changed"));
        assert!(
            HistoryStore::open(&history_path)
                .unwrap()
                .get_latest_all()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn pending_observations_recheck_credentials_before_any_persistence() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _home = CursorEnvGuard::set("CODEX_HOME", dir.path().to_str().unwrap());
        let cache_dir = dir.path().join("cache");
        let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", cache_dir.to_str().unwrap());
        let _cookie = CursorEnvGuard::set("CODEX_COOKIE", "");
        let _chatgpt_cookie = CursorEnvGuard::set("CHATGPT_COOKIE", "");
        let auth = dir.path().join("auth.json");
        let history_path = dir.path().join("history.sqlite");
        std::fs::write(
            &auth,
            r#"{"tokens":{"access_token":"account-a","account_id":"a"}}"#,
        )
        .unwrap();
        let request = FetchRequest::new(Provider::Codex);
        let first_scope = cache_scope(&request, SourceMode::OAuth).unwrap();
        let pending = pending_codex_observation(
            HistoryStore::open(&history_path).unwrap(),
            first_scope.clone(),
        );
        assert!(
            HistoryStore::open(&history_path)
                .unwrap()
                .get_latest_all()
                .unwrap()
                .is_empty()
        );
        assert!(!AppPaths::new().prompt_cache_file().exists());

        // A completed A response waits while the CLI installs B's credentials.
        std::fs::write(
            &auth,
            r#"{"tokens":{"access_token":"account-b","account_id":"b"}}"#,
        )
        .unwrap();
        assert_eq!(pending.changed_providers(), vec![Provider::Codex]);
        let discarded = pending.commit();
        assert!(discarded.results.payloads.is_empty());
        assert!(discarded.results.errors[0].contains("credentials changed"));
        assert!(discarded.outcomes.is_empty());
        assert!(
            HistoryStore::open(&history_path)
                .unwrap()
                .get_latest_all()
                .unwrap()
                .is_empty()
        );
        assert!(
            OfflineCache::new()
                .get_scoped("codex", &first_scope, "offline", None)
                .is_none()
        );
        assert!(!AppPaths::new().prompt_cache_file().exists());

        let current_scope = cache_scope(&request, SourceMode::OAuth).unwrap();
        let pending = pending_codex_observation(
            HistoryStore::open(&history_path).unwrap(),
            current_scope.clone(),
        );
        assert_eq!(pending.changed_providers().as_slice(), &[] as &[Provider]);
        let committed = pending.commit();
        assert_eq!(committed.results.payloads.len(), 1);
        let payload = &committed.results.payloads[0];
        assert_eq!(
            payload.observation_scope.as_deref(),
            Some(current_scope.as_str())
        );
        assert!(
            serde_json::to_value(payload)
                .unwrap()
                .get("observationScope")
                .is_none()
        );
        let store = HistoryStore::open(&history_path).unwrap();
        let latest = store.get_latest_all().unwrap();
        assert_eq!(latest.len(), 1);
        assert_eq!(
            committed.outcomes[0].snapshot_id,
            Some(latest[&Provider::Codex].id)
        );
        assert_eq!(store.get_account_summaries().unwrap().len(), 1);
        assert!(
            OfflineCache::new()
                .get_scoped("codex", &current_scope, "offline", None)
                .is_some()
        );
        assert!(AppPaths::new().prompt_cache_file().exists());
    }

    #[test]
    fn service_errors_preserve_the_original_failure_and_include_active_incidents() {
        let request = FetchRequest::new(Provider::Claude);
        let error = CautError::Timeout(5);
        let mut status = StatusPayload {
            indicator: StatusIndicator::Major,
            description: Some("Elevated error rate".to_string()),
            updated_at: None,
            url: "https://status.example".to_string(),
        };
        let original = fetch_error_message(&request, &error, None);
        let message = fetch_error_message(&request, &error, Some(&status));
        assert!(message.starts_with(&original));
        assert!(message.contains("Elevated error rate"));
        assert!(message.contains(&status.url));
        let config_error = CautError::Config("invalid source".to_string());
        assert_eq!(
            fetch_error_message(&request, &config_error, Some(&status)),
            fetch_error_message(&request, &config_error, None)
        );
        status.indicator = StatusIndicator::None;
        assert_eq!(
            fetch_error_message(&request, &error, Some(&status)),
            original
        );
    }

    #[test]
    fn payload_auth_warning_tracks_the_selected_token_and_successful_source() {
        use base64::Engine as _;

        let claims = serde_json::json!({
            "exp": chrono::Utc::now().timestamp() + 1800,
            "providerSecret": "secret-marker"
        });
        let token = format!(
            "e30.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut request = FetchRequest::new(Provider::Codex);
        request.ctx = FetchContext::with_account("selected", token);
        for (source, should_warn) in [("oauth", true), ("cli", false), ("web", false)] {
            let payload = build_payload(
                &request,
                UsageSnapshot::empty(),
                source.to_string(),
                None,
                None,
                &AuthHealthAggregator::new(),
            );
            assert_eq!(payload.auth_warning.is_some(), should_warn);
            assert!(
                payload
                    .auth_warning
                    .as_deref()
                    .is_none_or(|warning| !warning.contains("secret-marker"))
            );
        }
    }

    #[test]
    fn local_login_switch_does_not_attach_new_accounts_expiry_to_old_usage() {
        use base64::Engine as _;

        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _codex_home = CursorEnvGuard::set("CODEX_HOME", dir.path().to_str().unwrap());
        let _codex_cookie = CursorEnvGuard::set("CODEX_COOKIE", "");
        let _chatgpt_cookie = CursorEnvGuard::set("CHATGPT_COOKIE", "");
        let auth_path = dir.path().join("auth.json");
        let credentials = |seconds| {
            let claims = serde_json::json!({
                "exp": chrono::Utc::now().timestamp() + seconds
            });
            let token = format!(
                "e30.{}.sig",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string())
            );
            serde_json::json!({"tokens": {"access_token": token}}).to_string()
        };

        std::fs::write(&auth_path, credentials(172_800)).unwrap();
        let request = FetchRequest::new(Provider::Codex);
        let before = cache_scope(&request, SourceMode::OAuth).unwrap();
        // The provider response belongs to A, but a login switch installs B's
        // near-expiry credentials before health is checked for the response.
        std::fs::write(&auth_path, credentials(1800)).unwrap();
        let mut snapshot = UsageSnapshot::empty();
        snapshot.identity = Some(crate::core::models::ProviderIdentity {
            account_email: Some("account-a@example.com".to_string()),
            account_organization: None,
            login_method: Some("oauth".to_string()),
        });
        let mut payload = build_payload(
            &request,
            snapshot,
            "oauth".to_string(),
            None,
            None,
            &AuthHealthAggregator::new(),
        );
        assert!(
            payload.auth_warning.is_some(),
            "B's metadata would otherwise warn"
        );
        let after = cache_scope(&request, SourceMode::OAuth).unwrap();
        assert_ne!(before, after);
        assert!(
            guard_observation_scope(&request, &mut payload, Some(&before), Some(&after)).is_none()
        );
        assert!(payload.auth_warning.is_none());
        assert_eq!(
            payload.usage.identity.unwrap().account_email.as_deref(),
            Some("account-a@example.com")
        );
    }

    #[test]
    fn auth_warning_scope_guard_preserves_selected_accounts_and_other_sources() {
        let mut request = FetchRequest::new(Provider::Codex);
        for (before, after, stable) in [
            (Some("account-a"), Some("account-a"), true),
            (Some("account-a"), Some("account-b"), false),
            (Some("account-a"), None, false),
            (None, Some("account-b"), false),
            (None, None, false),
        ] {
            for source in ["oauth", "cli", "web", "api"] {
                for selected in [false, true] {
                    request.ctx = if selected {
                        FetchContext::with_account("selected", "fixture-token")
                    } else {
                        FetchContext::default()
                    };
                    let mut payload =
                        crate::test_utils::make_test_provider_payload("codex", source);
                    payload.auth_warning = Some("fixture warning".to_string());
                    let scope = guard_observation_scope(&request, &mut payload, before, after);
                    assert_eq!(scope.is_some(), stable);
                    assert_eq!(
                        payload.auth_warning.is_some(),
                        stable || selected || source != "oauth"
                    );
                }
            }
        }
    }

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
            &[Provider::JetBrainsAI, Provider::Antigravity],
            &AccountSelection::default(),
            || panic!("local providers do not need the token store"),
        )
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.ctx.account_token().is_none()));
    }

    #[test]
    fn local_only_monitoring_ignores_an_unrelated_broken_token_store() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _config = CursorEnvGuard::set("CAUT_CONFIG_DIR", dir.path().to_str().unwrap());
        std::fs::write(AppPaths::new().token_accounts_file(), "not valid JSON").unwrap();
        assert!(
            monitored_account_revisions(&[Provider::Antigravity])
                .unwrap()
                .is_empty()
        );
        assert!(monitored_account_revisions(&[Provider::Antigravity, Provider::Codex]).is_err());
    }

    #[test]
    fn monitored_selection_preserves_native_accounts_and_provider_order() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _config_dir = CursorEnvGuard::set("CAUT_CONFIG_DIR", dir.path().to_str().unwrap());
        let _config = CursorEnvGuard::set(
            "CAUT_CONFIG",
            dir.path().join("config.toml").to_str().unwrap(),
        );
        let _native = CursorEnvGuard::set("ZAI_API_KEY", "native-token");
        let _providers = CursorEnvGuard::set("CAUT_PROVIDERS", "zai,antigravity");
        let path = AppPaths::new().token_accounts_file();
        TokenAccountStore::update(&path, |store| {
            store.add(
                Provider::Zai,
                TokenAccount::new("personal", "saved-personal"),
            )?;
            store.add(Provider::Zai, TokenAccount::new("team", "saved-team"))?;
            store.set_active(Provider::Zai, "team")
        })
        .unwrap();
        let mut args = UsageArgs::default();
        let native = monitored_selection(&args).unwrap();
        assert_eq!(native.providers, [Provider::Zai, Provider::Antigravity]);
        assert_eq!(native.scopes[&Provider::Zai].len(), 1);
        TokenAccountStore::update(&path, |store| store.set_active(Provider::Zai, "personal"))
            .unwrap();
        assert_eq!(monitored_selection(&args).unwrap().scopes, native.scopes);

        args.all_accounts = true;
        let selected = monitored_selection(&args).unwrap();
        assert_eq!(selected.providers, native.providers);
        assert_eq!(selected.scopes[&Provider::Zai].len(), 2);
        assert_eq!(selected.scopes[&Provider::Antigravity].len(), 1);
        assert_ne!(
            selected.scopes[&Provider::Zai],
            native.scopes[&Provider::Zai]
        );
        std::fs::write(path, "invalid saved-account file").unwrap();
        assert!(monitored_selection(&args).is_err());
        args.all_accounts = false;
        assert_eq!(monitored_selection(&args).unwrap().scopes, native.scopes);
    }

    #[test]
    fn monitored_scope_tracks_policy_without_cacheable_credentials() {
        let _lock = crate::test_utils::lock_env();
        let args = UsageArgs {
            provider: Some("codex".into()),
            source: Some("cli".into()),
            ..UsageArgs::default()
        };
        let prepare = |strategies: &str| {
            prepare_usage_requests(
                &args,
                &config_from(&format!("[providers.codex]\nstrategies = {strategies}\n")),
                SourceMode::Cli,
                false,
                || panic!("native selection must not load saved accounts"),
            )
            .unwrap()
        };
        let requests = prepare("['web', 'oauth']");
        assert!(cache_scope(&requests[0], SourceMode::Cli).is_none());
        let original = monitored_request_scopes(&requests, SourceMode::Cli, &[None]);
        let aliases = prepare("['codex-oauth', 'codex-web', 'oauth']");
        assert_eq!(
            monitored_request_scopes(&aliases, SourceMode::Cli, &[None]),
            original
        );
        let mut restricted = prepare("['oauth']");
        let policy = monitored_request_scopes(&restricted, SourceMode::Cli, &[None]);
        assert_ne!(policy, original);
        restricted[0].ctx.api_base = Some("http://127.0.0.1:3210".into());
        let endpoint = monitored_request_scopes(&restricted, SourceMode::Cli, &[None]);
        assert_ne!(endpoint, policy);
        restricted[0].ctx.account_label = Some("different-account".into());
        assert_ne!(
            monitored_request_scopes(&restricted, SourceMode::Cli, &[None]),
            endpoint
        );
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
    fn all_accounts_expands_each_provider_and_preserves_local_discovery() {
        let mut store = store_with_zai_accounts().unwrap();
        store
            .add(
                Provider::Claude,
                TokenAccount::new("personal", "claude-personal"),
            )
            .unwrap();
        store
            .add(Provider::Claude, TokenAccount::new("team", "claude-team"))
            .unwrap();
        store.set_active(Provider::Claude, "team").unwrap();
        let requests = build_requests(
            &[
                Provider::Zai,
                Provider::Claude,
                Provider::Codex,
                Provider::Antigravity,
            ],
            &AccountSelection {
                all: true,
                ..Default::default()
            },
            || Ok(store),
        )
        .unwrap();
        let selections: Vec<_> = requests
            .iter()
            .map(|request| {
                (
                    request.provider,
                    request.ctx.account_label.as_deref(),
                    request.ctx.account_token(),
                )
            })
            .collect();
        assert_eq!(
            selections,
            [
                (Provider::Zai, Some("personal"), Some("tok-1")),
                (Provider::Zai, Some("team"), Some("tok-2")),
                (Provider::Claude, Some("personal"), Some("claude-personal")),
                (Provider::Claude, Some("team"), Some("claude-team")),
                (Provider::Codex, None, None),
                (Provider::Antigravity, None, None),
            ]
        );
        let ids: std::collections::HashSet<_> = requests
            .iter()
            .filter_map(|request| request.ctx.account_id.as_deref())
            .collect();
        assert_eq!(ids.len(), 4);
    }

    #[test]
    fn all_accounts_for_local_providers_does_not_load_token_storage() {
        let requests = build_requests(
            &[Provider::JetBrainsAI, Provider::Antigravity],
            &AccountSelection {
                all: true,
                ..Default::default()
            },
            || panic!("local providers must not read an unrelated token store"),
        )
        .unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests
                .iter()
                .all(|request| request.ctx.account_id.is_none())
        );
    }

    #[test]
    fn imported_duplicate_labels_preserve_selected_ids_without_exporting_them() {
        let accounts = [
            TokenAccount::new("work", "factory-key-a"),
            TokenAccount::new("work", "factory-key-b"),
        ];
        let ids: Vec<_> = accounts.iter().map(|account| account.id.clone()).collect();
        let imported = serde_json::json!({
            "version": 1,
            "providers": {
                "factory": {
                    "version": 1,
                    "activeIndex": 0,
                    "accounts": accounts,
                },
            },
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token-accounts.json");
        std::fs::write(&path, serde_json::to_vec(&imported).unwrap()).unwrap();
        let requests = build_requests(
            &[Provider::Factory],
            &AccountSelection {
                all: true,
                ..AccountSelection::default()
            },
            || TokenAccountStore::load(&path),
        )
        .unwrap();
        assert_eq!(requests.len(), 2);
        let auth_checker = AuthHealthAggregator::new();
        for (request, id) in requests.iter().zip(&ids) {
            assert_eq!(request.ctx.account_label.as_deref(), Some("work"));
            assert_eq!(request.ctx.account_id.as_deref(), Some(id.as_str()));
            let payload = build_payload(
                request,
                UsageSnapshot::empty(),
                "api".into(),
                None,
                None,
                &auth_checker,
            );
            assert_eq!(payload.account.as_deref(), Some("work"));
            assert_eq!(payload.selected_account_id.as_deref(), Some(id.as_str()));
            let mut public = serde_json::to_value(&payload).unwrap();
            assert!(!public.to_string().contains(id));
            assert!(public.get("selectedAccountId").is_none());
            public["selectedAccountId"] = serde_json::json!("untrusted-id");
            let decoded: ProviderPayload = serde_json::from_value(public).unwrap();
            assert!(decoded.selected_account_id.is_none());
        }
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
    fn label_selection_needs_one_supporting_provider() {
        let selection = AccountSelection {
            label: Some("personal".into()),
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
        for (selection, expected) in [
            (
                AccountSelection {
                    label: Some("missing".into()),
                    ..Default::default()
                },
                "missing",
            ),
            (
                AccountSelection {
                    index: Some(2),
                    ..Default::default()
                },
                "out of range",
            ),
        ] {
            let error =
                build_requests(&[Provider::Zai], &selection, store_with_zai_accounts).unwrap_err();
            assert!(error.to_string().contains(expected));
            let empty = build_requests(&[Provider::Zai], &selection, || {
                Ok(TokenAccountStore::empty())
            })
            .unwrap_err();
            assert!(empty.to_string().contains("No token accounts configured"));
        }

        let directory = tempfile::tempdir().unwrap();
        let malformed = directory.path().join("token-accounts.json");
        std::fs::write(&malformed, "not valid JSON").unwrap();
        for selection in [
            AccountSelection::default(),
            AccountSelection {
                all: true,
                ..Default::default()
            },
            AccountSelection {
                label: Some("personal".into()),
                ..Default::default()
            },
            AccountSelection {
                index: Some(0),
                ..Default::default()
            },
        ] {
            let parse_error = build_requests(&[Provider::Zai], &selection, || {
                TokenAccountStore::load(&malformed)
            })
            .unwrap_err();
            assert!(matches!(parse_error, CautError::ConfigParse { .. }));
            let read_error = build_requests(&[Provider::Zai], &selection, || {
                TokenAccountStore::load(directory.path())
            })
            .unwrap_err();
            assert!(matches!(read_error, CautError::Io(_)));
        }
    }

    #[test]
    fn all_accounts_with_an_empty_registry_yields_a_local_request() {
        let selection = AccountSelection {
            all: true,
            ..Default::default()
        };
        let requests = build_requests(&[Provider::Zai], &selection, || {
            Ok(TokenAccountStore::empty())
        })
        .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].provider, Provider::Zai);
        assert_eq!(requests[0].ctx.account_label, None);
        assert_eq!(requests[0].ctx.account_id, None);
        assert_eq!(requests[0].ctx.account_token(), None);
    }

    #[test]
    fn cache_scope_separates_accounts_tokens_sources_and_endpoints() {
        let mut request = FetchRequest::new(Provider::Codex);
        request.ctx =
            FetchContext::with_account("work", "private-token").with_account_id("stable-id");
        let initial = cache_scope(&request, SourceMode::Auto).unwrap();
        assert_eq!(initial.len(), 64);
        assert!(!initial.contains("private-token"));
        assert_eq!(cache_scope(&request, SourceMode::Auto).unwrap(), initial);
        assert_ne!(cache_scope(&request, SourceMode::OAuth).unwrap(), initial);
        request.ctx.api_base = Some("http://localhost:1234".to_string());
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), initial);
        request.ctx.api_base = None;
        request.ctx.account_id = Some("different-account".to_string());
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), initial);
        request.ctx.account_id = Some("stable-id".to_string());
        request.ctx.account_token = Some("rotated-token".to_string());
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), initial);
    }

    #[test]
    fn configured_strategy_cache_scope_tracks_policy_but_not_aliases_or_order() {
        let mut request = FetchRequest::new(Provider::Codex);
        request.ctx = FetchContext::with_account("selected", "selected-token");
        let unrestricted = cache_scope(&request, SourceMode::Auto).unwrap();
        request.ctx.strategies = Some(vec!["web".into(), "oauth".into()]);
        let restricted = cache_scope(&request, SourceMode::Auto).unwrap();
        assert_ne!(unrestricted, restricted);
        request.ctx.strategies = Some(vec![
            "codex-oauth".into(),
            "codex-web".into(),
            "oauth".into(),
        ]);
        assert_eq!(cache_scope(&request, SourceMode::Auto).unwrap(), restricted);
        request.ctx.strategies = Some(vec!["oauth".into()]);
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), restricted);
        assert!(cache_scope(&request, SourceMode::Web).is_none());
        assert!(cache_scope(&request, SourceMode::Cli).is_none());
        request.ctx.strategies = Some(vec!["unknown".into()]);
        assert!(cache_scope(&request, SourceMode::Auto).is_none());
    }

    #[test]
    fn claude_web_policy_tracks_cookie_rotation_without_an_unrelated_oauth_login() {
        let _env = crate::test_utils::lock_env();
        let _oauth = CursorEnvGuard::set("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat-unrelated");
        let _cookie_header = CursorEnvGuard::set("CLAUDE_COOKIE", "");
        let _cookie = CursorEnvGuard::set("CLAUDE_SESSION_KEY", "sk-ant-session-first");
        let mut request = FetchRequest::new(Provider::Claude);
        request.ctx.strategies = Some(vec!["web".into()]);
        let first = cache_scope(&request, SourceMode::Auto).unwrap();
        let _different_oauth = CursorEnvGuard::set("CLAUDE_CODE_OAUTH_TOKEN", "malformed token");
        assert_eq!(cache_scope(&request, SourceMode::Auto).unwrap(), first);
        let _different_cookie = CursorEnvGuard::set("CLAUDE_SESSION_KEY", "sk-ant-session-second");
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), first);
    }

    #[test]
    fn codex_web_policy_does_not_require_the_native_file_credential_store() {
        let _env = crate::test_utils::lock_env();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("config.toml"),
            "cli_auth_credentials_store = 'keyring'\n",
        )
        .unwrap();
        let _home = CursorEnvGuard::set("CODEX_HOME", directory.path().to_str().unwrap());
        let _cookie = CursorEnvGuard::set("CODEX_COOKIE", "__Secure-next-auth.session-token=first");
        let _other_cookie = CursorEnvGuard::set("CHATGPT_COOKIE", "");
        let mut request = FetchRequest::new(Provider::Codex);
        request.ctx.strategies = Some(vec!["web".into()]);
        let first = cache_scope(&request, SourceMode::Auto).unwrap();
        let _replacement =
            CursorEnvGuard::set("CODEX_COOKIE", "__Secure-next-auth.session-token=second");
        assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), first);
        assert!(cache_scope(&request, SourceMode::OAuth).is_none());
    }

    #[test]
    fn vertex_selected_credentials_keep_project_observation_identity() {
        use crate::core::models::ProviderIdentity;

        let mut store = TokenAccountStore::empty();
        store
            .add(
                Provider::VertexAI,
                TokenAccount::new("work", "selected-token"),
            )
            .unwrap();
        let requests = build_requests(
            &[Provider::VertexAI],
            &AccountSelection {
                label: Some("work".into()),
                ..Default::default()
            },
            || Ok(store),
        )
        .unwrap();
        let mut request = requests.into_iter().next().unwrap();
        assert_eq!(request.ctx.account_token(), Some("selected-token"));
        assert!(request.ctx.account_id.is_some());
        assert!(observation_token_account_id(&request).is_none());

        for email in [None, Some("same-user@example.com".to_string())] {
            let mut payload = crate::test_utils::make_test_provider_payload("vertexai", "oauth");
            payload.usage.identity = Some(ProviderIdentity {
                account_email: email,
                account_organization: Some("project-a".into()),
                login_method: Some("Google Cloud ADC".into()),
            });
            payload.account = observation_account_label(&request, &payload.usage);
            assert_eq!(payload.account.as_deref(), Some("project:project-a"));
            let first = crate::storage::history::observed_account_key(
                &payload,
                observation_token_account_id(&request),
            )
            .unwrap();

            request.ctx.account_label = Some("renamed-credential".into());
            payload.account = observation_account_label(&request, &payload.usage);
            assert_eq!(
                crate::storage::history::observed_account_key(
                    &payload,
                    observation_token_account_id(&request),
                )
                .unwrap(),
                first,
            );

            payload
                .usage
                .identity
                .as_mut()
                .unwrap()
                .account_organization = Some("project-b".into());
            payload.account = observation_account_label(&request, &payload.usage);
            assert_ne!(
                crate::storage::history::observed_account_key(
                    &payload,
                    observation_token_account_id(&request),
                )
                .unwrap(),
                first,
            );
        }

        request.provider = Provider::Codex;
        assert_eq!(
            observation_token_account_id(&request),
            request.ctx.account_id.as_deref(),
        );
    }

    struct CursorEnvGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl CursorEnvGuard {
        fn set(name: &'static str, value: &str) -> Self {
            assert!(crate::test_utils::env_lock_held());
            let previous = std::env::var_os(name);
            // SAFETY: the shared environment lock remains held until Drop
            // restores the previous value.
            #[allow(unsafe_code)]
            unsafe {
                std::env::set_var(name, value);
            }
            Self { name, previous }
        }
    }

    impl Drop for CursorEnvGuard {
        fn drop(&mut self) {
            #[allow(unsafe_code)]
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    #[test]
    fn ambient_api_cache_scopes_follow_credential_precedence_and_changes() {
        let _env = crate::test_utils::lock_env();
        for (provider, primary, secondary) in [
            (Provider::Zai, "ZAI_API_KEY", "GLM_API_KEY"),
            (Provider::Copilot, "COPILOT_GITHUB_TOKEN", "GH_TOKEN"),
        ] {
            let _primary = CursorEnvGuard::set(primary, "primary-secret");
            let _secondary = CursorEnvGuard::set(secondary, "secondary-secret");
            let mut request = FetchRequest::new(provider);
            let scope = cache_scope(&request, SourceMode::Auto).unwrap();
            assert_eq!(scope.len(), 64);
            assert!(!scope.contains("primary-secret"));
            {
                let _unused = CursorEnvGuard::set(secondary, "unrelated-secret");
                assert_eq!(
                    cache_scope(&request, SourceMode::Auto).as_deref(),
                    Some(scope.as_str())
                );
                let _changed = CursorEnvGuard::set(primary, "replacement-secret");
                assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), scope);
            }
            {
                let _empty = CursorEnvGuard::set(primary, " ");
                let fallback = cache_scope(&request, SourceMode::Auto).unwrap();
                assert_ne!(fallback, scope);
                let _changed = CursorEnvGuard::set(secondary, "replacement-secret");
                assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), fallback);
            }
            request.ctx = FetchContext::with_account("selected", "selected-secret");
            let selected = cache_scope(&request, SourceMode::Auto).unwrap();
            let _changed = CursorEnvGuard::set(primary, "replacement-secret");
            assert_eq!(
                cache_scope(&request, SourceMode::Auto).as_deref(),
                Some(selected.as_str())
            );
            request.ctx.api_base = Some("http://localhost:8123/another-endpoint".into());
            assert_ne!(cache_scope(&request, SourceMode::Auto).unwrap(), selected);
            for invalid in [" ", "Bearer", "bad\0token"] {
                request.ctx.account_token = Some(invalid.into());
                assert!(cache_scope(&request, SourceMode::Auto).is_none());
            }
        }
    }

    #[test]
    fn changed_ambient_api_credentials_cannot_publish_inflight_observations() {
        let _env = crate::test_utils::lock_env();
        for (provider, variable) in [
            (Provider::Zai, "ZAI_API_KEY"),
            (Provider::Copilot, "COPILOT_GITHUB_TOKEN"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let _cache = CursorEnvGuard::set("CAUT_CACHE_DIR", directory.path().to_str().unwrap());
            let _credential = CursorEnvGuard::set(variable, "original-secret");
            let request = FetchRequest::new(provider);
            let scope = cache_scope(&request, SourceMode::Api).unwrap();
            let history_path = directory.path().join("history.sqlite");
            let pending = PendingUsageReport {
                requests: vec![request],
                cache_scopes: vec![Some(scope.clone())],
                source_mode: SourceMode::Api,
                trigger: SnapshotTrigger::Periodic,
                history: Some(HistoryStore::open(&history_path).unwrap()),
                history_error: None,
                fetched: vec![FetchOutcome::success(
                    provider,
                    UsageSnapshot {
                        primary: Some(crate::core::models::RateWindow::new(40.0)),
                        ..UsageSnapshot::empty()
                    },
                    "api",
                    Vec::new(),
                )],
                statuses: HashMap::new(),
                offline: false,
                monitored_accounts: None,
            };
            let _replacement = CursorEnvGuard::set(variable, "replacement-secret");
            assert_eq!(pending.changed_providers(), vec![provider]);
            let report = pending.commit();
            assert!(report.results.payloads.is_empty());
            assert!(report.results.errors[0].contains("credentials changed during refresh"));
            assert!(report.outcomes.is_empty());
            assert!(
                HistoryStore::open(&history_path)
                    .unwrap()
                    .get_latest_all()
                    .unwrap()
                    .is_empty()
            );
            assert!(
                OfflineCache::new()
                    .get_scoped(provider.cli_name(), &scope, "offline", None)
                    .is_none()
            );
            assert!(!AppPaths::new().prompt_cache_file().exists());
        }
    }

    #[test]
    fn minimax_cache_tracks_implicit_credentials_and_selected_account_precedence() {
        let _env = crate::test_utils::lock_env();
        let _key = CursorEnvGuard::set("MINIMAX_CODING_API_KEY", "implicit-minimax-token");
        let mut request = FetchRequest::new(Provider::MiniMax);
        let implicit_scope = cache_scope(&request, SourceMode::Auto).unwrap();
        assert_eq!(implicit_scope.len(), 64);
        assert!(!implicit_scope.contains("implicit-minimax-token"));
        {
            let _rotated = CursorEnvGuard::set("MINIMAX_CODING_API_KEY", "rotated-minimax-token");
            assert_ne!(
                cache_scope(&request, SourceMode::Auto).unwrap(),
                implicit_scope,
            );
        }
        request.ctx = FetchContext::with_account("selected", "selected-minimax-token");
        let selected_scope = cache_scope(&request, SourceMode::Auto).unwrap();
        let _rotated = CursorEnvGuard::set("MINIMAX_CODING_API_KEY", "unrelated-implicit-token");
        assert_eq!(
            cache_scope(&request, SourceMode::Auto).unwrap(),
            selected_scope,
        );
        request.ctx.api_base = Some("http://localhost:8123/proxy".into());
        assert_ne!(
            cache_scope(&request, SourceMode::Auto).unwrap(),
            selected_scope,
        );
        request.ctx.account_token = Some(" ".into());
        assert!(cache_scope(&request, SourceMode::Auto).is_none());
    }

    #[test]
    fn cursor_cache_tracks_cookie_precedence_rotation_and_endpoint() {
        let _env = crate::test_utils::lock_env();
        let _header = CursorEnvGuard::set("CURSOR_COOKIE_HEADER", "header-cookie");
        let _cookie = CursorEnvGuard::set("CURSOR_COOKIE", "fallback-cookie");
        let mut request = FetchRequest::new(Provider::Cursor);
        let header_scope = cache_scope(&request, SourceMode::Web).unwrap();
        assert_eq!(header_scope.len(), 64);
        assert!(!header_scope.contains("header-cookie"));
        assert_eq!(
            cache_scope(&request, SourceMode::Web).unwrap(),
            header_scope
        );
        {
            let _other_fallback = CursorEnvGuard::set("CURSOR_COOKIE", "other-cookie");
            assert_eq!(
                cache_scope(&request, SourceMode::Web).unwrap(),
                header_scope
            );
        }
        {
            let _rotated_header = CursorEnvGuard::set("CURSOR_COOKIE_HEADER", "rotated-header");
            assert_ne!(
                cache_scope(&request, SourceMode::Web).unwrap(),
                header_scope
            );
        }
        {
            let _empty_header = CursorEnvGuard::set("CURSOR_COOKIE_HEADER", " ");
            let fallback_scope = cache_scope(&request, SourceMode::Web).unwrap();
            assert_ne!(fallback_scope, header_scope);
            let _rotated_cookie = CursorEnvGuard::set("CURSOR_COOKIE", "rotated-fallback");
            assert_ne!(
                cache_scope(&request, SourceMode::Web).unwrap(),
                fallback_scope
            );
        }
        request.ctx.api_base = Some("http://localhost:8123/cursor".to_string());
        assert_ne!(
            cache_scope(&request, SourceMode::Web).unwrap(),
            header_scope
        );
        request.ctx.api_base = None;
        request.ctx = FetchContext::with_account("selected", "selected-cookie");
        let selected_scope = cache_scope(&request, SourceMode::Web).unwrap();
        assert_ne!(selected_scope, header_scope);
        let _changed_header = CursorEnvGuard::set("CURSOR_COOKIE_HEADER", "changed-header");
        assert_eq!(
            cache_scope(&request, SourceMode::Web).unwrap(),
            selected_scope
        );
        assert_ne!(
            cache_scope(&request, SourceMode::Auto).unwrap(),
            selected_scope
        );
        request.ctx.account_token = Some(" ".to_string());
        assert!(cache_scope(&request, SourceMode::Web).is_none());
        request.ctx.account_token = Some("Cookie: WorkosCursorSessionToken=".to_string());
        assert!(cache_scope(&request, SourceMode::Web).is_none());
    }

    #[test]
    fn offline_fallback_does_not_hide_auth_or_contract_errors() {
        assert!(permits_cache_fallback(&CautError::Network(
            "offline".into()
        )));
        assert!(permits_cache_fallback(&CautError::Timeout(1)));
        assert!(permits_cache_fallback(&CautError::ProviderApiError {
            provider: "codex".into(),
            status_code: Some(503),
            message: "unavailable".into(),
        }));
        assert!(!permits_cache_fallback(&CautError::AuthInvalid {
            provider: "codex".into(),
            reason: "rejected".into(),
        }));
        assert!(!permits_cache_fallback(&CautError::ParseResponse(
            "invalid quota".into()
        )));
        assert!(!permits_cache_fallback(&CautError::NoAvailableStrategy(
            "codex".into()
        )));
        assert!(!permits_cache_fallback(&CautError::ProviderApiError {
            provider: "codex".into(),
            status_code: Some(400),
            message: "bad request".into(),
        }));
    }
}
