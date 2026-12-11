//! History command implementation.
//!
//! Manages usage history database: pruning old data, showing statistics,
//! displaying usage trends with ASCII/Unicode visualizations, and exporting
//! historical data to JSON or CSV formats.

pub mod anomalies;
mod files;
pub mod patterns;

use std::collections::BTreeSet;
use std::io::{BufWriter, Seek, Write};
use std::path::Path;

use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};

use crate::cli::args::{
    ExportFormat, HistoryCommand, HistoryExportArgs, HistoryPruneArgs, HistoryShowArgs,
    OutputFormat,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::render::human::{HistoryDay, HistoryRenderOptions, render_observed_history_chart};
use crate::storage::history::export::ExportSnapshot;
use crate::storage::{
    AppPaths, Config, DEFAULT_AGGREGATE_RETENTION_DAYS, DEFAULT_DETAILED_RETENTION_DAYS,
    DEFAULT_MAX_SIZE_BYTES, HistoryStore, RetentionPolicy,
};

/// Execute history commands.
///
/// # Errors
/// Returns an error if the history database cannot be opened, or if the
/// requested subcommand (show, prune, stats, export) fails.
pub fn execute(
    cmd: &HistoryCommand,
    format: OutputFormat,
    pretty: bool,
    no_color: bool,
) -> Result<()> {
    match cmd {
        HistoryCommand::Show(args) => execute_show(args, format, pretty, no_color),
        HistoryCommand::Patterns(args) => patterns::execute(args, format, pretty),
        HistoryCommand::Anomalies(args) => anomalies::execute(args, format, pretty),
        HistoryCommand::Prune(args) => execute_prune(args, format, pretty),
        HistoryCommand::Stats => execute_stats(format, pretty),
        HistoryCommand::Export(args) => execute_export(args),
        HistoryCommand::Backup { output } => {
            files::backup(&AppPaths::new().history_db_file(), output)?;
            eprintln!("Saved history database to {}", output.display());
            Ok(())
        }
        HistoryCommand::Repair { output } => execute_repair(output, format, pretty),
    }
}

fn execute_repair(output: &Path, format: OutputFormat, pretty: bool) -> Result<()> {
    let result = files::repair(&AppPaths::new().history_db_file(), output)?;
    let output_path = output.display().to_string();
    match format {
        OutputFormat::Json => {
            let document = serde_json::json!({
                "schemaVersion": "caut.v1",
                "command": "history repair",
                "data": {
                    "output": output_path,
                    "databaseSchemaVersion": result.schema_version,
                    "indexesRebuilt": result.indexes_rebuilt,
                    "sourceUnchanged": true,
                },
            });
            let rendered = if pretty {
                serde_json::to_string_pretty(&document)?
            } else {
                serde_json::to_string(&document)?
            };
            println!("{rendered}");
        }
        OutputFormat::Md | OutputFormat::Human => {
            let heading = if format == OutputFormat::Md {
                "## "
            } else {
                ""
            };
            let output_path =
                crate::cli::accounts::display_text(&output_path, format == OutputFormat::Md);
            println!("{heading}History index recovery");
            println!("Saved verified history copy to {output_path}");
            println!(
                "Rebuilt {} indexes; preserved recorded history and database schema {}.",
                result.indexes_rebuilt, result.schema_version,
            );
            println!("The current history database is unchanged.");
        }
    }
    Ok(())
}

/// Execute the show subcommand - display usage history with trend visualization.
#[allow(clippy::too_many_lines)]
fn execute_show(
    args: &HistoryShowArgs,
    format: OutputFormat,
    _pretty: bool,
    no_color: bool,
) -> Result<()> {
    let paths = AppPaths::new();
    let history_path = paths.history_db_file();

    // Include today and the preceding N-1 UTC dates. Compacted summaries
    // contain complete days and cannot be split at an arbitrary instant.
    let to = Utc::now();
    let from = args
        .days
        .checked_sub(1)
        .and_then(|days| {
            to.date_naive()
                .checked_sub_days(chrono::Days::new(u64::from(days)))
        })
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .ok_or_else(|| {
            CautError::Config(
                "History days must be positive and within the supported date range".into(),
            )
        })?
        .and_utc();

    // Check if database exists
    if !history_path.exists() {
        if args.account.is_some() {
            return Err(CautError::Config(
                "No history accounts have been observed".into(),
            ));
        }
        match format {
            OutputFormat::Json => {
                let output = serde_json::json!({
                    "schemaVersion": "caut.v1",
                    "command": "history show",
                    "data": null,
                    "message": "No history data available. Run `caut usage` to start collecting data."
                });
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
            OutputFormat::Md => {
                println!("# Usage History\n");
                println!("No history data available. Run `caut usage` to start collecting data.");
            }
            OutputFormat::Human => {
                println!("No history data available.");
                println!("Run `caut usage` to start collecting usage data.");
            }
        }
        return Ok(());
    }

    let store = HistoryStore::open(&history_path)?;

    // Parse provider filter
    let providers: Vec<Provider> = if let Some(ref provider_name) = args.provider {
        vec![Provider::from_cli_name(provider_name)?]
    } else {
        Provider::ALL.to_vec()
    };

    // Render options
    let mut options = HistoryRenderOptions::default();
    options.no_color = no_color || format != OutputFormat::Human;
    options.max_width = None;
    options.use_unicode = options.use_unicode && !args.ascii;

    let mut history = Vec::new();
    for provider in providers {
        let days = get_daily_history(&store, provider, args.account.as_deref(), from, to)?;
        if !days.is_empty() {
            history.push((provider, days));
        }
    }
    let heading = |provider: Provider| {
        args.account.as_ref().map_or_else(
            || provider.display_name().to_string(),
            |account| {
                format!(
                    "{} ({})",
                    provider.display_name(),
                    crate::cli::accounts::display_text(account, format == OutputFormat::Md)
                )
            },
        )
    };

    // Handle JSON format
    if format == OutputFormat::Json {
        let mut provider_data = Vec::new();

        for (provider, days) in &history {
            let day_json: Vec<_> = days
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "date": d.label,
                        "avgUsagePct": d.avg_primary_pct,
                        "totalCost": d.total_cost,
                        "hitLimit": d.hit_limit
                    })
                })
                .collect();

            let mut data = serde_json::json!({
                "provider": provider.cli_name(),
                "days": day_json
            });
            if let Some(account) = &args.account {
                data["account"] = serde_json::json!(account);
            }
            provider_data.push(data);
        }

        let output = serde_json::json!({
            "schemaVersion": "caut.v1",
            "command": "history show",
            "data": {
                "period": {
                    "from": from.format("%Y-%m-%d").to_string(),
                    "to": to.format("%Y-%m-%d").to_string(),
                    "days": args.days
                },
                "providers": provider_data
            }
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }

    // Handle Markdown format
    if format == OutputFormat::Md {
        println!("# Usage History\n");
        println!(
            "**Period:** {} to {} ({} days)\n",
            from.format("%Y-%m-%d"),
            to.format("%Y-%m-%d"),
            args.days
        );

        for (provider, days) in &history {
            println!("## {}\n", heading(*provider));
            println!("| Date | Usage % | Cost | Limit Hit |");
            println!("|------|---------|------|-----------|");
            for day in days {
                let cost = day
                    .total_cost
                    .map_or_else(|| "-".to_string(), |c| format!("${c:.2}"));
                let limit = if day.hit_limit { "Yes" } else { "-" };
                let usage = day
                    .avg_primary_pct
                    .map_or_else(|| "-".to_string(), |pct| format!("{pct:.1}%"));
                println!("| {} | {} | {} | {} |", day.label, usage, cost, limit);
            }
            println!();
        }

        if history.is_empty() {
            println!("No usage data found for the specified period.");
        }
        return Ok(());
    }

    // Human format - use the render_observed_history_chart function
    for (provider, days) in &history {
        let chart = render_observed_history_chart(&heading(*provider), days, &options);
        println!("{chart}");
        println!();
    }

    if history.is_empty() {
        println!("No usage data found for the specified period.");
        println!("Run `caut usage` to start collecting usage data.");
    }

    Ok(())
}

/// Get daily history data for a provider, suitable for chart rendering.
fn get_daily_history(
    store: &HistoryStore,
    provider: Provider,
    account: Option<&str>,
    from: chrono::DateTime<Utc>,
    to: chrono::DateTime<Utc>,
) -> Result<Vec<HistoryDay<Option<f64>>>> {
    Ok(store
        .daily_history(provider, account, from, to)?
        .into_iter()
        .map(|day| HistoryDay {
            label: day.date.format("%a %m/%d").to_string(),
            avg_primary_pct: day.average,
            total_cost: day.cost,
            hit_limit: day.maximum.is_some_and(|used| used >= 100.0),
        })
        .collect())
}

/// Execute the prune subcommand.
#[allow(clippy::too_many_lines)]
fn execute_prune(args: &HistoryPruneArgs, format: OutputFormat, pretty: bool) -> Result<()> {
    let paths = AppPaths::new();
    let history_path = paths.history_db_file();

    // Check if database exists
    if !history_path.exists() {
        if format == OutputFormat::Json {
            let output = serde_json::json!({
                "schemaVersion": "caut.v1",
                "command": "history prune",
                "data": null,
                "message": "No history database found"
            });
            if pretty {
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("{}", serde_json::to_string(&output)?);
            }
        } else {
            println!("No history database found at: {}", history_path.display());
            println!("Nothing to prune.");
        }
        return Ok(());
    }

    let store = HistoryStore::open(&history_path)?;

    // Command-line limits override the same policy used by automatic pruning.
    let mut policy = Config::load_for_invocation()?.storage.retention_policy()?;

    if let Some(days) = args.keep_days {
        policy = policy.with_detailed_days(days);
    }

    if let Some(days) = args.keep_aggregates {
        policy = policy.with_aggregate_days(days);
    }

    if let Some(mb) = args.max_size_mb {
        let bytes = mb
            .checked_mul(1024 * 1024)
            .ok_or_else(|| CautError::Config("Maximum history size is too large".to_string()))?;
        policy = policy.with_max_size(bytes);
    }

    // Get pre-prune stats
    let db_size_before = store.get_db_size()?;

    // Execute prune
    let result = store.prune(&policy, args.dry_run)?;

    // Output results
    match format {
        OutputFormat::Json => {
            let output = serde_json::json!({
                "schemaVersion": "caut.v1",
                "command": "history prune",
                "data": {
                    "dryRun": result.dry_run,
                    "detailedDeleted": result.detailed_deleted,
                    "sessionReceiptsDeleted": result.session_receipts_deleted,
                    "aggregatesCreated": result.aggregates_created,
                    "aggregatesDeleted": result.aggregates_deleted,
                    "bytesFreed": result.bytes_freed,
                    "durationMs": result.duration_ms,
                    "sizeLimitTriggered": result.size_limit_triggered,
                    "policy": {
                        "detailedRetentionDays": policy.detailed_retention_days,
                        "aggregateRetentionDays": policy.aggregate_retention_days,
                        "maxSizeBytes": policy.max_size_bytes,
                        "compactionEnabled": policy.compaction_enabled,
                    },
                    "dbSizeBefore": db_size_before,
                    "dbSizeAfter": if result.dry_run { db_size_before } else { store.get_db_size()? },
                }
            });

            if pretty {
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("{}", serde_json::to_string(&output)?);
            }
        }
        OutputFormat::Md => {
            println!("# History Prune Results\n");
            if result.dry_run {
                println!("**Mode:** Dry run (no changes made)\n");
            }
            println!("## Summary\n");
            println!("| Metric | Value |");
            println!("|--------|-------|");
            println!(
                "| Detailed snapshots {} | {} |",
                if result.dry_run {
                    "would be deleted"
                } else {
                    "deleted"
                },
                result.detailed_deleted
            );
            println!(
                "| Session receipts {} | {} |",
                if result.dry_run {
                    "would be deleted"
                } else {
                    "deleted"
                },
                result.session_receipts_deleted
            );
            println!(
                "| Daily aggregates {} | {} |",
                if result.dry_run {
                    "would be created"
                } else {
                    "created"
                },
                result.aggregates_created
            );
            println!(
                "| Old aggregates {} | {} |",
                if result.dry_run {
                    "would be deleted"
                } else {
                    "deleted"
                },
                result.aggregates_deleted
            );
            println!("| Duration | {} ms |", result.duration_ms);
            if !result.dry_run {
                println!("| Bytes freed | {} |", format_bytes(result.bytes_freed));
            }
            println!("\n## Policy\n");
            println!(
                "- Keep detailed snapshots: {}",
                format_retention_days(policy.detailed_retention_days)
            );
            println!(
                "- Keep daily aggregates: {}",
                format_retention_days(policy.aggregate_retention_days)
            );
            println!(
                "- Max database size: {}",
                format_size_limit(policy.max_size_bytes)
            );
            println!("- Compaction enabled: {}", policy.compaction_enabled);
        }
        OutputFormat::Human => {
            if result.dry_run {
                println!("Dry run - no changes made\n");
            }

            println!("History Prune Results");
            println!("---------------------");
            println!(
                "Detailed snapshots {}: {}",
                if result.dry_run {
                    "to delete"
                } else {
                    "deleted"
                },
                result.detailed_deleted
            );
            println!(
                "Session receipts {}: {}",
                if result.dry_run {
                    "to delete"
                } else {
                    "deleted"
                },
                result.session_receipts_deleted
            );
            println!(
                "Daily aggregates {}: {}",
                if result.dry_run {
                    "to create"
                } else {
                    "created"
                },
                result.aggregates_created
            );
            println!(
                "Old aggregates {}: {}",
                if result.dry_run {
                    "to delete"
                } else {
                    "deleted"
                },
                result.aggregates_deleted
            );
            println!("Duration: {} ms", result.duration_ms);

            if !result.dry_run && result.bytes_freed > 0 {
                println!("Bytes freed: {}", format_bytes(result.bytes_freed));
            }

            if result.size_limit_triggered {
                println!(
                    "\nSize limit ({}) was exceeded and triggered additional cleanup.",
                    format_size_limit(policy.max_size_bytes)
                );
            }

            println!("\nPolicy:");
            println!(
                "  Keep detailed snapshots: {}",
                format_retention_days(policy.detailed_retention_days)
            );
            println!(
                "  Keep daily aggregates: {}",
                format_retention_days(policy.aggregate_retention_days)
            );
            println!(
                "  Max database size: {}",
                format_size_limit(policy.max_size_bytes)
            );
            println!("  Compaction enabled: {}", policy.compaction_enabled);
        }
    }

    Ok(())
}

/// Execute the stats subcommand.
fn execute_stats(format: OutputFormat, pretty: bool) -> Result<()> {
    let paths = AppPaths::new();
    let history_path = paths.history_db_file();

    if !history_path.exists() {
        if format == OutputFormat::Json {
            let output = serde_json::json!({
                "schemaVersion": "caut.v1",
                "command": "history stats",
                "data": null,
                "message": "No history database found"
            });
            if pretty {
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("{}", serde_json::to_string(&output)?);
            }
        } else {
            println!("No history database found at: {}", history_path.display());
        }
        return Ok(());
    }

    let store = HistoryStore::open(&history_path)?;
    let db_size = store.get_db_size()?;
    let policy = Config::load_for_invocation()?.storage.retention_policy()?;

    // Count snapshots and aggregates (use raw SQL for efficiency)
    let snapshot_count = count_table(&store, "usage_snapshots")?;
    let aggregate_count = count_table(&store, "daily_aggregates")?;
    let prune_count = count_table(&store, "prune_history")?;

    match format {
        OutputFormat::Json => {
            let output = serde_json::json!({
                "schemaVersion": "caut.v1",
                "command": "history stats",
                "data": {
                    "databasePath": history_path.to_string_lossy(),
                    "databaseSizeBytes": db_size,
                    "snapshotCount": snapshot_count,
                    "aggregateCount": aggregate_count,
                    "pruneHistoryCount": prune_count,
                    "defaults": {
                        "detailedRetentionDays": DEFAULT_DETAILED_RETENTION_DAYS,
                        "aggregateRetentionDays": DEFAULT_AGGREGATE_RETENTION_DAYS,
                        "maxSizeBytes": DEFAULT_MAX_SIZE_BYTES,
                        "compactionEnabled": false,
                    },
                    "policy": {
                        "detailedRetentionDays": policy.detailed_retention_days,
                        "aggregateRetentionDays": policy.aggregate_retention_days,
                        "maxSizeBytes": policy.max_size_bytes,
                        "compactionEnabled": policy.compaction_enabled,
                    },
                }
            });
            if pretty {
                println!("{}", serde_json::to_string_pretty(&output)?);
            } else {
                println!("{}", serde_json::to_string(&output)?);
            }
        }
        OutputFormat::Md => {
            println!("# History Database Statistics\n");
            println!("| Property | Value |");
            println!("|----------|-------|");
            println!("| Database path | `{}` |", history_path.display());
            println!("| Database size | {} |", format_bytes(db_size));
            println!("| Snapshots | {snapshot_count} |");
            println!("| Daily aggregates | {aggregate_count} |");
            println!("| Prune operations | {prune_count} |");
        }
        OutputFormat::Human => {
            println!("History Database Statistics");
            println!("---------------------------");
            println!("Database: {}", history_path.display());
            println!("Size: {}", format_bytes(db_size));
            println!();
            println!("Records:");
            println!("  Snapshots: {snapshot_count}");
            println!("  Daily aggregates: {aggregate_count}");
            println!("  Prune history: {prune_count}");
        }
    }
    render_retention_policy(&policy, format);

    Ok(())
}

/// Render the effective retention settings alongside database statistics.
fn render_retention_policy(policy: &RetentionPolicy, format: OutputFormat) {
    let (heading, prefix, detailed, aggregates) = match format {
        OutputFormat::Json => return,
        OutputFormat::Md => (
            "\n## Retention Policy\n",
            "-",
            "Detailed retention",
            "Aggregate retention",
        ),
        OutputFormat::Human => ("\nRetention policy:", " ", "Detailed", "Aggregates"),
    };
    println!("{heading}");
    println!(
        "{prefix} {detailed}: {}",
        format_retention_days(policy.detailed_retention_days)
    );
    println!(
        "{prefix} {aggregates}: {}",
        format_retention_days(policy.aggregate_retention_days)
    );
    println!(
        "{prefix} Max size: {}",
        format_size_limit(policy.max_size_bytes)
    );
    println!("{prefix} Compaction enabled: {}", policy.compaction_enabled);
}

/// Execute the export subcommand - export history data to JSON or CSV.
fn execute_export(args: &HistoryExportArgs) -> Result<()> {
    let paths = AppPaths::new();
    let history_path = paths.history_db_file();

    // Check if database exists
    if !history_path.exists() {
        return Err(CautError::Config(
            "No history database found. Run `caut usage` to start collecting data.".to_string(),
        ));
    }

    let destination = args
        .output
        .as_deref()
        .map(|output| files::export_destination(&history_path, output))
        .transpose()?;
    let store = HistoryStore::open(&history_path)?;

    // Parse time range
    let to = if let Some(ref until_str) = args.until {
        parse_date_arg(until_str)?
    } else {
        Utc::now()
    };

    let from = if let Some(ref since_str) = args.since {
        parse_date_arg(since_str)?
    } else {
        // Default to all time (1 year ago)
        to - Duration::days(365)
    };

    if from > to {
        return Err(CautError::Config(
            "Start date (--since) must be before end date (--until)".to_string(),
        ));
    }

    // Parse provider filter
    let providers: Vec<Provider> = if let Some(ref provider_name) = args.provider {
        vec![Provider::from_cli_name(provider_name)?]
    } else {
        Provider::ALL.to_vec()
    };

    let count =
        export_selected_history(&store, &providers, from, to, args, destination.as_deref())?;

    // Print summary to stderr if writing to file
    if let Some(ref output_path) = args.output {
        eprintln!("Exported {count} snapshots to {}", output_path.display());
    }

    Ok(())
}

#[cfg(test)]
fn load_export_snapshots(
    store: &HistoryStore,
    providers: &[Provider],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    limit: Option<usize>,
) -> Result<Vec<ExportSnapshot>> {
    store
        .export_snapshots(providers, None, from, to, limit)?
        .collect()
}

fn export_selected_history(
    store: &HistoryStore,
    providers: &[Provider],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    args: &HistoryExportArgs,
    destination: Option<&Path>,
) -> Result<usize> {
    let snapshots =
        store.export_snapshots(providers, args.account.as_deref(), from, to, args.limit)?;
    let mut count = 0;
    let write = |writer: &mut dyn Write| {
        count = match args.format {
            ExportFormat::Json => export_json(writer, snapshots, from, to)?,
            ExportFormat::Csv => export_csv(writer, snapshots)?,
        };
        Ok(())
    };
    if let Some(path) = destination {
        files::write_export(path, write)?;
    } else {
        write_validated_stdout(write, &mut std::io::stdout().lock())?;
    }

    Ok(count)
}

/// A selected corrupt document must not publish even a header to stdout.
/// The spool bounds memory without retaining all decoded observations or JSON.
fn write_validated_stdout(
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
    output: &mut impl Write,
) -> Result<()> {
    let mut spool = tempfile::tempfile()?;
    {
        let mut writer = BufWriter::new(&mut spool);
        write(&mut writer)?;
        writer.flush()?;
    }
    spool.rewind()?;
    std::io::copy(&mut spool, output)?;
    output.flush()?;
    Ok(())
}

/// Parse a date argument (RFC3339 or YYYY-MM-DD format).
fn parse_date_arg(s: &str) -> Result<DateTime<Utc>> {
    // Try RFC3339 first
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }

    // Try YYYY-MM-DD format
    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        let datetime = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| CautError::Config(format!("Invalid date: {s}")))?;
        return Ok(Utc.from_utc_datetime(&datetime));
    }

    Err(CautError::Config(format!(
        "Invalid date format: '{s}'. Use RFC3339 (2026-01-18T12:00:00Z) or YYYY-MM-DD (2026-01-18)."
    )))
}

/// Export snapshots to JSON format.
fn export_json(
    mut writer: impl Write,
    snapshots: impl IntoIterator<Item = Result<ExportSnapshot>>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<usize> {
    write!(
        writer,
        "{{\n  \"schemaVersion\": \"caut.export.v1\",\n  \"exported_at\": \"{}\",\n  \"range\": {{\"start\": \"{}\", \"end\": \"{}\"}},\n  \"snapshots\": [",
        Utc::now().to_rfc3339(),
        from.to_rfc3339(),
        to.to_rfc3339(),
    )?;
    let mut providers = BTreeSet::new();
    let mut count = 0;
    for entry in snapshots {
        let entry = entry?;
        let s = &entry.snapshot;
        providers.insert(s.provider.cli_name());
        if count > 0 {
            write!(writer, ",")?;
        }
        write!(writer, "\n    ")?;
        let value = serde_json::json!({
                "id": s.id,
                "provider": s.provider.cli_name(),
                "fetched_at": s.fetched_at.to_rfc3339(),
                "source": s.source,
                "primary_used_pct": s.primary_used_pct,
                "primary_window_minutes": s.primary_window_minutes,
                "primary_resets_at": s.primary_resets_at.map(|dt| dt.to_rfc3339()),
                "secondary_used_pct": s.secondary_used_pct,
                "secondary_window_minutes": s.secondary_window_minutes,
                "secondary_resets_at": s.secondary_resets_at.map(|dt| dt.to_rfc3339()),
                "tertiary_used_pct": s.tertiary_used_pct,
                "tertiary_window_minutes": s.tertiary_window_minutes,
                "tertiary_resets_at": s.tertiary_resets_at.map(|dt| dt.to_rfc3339()),
                "cost_today_usd": s.cost_today_usd,
                "cost_mtd_usd": s.cost_mtd_usd,
                "credits_remaining": s.credits_remaining,
                "account_email": s.account_email,
                "account_org": s.account_org,
                "fetch_duration_ms": s.fetch_duration_ms,
                "usage": entry.usage.usage,
                "usage_complete": entry.usage.complete,
        });
        serde_json::to_writer(&mut writer, &value)
            .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to write JSON: {e}")))?;
        count += 1;
    }
    let summary = serde_json::json!({
        "total_snapshots": count,
        "providers": providers,
        "date_range_days": (to - from).num_days(),
    });
    write!(writer, "\n  ],\n  \"summary\": ")?;
    serde_json::to_writer(&mut writer, &summary)
        .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to write JSON: {e}")))?;
    writeln!(writer, "\n}}")
        .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to write newline: {e}")))?;
    writer
        .flush()
        .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to flush JSON export: {e}")))?;

    Ok(count)
}

/// Export snapshots to CSV format.
fn export_csv(
    mut writer: impl Write,
    snapshots: impl IntoIterator<Item = Result<ExportSnapshot>>,
) -> Result<usize> {
    // Write CSV header
    writeln!(
        writer,
        "id,provider,fetched_at,source,primary_used_pct,primary_window_minutes,primary_resets_at,\
         secondary_used_pct,secondary_window_minutes,secondary_resets_at,\
         tertiary_used_pct,tertiary_window_minutes,tertiary_resets_at,\
         cost_today_usd,cost_mtd_usd,credits_remaining,account_email,account_org,fetch_duration_ms,\
         usage_complete,usage_json"
    )
    .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to write CSV header: {e}")))?;

    // Write data rows
    let mut count = 0;
    for entry in snapshots {
        let entry = entry?;
        let s = &entry.snapshot;
        let usage_json = serde_json::to_string(&entry.usage.usage)?;
        writeln!(
            writer,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            s.id,
            csv_escape(s.provider.cli_name()),
            s.fetched_at.to_rfc3339(),
            csv_escape(&s.source),
            csv_opt_f64(s.primary_used_pct),
            csv_opt_i32(s.primary_window_minutes),
            csv_opt_datetime(s.primary_resets_at),
            csv_opt_f64(s.secondary_used_pct),
            csv_opt_i32(s.secondary_window_minutes),
            csv_opt_datetime(s.secondary_resets_at),
            csv_opt_f64(s.tertiary_used_pct),
            csv_opt_i32(s.tertiary_window_minutes),
            csv_opt_datetime(s.tertiary_resets_at),
            csv_opt_f64(s.cost_today_usd),
            csv_opt_f64(s.cost_mtd_usd),
            csv_opt_f64(s.credits_remaining),
            csv_opt_str(s.account_email.as_ref()),
            csv_opt_str(s.account_org.as_ref()),
            csv_opt_i64(s.fetch_duration_ms),
            entry.usage.complete,
            csv_escape(&usage_json),
        )
        .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to write CSV row: {e}")))?;
        count += 1;
    }
    writer
        .flush()
        .map_err(|e| CautError::Other(anyhow::anyhow!("Failed to flush CSV export: {e}")))?;

    Ok(count)
}

/// Escape a string for CSV (quote if contains comma, quote, or newline).
fn csv_escape(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Format optional f64 for CSV.
fn csv_opt_f64(v: Option<f64>) -> String {
    v.map_or(String::new(), |n| format!("{n}"))
}

/// Format optional i32 for CSV.
fn csv_opt_i32(v: Option<i32>) -> String {
    v.map_or(String::new(), |n| format!("{n}"))
}

/// Format optional i64 for CSV.
fn csv_opt_i64(v: Option<i64>) -> String {
    v.map_or(String::new(), |n| format!("{n}"))
}

/// Format optional datetime for CSV.
fn csv_opt_datetime(v: Option<DateTime<Utc>>) -> String {
    v.map_or(String::new(), |dt| dt.to_rfc3339())
}

/// Format optional string for CSV with escaping.
fn csv_opt_str(v: Option<&String>) -> String {
    v.map_or(String::new(), |s| csv_escape(s))
}

/// Count rows in a table.
fn count_table(store: &HistoryStore, table: &str) -> Result<i64> {
    store.count_rows(table)
}

fn format_retention_days(days: Option<i64>) -> String {
    days.map_or_else(|| "unlimited".to_string(), |days| format!("{days} days"))
}

fn format_size_limit(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "unlimited".to_string(), format_bytes)
}

/// Format bytes in human-readable form.
#[allow(clippy::cast_precision_loss)] // byte sizes fit comfortably in f64
fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{
        ProviderCostSnapshot, ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot,
    };
    use crate::storage::{MultiAccountDb, NewUsageSnapshot};
    use rusqlite::{Connection, params};
    use tempfile::TempDir;

    fn observed_at() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn scoped_usage() -> UsageSnapshot {
        UsageSnapshot {
            ordinary_usage_allowed: None,
            primary: None,
            secondary: None,
            tertiary: None,
            scoped: vec![ScopedWindow {
                label: "Opus, \"experimental\"".to_string(),
                kind: Some("weekly_scoped".to_string()),
                severity: Some("critical".to_string()),
                is_active: true,
                window: RateWindow {
                    used_percent: 100.0,
                    window_minutes: Some(10_080),
                    resets_at: Some(observed_at() + Duration::days(7)),
                    reset_description: Some("Resets \"soon\", Monday\nUTC".to_string()),
                },
            }],
            balances: Vec::new(),
            provider_cost: None,
            updated_at: observed_at(),
            identity: Some(ProviderIdentity {
                account_email: Some("test@example.com".to_string()),
                account_organization: Some("Research, \"North\"\r\nTeam".to_string()),
                login_method: Some("oauth".to_string()),
            }),
        }
    }

    fn budget_usage() -> UsageSnapshot {
        UsageSnapshot {
            scoped: Vec::new(),
            provider_cost: Some(ProviderCostSnapshot {
                used: 27.5,
                limit: 125.0,
                currency_code: "credits".to_string(),
                period: Some("Monthly, \"team\" allowance".to_string()),
                resets_at: Some(observed_at() + Duration::days(30)),
                updated_at: observed_at() - Duration::seconds(2),
            }),
            updated_at: observed_at() + Duration::minutes(1),
            ..scoped_usage()
        }
    }

    fn sample_exports() -> (Vec<ExportSnapshot>, [UsageSnapshot; 2]) {
        let store = HistoryStore::open_in_memory().unwrap();
        let scoped = scoped_usage();
        let budget = budget_usage();
        store.record_snapshot(&scoped, &Provider::Claude).unwrap();
        store.record_snapshot(&budget, &Provider::Codex).unwrap();
        let snapshots = load_export_snapshots(
            &store,
            &[Provider::Claude, Provider::Codex],
            observed_at() - Duration::hours(1),
            observed_at() + Duration::hours(1),
            None,
        )
        .unwrap();
        (snapshots, [budget, scoped])
    }

    fn parse_csv_records(csv: &str) -> Vec<Vec<String>> {
        let mut characters = csv.chars().peekable();
        let mut records = Vec::new();
        let mut row = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        while let Some(character) = characters.next() {
            match character {
                '"' if quoted && characters.peek() == Some(&'"') => {
                    characters.next();
                    field.push('"');
                }
                '"' => quoted = !quoted,
                ',' if !quoted => row.push(std::mem::take(&mut field)),
                '\n' if !quoted => {
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                }
                other => field.push(other),
            }
        }
        assert!(!quoted, "CSV has an unterminated quoted field");
        assert!(
            field.is_empty() && row.is_empty(),
            "CSV row lacks a terminator"
        );
        records
    }

    fn csv_column(header: &[String], name: &str) -> usize {
        header
            .iter()
            .position(|column| column == name)
            .unwrap_or_else(|| panic!("missing CSV column {name}"))
    }

    #[test]
    fn json_export_round_trips_scoped_and_budget_only_snapshots() {
        let (snapshots, expected) = sample_exports();
        let mut output = Vec::new();
        export_json(
            &mut output,
            snapshots.into_iter().map(Ok),
            observed_at() - Duration::hours(1),
            observed_at() + Duration::hours(1),
        )
        .unwrap();
        let document: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(document["schemaVersion"], "caut.export.v1");
        assert_eq!(document["summary"]["total_snapshots"], 2);
        assert_eq!(
            document["summary"]["providers"],
            serde_json::json!(["claude", "codex"])
        );
        for (row, usage) in document["snapshots"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&expected)
        {
            assert_eq!(row["usage_complete"], true);
            assert_eq!(row["usage"], serde_json::to_value(usage).unwrap());
            assert_eq!(row["source"], "unknown");
            assert!(row["id"].as_i64().unwrap() > 0);
            for field in [
                "primary_used_pct",
                "primary_window_minutes",
                "primary_resets_at",
                "secondary_used_pct",
                "secondary_window_minutes",
                "secondary_resets_at",
                "tertiary_used_pct",
                "tertiary_window_minutes",
                "tertiary_resets_at",
                "cost_today_usd",
                "cost_mtd_usd",
                "credits_remaining",
                "fetch_duration_ms",
            ] {
                assert_eq!(row.get(field), Some(&serde_json::Value::Null));
            }
            let restored: UsageSnapshot = serde_json::from_value(row["usage"].clone()).unwrap();
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(usage).unwrap()
            );
        }
    }

    #[test]
    fn csv_export_round_trips_json_quotes_commas_and_embedded_line_breaks() {
        let (snapshots, expected) = sample_exports();
        let mut output = Vec::new();
        export_csv(&mut output, snapshots.into_iter().map(Ok)).unwrap();
        let records = parse_csv_records(&String::from_utf8(output).unwrap());
        assert_eq!(records.len(), 3);
        assert_eq!(
            records[0],
            [
                "id",
                "provider",
                "fetched_at",
                "source",
                "primary_used_pct",
                "primary_window_minutes",
                "primary_resets_at",
                "secondary_used_pct",
                "secondary_window_minutes",
                "secondary_resets_at",
                "tertiary_used_pct",
                "tertiary_window_minutes",
                "tertiary_resets_at",
                "cost_today_usd",
                "cost_mtd_usd",
                "credits_remaining",
                "account_email",
                "account_org",
                "fetch_duration_ms",
                "usage_complete",
                "usage_json",
            ]
        );
        for (row, usage) in records[1..].iter().zip(&expected) {
            assert_eq!(row.len(), records[0].len());
            assert_eq!(row[csv_column(&records[0], "usage_complete")], "true");
            assert_eq!(
                row[csv_column(&records[0], "account_org")],
                "Research, \"North\"\r\nTeam"
            );
            let restored: UsageSnapshot =
                serde_json::from_str(&row[csv_column(&records[0], "usage_json")]).unwrap();
            assert_eq!(
                serde_json::to_value(restored).unwrap(),
                serde_json::to_value(usage).unwrap()
            );
        }
    }

    #[test]
    fn exports_mark_legacy_snapshots_partial_without_inventing_missing_fields() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("history.sqlite");
        let store = HistoryStore::open(&path).unwrap();
        let connection = Connection::open(&path).unwrap();
        let indexed = NewUsageSnapshot {
            provider: "claude".to_string(),
            fetched_at: observed_at(),
            source: "legacy".to_string(),
            ..NewUsageSnapshot::default()
        }
        .with_primary(40.0, Some(180), Some(observed_at() + Duration::hours(1)))
        .with_identity(Some("legacy@example.com"), None);
        MultiAccountDb::new(&connection)
            .insert_snapshot(&indexed)
            .unwrap();
        let rows = load_export_snapshots(
            &store,
            &[Provider::Claude],
            observed_at() - Duration::hours(1),
            observed_at() + Duration::hours(1),
            None,
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].usage.complete);

        let mut json = Vec::new();
        export_json(
            &mut json,
            rows.iter().cloned().map(Ok),
            observed_at(),
            observed_at(),
        )
        .unwrap();
        let document: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let row = &document["snapshots"][0];
        assert_eq!(row["usage_complete"], false);
        assert_eq!(row["primary_used_pct"], 40.0);
        assert_eq!(row["usage"]["primary"]["usedPercent"], 40.0);
        assert!(row["usage"]["primary"].get("resetDescription").is_none());
        assert!(row["usage"].get("scoped").is_none());
        assert!(row["usage"].get("providerCost").is_none());
        assert!(row["usage"]["identity"].get("loginMethod").is_none());

        let mut csv = Vec::new();
        export_csv(&mut csv, rows.into_iter().map(Ok)).unwrap();
        let records = parse_csv_records(&String::from_utf8(csv).unwrap());
        assert_eq!(
            records[1][csv_column(&records[0], "usage_complete")],
            "false"
        );
        let usage: serde_json::Value =
            serde_json::from_str(&records[1][csv_column(&records[0], "usage_json")]).unwrap();
        assert_eq!(usage, row["usage"]);
    }

    #[test]
    fn corrupt_selected_documents_leave_output_intact_and_unselected_rows_do_not_block() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("history.sqlite");
        let output_path = directory.path().join("export.json");
        let store = HistoryStore::open(&path).unwrap();
        let mut old = scoped_usage();
        old.updated_at -= Duration::minutes(1);
        let old_id = store.record_snapshot(&old, &Provider::Claude).unwrap();
        let valid_id = store
            .record_snapshot(&scoped_usage(), &Provider::Claude)
            .unwrap();
        let other_id = store
            .record_snapshot(&budget_usage(), &Provider::Codex)
            .unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute(
                "UPDATE usage_snapshots SET usage_json = 'corrupt' WHERE id IN (?1, ?2)",
                params![old_id, other_id],
            )
            .unwrap();
        let sentinel = "previous export must survive";
        std::fs::write(&output_path, sentinel).unwrap();
        let mut args = HistoryExportArgs {
            format: ExportFormat::Json,
            output: Some(output_path.clone()),
            since: None,
            until: None,
            provider: Some("claude".to_string()),
            account: None,
            limit: None,
        };
        let from = observed_at() - Duration::hours(1);
        let to = observed_at() + Duration::hours(1);
        for format in [ExportFormat::Json, ExportFormat::Csv] {
            args.format = format;
            assert!(
                export_selected_history(
                    &store,
                    &[Provider::Claude],
                    from,
                    to,
                    &args,
                    args.output.as_deref()
                )
                .is_err()
            );
            assert_eq!(std::fs::read_to_string(&output_path).unwrap(), sentinel);
        }

        let missing_path = directory.path().join("must-not-be-created.json");
        args.output = Some(missing_path.clone());
        assert!(
            export_selected_history(
                &store,
                &[Provider::Claude],
                from,
                to,
                &args,
                args.output.as_deref()
            )
            .is_err()
        );
        assert!(!missing_path.exists());

        args.output = Some(output_path.clone());
        args.format = ExportFormat::Json;
        args.limit = Some(1);
        assert_eq!(
            export_selected_history(
                &store,
                &[Provider::Claude],
                from,
                to,
                &args,
                args.output.as_deref()
            )
            .unwrap(),
            1
        );
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&output_path).unwrap()).unwrap();
        assert_eq!(document["snapshots"][0]["id"], valid_id);

        let filtered =
            load_export_snapshots(&store, &[Provider::Claude], observed_at(), to, None).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].snapshot.id, valid_id);
        assert!(
            load_export_snapshots(&store, &[Provider::Codex], from, to, Some(0))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn export_limit_uses_latest_insertion_when_provider_timestamps_match() {
        let store = HistoryStore::open_in_memory().unwrap();
        store
            .record_snapshot(&scoped_usage(), &Provider::Claude)
            .unwrap();
        let mut latest = scoped_usage();
        latest.scoped[0].window.used_percent = 75.0;
        let id = store.record_snapshot(&latest, &Provider::Claude).unwrap();
        let rows = load_export_snapshots(
            &store,
            &[Provider::Claude],
            observed_at(),
            observed_at(),
            Some(1),
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].snapshot.id, id);
        assert_eq!(
            serde_json::to_value(&rows[0].usage.usage).unwrap(),
            serde_json::to_value(latest).unwrap()
        );
    }

    struct FailsOnFlush;

    impl Write for FailsOnFlush {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("simulated output failure"))
        }
    }

    #[test]
    fn exports_report_buffer_flush_failures() {
        assert!(export_json(FailsOnFlush, [], observed_at(), observed_at()).is_err());
        assert!(export_csv(FailsOnFlush, []).is_err());
    }
}
