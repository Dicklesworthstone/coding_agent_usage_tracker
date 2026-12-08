//! Shell prompt integration command.
//!
//! Provides fast, cached usage output for shell prompt integration.
//! Designed for <50ms execution time by reading from cache only.
//!
//! # Staleness Handling
//!
//! The prompt command handles stale cache data gracefully:
//! - **Fresh** (< 5 min): Display normally
//! - **Stale** (5-30 min): Display with "~" prefix
//! - **Very stale** (30+ min): Display with "?" prefix
//! - **Missing**: Display nothing (graceful degradation)

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cli::args::{PromptArgs, PromptFormat, ShellType};
use crate::core::models::ProviderPayload;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use crate::storage::cache::{Staleness, write};

use crate::storage::token_accounts::{TokenAccountStore, with_writer_lock};

const LOCAL_LOGIN: &str = "local";

/// Cached prompt data for a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptCache {
    /// Last file update, also the observation timestamp for legacy entries.
    pub cached_at: DateTime<Utc>,
    /// Provider entries with usage data.
    pub providers: Vec<ProviderPromptData>,
}

/// Usage data for a single provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderPromptData {
    /// Provider name (`cli_name`).
    pub provider: String,
    /// Digest of a saved/environment credential, or "local" for the provider's own login.
    /// Older caches did not record which account supplied an observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_key: Option<String>,
    /// Provider observation time; old caches use the enclosing cache timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    /// Primary usage percentage (session window).
    pub primary_pct: Option<f64>,
    /// Secondary usage percentage (weekly window).
    pub secondary_pct: Option<f64>,
    /// Highest measured utilization including model-specific quotas and capped spending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limiting_pct: Option<f64>,
    /// The provider's explicit permission for ordinary requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary_usage_allowed: Option<bool>,
    /// Credits remaining (if applicable).
    pub credits_remaining: Option<f64>,
    /// Today's cost in USD (if applicable).
    pub cost_today_usd: Option<f64>,
}

fn account_key(id: &str, token: &str) -> String {
    let framed = serde_json::json!([id, token.trim()]);
    hex::encode(Sha256::digest(framed.to_string().as_bytes()))
}

fn local_account_key(provider: Provider) -> String {
    if provider == Provider::Claude
        && let Some(token) = crate::providers::claude::environment_oauth_token()
    {
        return account_key(crate::providers::claude::OAUTH_TOKEN_ENV, &token);
    }
    LOCAL_LOGIN.to_owned()
}

impl ProviderPromptData {
    pub(super) fn from_observation(
        payload: &ProviderPayload,
        account: Option<(&str, &str)>,
    ) -> Self {
        Self {
            provider: payload.provider.clone(),
            account_key: Some(account.map_or_else(
                || {
                    if payload.source == "oauth"
                        && let Ok(provider) = Provider::from_cli_name(&payload.provider)
                    {
                        return local_account_key(provider);
                    }
                    LOCAL_LOGIN.to_owned()
                },
                |(id, token)| account_key(id, token),
            )),
            observed_at: Some(payload.usage.updated_at),
            primary_pct: payload.usage.primary.as_ref().map(|w| w.used_percent),
            secondary_pct: payload.usage.secondary.as_ref().map(|w| w.used_percent),
            limiting_pct: payload.usage.worst_used_percent(),
            ordinary_usage_allowed: payload.usage.ordinary_usage_allowed,
            credits_remaining: payload.credits.as_ref().map(|c| c.remaining),
            cost_today_usd: None,
        }
    }
}

/// Execute the prompt command.
///
/// # Errors
/// Returns an error if the prompt cache cannot be read or deserialized.
pub fn execute(args: &PromptArgs) -> Result<()> {
    // Handle --install flag for shell snippets
    if let Some(shell) = args.install {
        print_install_snippet(shell);
        return Ok(());
    }

    // Read from cache only - never do network fetch
    let paths = AppPaths::new();
    let cache_path = paths.prompt_cache_file();

    let Some(cache) = read_active_cache(&cache_path, &paths.token_accounts_file()).unwrap_or(None)
    else {
        return Ok(());
    };

    // Determine if we should use color
    let use_color = if args.no_color {
        false
    } else if args.color {
        true
    } else {
        // Auto-detect: disable color in non-TTY
        atty::is(atty::Stream::Stdout) && std::env::var("NO_COLOR").is_err()
    };

    let output = render_prompt_cache(&cache, args, Utc::now(), use_color);
    print!("{output}");

    Ok(())
}

fn read_prompt_cache(path: &Path) -> Result<Option<PromptCache>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(serde_json::from_str(&content)?))
}

/// Resolve the active selection at read time. A switch or token replacement can
/// happen in another process while a fetch for the previous account is in flight.
fn read_active_cache(path: &Path, account_path: &Path) -> Result<Option<PromptCache>> {
    let Some(mut cache) = read_prompt_cache(path)? else {
        return Ok(None);
    };
    let store = TokenAccountStore::load(account_path).ok();
    let mut seen = HashSet::new();
    let mut ambiguous = HashSet::new();
    for entry in &cache.providers {
        if entry.account_key.is_none() && !seen.insert(entry.provider.clone()) {
            ambiguous.insert(entry.provider.clone());
        }
    }
    let mut active_keys = HashMap::new();
    cache.providers.retain(|entry| {
        let Ok(provider) = Provider::from_cli_name(&entry.provider) else {
            return false;
        };
        let key = active_keys.entry(provider).or_insert_with(|| {
            if !provider.supports_token_accounts() {
                return Some(LOCAL_LOGIN.to_owned());
            }
            Some(store.as_ref()?.get_active(provider).map_or_else(
                || local_account_key(provider),
                |active| account_key(&active.id, active.credential()),
            ))
        });
        entry.account_key.as_ref().map_or_else(
            || {
                // An old multi-account cache has no trustworthy mapping. Keep
                // unambiguous local data when this provider has no saved registry entry.
                key.as_deref() == Some(LOCAL_LOGIN)
                    && (!provider.supports_token_accounts()
                        || store
                            .as_ref()
                            .is_some_and(|store| store.get_provider(provider).is_none()))
                    && !ambiguous.contains(&entry.provider)
            },
            |scope| key.as_ref() == Some(scope),
        )
    });
    Ok(Some(cache))
}

fn observation_age(
    entry: &ProviderPromptData,
    legacy_timestamp: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<Duration> {
    now.signed_duration_since(entry.observed_at.unwrap_or(legacy_timestamp))
        .to_std()
        .ok()
}

fn render_prompt_cache(
    cache: &PromptCache,
    args: &PromptArgs,
    now: DateTime<Utc>,
    use_color: bool,
) -> String {
    let mut parts = Vec::new();
    for entry in &cache.providers {
        if args
            .provider
            .as_ref()
            .is_some_and(|name| *name != entry.provider)
        {
            continue;
        }
        let Some(age) = observation_age(entry, cache.cached_at, now) else {
            // Future timestamps cannot establish a fresh observation.
            continue;
        };
        let staleness = if args.strict_freshness {
            if age >= Duration::from_secs(args.cache_max_age) {
                continue;
            }
            Staleness::Fresh
        } else {
            Staleness::from_age_secs(age.as_secs())
        };
        if !staleness.is_usable() {
            continue;
        }
        let rendered =
            format_prompt_with_staleness(&[entry], args.prompt_format, use_color, staleness);
        if rendered.is_empty() {
            continue;
        }
        if matches!(
            args.prompt_format,
            PromptFormat::Minimal | PromptFormat::Icon
        ) {
            return rendered;
        }
        parts.push(rendered);
    }
    parts.join(" ")
}

/// Format prompt output according to the requested format.
#[expect(dead_code)]
fn format_prompt(
    providers: &[&ProviderPromptData],
    format: PromptFormat,
    use_color: bool,
) -> String {
    format_prompt_with_staleness(providers, format, use_color, Staleness::Fresh)
}

/// Format prompt output with staleness indicator.
fn format_prompt_with_staleness(
    providers: &[&ProviderPromptData],
    format: PromptFormat,
    use_color: bool,
    staleness: Staleness,
) -> String {
    let base_output = match format {
        PromptFormat::Minimal => format_minimal(providers, use_color),
        PromptFormat::Compact => format_compact(providers, use_color),
        PromptFormat::Full => format_full(providers, use_color),
        PromptFormat::Icon => format_icon(providers, use_color),
    };

    // Add staleness prefix if not fresh
    if staleness == Staleness::Fresh || base_output.is_empty() {
        base_output
    } else {
        format!("{}{}", staleness.prefix(), base_output)
    }
}

/// Minimal format: "45%"
fn format_minimal(providers: &[&ProviderPromptData], use_color: bool) -> String {
    providers
        .iter()
        .find_map(|provider| quota_indicator(provider, use_color, false))
        .unwrap_or_default()
}

/// Compact format: "claude:45%|$12"
fn format_compact(providers: &[&ProviderPromptData], use_color: bool) -> String {
    let parts: Vec<String> = providers
        .iter()
        .map(|p| format_provider_compact(p, use_color))
        .filter(|s| !s.is_empty())
        .collect();

    parts.join(" ")
}

/// Full format: "claude:45%/67% codex:$12.34"
fn format_full(providers: &[&ProviderPromptData], use_color: bool) -> String {
    let parts: Vec<String> = providers
        .iter()
        .map(|p| format_provider_full(p, use_color))
        .filter(|s| !s.is_empty())
        .collect();

    parts.join(" ")
}

/// Icon format: "⚡45%"
fn format_icon(providers: &[&ProviderPromptData], use_color: bool) -> String {
    providers
        .iter()
        .find_map(|provider| quota_indicator(provider, use_color, true))
        .unwrap_or_default()
}

fn limiting_percent(provider: &ProviderPromptData) -> Option<f64> {
    [
        provider.primary_pct,
        provider.secondary_pct,
        provider.limiting_pct,
    ]
    .into_iter()
    .flatten()
    .filter(|pct| pct.is_finite() && *pct >= 0.0)
    .reduce(f64::max)
}

fn quota_indicator(provider: &ProviderPromptData, use_color: bool, icon: bool) -> Option<String> {
    let (text, color_pct) = if provider.ordinary_usage_allowed == Some(false) {
        (if icon { "⛔blocked" } else { "blocked" }.to_owned(), 100.0)
    } else {
        let pct = limiting_percent(provider)?;
        let prefix = if !icon {
            ""
        } else if pct >= 90.0 {
            "⚠️"
        } else if pct >= 70.0 {
            "⚡"
        } else {
            "✓"
        };
        (format!("{prefix}{pct:.0}%"), pct)
    };
    Some(if use_color {
        colorize_by_percent(&text, color_pct)
    } else {
        text
    })
}

/// Format a single provider in compact format.
fn format_provider_compact(provider: &ProviderPromptData, use_color: bool) -> String {
    let mut parts = Vec::new();

    if let Some(indicator) = quota_indicator(provider, use_color, false) {
        parts.push(indicator);
    }

    // Add cost if available
    if let Some(cost) = provider.cost_today_usd {
        let cost_str = if cost >= 100.0 {
            format!("${cost:.0}")
        } else if cost >= 10.0 {
            format!("${cost:.1}")
        } else {
            format!("${cost:.2}")
        };
        parts.push(cost_str);
    }

    // Add credits if available and no cost
    if provider.cost_today_usd.is_none()
        && let Some(credits) = provider.credits_remaining
    {
        let precision = usize::from(credits < 100.0);
        let amount = format!("{credits:.precision$}");
        if provider.provider == Provider::Factory.cli_name() {
            parts.push(format!("${amount}"));
        } else {
            parts.push(format!("{amount}cr"));
        }
    }

    if parts.is_empty() {
        return String::new();
    }

    // Short provider name
    let short_name = short_provider_name(&provider.provider);
    format!("{}:{}", short_name, parts.join("|"))
}

/// Format a single provider in full format.
fn format_provider_full(provider: &ProviderPromptData, use_color: bool) -> String {
    let mut parts = Vec::new();

    if provider.ordinary_usage_allowed == Some(false) {
        parts.push(quota_indicator(provider, use_color, false).unwrap_or_default());
    }
    let windows = match (provider.primary_pct, provider.secondary_pct) {
        (Some(primary), Some(secondary)) => Some(format!("{primary:.0}%/{secondary:.0}%")),
        (Some(primary), None) => Some(format!("{primary:.0}%")),
        (None, Some(secondary)) => Some(format!("secondary:{secondary:.0}%")),
        (None, None) => None,
    };
    if let Some(windows) = windows {
        let color_pct = provider
            .primary_pct
            .into_iter()
            .chain(provider.secondary_pct)
            .reduce(f64::max)
            .unwrap_or_default();
        parts.push(if use_color {
            colorize_by_percent(&windows, color_pct)
        } else {
            windows
        });
    }
    if let Some(pct) = provider.limiting_pct
        && [provider.primary_pct, provider.secondary_pct]
            .into_iter()
            .flatten()
            .all(|value| value < pct)
    {
        let limit = format!("limit:{pct:.0}%");
        parts.push(if use_color {
            colorize_by_percent(&limit, pct)
        } else {
            limit
        });
    }

    // Add cost
    if let Some(cost) = provider.cost_today_usd {
        parts.push(format!("${cost:.2}"));
    }

    // Add credits
    if let Some(credits) = provider.credits_remaining {
        if provider.provider == Provider::Factory.cli_name() {
            parts.push(format!("cr:${credits:.2}"));
        } else {
            parts.push(format!("cr:{credits:.2}"));
        }
    }

    if parts.is_empty() {
        return String::new();
    }

    let short_name = short_provider_name(&provider.provider);
    format!("{}:{}", short_name, parts.join("|"))
}

/// Get short provider name for prompt display.
fn short_provider_name(name: &str) -> &str {
    match name {
        "claude" => "cl",
        "codex" => "cx",
        "gemini" => "gm",
        "cursor" => "cu",
        "copilot" => "cp",
        "kimik2" => "k2",
        _ => &name[..2.min(name.len())],
    }
}

/// Colorize text based on percentage (ANSI codes).
fn colorize_by_percent(text: &str, percent: f64) -> String {
    let color_code = if percent >= 90.0 {
        "\x1b[31m" // Red
    } else if percent >= 70.0 {
        "\x1b[33m" // Yellow
    } else {
        "\x1b[32m" // Green
    };
    format!("{color_code}{text}\x1b[0m")
}

/// Print shell installation snippet.
fn print_install_snippet(shell: ShellType) {
    match shell {
        ShellType::Bash => print_bash_snippet(),
        ShellType::Zsh => print_zsh_snippet(),
        ShellType::Fish => print_fish_snippet(),
    }
}

/// Bash installation snippet.
fn print_bash_snippet() {
    println!(
        r#"# Add to your ~/.bashrc or ~/.bash_profile
# caut shell prompt integration

_caut_prompt() {{
    local usage
    usage=$(caut prompt 2>/dev/null)
    if [ -n "$usage" ]; then
        echo "[$usage] "
    fi
}}

# Option 1: Simple PS1 modification
PS1='$(_caut_prompt)\u@\h:\w$ '

# Option 2: Use PROMPT_COMMAND for more control
# PROMPT_COMMAND='_caut_prompt_cmd'
# _caut_prompt_cmd() {{
#     local usage=$(caut prompt 2>/dev/null)
#     if [ -n "$usage" ]; then
#         PS1="[$usage] \u@\h:\w$ "
#     else
#         PS1="\u@\h:\w$ "
#     fi
# }}

# Tip: Run 'caut usage' periodically to refresh the cache
# Example: Add to crontab: */5 * * * * caut usage --json > /dev/null 2>&1
"#
    );
}

/// Zsh installation snippet.
fn print_zsh_snippet() {
    println!(
        r#"# Add to your ~/.zshrc
# caut shell prompt integration

_caut_prompt() {{
    local usage
    usage=$(caut prompt 2>/dev/null)
    if [[ -n "$usage" ]]; then
        echo "[$usage] "
    fi
}}

# Option 1: Add to PROMPT
PROMPT='$(_caut_prompt)%n@%m:%~%# '

# Option 2: Use precmd hook
# precmd() {{
#     local usage=$(caut prompt 2>/dev/null)
#     if [[ -n "$usage" ]]; then
#         PROMPT="[$usage] %n@%m:%~%# "
#     else
#         PROMPT="%n@%m:%~%# "
#     fi
# }}

# Option 3: Right-side prompt
# RPROMPT='$(_caut_prompt)'

# Tip: Run 'caut usage' periodically to refresh the cache
# Example: Add to crontab: */5 * * * * caut usage --json > /dev/null 2>&1
"#
    );
}

/// Fish installation snippet.
fn print_fish_snippet() {
    println!(
        r#"# Add to your ~/.config/fish/config.fish
# caut shell prompt integration

function fish_prompt
    set -l usage (caut prompt 2>/dev/null)
    if test -n "$usage"
        set_color yellow
        echo -n "[$usage] "
        set_color normal
    end

    # Your normal prompt follows
    set_color green
    echo -n (whoami)
    set_color normal
    echo -n "@"
    set_color blue
    echo -n (hostname -s)
    set_color normal
    echo -n ":"
    set_color cyan
    echo -n (prompt_pwd)
    set_color normal
    echo -n "> "
end

# Tip: Run 'caut usage' periodically to refresh the cache
# Example: Add to crontab: */5 * * * * caut usage --json > /dev/null 2>&1
"#
    );
}

/// Update the prompt cache from fetch results.
/// Called by the usage command after successful fetches.
///
/// # Errors
/// Returns an error if the cache file cannot be written to disk.
pub fn update_cache(providers: &[ProviderPromptData]) -> Result<()> {
    update_cache_at(&AppPaths::new().prompt_cache_file(), providers, Utc::now())
}

fn update_cache_at(
    path: &Path,
    providers: &[ProviderPromptData],
    now: DateTime<Utc>,
) -> Result<()> {
    if providers.is_empty() {
        return Ok(());
    }
    with_writer_lock(path, |target| merge_prompt_cache(target, providers, now))
}

fn merge_prompt_cache(
    path: &Path,
    providers: &[ProviderPromptData],
    now: DateTime<Utc>,
) -> Result<()> {
    let existing = match read_prompt_cache(path) {
        Ok(existing) => existing,
        Err(CautError::Json(error)) => {
            tracing::warn!("Replacing unreadable prompt cache: {error}");
            None
        }
        Err(error) => return Err(error),
    };
    let mut cache = existing.unwrap_or_else(|| PromptCache {
        cached_at: now,
        providers: Vec::new(),
    });
    preserve_legacy_observation_times(&mut cache);
    for incoming in providers {
        // Minimal and icon modes show the first matching provider. Keep its
        // place even when an identifiable account replaces a legacy row.
        let first_position = cache
            .providers
            .iter()
            .position(|entry| entry.provider == incoming.provider);
        if incoming.account_key.is_some() {
            // Drop unidentified legacy entries for a newly measured provider.
            cache
                .providers
                .retain(|entry| entry.provider != incoming.provider || entry.account_key.is_some());
        }
        let mut fresh = incoming.clone();
        fresh.observed_at.get_or_insert(now);
        if let Some(previous) = cache.providers.iter_mut().find(|entry| {
            entry.provider == fresh.provider && entry.account_key == fresh.account_key
        }) {
            if previous.observed_at <= fresh.observed_at || previous.observed_at > Some(now) {
                *previous = fresh;
            }
        } else {
            let position = cache
                .providers
                .iter()
                .rposition(|entry| entry.provider == fresh.provider)
                .map(|last| last + 1)
                .or(first_position)
                .unwrap_or(cache.providers.len());
            cache.providers.insert(position, fresh);
        }
    }
    cache.cached_at = now;
    write(path, &cache)
}

fn preserve_legacy_observation_times(cache: &mut PromptCache) {
    for entry in &mut cache.providers {
        entry.observed_at.get_or_insert(cache.cached_at);
    }
}

/// Remove old login observations before a daemon credential refresh is attempted.
pub(crate) fn invalidate_cache(providers: &[Provider]) -> Result<()> {
    invalidate_cache_at(&AppPaths::new().prompt_cache_file(), providers, Utc::now())
}

/// Retire every account's current prompt observation when its provider's
/// selected policy or request scope changes.
pub(crate) fn invalidate_provider_cache(providers: &[Provider]) -> Result<()> {
    invalidate_provider_cache_at(&AppPaths::new().prompt_cache_file(), providers, Utc::now())
}

fn invalidate_provider_cache_at(
    path: &Path,
    providers: &[Provider],
    now: DateTime<Utc>,
) -> Result<()> {
    if providers.is_empty() {
        return Ok(());
    }
    with_writer_lock(path, |target| {
        let Some(mut cache) = read_prompt_cache(target)? else {
            return Ok(());
        };
        let previous_count = cache.providers.len();
        preserve_legacy_observation_times(&mut cache);
        cache.providers.retain(|entry| {
            !providers
                .iter()
                .any(|provider| provider.cli_name() == entry.provider)
        });
        if cache.providers.len() == previous_count {
            return Ok(());
        }
        cache.cached_at = now;
        write(target, &cache)
    })
}

fn invalidate_cache_at(path: &Path, providers: &[Provider], now: DateTime<Utc>) -> Result<()> {
    if providers.is_empty() {
        return Ok(());
    }
    with_writer_lock(path, |target| {
        invalidate_local_logins(target, providers, now)
    })
}

fn invalidate_local_logins(path: &Path, providers: &[Provider], now: DateTime<Utc>) -> Result<()> {
    let Some(mut cache) = read_prompt_cache(path)? else {
        return Ok(());
    };
    let previous_count = cache.providers.len();
    preserve_legacy_observation_times(&mut cache);
    cache.providers.retain(|entry| {
        entry
            .account_key
            .as_deref()
            .is_some_and(|key| key != LOCAL_LOGIN)
            || !providers
                .iter()
                .any(|provider| provider.cli_name() == entry.provider)
    });
    if cache.providers.len() == previous_count {
        return Ok(());
    }
    cache.cached_at = now;
    write(path, &cache)
}

/// Update the prompt cache asynchronously (non-blocking).
/// Called by the usage command after successful fetches.
/// Returns immediately without waiting for write to complete.
pub fn update_cache_async(providers: Vec<ProviderPromptData>) {
    drop(spawn_cache_update(
        AppPaths::new().prompt_cache_file(),
        providers,
        Utc::now(),
    ));
}

fn spawn_cache_update(
    path: PathBuf,
    providers: Vec<ProviderPromptData>,
    now: DateTime<Utc>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Err(error) = update_cache_at(&path, &providers, now) {
            tracing::warn!("Failed to update prompt cache: {error}");
        }
    })
}

/// Check if the prompt cache exists and is fresh.
#[must_use]
pub fn cache_is_fresh(max_age_secs: u64) -> bool {
    let paths = AppPaths::new();
    cache_is_fresh_at(
        &paths.prompt_cache_file(),
        &paths.token_accounts_file(),
        Duration::from_secs(max_age_secs),
        Utc::now(),
    )
}

fn cache_is_fresh_at(path: &Path, accounts: &Path, max_age: Duration, now: DateTime<Utc>) -> bool {
    read_active_cache(path, accounts)
        .ok()
        .flatten()
        .is_some_and(|cache| {
            !cache.providers.is_empty()
                && cache.providers.iter().all(|entry| {
                    observation_age(entry, cache.cached_at, now).is_some_and(|age| age < max_age)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_data() -> ProviderPromptData {
        ProviderPromptData {
            provider: "claude".to_string(),
            observed_at: None,
            primary_pct: Some(45.5),
            secondary_pct: Some(32.0),
            account_key: None,
            limiting_pct: None,
            ordinary_usage_allowed: None,
            credits_remaining: None,
            cost_today_usd: Some(12.34),
        }
    }

    #[test]
    fn format_minimal_shows_percent() {
        let data = make_test_data();
        let output = format_minimal(&[&data], false);
        assert_eq!(output, "46%");
    }

    #[test]
    fn format_compact_shows_provider_and_usage() {
        let data = make_test_data();
        let output = format_compact(&[&data], false);
        assert!(output.contains("cl:"));
        assert!(output.contains("46%"));
        // Costs >= $10 are formatted with 1 decimal place
        assert!(output.contains("$12.3"));
    }

    #[test]
    fn format_full_shows_both_windows() {
        let data = make_test_data();
        let output = format_full(&[&data], false);
        assert!(output.contains("cl:"));
        assert!(output.contains("46%/32%"));
    }

    #[test]
    fn format_icon_shows_icon_based_on_usage() {
        let low_usage = ProviderPromptData {
            provider: "claude".to_string(),
            observed_at: None,
            primary_pct: Some(30.0),
            secondary_pct: None,
            account_key: None,
            limiting_pct: None,
            ordinary_usage_allowed: None,
            credits_remaining: None,
            cost_today_usd: None,
        };
        let output = format_icon(&[&low_usage], false);
        assert!(output.contains("✓"));

        let high_usage = ProviderPromptData {
            primary_pct: Some(95.0),
            ..low_usage
        };
        let output = format_icon(&[&high_usage], false);
        assert!(output.contains("⚠️"));
    }

    #[test]
    fn wallet_credits_are_distinct_from_dollar_spend() {
        let mut data = ProviderPromptData {
            provider: "kimik2".into(),
            account_key: None,
            limiting_pct: None,
            ordinary_usage_allowed: None,
            credits_remaining: Some(4523.0),
            primary_pct: None,
            secondary_pct: None,
            cost_today_usd: None,
            observed_at: None,
        };
        assert_eq!(format_provider_compact(&data, false), "k2:4523cr");
        assert_eq!(format_provider_full(&data, false), "k2:cr:4523.00");
        data.cost_today_usd = Some(7.25);
        assert_eq!(format_provider_full(&data, false), "k2:$7.25|cr:4523.00");
        data.provider = "factory".into();
        data.cost_today_usd = None;
        data.credits_remaining = Some(12.5);
        assert_eq!(format_provider_compact(&data, false), "fa:$12.5");
        assert_eq!(format_provider_full(&data, false), "fa:cr:$12.50");
    }

    #[test]
    fn formats_include_the_tightest_quota_and_an_explicit_provider_block() {
        let mut entry = make_test_data();
        entry.limiting_pct = Some(97.0);
        assert_eq!(format_minimal(&[&entry], false), "97%");
        assert_eq!(format_icon(&[&entry], false), "⚠️97%");
        assert_eq!(format_provider_compact(&entry, false), "cl:97%|$12.3");
        assert_eq!(
            format_provider_full(&entry, false),
            "cl:46%/32%|limit:97%|$12.34"
        );

        entry.ordinary_usage_allowed = Some(false);
        assert_eq!(format_minimal(&[&entry], false), "blocked");
        assert_eq!(format_icon(&[&entry], false), "⛔blocked");
        assert!(format_provider_compact(&entry, false).starts_with("cl:blocked"));
        assert!(format_provider_full(&entry, false).starts_with("cl:blocked"));

        let legacy: ProviderPromptData = serde_json::from_value(serde_json::json!({
            "provider": "claude", "primary_pct": 4, "secondary_pct": 92
        }))
        .unwrap();
        assert_eq!(format_minimal(&[&legacy], false), "92%");
    }

    #[test]
    fn short_provider_names() {
        assert_eq!(short_provider_name("claude"), "cl");
        assert_eq!(short_provider_name("codex"), "cx");
        assert_eq!(short_provider_name("gemini"), "gm");
        assert_eq!(short_provider_name("cursor"), "cu");
        assert_eq!(short_provider_name("copilot"), "cp");
        assert_eq!(short_provider_name("kimi"), "ki");
    }

    #[test]
    fn colorize_green_for_low_usage() {
        let output = colorize_by_percent("45%", 45.0);
        assert!(output.contains("\x1b[32m")); // Green
    }

    #[test]
    fn colorize_yellow_for_medium_usage() {
        let output = colorize_by_percent("75%", 75.0);
        assert!(output.contains("\x1b[33m")); // Yellow
    }

    #[test]
    fn colorize_red_for_high_usage() {
        let output = colorize_by_percent("95%", 95.0);
        assert!(output.contains("\x1b[31m")); // Red
    }

    // Staleness tests

    #[test]
    fn format_prompt_with_staleness_fresh_no_prefix() {
        let data = make_test_data();
        let output =
            format_prompt_with_staleness(&[&data], PromptFormat::Minimal, false, Staleness::Fresh);
        assert_eq!(output, "46%");
        assert!(!output.starts_with('~'));
        assert!(!output.starts_with('?'));
    }

    #[test]
    fn format_prompt_with_staleness_stale_prefix() {
        let data = make_test_data();
        let output =
            format_prompt_with_staleness(&[&data], PromptFormat::Minimal, false, Staleness::Stale);
        assert!(
            output.starts_with('~'),
            "Expected ~ prefix for stale data: {output}"
        );
        assert!(output.contains("46%"));
    }

    #[test]
    fn format_prompt_with_staleness_very_stale_prefix() {
        let data = make_test_data();
        let output = format_prompt_with_staleness(
            &[&data],
            PromptFormat::Minimal,
            false,
            Staleness::VeryStale,
        );
        assert!(
            output.starts_with('?'),
            "Expected ? prefix for very stale data: {output}"
        );
        assert!(output.contains("46%"));
    }

    #[test]
    fn format_prompt_with_empty_providers_no_prefix() {
        let providers: Vec<&ProviderPromptData> = vec![];
        let output = format_prompt_with_staleness(
            &providers,
            PromptFormat::Minimal,
            false,
            Staleness::Stale,
        );
        assert_eq!(output, ""); // Empty output should not have prefix
    }

    fn cache_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn cache_entry(
        provider: &str,
        primary_pct: Option<f64>,
        observed_at: Option<DateTime<Utc>>,
    ) -> ProviderPromptData {
        ProviderPromptData {
            provider: provider.to_string(),
            observed_at,
            primary_pct,
            secondary_pct: None,
            account_key: None,
            limiting_pct: None,
            ordinary_usage_allowed: None,
            credits_remaining: None,
            cost_today_usd: None,
        }
    }

    fn prompt_args(format: PromptFormat) -> PromptArgs {
        PromptArgs {
            provider: None,
            prompt_format: format,
            color: false,
            no_color: true,
            cache_max_age: 60,
            strict_freshness: false,
            install: None,
        }
    }

    #[test]
    fn active_selection_survives_other_accounts_daemon_refreshes_and_token_replacement() {
        use crate::storage::token_accounts::TokenAccount;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prompt.json");
        let tokens = dir.path().join("accounts.json");
        let now = cache_time();
        let first = TokenAccount::new("work", "work-secret");
        let second = TokenAccount::new("home", "home-secret");
        let row = |scope, pct| ProviderPromptData {
            account_key: Some(scope),
            ..cache_entry("codex", Some(pct), Some(now))
        };
        let work = row(account_key(&first.id, &first.token), 10.0);
        let home = row(account_key(&second.id, &second.token), 80.0);
        let local = row(LOCAL_LOGIN.to_owned(), 60.0);
        TokenAccountStore::update(&tokens, |store| {
            store.add(Provider::Codex, first)?;
            store.add(Provider::Codex, second)
        })
        .unwrap();
        let display = || {
            let cache = read_active_cache(&path, &tokens).unwrap().unwrap();
            render_prompt_cache(&cache, &prompt_args(PromptFormat::Compact), now, false)
        };
        update_cache_at(&path, &[home.clone(), work.clone(), local.clone()], now).unwrap();
        assert_eq!(display(), "cx:10%");
        TokenAccountStore::update(&tokens, |s| s.set_active(Provider::Codex, "home")).unwrap();
        assert_eq!(display(), "cx:80%");
        // Late work and daemon observations do not become the active home measurement.
        update_cache_at(&path, &[work, local], now).unwrap();
        invalidate_cache_at(&path, &[Provider::Codex], now).unwrap();
        assert_eq!(display(), "cx:80%");
        let mut older = home;
        older.primary_pct = Some(2.0);
        older.observed_at = Some(now - chrono::Duration::minutes(1));
        update_cache_at(&path, &[older], now).unwrap();
        assert_eq!(display(), "cx:80%");
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains("home-secret") && !content.contains("work-secret"));
        let before = std::fs::read_to_string(&tokens).unwrap();
        std::fs::write(&tokens, before.replace("home-secret", "replacement")).unwrap();
        assert_eq!(display(), "");
    }

    #[test]
    fn provider_policy_invalidation_clears_saved_and_environment_accounts_only_for_that_provider() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("prompt.json");
        let old = cache_time();
        let now = old + chrono::Duration::minutes(10);
        let saved = account_key("saved-id", "saved-token");
        let environment = account_key(crate::providers::claude::OAUTH_TOKEN_ENV, "env-token");
        let mut entries: Vec<_> = [
            None,
            Some(LOCAL_LOGIN.to_owned()),
            Some(saved),
            Some(environment),
        ]
        .into_iter()
        .map(|account_key| ProviderPromptData {
            account_key,
            ..cache_entry("claude", Some(40.0), Some(old))
        })
        .collect();
        let peer_key = account_key("peer-id", "peer-token");
        entries.push(ProviderPromptData {
            account_key: Some(peer_key.clone()),
            ..cache_entry("codex", Some(70.0), None)
        });
        write(
            &path,
            &PromptCache {
                cached_at: old,
                providers: entries,
            },
        )
        .unwrap();
        // Login changes still preserve separately selected saved/env accounts.
        invalidate_cache_at(&path, &[Provider::Claude], now).unwrap();
        assert_eq!(
            read_prompt_cache(&path).unwrap().unwrap().providers.len(),
            3
        );
        invalidate_provider_cache_at(&path, &[Provider::Claude], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers.len(), 1);
        let peer = &cache.providers[0];
        assert_eq!(peer.provider, "codex");
        assert_eq!(peer.account_key.as_deref(), Some(peer_key.as_str()));
        assert_eq!(peer.observed_at, Some(old));
        assert_eq!(peer.primary_pct, Some(70.0));
        let unchanged = std::fs::read(&path).unwrap();
        // A failed replacement fetch must not restore incompatible observations.
        update_cache_at(&path, &[], now + chrono::Duration::minutes(1)).unwrap();
        invalidate_provider_cache_at(&path, &[Provider::Claude], now).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), unchanged);
    }

    #[test]
    fn partial_disk_updates_preserve_other_providers_and_their_actual_ages() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let old = cache_time();
        let now = old + chrono::Duration::minutes(10);
        update_cache_at(&path, &[cache_entry("claude", Some(25.0), Some(old))], old).unwrap();
        update_cache_at(&path, &[cache_entry("codex", Some(75.0), Some(now))], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers.len(), 2);
        assert_eq!(cache.providers[0].provider, "claude");
        assert_eq!(cache.providers[0].observed_at, Some(old));
        assert_eq!(cache.providers[1].observed_at, Some(now));
        assert_eq!(cache.cached_at, now);
        assert!(!cache_is_fresh_at(
            &path,
            &path.with_extension("accounts"),
            Duration::from_secs(60),
            now
        ));

        let mut args = prompt_args(PromptFormat::Compact);
        assert_eq!(
            render_prompt_cache(&cache, &args, now, false),
            "~cl:25% cx:75%"
        );
        args.strict_freshness = true;
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "cx:75%");
        args.provider = Some("claude".to_string());
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "");

        let refreshed = cache_entry("claude", Some(30.0), Some(now));
        update_cache_at(&path, &[refreshed], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers[0].provider, "claude");
        assert_eq!(cache.providers[1].provider, "codex");
        assert!(cache_is_fresh_at(
            &path,
            &path.with_extension("accounts"),
            Duration::from_secs(60),
            now
        ));
    }

    #[test]
    fn legacy_disk_entries_keep_their_original_timestamp_after_merge_and_invalidation() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let old = cache_time();
        let now = old + chrono::Duration::minutes(31);
        let legacy = PromptCache {
            cached_at: old,
            providers: vec![cache_entry("claude", Some(25.0), None)],
        };
        write(&path, &legacy).unwrap();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("observed_at")
        );
        let legacy = read_prompt_cache(&path).unwrap().unwrap();
        let args = prompt_args(PromptFormat::Compact);
        assert_eq!(render_prompt_cache(&legacy, &args, now, false), "?cl:25%");

        update_cache_at(&path, &[cache_entry("codex", Some(75.0), Some(now))], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers[0].observed_at, Some(old));
        assert_eq!(
            render_prompt_cache(&cache, &args, now, false),
            "?cl:25% cx:75%"
        );

        invalidate_cache_at(&path, &[Provider::Codex], now).unwrap();
        let retained = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(retained.providers.len(), 1);
        assert_eq!(retained.providers[0].observed_at, Some(old));
        assert_eq!(render_prompt_cache(&retained, &args, now, false), "?cl:25%");
        assert!(!cache_is_fresh_at(
            &path,
            &path.with_extension("accounts"),
            Duration::from_secs(60),
            now
        ));
    }

    #[test]
    fn entry_ages_control_expiry_future_timestamps_and_strict_boundaries() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let now = cache_time();
        let entries = [
            cache_entry("claude", Some(10.0), Some(now - chrono::Duration::hours(1))),
            cache_entry(
                "codex",
                Some(90.0),
                Some(now + chrono::Duration::seconds(1)),
            ),
            cache_entry(
                "gemini",
                Some(60.0),
                Some(now - chrono::Duration::minutes(31)),
            ),
            cache_entry(
                "cursor",
                Some(20.0),
                Some(now - chrono::Duration::seconds(59)),
            ),
        ];
        update_cache_at(&path, &entries, now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        let mut args = prompt_args(PromptFormat::Compact);
        assert_eq!(
            render_prompt_cache(&cache, &args, now, false),
            "?gm:60% cu:20%"
        );
        args.strict_freshness = true;
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "cu:20%");
        args.provider = Some("cursor".to_string());
        assert_eq!(
            render_prompt_cache(&cache, &args, now + chrono::Duration::seconds(1), false),
            ""
        );
        args.cache_max_age = 0;
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "");
    }

    #[test]
    fn invalidated_login_stays_absent_when_the_replacement_fetch_fails() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let old = cache_time();
        let now = old + chrono::Duration::minutes(10);
        update_cache_at(
            &path,
            &[
                cache_entry("claude", Some(10.0), Some(old)),
                cache_entry("codex", Some(70.0), Some(old)),
            ],
            old,
        )
        .unwrap();
        invalidate_cache_at(&path, &[Provider::Claude], now).unwrap();
        let after_invalidation = std::fs::read(&path).unwrap();
        // A failed live fetch has no fresh observations to insert.
        update_cache_at(&path, &[], now + chrono::Duration::minutes(5)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), after_invalidation);
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers.len(), 1);
        assert_eq!(cache.providers[0].provider, "codex");
        assert_eq!(cache.providers[0].observed_at, Some(old));
        let args = prompt_args(PromptFormat::Compact);
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "~cx:70%");

        invalidate_cache_at(&path, &[Provider::Codex], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert!(cache.providers.is_empty());
        assert_eq!(render_prompt_cache(&cache, &args, now, false), "");
        assert!(!cache_is_fresh_at(
            &path,
            &path.with_extension("accounts"),
            Duration::from_secs(60),
            now
        ));
    }

    #[test]
    fn background_partial_updates_use_the_same_observation_age_semantics() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let old = cache_time();
        let now = old + chrono::Duration::minutes(10);
        update_cache_at(&path, &[cache_entry("claude", Some(25.0), Some(old))], old).unwrap();
        spawn_cache_update(
            path.clone(),
            vec![cache_entry("codex", Some(75.0), Some(now))],
            now,
        )
        .join()
        .unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers[0].observed_at, Some(old));
        let args = prompt_args(PromptFormat::Compact);
        assert_eq!(
            render_prompt_cache(&cache, &args, now, false),
            "~cl:25% cx:75%"
        );
    }

    #[test]
    fn concurrent_partial_disk_writers_do_not_lose_other_provider_updates() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let now = cache_time();
        let threads: Vec<_> = ["claude", "codex", "gemini", "cursor"]
            .into_iter()
            .map(|provider| {
                let path = path.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    update_cache_at(&path, &[cache_entry(provider, Some(50.0), Some(now))], now)
                        .unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        let mut providers: Vec<_> = cache
            .providers
            .iter()
            .map(|entry| entry.provider.as_str())
            .collect();
        providers.sort_unstable();
        assert_eq!(providers, ["claude", "codex", "cursor", "gemini"]);
        assert!(
            cache
                .providers
                .iter()
                .all(|entry| entry.observed_at == Some(now))
        );
    }

    #[test]
    fn minimal_and_icon_formats_never_invent_zero_usage_for_missing_quota() {
        let missing = cache_entry("claude", None, Some(cache_time()));
        assert_eq!(format_minimal(&[&missing], false), "");
        assert_eq!(format_icon(&[&missing], false), "");
        let available = cache_entry("codex", Some(25.0), Some(cache_time()));
        assert_eq!(format_minimal(&[&missing, &available], false), "25%");
        assert_eq!(format_icon(&[&missing, &available], false), "✓25%");

        let cache = PromptCache {
            cached_at: cache_time(),
            providers: vec![missing, available],
        };
        for format in [PromptFormat::Minimal, PromptFormat::Icon] {
            let mut args = prompt_args(format);
            assert_ne!(render_prompt_cache(&cache, &args, cache_time(), false), "");
            args.provider = Some("claude".to_string());
            assert_eq!(render_prompt_cache(&cache, &args, cache_time(), false), "");
        }
    }

    #[test]
    fn empty_updates_do_not_create_cache_and_new_data_can_replace_corrupt_cache() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("prompt.json");
        let now = cache_time();
        update_cache_at(&path, &[], now).unwrap();
        invalidate_cache_at(&path, &[Provider::Claude], now).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, "{broken").unwrap();
        assert!(read_prompt_cache(&path).is_err());
        update_cache_at(&path, &[cache_entry("claude", Some(20.0), None)], now).unwrap();
        let cache = read_prompt_cache(&path).unwrap().unwrap();
        assert_eq!(cache.providers[0].observed_at, Some(now));
        assert!(cache_is_fresh_at(
            &path,
            &path.with_extension("accounts"),
            Duration::from_secs(60),
            now
        ));
    }
}
