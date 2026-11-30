//! Public provider service status, independent of account and usage data.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::Serialize;

use crate::cli::args::{OutputFormat, StatusArgs};
use crate::core::models::{StatusIndicator, StatusPayload};
use crate::core::provider::{Provider, ProviderSelection};
use crate::core::status::{STATUS_TTL, StatusFetcher};
use crate::error::Result;
use crate::storage::{AppPaths, cache};

#[derive(Serialize)]
struct StatusRow {
    provider: &'static str,
    status: Option<StatusPayload>,
}

/// Fetch and display service health, returning the incident-specific exit code.
///
/// # Errors
/// Returns an error for invalid provider selections or JSON serialization.
pub async fn execute(args: &StatusArgs, format: OutputFormat, pretty: bool) -> Result<u8> {
    let providers = ProviderSelection::from_arg(&args.provider)?.providers();
    let directory = AppPaths::new().cache.join("status");
    let rows = collect(&providers, &directory, args.refresh).await;
    if !args.quiet {
        match format {
            OutputFormat::Json => {
                let json = if pretty {
                    serde_json::to_string_pretty(&rows)?
                } else {
                    serde_json::to_string(&rows)?
                };
                println!("{json}");
            }
            OutputFormat::Human | OutputFormat::Md => print_table(&rows, format),
        }
    }
    Ok(exit_code(&rows))
}

async fn collect(providers: &[Provider], directory: &Path, refresh: bool) -> Vec<StatusRow> {
    let mut statuses = HashMap::new();
    let mut missing = Vec::new();
    let mut urls = HashSet::new();
    for &provider in providers {
        let Some(url) = provider.status_page_url() else {
            continue;
        };
        let path = directory.join(format!("{}-v1.json", provider.cli_name()));
        if !refresh
            && let Ok(Some(status)) = cache::read_if_fresh(&path, STATUS_TTL)
        {
            statuses.insert(provider, status);
        } else {
            urls.insert(url);
            missing.push((provider, url, path));
        }
    }
    if !urls.is_empty() {
        let fetched = StatusFetcher::new().fetch_many(urls).await;
        for (provider, url, path) in missing {
            if let Some(status) = fetched.get(url) {
                if let Err(error) = cache::write(&path, status) {
                    tracing::debug!(%error, "Could not cache public service status");
                }
                statuses.insert(provider, status.clone());
            }
        }
    }
    providers
        .iter()
        .map(|provider| StatusRow {
            provider: provider.cli_name(),
            status: statuses.remove(provider),
        })
        .collect()
}

fn exit_code(rows: &[StatusRow]) -> u8 {
    let mut available = false;
    let mut unknown = false;
    let mut minor = false;
    for status in rows.iter().filter_map(|row| row.status.as_ref()) {
        available = true;
        match status.indicator {
            StatusIndicator::Major | StatusIndicator::Critical => return 2,
            StatusIndicator::Minor | StatusIndicator::Maintenance => minor = true,
            StatusIndicator::Unknown => unknown = true,
            StatusIndicator::None => {}
        }
    }
    if minor {
        1
    } else if unknown || !available {
        3
    } else {
        0
    }
}

fn print_table(rows: &[StatusRow], format: OutputFormat) {
    let markdown = format == OutputFormat::Md;
    if markdown {
        println!("| Provider | Status | Details |");
        println!("| --- | --- | --- |");
    } else {
        println!("{:<14} {:<14} DETAILS", "PROVIDER", "STATUS");
    }
    for row in rows {
        let (indicator, description) = row.status.as_ref().map_or(
            ("Unavailable", "No public status feed configured"),
            |status| {
                (
                    status.indicator.label(),
                    status.description.as_deref().unwrap_or(""),
                )
            },
        );
        let detail: String = description
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        if markdown {
            let detail = detail.replace('|', "\\|");
            println!("| {} | {indicator} | {detail} |", row.provider);
        } else {
            println!("{:<14} {indicator:<14} {detail}", row.provider);
        }
    }
}
