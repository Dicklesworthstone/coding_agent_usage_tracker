//! Provider fetch pipeline and strategies.
//!
//! Implements the ordered strategy fallback system from `CodexBar`.
//! See `EXISTING_CODEXBAR_STRUCTURE.md` section 6.

use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};

use super::models::{CreditsSnapshot, UsageSnapshot};
use super::provider::Provider;
use crate::error::{CautError, Result};

// =============================================================================
// Source Mode
// =============================================================================

/// Data source mode for fetching provider data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourceMode {
    /// Automatically select best available source.
    #[default]
    Auto,
    /// Web scraping / cookies.
    Web,
    /// CLI tool / RPC.
    Cli,
    /// OAuth API.
    OAuth,
    /// Direct API with a token / API key.
    Api,
    /// Local files or a local probe (no network credentials).
    Local,
}

impl SourceMode {
    /// Every accepted `--source` value, for error messages.
    pub const ARG_VALUES: &'static str = "auto, web, cli, oauth, api, local";

    /// Parse from CLI argument.
    #[must_use]
    pub fn from_arg(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "web" => Some(Self::Web),
            "cli" => Some(Self::Cli),
            "oauth" => Some(Self::OAuth),
            "api" => Some(Self::Api),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
}

// =============================================================================
// Fetch Context
// =============================================================================

/// Per-fetch inputs that are not baked into a provider's strategy table.
///
/// The usage command builds one of these per provider (or per token account
/// with `--all-accounts`) so a strategy can prefer an explicitly selected
/// credential over whatever it would discover on its own.
#[derive(Clone, Default)]
pub struct FetchContext {
    /// Credential from a selected token account: an API key, a cookie header,
    /// or an OAuth access token, depending on the provider.
    pub account_token: Option<String>,
    /// Explicit registered Codex home, bound to its enrolled identity.
    pub codex_profile: Option<crate::providers::codex::CodexProfile>,
    /// Explicit Gemini CLI home, bound to its enrolled file login and project.
    pub gemini_profile: Option<crate::providers::gemini::GeminiProfile>,
    /// Explicit Claude configuration directory, bound to its native file login.
    pub claude_profile: Option<crate::providers::claude::ClaudeProfile>,
    /// Label of the selected token account, echoed into the payload.
    pub account_label: Option<String>,
    /// Stable token-store identifier, used to attribute history even when
    /// a provider omits identity or the user renames the account's label.
    pub account_id: Option<String>,
    /// API base URL override from the config file (`providers.<name>.api_base`).
    pub api_base: Option<String>,
    /// Configured strategy allowlist. Entries may be full strategy IDs or
    /// provider-local names; the provider's fallback order is preserved.
    pub strategies: Option<Vec<String>>,
    /// Overall fetch deadline, supplied by the pipeline. Providers can stop
    /// optional enrichment before it would discard an already usable response.
    pub deadline: Option<tokio::time::Instant>,
    /// A verification request after native credential renewal must measure
    /// the replacement without starting another explicit renewal attempt.
    pub auth_recovery_disabled: bool,
}

impl std::fmt::Debug for FetchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchContext")
            .field("account_label", &self.account_label)
            .field("account_id", &self.account_id)
            .field("strategies", &self.strategies)
            .field("deadline", &self.deadline)
            .field("auth_recovery_disabled", &self.auth_recovery_disabled)
            .finish_non_exhaustive()
    }
}

impl FetchContext {
    /// Context carrying a token-account credential.
    #[must_use]
    pub fn with_account(label: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            account_token: Some(token.into()),
            codex_profile: None,
            gemini_profile: None,
            claude_profile: None,
            account_label: Some(label.into()),
            account_id: None,
            api_base: None,
            strategies: None,
            deadline: None,
            auth_recovery_disabled: false,
        }
    }

    /// Attach the stable identifier of a selected token account.
    #[must_use]
    pub fn with_account_id(mut self, id: impl Into<String>) -> Self {
        self.account_id = Some(id.into());
        self
    }

    /// The token-account credential, trimmed, if one was selected and is non-empty.
    #[must_use]
    pub fn account_token(&self) -> Option<&str> {
        self.account_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// Whether configuration permits a strategy, including work performed
    /// inside another strategy (such as native CLI credential renewal).
    pub(crate) fn permits_strategy(&self, provider: Provider, id: &str) -> bool {
        self.strategies.as_ref().is_none_or(|configured| {
            configured
                .iter()
                .any(|name| strategy_name_matches(provider, id, name))
        })
    }

    /// Reject an empty selected credential before discovering another login.
    ///
    /// A missing selection permits local credentials; a selected empty token
    /// must remain an error, including for imported or manually edited stores.
    ///
    /// # Errors
    /// Returns an authentication error when a selected token is missing or empty.
    pub(crate) fn validate_account_token(&self, provider: Provider) -> Result<()> {
        if let Some(profile) = &self.codex_profile
            && (provider != Provider::Codex
                || self.gemini_profile.is_some()
                || self.claude_profile.is_some()
                || self.account_token().is_none()
                || profile.credential().as_deref() != self.account_token())
        {
            return Err(CautError::AuthInvalid {
                provider: provider.cli_name().to_string(),
                reason: "the linked Codex profile is unavailable or its login identity changed; check its auth.json or link the new account".to_string(),
            });
        }
        if let Some(profile) = &self.gemini_profile
            && (provider != Provider::Gemini
                || self.codex_profile.is_some()
                || self.claude_profile.is_some()
                || self.account_token().is_none()
                || profile.credential().as_deref() != self.account_token())
        {
            return Err(CautError::AuthInvalid {
                provider: provider.cli_name().to_string(),
                reason: "the linked Gemini profile is unavailable or its login identity changed; check .gemini/oauth_creds.json or link the new account".to_string(),
            });
        }
        if let Some(profile) = &self.claude_profile
            && (provider != Provider::Claude
                || self.codex_profile.is_some()
                || self.gemini_profile.is_some()
                || self.account_token().is_none()
                || profile.credential().as_deref() != self.account_token())
        {
            return Err(CautError::AuthInvalid {
                provider: provider.cli_name().to_string(),
                reason: "the linked Claude profile is unavailable or its login identity changed; check .credentials.json and .claude.json or link the new account".into(),
            });
        }
        let selected = self.account_token.is_some()
            || self.account_label.is_some()
            || self.account_id.is_some();
        if selected && self.account_token().is_none() {
            return Err(CautError::AuthInvalid {
                provider: provider.cli_name().to_string(),
                reason: "selected token account has an empty credential; replace its token"
                    .to_string(),
            });
        }
        Ok(())
    }

    pub(crate) const fn has_linked_profile(&self) -> bool {
        self.codex_profile.is_some()
            || self.gemini_profile.is_some()
            || self.claude_profile.is_some()
    }
}

// =============================================================================
// Fetch Kind
// =============================================================================

/// Kind of fetch strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchKind {
    /// CLI tool (e.g., `codex`, `claude`).
    Cli,
    /// Web scraping with cookies.
    Web,
    /// OAuth API.
    OAuth,
    /// API with token.
    ApiToken,
    /// Local file probe.
    LocalProbe,
    /// Captured local observations, available only with an explicit local source.
    LocalCapture,
    /// Web dashboard scraping.
    WebDashboard,
}

impl FetchKind {
    /// Source label for output.
    #[must_use]
    pub const fn source_label(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Web => "web",
            Self::OAuth => "oauth",
            Self::ApiToken => "api",
            Self::LocalProbe | Self::LocalCapture => "local",
            Self::WebDashboard => "web-dashboard",
        }
    }

    const fn supports_mode(self, mode: SourceMode) -> bool {
        match mode {
            SourceMode::Auto => !matches!(self, Self::LocalCapture),
            SourceMode::Web => matches!(self, Self::Web | Self::WebDashboard),
            SourceMode::Cli => matches!(self, Self::Cli),
            SourceMode::OAuth => matches!(self, Self::OAuth),
            SourceMode::Api => matches!(self, Self::ApiToken),
            SourceMode::Local => matches!(self, Self::LocalProbe | Self::LocalCapture),
        }
    }
}

fn strategy_name_matches(provider: Provider, id: &str, configured: &str) -> bool {
    let configured = configured.trim();
    configured == id
        || id
            .strip_prefix(provider.cli_name())
            .and_then(|suffix| suffix.strip_prefix('-'))
            == Some(configured)
}

// =============================================================================
// Fetch Strategy
// =============================================================================

/// A fetch strategy for a provider.
pub struct FetchStrategy {
    /// Unique ID for this strategy.
    pub id: &'static str,
    /// Kind of fetch.
    pub kind: FetchKind,
    /// Check if this strategy is available for the given context.
    pub is_available: fn(&FetchContext) -> bool,
    /// Whether to fallback on error.
    pub should_fallback: fn(&crate::error::CautError) -> bool,
}

impl std::fmt::Debug for FetchStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchStrategy")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

// =============================================================================
// Fetch Attempt
// =============================================================================

/// Record of a single fetch attempt.
#[derive(Debug, Clone)]
pub struct FetchAttempt {
    pub strategy_id: String,
    pub kind: FetchKind,
    pub started_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub success: bool,
    pub error: Option<String>,
}

// =============================================================================
// Provider Fetch Result
// =============================================================================

/// What one strategy run produced: the usage snapshot plus any data that
/// does not belong on it, such as a Codex credit balance.
#[derive(Debug, Clone)]
pub struct ProviderFetch {
    pub usage: UsageSnapshot,
    pub credits: Option<CreditsSnapshot>,
    /// Non-secret reporting identity read from the same capture as the usage.
    /// Kept internal to the pipeline; never accepted from or emitted into JSON.
    pub captured_scope: Option<String>,
}

impl From<UsageSnapshot> for ProviderFetch {
    fn from(usage: UsageSnapshot) -> Self {
        Self {
            usage,
            credits: None,
            captured_scope: None,
        }
    }
}

// =============================================================================
// Fetch Outcome
// =============================================================================

/// Result of a fetch pipeline execution.
#[derive(Debug)]
pub struct FetchOutcome {
    pub provider: Provider,
    pub result: Result<UsageSnapshot>,
    /// Credit balance reported alongside the usage (Codex), if any.
    pub credits: Option<CreditsSnapshot>,
    /// Reporting identity bound to the returned measurement, when supplied.
    pub captured_scope: Option<String>,
    pub attempts: Vec<FetchAttempt>,
    pub source_label: String,
}

impl FetchOutcome {
    /// Create a successful outcome.
    #[must_use]
    pub fn success(
        provider: Provider,
        snapshot: UsageSnapshot,
        source: &str,
        attempts: Vec<FetchAttempt>,
    ) -> Self {
        Self {
            provider,
            result: Ok(snapshot),
            credits: None,
            captured_scope: None,
            attempts,
            source_label: source.to_string(),
        }
    }

    /// Attach a credit balance to a successful outcome.
    #[must_use]
    pub fn with_credits(mut self, credits: Option<CreditsSnapshot>) -> Self {
        self.credits = credits;
        self
    }

    /// Attach the identity read from the same capture as the usage snapshot.
    #[must_use]
    pub fn with_captured_scope(mut self, captured_scope: Option<String>) -> Self {
        self.captured_scope = captured_scope;
        self
    }

    /// Create a failed outcome.
    #[must_use]
    pub const fn failure(
        provider: Provider,
        error: crate::error::CautError,
        attempts: Vec<FetchAttempt>,
    ) -> Self {
        Self {
            provider,
            result: Err(error),
            credits: None,
            captured_scope: None,
            attempts,
            source_label: String::new(),
        }
    }

    /// Whether the fetch succeeded.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.result.is_ok()
    }
}

// =============================================================================
// Fetch Plan
// =============================================================================

/// Ordered list of strategies to try for a provider.
#[derive(Debug)]
pub struct FetchPlan {
    pub provider: Provider,
    pub strategies: Vec<FetchStrategy>,
}

impl FetchPlan {
    /// Create a new fetch plan.
    #[must_use]
    pub const fn new(provider: Provider, strategies: Vec<FetchStrategy>) -> Self {
        Self {
            provider,
            strategies,
        }
    }

    /// Filter strategies by source mode.
    #[must_use]
    pub fn for_mode(&self, mode: SourceMode) -> Vec<&FetchStrategy> {
        self.strategies
            .iter()
            .filter(|strategy| strategy.kind.supports_mode(mode))
            .collect()
    }

    /// Apply a configured allowlist without probing credentials or changing
    /// the provider's fallback order. Full IDs and provider-local names name
    /// the same strategy; duplicates do not cause repeated requests.
    ///
    /// # Errors
    /// Returns a configuration error for an empty list or an unknown strategy.
    pub fn configured_strategies(
        &self,
        configured: Option<&[String]>,
    ) -> Result<Vec<&FetchStrategy>> {
        let Some(configured) = configured else {
            return Ok(self.strategies.iter().collect());
        };
        let provider = self.provider.cli_name();
        if configured.is_empty() {
            return Err(CautError::Config(format!(
                "[providers.{provider}].strategies must contain at least one strategy; use enabled = false to disable the provider"
            )));
        }
        for name in configured {
            if !self
                .strategies
                .iter()
                .any(|strategy| strategy_name_matches(self.provider, strategy.id, name))
            {
                let valid = self
                    .strategies
                    .iter()
                    .map(|strategy| strategy.id)
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(CautError::Config(format!(
                    "Unknown strategy {name:?} in [providers.{provider}].strategies. Valid strategies: {valid} (provider prefix optional)"
                )));
            }
        }
        Ok(self
            .strategies
            .iter()
            .filter(|strategy| {
                configured
                    .iter()
                    .any(|name| strategy_name_matches(self.provider, strategy.id, name))
            })
            .collect())
    }

    /// Select strategies using both the configured allowlist and the source
    /// flag. An explicit source never re-enables a disabled strategy, and a
    /// local capture still requires an explicit local source.
    ///
    /// # Errors
    /// Returns a configuration error for an invalid allowlist or when it
    /// excludes every strategy for the requested source.
    pub fn for_context(&self, mode: SourceMode, ctx: &FetchContext) -> Result<Vec<&FetchStrategy>> {
        let configured = self.configured_strategies(ctx.strategies.as_deref())?;
        let selected: Vec<_> = configured
            .iter()
            .copied()
            .filter(|strategy| strategy.kind.supports_mode(mode))
            .collect();
        if selected.is_empty() && ctx.strategies.is_some() {
            let provider = self.provider.cli_name();
            let source = format!("{mode:?}").to_lowercase();
            let allowed = configured
                .iter()
                .map(|strategy| strategy.id)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CautError::Config(format!(
                "[providers.{provider}].strategies does not allow source {source:?}; permitted strategies: {allowed}. Choose a matching --source or update the allowlist"
            )));
        }
        Ok(selected)
    }
}

/// Type alias for async fetch function.
pub type FetchFn =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<UsageSnapshot>> + Send>> + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_context_omits_selected_credentials() {
        let ctx = FetchContext::with_account("work", "sensitive-credential");
        let debug = format!("{ctx:?}");
        assert!(debug.contains("work"));
        assert!(!debug.contains("sensitive-credential"));
    }

    #[test]
    fn configured_strategy_names_preserve_fallback_order_and_deduplicate_aliases() {
        let plan = crate::providers::codex::fetch_plan();
        let names = ["web", "codex-cli-rpc", "oauth", "codex-oauth"].map(String::from);
        let configured = plan.configured_strategies(Some(&names)).unwrap();
        assert_eq!(
            configured
                .iter()
                .map(|strategy| strategy.id)
                .collect::<Vec<_>>(),
            ["codex-oauth", "codex-cli-rpc", "codex-web"]
        );
        for &provider in Provider::ALL {
            let plan = crate::providers::fetch_plan(provider);
            for strategy in &plan.strategies {
                let names = [strategy.id.to_string()];
                let configured = plan.configured_strategies(Some(&names)).unwrap();
                assert_eq!(configured.len(), 1);
                assert_eq!(configured[0].id, strategy.id);
            }
        }
    }

    #[test]
    fn invalid_strategy_configuration_fails_before_any_availability_probe() {
        let plan = FetchPlan::new(
            Provider::Codex,
            vec![FetchStrategy {
                id: "codex-oauth",
                kind: FetchKind::OAuth,
                is_available: |_| panic!("configuration validation must not probe credentials"),
                should_fallback: |_| true,
            }],
        );
        for names in [
            vec![],
            vec![""],
            vec!["   "],
            vec!["claude-oauth"],
            vec!["cli-rpc"],
        ] {
            let configured = names.into_iter().map(String::from).collect::<Vec<_>>();
            let error = plan.configured_strategies(Some(&configured)).unwrap_err();
            assert!(matches!(error, CautError::Config(_)));
            assert!(error.to_string().contains("[providers.codex].strategies"));
        }
    }

    #[test]
    fn source_selection_intersects_strategy_policy_and_keeps_captures_explicit() {
        let plan = crate::providers::claude::fetch_plan();
        let ctx = FetchContext {
            strategies: Some(vec!["oauth".into()]),
            ..FetchContext::default()
        };
        let selected = plan.for_context(SourceMode::Auto, &ctx).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "claude-oauth");
        assert!(plan.for_context(SourceMode::Web, &ctx).is_err());
        assert!(plan.for_context(SourceMode::Cli, &ctx).is_err());

        let ctx = FetchContext {
            strategies: Some(vec!["statusline".into()]),
            ..FetchContext::default()
        };
        assert!(plan.for_context(SourceMode::Auto, &ctx).is_err());
        assert_eq!(
            plan.for_context(SourceMode::Local, &ctx).unwrap()[0].id,
            "claude-statusline"
        );
        assert!(
            plan.for_mode(SourceMode::Auto)
                .iter()
                .all(|strategy| strategy.kind != FetchKind::LocalCapture)
        );
    }
}
