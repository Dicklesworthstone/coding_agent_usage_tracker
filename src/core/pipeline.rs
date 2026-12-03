//! Provider fetch pipeline executor.
//!
//! Orchestrates the execution of fetch strategies for providers.

use std::future::Future;
use std::time::Instant;

use chrono::Utc;
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use tokio::time::{Duration, timeout_at};

use super::fetch_plan::{
    FetchAttempt, FetchContext, FetchOutcome, FetchPlan, FetchStrategy, ProviderFetch, SourceMode,
};
use super::provider::Provider;
use crate::error::CautError;
use crate::providers;

/// One unit of fetch work: a provider plus the context to fetch it with.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    pub provider: Provider,
    pub ctx: FetchContext,
    /// Configured timeout; `None` uses the provider's default.
    pub timeout: Option<Duration>,
}

impl FetchRequest {
    /// A request with an empty context (local credential discovery only).
    #[must_use]
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            ctx: FetchContext::default(),
            timeout: None,
        }
    }
}

/// Execute the fetch pipeline for a provider with an empty context.
pub async fn fetch_provider(provider: Provider, mode: SourceMode) -> FetchOutcome {
    fetch_provider_with_context(provider, mode, &FetchContext::default()).await
}

/// Execute the fetch pipeline for a provider.
///
/// Tries strategies in order until one succeeds or all fail.
pub async fn fetch_provider_with_context(
    provider: Provider,
    mode: SourceMode,
    ctx: &FetchContext,
) -> FetchOutcome {
    let plan = providers::fetch_plan(provider);
    execute_fetch_plan(&plan, mode, ctx, |strategy_id| {
        providers::execute(provider, strategy_id, ctx)
    })
    .await
}

/// Execute the shared strategy loop with an injectable transport boundary.
async fn execute_fetch_plan<F, Fut>(
    plan: &FetchPlan,
    mode: SourceMode,
    ctx: &FetchContext,
    mut execute: F,
) -> FetchOutcome
where
    F: FnMut(&'static str) -> Fut,
    Fut: Future<Output = crate::error::Result<ProviderFetch>>,
{
    let provider = plan.provider;
    let strategies = match select_strategies(plan, mode, ctx) {
        Ok(strategies) => strategies,
        Err(error) => return FetchOutcome::failure(provider, error, Vec::new()),
    };

    let mut attempts = Vec::new();
    let mut last_error: Option<CautError> = None;

    for strategy in strategies {
        // Check availability
        if !(strategy.is_available)(ctx) {
            tracing::debug!(
                provider = %provider.cli_name(),
                strategy = strategy.id,
                "Strategy not available, skipping"
            );
            continue;
        }

        tracing::info!(
            provider = %provider.cli_name(),
            strategy = strategy.id,
            "Trying fetch strategy"
        );

        let started_at = Utc::now();
        let start = Instant::now();

        // Execute the fetch
        let result = execute(strategy.id).await;
        #[allow(clippy::cast_possible_truncation)] // fetch durations won't exceed u64::MAX ms
        let duration_ms = start.elapsed().as_millis() as u64;

        let attempt = FetchAttempt {
            strategy_id: strategy.id.to_string(),
            kind: strategy.kind,
            started_at,
            duration_ms,
            success: result.is_ok(),
            error: result.as_ref().err().map(std::string::ToString::to_string),
        };
        attempts.push(attempt);

        match result {
            Ok(ProviderFetch {
                usage: snapshot,
                credits,
                captured_scope,
            }) => {
                // Differentiate "fetched rate-limit data" from "fetched identity
                // only" so users understand why `primary`/`secondary` may be absent
                // on platforms where the CLI doesn't expose quota (see #7).
                if snapshot.has_quota() || credits.is_some() || !snapshot.balances.is_empty() {
                    tracing::info!(
                        provider = %provider.cli_name(),
                        strategy = strategy.id,
                        duration_ms,
                        "Fetch succeeded (quota or credit balance populated)"
                    );
                } else {
                    tracing::info!(
                        provider = %provider.cli_name(),
                        strategy = strategy.id,
                        duration_ms,
                        "Fetch completed (identity only — no rate-limit data available from this strategy)"
                    );
                }
                return FetchOutcome::success(
                    provider,
                    snapshot,
                    strategy.kind.source_label(),
                    attempts,
                )
                .with_credits(credits)
                .with_captured_scope(captured_scope);
            }
            Err(e) => {
                tracing::warn!(
                    provider = %provider.cli_name(),
                    strategy = strategy.id,
                    error = %e,
                    "Fetch failed"
                );

                // Preserve a provider's cooldown even if another strategy could
                // return identity-only data or replace the throttling error.
                if is_rate_limited(&e) || !(strategy.should_fallback)(&e) {
                    tracing::debug!(
                        provider = %provider.cli_name(),
                        strategy = strategy.id,
                        "Stopping fetch without fallback"
                    );
                    return FetchOutcome::failure(provider, e, attempts);
                }
                last_error = Some(e);
            }
        }
    }

    // Every available strategy failed: the last real error says more than
    // "no strategy" does. Nothing was even available otherwise.
    let error = last_error
        .unwrap_or_else(|| CautError::NoAvailableStrategy(provider.cli_name().to_string()));
    FetchOutcome::failure(provider, error, attempts)
}

/// Resolve source policy and account selection before any availability probe.
fn select_strategies<'a>(
    plan: &'a FetchPlan,
    mode: SourceMode,
    ctx: &FetchContext,
) -> crate::error::Result<Vec<&'a FetchStrategy>> {
    ctx.validate_account_token(plan.provider)?;
    let strategies = plan.for_context(mode, ctx)?;
    if !strategies.is_empty() {
        return Ok(strategies);
    }
    Err(if plan.strategies.is_empty() {
        CautError::NoAvailableStrategy(plan.provider.cli_name().to_string())
    } else {
        CautError::UnsupportedSource {
            provider: plan.provider.cli_name().to_string(),
            source_type: format!("{mode:?}").to_lowercase(),
        }
    })
}

const fn is_rate_limited(error: &CautError) -> bool {
    matches!(
        error,
        CautError::RateLimited { .. }
            | CautError::ProviderApiError {
                status_code: Some(429),
                ..
            }
    )
}

/// Fetch multiple providers in parallel.
pub async fn fetch_providers(providers: &[Provider], mode: SourceMode) -> Vec<FetchOutcome> {
    fetch_providers_with_timeout(providers, mode, None).await
}

/// Fetch multiple providers in parallel with a per-provider timeout.
pub async fn fetch_providers_with_timeout(
    providers: &[Provider],
    mode: SourceMode,
    timeout_override: Option<Duration>,
) -> Vec<FetchOutcome> {
    let requests: Vec<FetchRequest> = providers.iter().map(|&p| FetchRequest::new(p)).collect();
    fetch_requests(&requests, mode, timeout_override).await
}

/// Run several fetch requests in parallel, each under its own timeout:
/// `timeout_override` (the CLI flag), else the request's configured
/// timeout, else the provider default.
pub async fn fetch_requests(
    requests: &[FetchRequest],
    mode: SourceMode,
    timeout_override: Option<Duration>,
) -> Vec<FetchOutcome> {
    let futures: Vec<_> = requests
        .iter()
        .map(|request| {
            let timeout = timeout_override
                .or(request.timeout)
                .unwrap_or_else(|| request.provider.default_timeout());
            fetch_provider_with_timeout(request.provider, mode, &request.ctx, timeout)
        })
        .collect();

    futures::future::join_all(futures).await
}

/// Poll a monitored account batch until every request completes or a provider
/// asks for a cooldown. A slow peer must not hold an already received 429 inside
/// a cancellable future when credentials change. Results retain request order.
pub(crate) async fn fetch_monitored_requests(
    requests: &[FetchRequest],
    mode: SourceMode,
    timeout_override: Option<Duration>,
) -> Vec<FetchOutcome> {
    let fetches = requests.iter().map(|request| {
        let timeout = timeout_override
            .or(request.timeout)
            .unwrap_or_else(|| request.provider.default_timeout());
        fetch_provider_with_timeout(request.provider, mode, &request.ctx, timeout)
    });
    collect_monitored_outcomes(requests, fetches).await
}

async fn collect_monitored_outcomes<Fut>(
    requests: &[FetchRequest],
    fetches: impl IntoIterator<Item = Fut>,
) -> Vec<FetchOutcome>
where
    Fut: Future<Output = FetchOutcome>,
{
    let mut pending: FuturesUnordered<_> = fetches
        .into_iter()
        .enumerate()
        .map(|(index, fetch)| async move { (index, fetch.await) })
        .collect();
    let mut outcomes: Vec<_> = std::iter::repeat_with(|| None)
        .take(requests.len())
        .collect();
    while let Some((index, outcome)) = pending.next().await {
        let rate_limited = outcome.result.as_ref().is_err_and(is_rate_limited);
        outcomes[index] = Some(outcome);
        if rate_limited {
            // Preserve successes and longer Retry-After values that are already
            // available, without waiting for another network response.
            while let Some(Some((index, outcome))) = pending.next().now_or_never() {
                outcomes[index] = Some(outcome);
            }
            break;
        }
    }
    drop(pending);
    requests
        .iter()
        .zip(outcomes)
        .map(|(request, outcome)| {
            outcome.unwrap_or_else(|| {
                FetchOutcome::failure(
                    request.provider,
                    CautError::ProviderUnavailable {
                        provider: request.provider.cli_name().to_string(),
                        message: "refresh deferred after another account reported a cooldown"
                            .to_string(),
                    },
                    Vec::new(),
                )
            })
        })
        .collect()
}

async fn fetch_provider_with_timeout(
    provider: Provider,
    mode: SourceMode,
    ctx: &FetchContext,
    timeout_duration: Duration,
) -> FetchOutcome {
    let now = tokio::time::Instant::now();
    let deadline = request_deadline(now, timeout_duration, ctx.deadline);
    let mut ctx = ctx.clone();
    ctx.deadline = deadline;
    let fetch = fetch_provider_with_context(provider, mode, &ctx);
    let outcome = match deadline {
        Some(deadline) => timeout_at(deadline, fetch).await,
        // A duration beyond the clock's range is effectively unbounded. An
        // existing deadline is still honored, and provider timeouts still apply.
        None => Ok(fetch.await),
    };
    outcome.unwrap_or_else(|_| {
        FetchOutcome::failure(
            provider,
            CautError::TimeoutWithProvider {
                provider: provider.cli_name().to_string(),
                seconds: timeout_duration.as_secs(),
            },
            Vec::new(),
        )
    })
}

fn request_deadline(
    now: tokio::time::Instant,
    timeout_duration: Duration,
    existing: Option<tokio::time::Instant>,
) -> Option<tokio::time::Instant> {
    match (now.checked_add(timeout_duration), existing) {
        (Some(configured), Some(existing)) => Some(configured.min(existing)),
        (configured, existing) => configured.or(existing),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::{FetchKind, FetchStrategy};
    use crate::core::models::UsageSnapshot;

    #[tokio::test]
    async fn monitored_cooldown_cancels_pending_peers_and_preserves_ready_results() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Cancelled(Arc<AtomicBool>);
        impl Drop for Cancelled {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        for first_error in [
            CautError::RateLimited {
                provider: "codex".into(),
                retry_after: Some(Duration::from_secs(30)),
                message: "short cooldown".into(),
            },
            CautError::ProviderApiError {
                provider: "codex".into(),
                status_code: Some(429),
                message: "HTTP cooldown".into(),
            },
        ] {
            let requests: Vec<_> = ["pending", "first-limit", "ready", "longer-limit"]
                .into_iter()
                .map(|label| FetchRequest {
                    provider: Provider::Codex,
                    ctx: FetchContext::with_account(label, "test-token"),
                    timeout: None,
                })
                .collect();
            let cancelled = Arc::new(AtomicBool::new(false));
            let guard = Cancelled(Arc::clone(&cancelled));
            let fetches: Vec<futures::future::BoxFuture<'static, FetchOutcome>> = vec![
                async move {
                    let _guard = guard;
                    std::future::pending::<FetchOutcome>().await
                }
                .boxed(),
                std::future::ready(FetchOutcome::failure(
                    Provider::Codex,
                    first_error,
                    Vec::new(),
                ))
                .boxed(),
                std::future::ready(FetchOutcome::success(
                    Provider::Codex,
                    UsageSnapshot::empty(),
                    "ready-account",
                    Vec::new(),
                ))
                .boxed(),
                std::future::ready(FetchOutcome::failure(
                    Provider::Codex,
                    CautError::RateLimited {
                        provider: "codex".into(),
                        retry_after: Some(Duration::from_secs(240)),
                        message: "long cooldown".into(),
                    },
                    Vec::new(),
                ))
                .boxed(),
            ];
            let outcomes = tokio::time::timeout(
                Duration::from_secs(1),
                collect_monitored_outcomes(&requests, fetches),
            )
            .await
            .expect("a received cooldown must not wait for its pending peer");
            assert!(cancelled.load(Ordering::SeqCst));
            assert_eq!(outcomes.len(), requests.len());
            assert!(matches!(
                &outcomes[0].result,
                Err(CautError::ProviderUnavailable { message, .. })
                    if message.contains("refresh deferred")
            ));
            assert!(outcomes[1].result.as_ref().is_err_and(is_rate_limited));
            assert!(outcomes[2].result.is_ok());
            assert_eq!(outcomes[2].source_label, "ready-account");
            assert_eq!(
                outcomes[3].result.as_ref().unwrap_err().retry_after(),
                Some(Duration::from_secs(240))
            );
        }
    }

    #[tokio::test]
    async fn monitored_non_rate_failure_keeps_waiting_for_live_peers() {
        let requests = [
            FetchRequest::new(Provider::Codex),
            FetchRequest::new(Provider::Codex),
        ];
        let fetches: Vec<futures::future::BoxFuture<'static, FetchOutcome>> = vec![
            std::future::ready(FetchOutcome::failure(
                Provider::Codex,
                CautError::AuthInvalid {
                    provider: "codex".into(),
                    reason: "expired account".into(),
                },
                Vec::new(),
            ))
            .boxed(),
            async {
                tokio::task::yield_now().await;
                FetchOutcome::success(
                    Provider::Codex,
                    UsageSnapshot::empty(),
                    "live-peer",
                    Vec::new(),
                )
            }
            .boxed(),
        ];
        let outcomes = collect_monitored_outcomes(&requests, fetches).await;
        assert!(matches!(
            outcomes[0].result,
            Err(CautError::AuthInvalid { .. })
        ));
        assert!(outcomes[1].result.is_ok());
        assert_eq!(outcomes[1].source_label, "live-peer");
    }

    fn fallback_test_plan() -> FetchPlan {
        FetchPlan::new(
            Provider::Claude,
            vec![
                FetchStrategy {
                    id: "primary-api",
                    kind: FetchKind::OAuth,
                    is_available: |_| true,
                    should_fallback: |_| true,
                },
                FetchStrategy {
                    id: "identity-fallback",
                    kind: FetchKind::Cli,
                    is_available: |_| true,
                    should_fallback: |_| false,
                },
            ],
        )
    }

    #[tokio::test]
    async fn empty_selected_tokens_never_probe_or_execute_ambient_strategies() {
        for &provider in Provider::ALL {
            let plan = FetchPlan::new(
                provider,
                vec![FetchStrategy {
                    id: "ambient-login",
                    kind: FetchKind::OAuth,
                    is_available: |_| panic!("must not inspect another login"),
                    should_fallback: |_| true,
                }],
            );
            for token in ["", " \t\n\u{2003}"] {
                for mode in [
                    SourceMode::Auto,
                    SourceMode::OAuth,
                    SourceMode::Cli,
                    SourceMode::Web,
                    SourceMode::Api,
                    SourceMode::Local,
                ] {
                    let context = FetchContext::with_account("selected", token);
                    let outcome = execute_fetch_plan(&plan, mode, &context, |_| async {
                        panic!("must not fetch another login")
                    })
                    .await;
                    assert!(matches!(
                        outcome.result,
                        Err(CautError::AuthInvalid { provider: name, reason })
                            if name == provider.cli_name() && reason.contains("empty credential")
                    ));
                    assert!(outcome.attempts.is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn throttling_stops_before_successful_fallback_and_preserves_original_error() {
        for error in [
            CautError::RateLimited {
                provider: "claude".to_string(),
                retry_after: Some(Duration::from_secs(900)),
                message: "provider cooldown".to_string(),
            },
            CautError::ProviderApiError {
                provider: "claude".to_string(),
                status_code: Some(429),
                message: "HTTP throttling".to_string(),
            },
        ] {
            let expected_code = error.error_code();
            let expected_retry = error.retry_after();
            let expected_message = error.to_string();
            let mut failure = Some(error);
            let mut executed = Vec::new();
            let outcome = execute_fetch_plan(
                &fallback_test_plan(),
                SourceMode::Auto,
                &FetchContext::default(),
                |strategy| {
                    executed.push(strategy);
                    std::future::ready(if strategy == "primary-api" {
                        Err(failure.take().expect("one primary request"))
                    } else {
                        Ok(ProviderFetch {
                            usage: UsageSnapshot::empty(),
                            credits: None,
                            captured_scope: None,
                        })
                    })
                },
            )
            .await;
            assert_eq!(executed, ["primary-api"]);
            assert_eq!(outcome.attempts.len(), 1);
            assert_eq!(outcome.attempts[0].strategy_id, "primary-api");
            assert!(!outcome.attempts[0].success);
            let error = outcome
                .result
                .expect_err("throttling must reach the caller");
            assert_eq!(error.error_code(), expected_code);
            assert_eq!(error.retry_after(), expected_retry);
            assert_eq!(error.to_string(), expected_message);
        }
    }

    #[tokio::test]
    async fn ordinary_provider_failure_still_executes_available_fallback() {
        let mut executed = Vec::new();
        let outcome = execute_fetch_plan(
            &fallback_test_plan(),
            SourceMode::Auto,
            &FetchContext::default(),
            |strategy| {
                executed.push(strategy);
                std::future::ready(if strategy == "primary-api" {
                    Err(CautError::ProviderUnavailable {
                        provider: "claude".to_string(),
                        message: "temporarily unavailable".to_string(),
                    })
                } else {
                    Ok(ProviderFetch {
                        usage: UsageSnapshot::empty(),
                        credits: None,
                        captured_scope: None,
                    })
                })
            },
        )
        .await;
        assert_eq!(executed, ["primary-api", "identity-fallback"]);
        assert!(outcome.result.is_ok());
        assert_eq!(outcome.attempts.len(), 2);
        assert!(!outcome.attempts[0].success);
        assert!(outcome.attempts[1].success);
        assert_eq!(outcome.source_label, "cli");
    }

    #[tokio::test]
    async fn configured_strategy_policy_never_probes_or_runs_disabled_fallbacks() {
        let plan = FetchPlan::new(
            Provider::Codex,
            vec![
                FetchStrategy {
                    id: "codex-oauth",
                    kind: FetchKind::OAuth,
                    is_available: |_| true,
                    should_fallback: |_| true,
                },
                FetchStrategy {
                    id: "codex-cli-rpc",
                    kind: FetchKind::Cli,
                    is_available: |_| panic!("disabled CLI must not be probed"),
                    should_fallback: |_| false,
                },
            ],
        );
        let ctx = FetchContext {
            strategies: Some(vec!["oauth".into()]),
            ..FetchContext::default()
        };
        let mut executed = Vec::new();
        let outcome = execute_fetch_plan(&plan, SourceMode::Auto, &ctx, |strategy| {
            executed.push(strategy);
            std::future::ready(Err(CautError::AuthExpired {
                provider: "codex".into(),
            }))
        })
        .await;
        assert_eq!(executed, ["codex-oauth"]);
        assert!(matches!(outcome.result, Err(CautError::AuthExpired { .. })));
        assert_eq!(outcome.attempts.len(), 1);

        let outcome = execute_fetch_plan(&plan, SourceMode::Cli, &ctx, |_| async {
            panic!("an explicit source cannot bypass configured policy")
        })
        .await;
        assert!(matches!(outcome.result, Err(CautError::Config(_))));
        assert!(outcome.attempts.is_empty());
    }

    #[tokio::test]
    async fn configuration_can_skip_the_default_strategy_and_use_an_allowed_source() {
        let plan = FetchPlan::new(
            Provider::Claude,
            vec![
                FetchStrategy {
                    id: "claude-oauth",
                    kind: FetchKind::OAuth,
                    is_available: |_| panic!("disabled OAuth must not read credentials"),
                    should_fallback: |_| false,
                },
                FetchStrategy {
                    id: "claude-web",
                    kind: FetchKind::Web,
                    is_available: |_| true,
                    should_fallback: |_| false,
                },
            ],
        );
        let ctx = FetchContext {
            strategies: Some(vec!["web".into()]),
            ..FetchContext::default()
        };
        let mut executed = Vec::new();
        let outcome = execute_fetch_plan(&plan, SourceMode::Auto, &ctx, |strategy| {
            executed.push(strategy);
            std::future::ready(Ok(UsageSnapshot::empty().into()))
        })
        .await;
        assert!(outcome.is_success());
        assert_eq!(executed, ["claude-web"]);
        assert_eq!(outcome.source_label, "web");
    }

    #[test]
    fn request_deadline_preserves_the_shorter_budget_without_overflow() {
        let now = tokio::time::Instant::now();
        let short = now + Duration::from_secs(5);
        let long = now + Duration::from_secs(30);
        assert_eq!(
            request_deadline(now, Duration::from_secs(30), Some(short)),
            Some(short)
        );
        assert_eq!(
            request_deadline(now, Duration::from_secs(5), Some(long)),
            Some(short)
        );
        assert_eq!(
            request_deadline(now, Duration::from_secs(5), None),
            Some(short)
        );
        assert_eq!(
            request_deadline(now, Duration::MAX, Some(short)),
            Some(short)
        );
        assert!(request_deadline(now, Duration::MAX, None).is_none());
    }

    #[test]
    fn test_get_fetch_plan_codex() {
        let plan = providers::fetch_plan(Provider::Codex);
        assert_eq!(plan.provider, Provider::Codex);
        assert!(!plan.strategies.is_empty());
    }

    #[test]
    fn test_get_fetch_plan_claude() {
        let plan = providers::fetch_plan(Provider::Claude);
        assert_eq!(plan.provider, Provider::Claude);
        assert!(!plan.strategies.is_empty());
    }

    #[tokio::test]
    async fn source_mode_without_matching_strategy_is_unsupported() {
        // Claude has no API-token strategy.
        let outcome = fetch_provider(Provider::Claude, SourceMode::Api).await;
        assert!(matches!(
            outcome.result,
            Err(CautError::UnsupportedSource { .. })
        ));
        assert!(outcome.attempts.is_empty());
    }

    #[test]
    fn fetch_request_new_has_empty_context() {
        let request = FetchRequest::new(Provider::Zai);
        assert_eq!(request.provider, Provider::Zai);
        assert!(request.ctx.account_token().is_none());
    }
}
