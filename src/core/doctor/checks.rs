//! Provider health checks for the doctor command.
//!
//! Implements diagnostic checks for CLI installation, authentication,
//! and API reachability for each provider.

use super::{CheckStatus, DiagnosticCheck, ProviderHealth};
use crate::core::cli_runner::run_command;
use crate::core::credential_health::{AuthHealthAggregator, OverallHealth};
use crate::core::provider::Provider;
use crate::providers::{self, FetchContext, FetchKind, FetchStrategy, claude};
use crate::storage::token_accounts::TokenAccountStore;
use crate::storage::{AppPaths, Config};
use std::time::{Duration, Instant};

/// Default timeout for CLI version checks.
const CLI_VERSION_TIMEOUT: Duration = Duration::from_secs(3);

/// Check binaries used by the provider's actual fetch strategies.
pub async fn check_cli_installed(provider: Provider) -> (DiagnosticCheck, Option<String>) {
    let context = provider_context(provider);
    check_configured_cli(provider, &context).await
}

async fn check_configured_cli(
    provider: Provider,
    context: &crate::error::Result<FetchContext>,
) -> (DiagnosticCheck, Option<String>) {
    let start = Instant::now();
    let name = if provider == Provider::Kiro {
        "kiro-cli"
    } else {
        provider.cli_name()
    };
    let plan = providers::fetch_plan(provider);
    let strategies = context
        .as_ref()
        .ok()
        .and_then(|ctx| plan.configured_strategies(ctx.strategies.as_deref()).ok());
    let Some(strategies) = strategies else {
        return (
            DiagnosticCheck::new(
                format!("{name} CLI installed"),
                CheckStatus::Skipped {
                    reason: "Cannot resolve the configured quota strategies; check the configuration and account store".into(),
                },
            )
            .with_duration(start.elapsed()),
            None,
        );
    };
    let has_cli = strategies.iter().any(|s| s.kind == FetchKind::Cli);
    let requires_cli = has_cli && strategies.iter().all(|s| s.kind == FetchKind::Cli);
    let mut version = None;
    let status = if has_cli {
        let path = if provider == Provider::Kiro {
            providers::kiro::resolve_cli_binary()
        } else {
            which::which(name).ok()
        };
        if let Some(path) = path {
            if let Some(program) = path.to_str() {
                version = get_cli_version(program).await;
            }
            CheckStatus::Pass {
                details: Some(format!("Found {}", path.display())),
            }
        } else if requires_cli {
            CheckStatus::Fail {
                reason: format!("{name} not found"),
                suggestion: Some(format!("Install {name} and make it available on PATH")),
            }
        } else {
            CheckStatus::Skipped {
                reason: format!("Optional {name} CLI not found; checking other quota sources"),
            }
        }
    } else {
        CheckStatus::Skipped {
            reason: "This quota source does not use a provider CLI".into(),
        }
    };
    (
        DiagnosticCheck::new(format!("{name} CLI installed"), status)
            .with_duration(start.elapsed()),
        version,
    )
}

/// Read only the standard version flag. Arbitrary command output is never
/// included as a version or interpreted as evidence of authentication.
async fn get_cli_version(program: &str) -> Option<String> {
    let output = run_command(program, &["--version"], CLI_VERSION_TIMEOUT)
        .await
        .ok()?;
    output
        .success()
        .then(|| extract_version(&output.stdout).or_else(|| extract_version(&output.stderr)))
        .flatten()
}

/// Extract version string from CLI output.
fn extract_version(output: &str) -> Option<String> {
    // Look for common version patterns
    // Pattern: "version X.Y.Z" or "vX.Y.Z" or just "X.Y.Z" (including prerelease like X.Y.Z-beta)
    for line in output.lines() {
        let line = line.trim();
        // Skip empty lines
        if line.is_empty() {
            continue;
        }

        // Look for version number patterns
        for word in line.split_whitespace() {
            let word = word.trim_start_matches('v');
            // Check if it looks like a version number
            if word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                // Must contain at least one dot and start with digits
                // Allow alphanumeric for prerelease identifiers (e.g., 0.6.1-beta, 1.0.0-rc.1)
                if word.contains('.') && is_version_string(word) {
                    return Some(word.to_string());
                }
            }
        }
    }

    None
}

/// Check if a string looks like a version number.
fn is_version_string(s: &str) -> bool {
    // Must start with a digit and contain reasonable version characters
    // Allow: digits, dots, dashes, and lowercase letters (for prerelease identifiers)
    let release = s.split(['-', '+']).next().unwrap_or_default();
    s.len() <= 64
        && release.contains('.')
        && release
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+')
}

/// Check local prerequisites for the same account and quota sources used by usage.
pub async fn check_authenticated(provider: Provider) -> DiagnosticCheck {
    let start = Instant::now();
    let context = provider_context(provider);
    let status = configured_source_status(provider, &context).await;
    DiagnosticCheck::new(format!("{} quota source", provider.display_name()), status)
        .with_duration(start.elapsed())
}

async fn configured_source_status(
    provider: Provider,
    context: &crate::error::Result<FetchContext>,
) -> CheckStatus {
    match context {
        Ok(ctx) => source_status(provider, ctx).await,
        Err(_) => CheckStatus::Fail {
            reason: "Cannot read the selected configuration or token-account store".into(),
            suggestion: Some("Check CAUT_CONFIG and caut token-accounts list".into()),
        },
    }
}

fn provider_context(provider: Provider) -> crate::error::Result<FetchContext> {
    let config = Config::load_for_invocation()?;
    let mut ctx = FetchContext::default();
    if provider.supports_token_accounts() {
        let store = TokenAccountStore::load(&AppPaths::new().token_accounts_file())?;
        if let Some(account) = store.get_active(provider) {
            ctx = FetchContext::with_account(&account.label, &account.token)
                .with_account_id(&account.id);
        }
    }
    if let Some(settings) = config.providers.settings.get(provider.cli_name()) {
        ctx.api_base.clone_from(&settings.api_base);
        ctx.strategies.clone_from(&settings.strategies);
    }
    Ok(ctx)
}

fn pass(details: impl Into<String>) -> CheckStatus {
    CheckStatus::Pass {
        details: Some(details.into()),
    }
}

fn setup_hint(provider: Provider) -> String {
    match provider {
        Provider::Antigravity => "Configure the Antigravity statusLine command to run caut antigravity-statusline, then open /usage",
        Provider::JetBrainsAI => "Open the IDE's AI Assistant quota view or set JETBRAINS_IDE_BASE_PATH",
        Provider::Zai => "Set ZAI_API_KEY or GLM_API_KEY, or activate a z.ai token account",
        Provider::Kimi => "Set KIMI_CODE_API_KEY or activate a Kimi Code token account",
        Provider::KimiK2 => "Set KIMREL_API_KEY or KIMI_K2_API_KEY, or activate a Kimrel token account",
        Provider::MiniMax => "Set MINIMAX_CODING_API_KEY or activate a MiniMax subscription token account",
        Provider::OpenCode => "Set OPENCODE_GO_API_KEY or activate an OpenCode Go token account",
        Provider::Factory => "Set FACTORY_API_KEY or activate a Factory token account",
        Provider::Copilot => "Set COPILOT_GITHUB_TOKEN or activate a Copilot token account; gh auth login can supply the official GitHub endpoint",
        Provider::Kiro => "Sign into kiro-cli or configure its state database",
        Provider::VertexAI => "Configure the Google Cloud project and application-default credentials or a Vertex access token",
        _ => provider.auth_suggestion(),
    }.into()
}

fn missing(provider: Provider) -> CheckStatus {
    CheckStatus::Fail {
        reason: "No usable local quota source or credential found".into(),
        suggestion: Some(setup_hint(provider)),
    }
}

async fn source_status(provider: Provider, ctx: &FetchContext) -> CheckStatus {
    let plan = providers::fetch_plan(provider);
    let strategies = match ctx
        .validate_account_token(provider)
        .and_then(|()| plan.configured_strategies(ctx.strategies.as_deref()))
    {
        Ok(strategies) => strategies,
        Err(error) => {
            return CheckStatus::Fail {
                reason: error.to_string(),
                suggestion: Some(
                    "Check the provider's strategies and selected token account".into(),
                ),
            };
        }
    };
    if let Some(local) = strategies.iter().find(|s| s.kind == FetchKind::LocalProbe) {
        // Both local providers read their own capture/IDE file. The regular
        // fetcher checks format, observation age and quota reset times.
        return match providers::execute(provider, local.id, ctx).await {
            Ok(report) if report.usage.primary.is_some() || !report.usage.scoped.is_empty() => {
                pass(format!("Read a local quota observation from {}", local.id))
            }
            Ok(_) => CheckStatus::Fail {
                reason: "The local source has no measured quota windows".into(),
                suggestion: Some(setup_hint(provider)),
            },
            Err(error) => CheckStatus::Fail {
                reason: error.to_string(),
                suggestion: Some(setup_hint(provider)),
            },
        };
    }
    let api_inputs = match provider {
        Provider::Kimi => Some(providers::kimi::credential_fingerprint(ctx).is_some()),
        Provider::MiniMax => Some(providers::minimax::credential_fingerprint(ctx).is_some()),
        Provider::Factory => Some(providers::factory::credential_fingerprint(ctx).is_some()),
        Provider::Zai => Some(providers::zai::request_inputs(ctx).is_ok()),
        Provider::KimiK2 => Some(providers::kimik2::request_inputs(ctx).is_ok()),
        Provider::OpenCode => Some(providers::opencode::request_inputs(ctx).is_ok()),
        _ => None,
    };
    if let Some(configured) = api_inputs {
        return if configured {
            pass(format!(
                "{}: API credential and endpoint configured; provider access unverified",
                strategies[0].id
            ))
        } else {
            missing(provider)
        };
    }
    match provider {
        Provider::Cursor => {
            return if providers::cursor::credential_fingerprint(ctx).is_some() {
                pass("Cursor session cookie configured; sign-in unverified")
            } else {
                missing(provider)
            };
        }
        Provider::VertexAI => {
            return if providers::vertexai::credential_fingerprint(ctx).is_some() {
                pass("Project, endpoint and local OAuth inputs configured; IAM access unverified")
            } else {
                missing(provider)
            };
        }
        Provider::Gemini => {
            return match providers::gemini::auth_summary_for(ctx) {
                Ok(summary) => pass(summary),
                Err(error) => CheckStatus::Fail {
                    reason: error.to_string(),
                    suggestion: Some(setup_hint(provider)),
                },
            };
        }
        Provider::Copilot => {
            return match providers::copilot::local_credential_source(ctx) {
                Ok(true) => pass("GitHub token configured; subscription and access unverified"),
                Ok(false) => CheckStatus::Skipped {
                    reason:
                        "gh is available for the official GitHub endpoint; CLI login unverified"
                            .into(),
                },
                Err(_) => missing(provider),
            };
        }
        Provider::Amp => {
            return if ctx.account_token().is_some()
                || providers::common::env_secret(&["AMP_API_KEY"]).is_some()
            {
                pass("Amp API key configured for amp usage; sign-in unverified")
            } else {
                CheckStatus::Skipped {
                    reason: "amp usage uses the CLI's login; run amp login if needed".into(),
                }
            };
        }
        _ => {}
    }
    available_plan_status(provider, ctx, &strategies)
}

fn available_plan_status(
    provider: Provider,
    ctx: &FetchContext,
    strategies: &[&FetchStrategy],
) -> CheckStatus {
    if provider == Provider::Claude
        && strategies
            .iter()
            .any(|strategy| strategy.id == "claude-oauth")
        && ctx.account_token().is_none()
        && let Some(token) = claude::environment_oauth_token()
    {
        return if claude::oauth_token_is_well_formed(&token) {
            pass(
                "CLAUDE_CODE_OAUTH_TOKEN configured; provider access and token lifetime unverified",
            )
        } else {
            CheckStatus::Fail {
                reason: "CLAUDE_CODE_OAUTH_TOKEN is empty or contains invalid characters"
                    .to_string(),
                suggestion: Some(crate::core::credential_health::get_reauth_instructions(
                    &provider,
                    claude::OAUTH_TOKEN_ENV,
                )),
            }
        };
    }
    let sources: Vec<_> = strategies
        .iter()
        .filter(|s| s.kind != FetchKind::Cli && (s.is_available)(ctx))
        .map(|s| s.id)
        .collect();
    if !sources.is_empty() {
        if provider == Provider::Claude
            && ctx.account_token().is_none()
            && sources.contains(&"claude-oauth")
            && let Some((source, content)) = claude::read_credentials_payload()
            && let status @ CheckStatus::Pass { .. } =
                claude_auth_status_from_payload(source, &content)
        {
            return status;
        }
        return pass(format!(
            "Configured quota source(s): {}. Provider access unverified.",
            sources.join(", ")
        ));
    }
    if strategies
        .iter()
        .any(|s| s.kind == FetchKind::Cli && (s.is_available)(ctx))
    {
        return CheckStatus::Skipped {
            reason: "The installed CLI manages sign-in; login has not been checked".into(),
        };
    }
    missing(provider)
}

/// Classify a Claude credentials payload (the `.credentials.json` schema)
/// into a doctor status.
fn claude_auth_status_from_payload(
    source: claude::CredentialsSource,
    content: &str,
) -> CheckStatus {
    let json: serde_json::Value = match serde_json::from_str(content) {
        Ok(json) => json,
        Err(e) => {
            return CheckStatus::Fail {
                reason: format!("Credentials in {} invalid: {e}", source.label()),
                suggestion: Some(Provider::Claude.auth_suggestion().to_string()),
            };
        }
    };

    // Claude's credentials payload uses top-level keys:
    //   "claudeAiOauth" (main auth with accessToken, subscriptionType, etc.)
    //   "mcpOAuth" (MCP plugin OAuth tokens)
    let Some(oauth) = json.get("claudeAiOauth") else {
        // No primary Claude OAuth; check for MCP-only auth
        let reason = if json.get("mcpOAuth").is_some() {
            "Only MCP OAuth found, no primary Claude auth".to_string()
        } else {
            "Invalid credentials format (no claudeAiOauth key)".to_string()
        };
        return CheckStatus::Fail {
            reason,
            suggestion: Some(Provider::Claude.auth_suggestion().to_string()),
        };
    };

    // Extract subscription type for richer status
    let sub_type = oauth
        .get("subscriptionType")
        .and_then(|s| s.as_str())
        .unwrap_or("unknown");
    let has_token = oauth
        .get("accessToken")
        .and_then(|t| t.as_str())
        .is_some_and(|s| !s.is_empty());

    if has_token {
        CheckStatus::Pass {
            details: Some(format!(
                "OAuth token present (plan: {sub_type}, source: {}); provider access unverified",
                source.label()
            )),
        }
    } else {
        CheckStatus::Fail {
            reason: "OAuth entry present but access token missing".to_string(),
            suggestion: Some(Provider::Claude.auth_suggestion().to_string()),
        }
    }
}

/// Check credential health (token expiration, etc.) for a provider.
#[must_use]
pub fn check_credential_health(provider: Provider) -> Option<DiagnosticCheck> {
    let start = Instant::now();
    let aggregator = AuthHealthAggregator::new();
    let health = aggregator.check_provider(provider);

    // Only return a check if we actually found credentials to evaluate
    if health.sources.is_empty() {
        return None;
    }

    let status = match health.overall {
        OverallHealth::Healthy => CheckStatus::Pass {
            details: Some(
                health
                    .sources
                    .iter()
                    .filter_map(|s| match &s.health {
                        crate::core::credential_health::CredentialHealth::OAuth(oauth) => {
                            Some(format!("{}: {}", s.source_type, oauth.description()))
                        }
                        crate::core::credential_health::CredentialHealth::Jwt(jwt) => {
                            Some(format!("{}: {}", s.source_type, jwt.description()))
                        }
                        crate::core::credential_health::CredentialHealth::ApiKeyPresent => {
                            Some(format!("{}: API key present", s.source_type))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            ),
        },
        OverallHealth::ExpiringSoon => {
            let warning_msg = health
                .warning_message()
                .unwrap_or_else(|| "Token expiring soon".to_string());
            CheckStatus::Warning {
                details: warning_msg,
                suggestion: health.recommended_action,
            }
        }
        OverallHealth::Expired => {
            let error_msg = health
                .warning_message()
                .unwrap_or_else(|| "Token expired".to_string());
            CheckStatus::Fail {
                reason: error_msg,
                suggestion: health.recommended_action,
            }
        }
        OverallHealth::Missing => {
            // Missing is already handled by check_authenticated, skip here
            return None;
        }
        OverallHealth::Unknown => CheckStatus::Skipped {
            reason: "Unable to determine credential health".to_string(),
        },
    };

    Some(DiagnosticCheck {
        name: format!("{} credential health", provider.display_name()),
        status,
        duration: Some(start.elapsed()),
    })
}

/// Report the scope of this passive diagnostic without sending credentials.
pub async fn check_api_reachable(provider: Provider) -> DiagnosticCheck {
    let start = Instant::now();
    DiagnosticCheck::new(
        format!("{} API reachability", provider.display_name()),
        CheckStatus::Skipped {
            reason: format!(
                "No network request made. Check current quota with caut usage --provider {}",
                provider.cli_name()
            ),
        },
    )
    .with_duration(start.elapsed())
}

/// Run all passive health checks for a provider.
pub async fn check_provider_health(provider: Provider) -> ProviderHealth {
    let start = Instant::now();
    let context = provider_context(provider);
    let source_check = configured_source_status(provider, &context);
    let ((cli_installed, cli_version), status) =
        tokio::join!(check_configured_cli(provider, &context), source_check);
    let authenticated =
        DiagnosticCheck::new(format!("{} quota source", provider.display_name()), status)
            .with_duration(start.elapsed());
    // Local OAuth expiry is relevant only when a saved account or web session
    // has not selected a different credential.
    let credential_health = context
        .ok()
        .filter(|ctx| ctx.account_token().is_none())
        .and_then(|ctx| {
            let plan = providers::fetch_plan(provider);
            let strategies = plan.configured_strategies(ctx.strategies.as_deref()).ok()?;
            let oauth = matches!(
                provider,
                Provider::Gemini | Provider::Claude | Provider::Codex
            ) && strategies
                .iter()
                .any(|strategy| strategy.kind == FetchKind::OAuth)
                && ((provider == Provider::Claude && claude::environment_oauth_token().is_some())
                    || !strategies.iter().any(|s| {
                        matches!(s.kind, FetchKind::Web | FetchKind::WebDashboard)
                            && (s.is_available)(&ctx)
                    }));
            oauth.then(|| check_credential_health(provider)).flatten()
        });
    ProviderHealth {
        provider,
        cli_installed,
        cli_version,
        authenticated,
        credential_health,
        api_reachable: check_api_reachable(provider).await,
    }
}

/// Run health checks for multiple providers in parallel.
pub async fn check_all_providers(providers: &[Provider]) -> Vec<ProviderHealth> {
    check_all_providers_with_timeout(providers, Duration::from_secs(5)).await
}

pub(crate) async fn check_all_providers_with_timeout(
    providers: &[Provider],
    timeout: Duration,
) -> Vec<ProviderHealth> {
    futures::future::join_all(providers.iter().map(|&provider| async move {
        // Some credential stores expose synchronous OS calls. Bound caller
        // latency even if one desktop keyring is unavailable, while an inner
        // deadline still cancels CLI work when the blocking probe resumes.
        let runtime = tokio::runtime::Handle::current();
        let worker = tokio::task::spawn_blocking(move || {
            runtime.block_on(async {
                tokio::time::timeout(timeout, check_provider_health(provider)).await
            })
        });
        let status = match tokio::time::timeout(timeout, worker).await {
            Ok(Ok(Ok(health))) => return health,
            Ok(Err(_)) => CheckStatus::Fail {
                reason: "Local diagnostic worker failed".into(),
                suggestion: None,
            },
            _ => CheckStatus::Timeout { after: timeout },
        };
        let unavailable = |name| DiagnosticCheck::new(name, status.clone());
        ProviderHealth {
            provider,
            cli_installed: unavailable("CLI check"),
            cli_version: None,
            authenticated: unavailable("Quota source"),
            credential_health: None,
            api_reachable: check_api_reachable(provider).await,
        }
    }))
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_auth_status_keychain_payload_with_zero_expiry_passes() {
        // Claude Code on macOS stores this in the Keychain; `expiresAt: 0`
        // is a sentinel, not a stale token. See issue #10.
        let payload = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-x","expiresAt":0,"subscriptionType":"max"},"mcpOAuth":{}}"#;
        match claude_auth_status_from_payload(claude::CredentialsSource::MacosKeychain, payload) {
            CheckStatus::Pass { details } => {
                let details = details.expect("details");
                assert!(details.contains("plan: max"), "{details}");
                assert!(details.contains("macOS Keychain"), "{details}");
            }
            other => panic!("expected Pass, got {other:?}"),
        }
    }

    #[test]
    fn claude_auth_status_reports_source_and_failures() {
        let file = claude::CredentialsSource::File;
        match claude_auth_status_from_payload(file, r#"{"mcpOAuth":{"s":{}}}"#) {
            CheckStatus::Fail { reason, .. } => {
                assert!(reason.contains("Only MCP OAuth"), "{reason}");
            }
            other => panic!("expected Fail, got {other:?}"),
        }
        match claude_auth_status_from_payload(file, r#"{"claudeAiOauth":{"accessToken":""}}"#) {
            CheckStatus::Fail { reason, .. } => {
                assert!(reason.contains("access token missing"), "{reason}");
            }
            other => panic!("expected Fail, got {other:?}"),
        }
        match claude_auth_status_from_payload(file, "not json") {
            CheckStatus::Fail { reason, .. } => {
                assert!(reason.contains("credentials file"), "{reason}");
            }
            other => panic!("expected Fail, got {other:?}"),
        }
        match claude_auth_status_from_payload(file, r#"{"foo":1}"#) {
            CheckStatus::Fail { reason, .. } => {
                assert!(reason.contains("no claudeAiOauth"), "{reason}");
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn extract_version_from_output() {
        assert_eq!(
            extract_version("claude version 0.2.105"),
            Some("0.2.105".to_string())
        );
        assert_eq!(extract_version("v1.2.3"), Some("1.2.3".to_string()));
        assert_eq!(
            extract_version("codex 0.6.1-beta"),
            Some("0.6.1-beta".to_string())
        );
        assert_eq!(extract_version("Version: 2.0.0"), Some("2.0.0".to_string()));
    }

    #[test]
    fn extract_version_handles_multiline() {
        let output = "Claude Code CLI\nversion 0.2.105\nCopyright 2024";
        assert_eq!(extract_version(output), Some("0.2.105".to_string()));
    }

    #[test]
    fn extract_version_fallback() {
        let output = "unknown output format";
        let result = extract_version(output);
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn check_cli_installed_nonexistent() {
        let provider = Provider::Codex;
        let (check, version) = check_cli_installed(provider).await;

        // This test's result depends on whether codex is installed
        // Just verify the check runs and returns valid structure
        assert!(check.name.contains("codex"));
        assert!(check.duration.is_some());

        match &check.status {
            CheckStatus::Pass { details } => {
                assert!(details.is_some());
                // Version may or may not be found
            }
            CheckStatus::Fail { reason, suggestion } => {
                assert!(reason.contains("not found"));
                assert!(suggestion.is_some());
                assert!(version.is_none());
            }
            CheckStatus::Skipped { reason } => assert!(reason.contains("Optional")),
            _ => panic!("Unexpected status"),
        }
    }

    #[tokio::test]
    async fn check_authenticated_returns_valid_structure() {
        let check = check_authenticated(Provider::Claude).await;

        assert!(check.name.contains("Claude"));
        assert!(check.name.contains("quota source"));
        assert!(check.duration.is_some());

        // Status can be Pass, Fail, or Skipped depending on local setup
        match check.status {
            CheckStatus::Pass { .. } | CheckStatus::Fail { .. } | CheckStatus::Skipped { .. } => {}
            _ => panic!("Unexpected status for auth check"),
        }
    }

    #[tokio::test]
    async fn check_api_reachable_returns_valid_structure() {
        let check = check_api_reachable(Provider::Codex).await;

        assert!(check.name.contains("Codex"));
        assert!(check.name.contains("API"));
        assert!(check.duration.is_some());

        assert!(matches!(check.status, CheckStatus::Skipped { .. }));
    }

    #[tokio::test]
    async fn check_provider_health_returns_complete_struct() {
        let health = check_provider_health(Provider::Claude).await;

        assert_eq!(health.provider, Provider::Claude);
        assert!(health.cli_installed.name.contains("claude"));
        assert!(health.authenticated.name.contains("quota source"));
        assert!(health.api_reachable.name.contains("API"));
    }

    #[tokio::test]
    async fn check_all_providers_runs_in_parallel() {
        let providers = vec![Provider::Codex, Provider::Claude];

        let results = check_all_providers(&providers).await;

        // Should have results for both providers
        assert_eq!(results.len(), 2);

        // Verify each result has the correct provider
        let provider_ids: Vec<_> = results.iter().map(|r| r.provider).collect();
        assert!(provider_ids.contains(&Provider::Codex));
        assert!(provider_ids.contains(&Provider::Claude));
    }

    #[test]
    fn provider_install_suggestion_not_empty() {
        for provider in Provider::ALL {
            let suggestion = provider.install_suggestion();
            assert_ne!(suggestion, "");
        }
    }

    #[test]
    fn provider_auth_suggestion_not_empty() {
        for provider in Provider::ALL {
            let suggestion = provider.auth_suggestion();
            assert_ne!(suggestion, "");
        }
    }
}
