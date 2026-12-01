//! Doctor command implementation.

use crate::cli::args::{DoctorArgs, OutputFormat};
use crate::core::doctor::checks::check_all_providers_with_timeout;
use crate::core::doctor::{CheckStatus, DiagnosticCheck, DoctorReport};
use crate::core::provider::{Provider, ProviderSelection};
use crate::error::Result;
use crate::render::doctor;
use crate::storage::config::Config;
use std::time::Instant;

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
    let providers = if let Some(provider_args) = &args.provider {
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
    let provider_health =
        check_all_providers_with_timeout(&providers, std::time::Duration::from_secs(args.timeout))
            .await;

    // Build report
    let report = DoctorReport {
        caut_version: env!("CARGO_PKG_VERSION").to_string(),
        caut_git_sha: option_env!("VERGEN_GIT_SHA")
            .unwrap_or("unknown")
            .to_string(),
        config_status,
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
    match Config::load_for_invocation() {
        Ok(_config) => {
            if config_path.exists() {
                DiagnosticCheck {
                    name: "Config".to_string(),
                    status: CheckStatus::Pass {
                        details: Some(format!("{}", config_path.display())),
                    },
                    duration: Some(start.elapsed()),
                }
            } else {
                // Config loaded but using defaults (file doesn't exist)
                DiagnosticCheck {
                    name: "Config".to_string(),
                    status: CheckStatus::Pass {
                        details: Some("Using defaults".to_string()),
                    },
                    duration: Some(start.elapsed()),
                }
            }
        }
        Err(_) => DiagnosticCheck {
            name: "Config".to_string(),
            status: CheckStatus::Fail {
                reason: "Failed to load or validate the configuration file".into(),
                suggestion: Some(format!("Check {}", config_path.display())),
            },
            duration: Some(start.elapsed()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_config_returns_check() {
        let check = check_config();
        assert_eq!(check.name, "Config");
        assert!(check.duration.is_some());
    }
}
