//! Doctor command implementation.

use crate::cli::args::{DoctorArgs, OutputFormat};
use crate::core::doctor::checks::check_all_providers_with_timeout;
use crate::core::doctor::{CheckStatus, DiagnosticCheck, DoctorReport};
use crate::core::provider::{Provider, ProviderSelection};
use crate::error::Result;
use crate::render::doctor;
use crate::storage::config::Config;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::path::Path;
use std::time::{Duration, Instant};

/// Execute the doctor command.
///
/// # Errors
/// Returns an error if provider selection parsing fails or if output
/// rendering encounters an error.
pub async fn execute(
    args: &DoctorArgs,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    let start = Instant::now();

    tracing::debug!(?args.provider, ?args.timeout, "Starting doctor checks");

    // Parse provider selection
    let providers = if args.local {
        Vec::new()
    } else if let Some(provider_args) = &args.provider {
        let mut providers = Vec::new();
        for name in provider_args {
            let selection = ProviderSelection::from_arg(name)?;
            for provider in selection.providers() {
                if !providers.contains(&provider) {
                    providers.push(provider);
                }
            }
        }
        providers
    } else {
        // Default to primary providers (Codex + Claude)
        Provider::PRIMARY.to_vec()
    };

    // Check config status
    let config_status = check_config();

    // Run provider checks in parallel
    if args.timeout == 0 {
        return Err(crate::error::CautError::Config(
            "--timeout must be positive".into(),
        ));
    }
    let timeout = Duration::from_secs(args.timeout);
    let (provider_health, mut system_checks, monitor) = tokio::join!(
        check_all_providers_with_timeout(&providers, timeout),
        crate::core::doctor::storage::check_history(
            crate::storage::AppPaths::new().history_db_file(),
            timeout
        ),
        check_monitor(
            args.pid_file.as_deref(),
            args.api_token_file.as_deref(),
            timeout
        ),
    );
    system_checks.push(monitor);

    // Build report
    let report = DoctorReport {
        caut_version: env!("CARGO_PKG_VERSION").to_string(),
        caut_git_sha: option_env!("VERGEN_GIT_SHA")
            .unwrap_or("unknown")
            .to_string(),
        config_status,
        system_checks,
        providers: provider_health,
        total_duration: start.elapsed(),
    };

    // Render output
    match format {
        OutputFormat::Human => {
            print!("{}", doctor::render_human(&report, no_color)?);
        }
        OutputFormat::Json => {
            let json = doctor::render_json(&report, pretty)?;
            println!("{json}");
        }
        OutputFormat::Md => {
            let md = doctor::render_md(&report)?;
            print!("{md}");
        }
    }

    // Return exit code based on health status
    let (_, needs_attention) = report.summary();
    if needs_attention > 0 {
        // Non-zero exit for scripting
        std::process::exit(1);
    }

    Ok(())
}

/// Check if configuration is present and valid.
fn check_config() -> DiagnosticCheck {
    let start = Instant::now();

    let config_path = std::env::var_os(crate::storage::config::ENV_CONFIG)
        .map_or_else(Config::config_path, std::path::PathBuf::from);
    let status = Config::load_for_invocation().map_or_else(
        |_| CheckStatus::Fail {
            reason: "Failed to load or validate the configuration file".into(),
            suggestion: Some(format!("Check {}", config_path.display())),
        },
        |_| {
            let details = if config_path.exists() {
                config_path.display().to_string()
            } else {
                "Using defaults".into()
            };
            CheckStatus::Pass {
                details: Some(details),
            }
        },
    );
    DiagnosticCheck::new("Config", status).with_duration(start.elapsed())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MonitorHealth {
    status: MonitorStatus,
    last_refresh: Option<DateTime<Utc>>,
    refresh_count: u64,
    cached_providers: usize,
    cached_errors: usize,
    credential_watches: usize,
    #[serde(default)]
    circuits: Vec<MonitorCircuit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MonitorStatus {
    Ok,
    Starting,
    Degraded,
}

#[derive(Deserialize)]
struct MonitorCircuit {
    state: crate::storage::CircuitState,
}

impl MonitorHealth {
    fn diagnostic(&self, now: DateTime<Utc>) -> CheckStatus {
        let cooling = self
            .circuits
            .iter()
            .filter(|circuit| circuit.state != crate::storage::CircuitState::Closed)
            .count();
        let details = format!(
            "{} refreshes, {} cached observations, {} credential watches, {} errors, {cooling} provider cooldowns",
            self.refresh_count, self.cached_providers, self.credential_watches, self.cached_errors
        );
        let problem = match self.status {
            MonitorStatus::Starting => {
                Some("Monitor is starting and has not completed its first refresh")
            }
            MonitorStatus::Degraded => Some("Monitor is running with collection errors"),
            MonitorStatus::Ok if self.cached_errors > 0 || cooling > 0 => {
                Some("Monitor has collection errors or providers in cooldown")
            }
            MonitorStatus::Ok if self.refresh_count == 0 || self.last_refresh.is_none() => {
                Some("Monitor has not published a completed refresh")
            }
            MonitorStatus::Ok
                if self
                    .last_refresh
                    .is_some_and(|at| at > now + chrono::Duration::seconds(5)) =>
            {
                Some("Monitor refresh timestamp is in the future; check the system clock")
            }
            MonitorStatus::Ok
                if self.last_refresh.is_some_and(|at| {
                    (now - at).num_seconds()
                        > i64::try_from(crate::storage::cache::DEFAULT_OFFLINE_TTL_SECS)
                            .unwrap_or(i64::MAX)
                }) =>
            {
                Some("Monitor has not completed a refresh within the offline freshness limit")
            }
            MonitorStatus::Ok => None,
        };
        problem.map_or_else(
            || CheckStatus::Pass { details: Some(details.clone()) },
            |problem| CheckStatus::Warning {
                details: format!("{problem}; {details}"),
                suggestion: Some("Inspect caut daemon logs and caut query health for provider errors and retry times".into()),
            },
        )
    }
}

async fn check_monitor(
    discovery: Option<&Path>,
    token_file: Option<&Path>,
    timeout: Duration,
) -> DiagnosticCheck {
    let start = Instant::now();
    let status =
        match tokio::time::timeout(timeout, monitor_status(discovery, token_file, timeout)).await {
            Ok(status) => status,
            Err(_) => CheckStatus::Timeout { after: timeout },
        };
    DiagnosticCheck::new("Background monitor", status).with_duration(start.elapsed())
}

async fn monitor_status(
    discovery: Option<&Path>,
    token_file: Option<&Path>,
    timeout: Duration,
) -> CheckStatus {
    let path = super::daemon::discovery_path(discovery);
    let address = match super::daemon::discover_address(Some(&path)) {
        Ok(Some(address)) => address,
        Ok(None) => {
            return match path.try_exists() {
                Ok(false) if discovery.is_none() => CheckStatus::Skipped {
                    reason:
                        "No background monitor is registered; direct CLI usage remains available"
                            .into(),
                },
                Ok(exists) => CheckStatus::Warning {
                    details: if exists {
                        "Monitor discovery record has no live owner".into()
                    } else {
                        "No monitor is registered at the selected discovery path".into()
                    },
                    suggestion: Some(
                        "Start caut daemon with the intended --pid-file or use caut serve".into(),
                    ),
                },
                Err(_) => monitor_failure(
                    "Cannot inspect monitor discovery",
                    "Check access to the selected discovery file",
                ),
            };
        }
        Err(_) => {
            return monitor_failure(
                "Monitor discovery is unreadable or invalid",
                "Check the discovery file and caut daemon logs",
            );
        }
    };
    fetch_monitor_health(address, token_file, timeout).await
}

async fn fetch_monitor_health(
    address: std::net::SocketAddr,
    token_file: Option<&Path>,
    timeout: Duration,
) -> CheckStatus {
    let token = match super::serve::load_api_token(token_file) {
        Ok(token) => token,
        Err(_) => {
            return monitor_failure(
                "Cannot load monitor authentication",
                "Check --api-token-file or CAUT_API_TOKEN",
            );
        }
    };
    let client = match reqwest::Client::builder()
        .user_agent(concat!("caut/", env!("CARGO_PKG_VERSION")))
        .no_proxy()
        .connect_timeout(timeout)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return monitor_failure(
                "Cannot initialize monitor health request",
                "Check the local HTTP client configuration",
            );
        }
    };
    let mut request = client.get(format!("http://{address}/health"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) if error.is_timeout() => return CheckStatus::Timeout { after: timeout },
        Err(_) => {
            return monitor_failure(
                "A monitor owns the discovery record but its health endpoint is unreachable",
                "Inspect caut daemon logs and the bound address",
            );
        }
    };
    if !response.status().is_success() {
        return monitor_failure(
            &format!(
                "Monitor health request returned HTTP {}",
                response.status().as_u16()
            ),
            "Check monitor authentication (--api-token-file or CAUT_API_TOKEN), rate limits, and caut daemon logs",
        );
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len().saturating_add(chunk.len()) <= 65_536 => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            Err(error) if error.is_timeout() => return CheckStatus::Timeout { after: timeout },
            _ => {
                return monitor_failure(
                    "Monitor returned an unreadable or oversized health response",
                    "Check that the discovery record belongs to a caut monitor",
                );
            }
        }
    }
    match serde_json::from_slice::<MonitorHealth>(&body) {
        Ok(health) => health.diagnostic(Utc::now()),
        Err(_) => monitor_failure(
            "Monitor returned an invalid health document",
            "Check that the discovery record belongs to a compatible caut monitor",
        ),
    }
}

fn monitor_failure(reason: &str, suggestion: &str) -> CheckStatus {
    CheckStatus::Fail {
        reason: reason.into(),
        suggestion: Some(suggestion.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn check_config_returns_check() {
        let check = check_config();
        assert_eq!(check.name, "Config");
        assert!(check.duration.is_some());
    }

    fn healthy() -> serde_json::Value {
        json!({
            "status": "ok", "lastRefresh": Utc::now(), "refreshCount": 2,
            "cachedProviders": 3, "cachedErrors": 0, "credentialWatches": 3,
            "circuits": []
        })
    }

    #[test]
    fn monitor_health_reports_collection_and_freshness_problems() {
        let baseline = healthy();
        let health: MonitorHealth = serde_json::from_value(baseline.clone()).unwrap();
        assert!(matches!(
            health.diagnostic(Utc::now()),
            CheckStatus::Pass { .. }
        ));
        for (key, value) in [
            ("status", json!("starting")),
            ("status", json!("degraded")),
            ("cachedErrors", json!(2)),
            ("refreshCount", json!(0)),
            ("lastRefresh", serde_json::Value::Null),
            (
                "lastRefresh",
                json!(Utc::now() - chrono::Duration::hours(2)),
            ),
            (
                "lastRefresh",
                json!(Utc::now() + chrono::Duration::hours(1)),
            ),
            ("circuits", json!([{ "state": "open" }])),
        ] {
            let mut observation = baseline.clone();
            observation[key] = value;
            let health: MonitorHealth = serde_json::from_value(observation).unwrap();
            assert!(
                matches!(health.diagnostic(Utc::now()), CheckStatus::Warning { .. }),
                "{key}"
            );
        }
    }

    #[tokio::test]
    async fn monitor_health_uses_live_discovery_and_selected_authentication() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .and(header("authorization", "Bearer doctor-test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(healthy()))
            .expect(1)
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let discovery = temp.path().join("server.json");
        let token_file = temp.path().join("api-token");
        std::fs::write(&token_file, "doctor-test-token\n").unwrap();
        let _registration =
            super::super::daemon::Registration::publish(Some(&discovery), *server.address())
                .unwrap();
        let check =
            check_monitor(Some(&discovery), Some(&token_file), Duration::from_secs(2)).await;
        assert!(
            matches!(check.status, CheckStatus::Pass { .. }),
            "{check:?}"
        );
        assert!(
            !serde_json::to_string(&check)
                .unwrap()
                .contains("doctor-test-token")
        );
    }

    #[tokio::test]
    async fn stale_discovery_is_reported_without_contacting_its_old_address() {
        let server = MockServer::start().await;
        let temp = tempfile::tempdir().unwrap();
        let discovery = temp.path().join("server.json");
        let registration =
            super::super::daemon::Registration::publish(Some(&discovery), *server.address())
                .unwrap();
        let record = std::fs::read(&discovery).unwrap();
        drop(registration);
        std::fs::write(&discovery, record).unwrap();
        let check = check_monitor(Some(&discovery), None, Duration::from_secs(1)).await;
        assert!(matches!(check.status, CheckStatus::Warning { .. }));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn monitor_errors_and_invalid_documents_never_echo_response_content() {
        for (status, body) in [
            (401, "private-secret-token"),
            (302, "private-secret-token"),
            (200, r#"{"status":"private-secret-token"}"#),
        ] {
            let server = MockServer::start().await;
            Mock::given(path("/health"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("Location", format!("{}/redirected", server.uri()))
                        .set_body_string(body),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(path("/redirected"))
                .respond_with(ResponseTemplate::new(200))
                .expect(0)
                .mount(&server)
                .await;
            let temp = tempfile::tempdir().unwrap();
            let discovery = temp.path().join("server.json");
            let _registration =
                super::super::daemon::Registration::publish(Some(&discovery), *server.address())
                    .unwrap();
            let check = check_monitor(Some(&discovery), None, Duration::from_secs(1)).await;
            assert!(matches!(check.status, CheckStatus::Fail { .. }));
            assert!(
                !serde_json::to_string(&check)
                    .unwrap()
                    .contains("private-secret-token")
            );
        }
    }

    #[tokio::test]
    async fn stalled_monitor_cannot_hold_up_diagnostics() {
        let server = MockServer::start().await;
        Mock::given(path("/health"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(5))
                    .set_body_json(healthy()),
            )
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let discovery = temp.path().join("server.json");
        let _registration =
            super::super::daemon::Registration::publish(Some(&discovery), *server.address())
                .unwrap();
        let check = check_monitor(Some(&discovery), None, Duration::from_millis(20)).await;
        assert!(matches!(check.status, CheckStatus::Timeout { .. }));
        assert!(check.duration.unwrap() < Duration::from_secs(2));
    }
}
