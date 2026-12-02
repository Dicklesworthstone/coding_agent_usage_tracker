//! Selected-account history, with one bounded read and explicit missing data.

use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Widget},
};
use serde::Deserialize;

use crate::error::{CautError, Result};

use super::fleet::{AccountKey, display_text};

#[derive(Debug)]
pub(super) struct AccountHistory {
    read_at: DateTime<Utc>,
    until: DateTime<Utc>,
    storage_available: bool,
    days: Vec<HistoryDay>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryDay {
    provider: String,
    date: NaiveDate,
    average_primary_used_percent: Option<f64>,
    maximum_primary_used_percent: Option<f64>,
    cost_usd: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryResponse {
    schema_version: String,
    data_source: String,
    live: bool,
    storage_available: bool,
    generated_at: DateTime<Utc>,
    resolution: String,
    provider: String,
    account: String,
    period: HistoryPeriod,
    data: Vec<HistoryDay>,
    pagination: HistoryPagination,
}

#[derive(Deserialize)]
struct HistoryPeriod {
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    days: u32,
    timezone: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryPagination {
    has_more: bool,
    next_cursor: Option<String>,
}

impl AccountHistory {
    pub(super) fn parse(body: &str, account: &AccountKey) -> Result<Self> {
        let invalid = || CautError::Config("Daemon returned invalid account history".into());
        let response: HistoryResponse = serde_json::from_str(body).map_err(|_| invalid())?;
        let period = response.period;
        if response.schema_version != "caut.v1"
            || response.data_source != "history"
            || response.live
            || response.resolution != "daily"
            || response.provider != account.provider.cli_name()
            || response.account != account.id
            || period.days != 7
            || period.timezone != "UTC"
            || period.from > period.to
            || period.from.time() != chrono::NaiveTime::MIN
            || period
                .to
                .date_naive()
                .signed_duration_since(period.from.date_naive())
                .num_days()
                != 6
            || response.data.len() > 7
            || response.pagination.has_more
            || response.pagination.next_cursor.is_some()
            || (!response.storage_available && !response.data.is_empty())
        {
            return Err(invalid());
        }
        let mut previous = None;
        for day in &response.data {
            if day.provider != response.provider
                || day.date < period.from.date_naive()
                || day.date > period.to.date_naive()
                || previous.is_some_and(|previous| day.date <= previous)
                || [
                    day.average_primary_used_percent,
                    day.maximum_primary_used_percent,
                    day.cost_usd,
                ]
                .into_iter()
                .flatten()
                .any(|value| !value.is_finite() || value < 0.0)
            {
                return Err(invalid());
            }
            previous = Some(day.date);
        }
        let mut rows = response.data.into_iter().peekable();
        let days = (0..7)
            .map(|offset| {
                // Validated endpoints guarantee these seven dates are representable.
                let date = period.from.date_naive() + chrono::Duration::days(offset);
                rows.next_if(|row| row.date == date)
                    .unwrap_or_else(|| HistoryDay {
                        provider: response.provider.clone(),
                        date,
                        average_primary_used_percent: None,
                        maximum_primary_used_percent: None,
                        cost_usd: None,
                    })
            })
            .collect();
        Ok(Self {
            read_at: response.generated_at,
            until: period.to,
            storage_available: response.storage_available,
            days,
        })
    }

    fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(format!(
            "Saved read {} UTC; last day is partial through {} UTC",
            self.read_at.format("%m-%d %H:%M:%S"),
            self.until.format("%H:%M:%S")
        ))];
        if !self.storage_available {
            lines.push(Line::from(
                "History storage is unavailable; measurements are unknown.",
            ));
        }
        let mut trend = vec![Span::raw("Daily primary average: ")];
        for day in &self.days {
            let (bar, color) = bar(day.average_primary_used_percent);
            trend.push(Span::styled(format!("{bar} "), Style::default().fg(color)));
        }
        trend.push(Span::raw(" 0–100%; · unknown"));
        lines.push(Line::from(trend));
        lines.push(Line::from(if width < 60 {
            "UTC day Avg % Peak %      USD"
        } else {
            "UTC date       Avg %   Peak %        USD"
        }));
        for day in &self.days {
            let average = measurement(day.average_primary_used_percent, 1);
            let maximum = measurement(day.maximum_primary_used_percent, 1);
            let cost = measurement(day.cost_usd, 2);
            lines.push(Line::from(if width < 60 {
                format!(
                    "{} {average:>6} {maximum:>6} {cost:>8}",
                    day.date.format("%m-%d")
                )
            } else {
                format!("{} {average:>8} {maximum:>8} {cost:>10}", day.date)
            }));
        }
        lines.push(Line::from(
            "— means no recorded measurement; quota resets can lower usage.",
        ));
        lines.push(Line::from(
            "Primary quota only. Costs are observed daily peaks, not summed polls.",
        ));
        lines
    }
}

fn measurement(value: Option<f64>, precision: usize) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.precision$}"))
}

const fn bar(value: Option<f64>) -> (&'static str, Color) {
    let Some(value) = value else {
        return ("·", Color::DarkGray);
    };
    let glyph = if value < 12.5 {
        "▁"
    } else if value < 25.0 {
        "▂"
    } else if value < 37.5 {
        "▃"
    } else if value < 50.0 {
        "▄"
    } else if value < 62.5 {
        "▅"
    } else if value < 75.0 {
        "▆"
    } else if value < 87.5 {
        "▇"
    } else {
        "█"
    };
    let color = if value >= 100.0 {
        Color::Red
    } else if value >= 80.0 {
        Color::Yellow
    } else {
        Color::Cyan
    };
    (glyph, color)
}

pub(super) struct HistoryState {
    pub(super) key: AccountKey,
    data: Option<AccountHistory>,
    error: Option<String>,
    last_attempt: Option<Instant>,
}

impl HistoryState {
    pub(super) const fn new(key: AccountKey) -> Self {
        Self {
            key,
            data: None,
            error: None,
            last_attempt: None,
        }
    }

    pub(super) fn needs_refresh(&self, interval: Duration) -> bool {
        self.last_attempt.is_none_or(|at| at.elapsed() >= interval)
    }

    pub(super) fn requested(&mut self) {
        self.last_attempt = Some(Instant::now());
    }

    pub(super) const fn invalidate(&mut self) {
        self.last_attempt = None;
    }

    pub(super) fn complete(&mut self, result: Result<AccountHistory>) {
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.error = None;
            }
            Err(error) => self.error = Some(display_text(&error.to_string())),
        }
    }

    pub(super) fn render(&self, label: &str, pending: bool, area: Rect, buf: &mut Buffer) {
        let mut lines = vec![Line::from(format!(
            "Account ID: {}",
            display_text(&self.key.id)
        ))];
        if let Some(error) = &self.error {
            lines.push(Line::styled(
                if self.data.is_some() {
                    "History read failed; showing an older saved read."
                } else {
                    "History unavailable; quota and cost history are unknown."
                },
                Style::default().fg(Color::Yellow),
            ));
            lines.push(Line::from(error.clone()));
        }
        if pending || (self.data.is_none() && self.error.is_none()) {
            lines.push(Line::from("Loading saved history…"));
        }
        if let Some(data) = &self.data {
            lines.extend(data.lines(area.width.saturating_sub(2)));
        }
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(
                        " {} · {} · 7-day history ",
                        self.key.provider.display_name(),
                        label
                    ))
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan)),
            )
            .render(area, buf);
    }
}

#[cfg(test)]
pub(super) fn test_response(account: &AccountKey) -> serde_json::Value {
    serde_json::json!({
        "schemaVersion": "caut.v1", "command": "history",
        "dataSource": "history", "live": false, "storageAvailable": true,
        "generatedAt": "2026-11-30T12:00:00Z", "resolution": "daily",
        "provider": account.provider.cli_name(), "account": account.id,
        "period": {
            "from": "2026-11-24T00:00:00Z", "to": "2026-11-30T12:00:00Z",
            "days": 7, "timezone": "UTC"
        },
        "data": [
            {"provider": account.provider.cli_name(), "date": "2026-11-24",
             "averagePrimaryUsedPercent": 20.0, "maximumPrimaryUsedPercent": 40.0,
             "costUsd": null},
            {"provider": account.provider.cli_name(), "date": "2026-11-26",
             "averagePrimaryUsedPercent": 0.0, "maximumPrimaryUsedPercent": 0.0,
             "costUsd": 0.0},
            {"provider": account.provider.cli_name(), "date": "2026-11-30",
             "averagePrimaryUsedPercent": 80.0, "maximumPrimaryUsedPercent": 100.0,
             "costUsd": 5.75}
        ],
        "pagination": {"limit": 7, "hasMore": false, "nextCursor": null}
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::provider::Provider;
    use serde_json::json;

    fn account() -> AccountKey {
        AccountKey {
            provider: Provider::Claude,
            id: "stable-account".into(),
        }
    }

    fn render(state: &HistoryState, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        state.render("Work", false, area, &mut buffer);
        buffer
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect()
    }

    #[test]
    fn seven_day_view_keeps_missing_days_distinct_from_observed_zero() {
        let key = account();
        let parsed = AccountHistory::parse(&test_response(&key).to_string(), &key).unwrap();
        assert_eq!(parsed.days.len(), 7);
        assert_eq!(parsed.days[1].date.to_string(), "2026-11-25");
        assert!(parsed.days[1].average_primary_used_percent.is_none());
        assert!(parsed.days[0].cost_usd.is_none());
        assert_eq!(measurement(parsed.days[2].cost_usd, 2), "0.00");
        assert_eq!(
            measurement(parsed.days[2].average_primary_used_percent, 1),
            "0.0"
        );
        let mut state = HistoryState::new(key);
        state.complete(Ok(parsed));
        let text = render(&state, 80, 17);
        for expected in [
            "Work",
            "7-day history",
            "2026-11-24",
            "2026-11-25",
            "2026-11-30",
            "5.75",
            "0.00",
            "20.0",
            "—",
            "· unknown",
            "last day is partial",
            "Primary quota only",
            "quota resets",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
        for (width, height) in [(0, 0), (1, 1), (20, 5), (40, 12), (80, 24), (140, 50)] {
            let _ = render(&state, width, height);
        }
    }

    #[test]
    fn history_rejects_wrong_account_period_and_incomplete_or_invalid_data() {
        let key = account();
        for (pointer, value) in [
            ("/account", json!("another-account")),
            ("/provider", json!("codex")),
            ("/schemaVersion", json!("future.v2")),
            ("/live", json!(true)),
            ("/dataSource", json!("live")),
            ("/resolution", json!("snapshots")),
            ("/period/days", json!(30)),
            ("/period/from", json!("2026-11-23T00:00:00Z")),
            ("/period/from", json!("2026-11-24T01:00:00Z")),
            ("/period/timezone", json!("local")),
            ("/pagination/hasMore", json!(true)),
            ("/pagination/nextCursor", json!("unexpected-page")),
            ("/storageAvailable", json!(false)),
            ("/data/0/provider", json!("codex")),
            ("/data/0/date", json!("2026-11-23")),
            ("/data/1/date", json!("2026-11-24")),
            ("/data/2/costUsd", json!(-1)),
            ("/data/0/averagePrimaryUsedPercent", json!(-1)),
        ] {
            let mut body = test_response(&key);
            *body.pointer_mut(pointer).unwrap() = value;
            assert!(
                AccountHistory::parse(&body.to_string(), &key).is_err(),
                "{pointer}"
            );
        }
        assert!(AccountHistory::parse("invalid JSON", &key).is_err());
    }

    #[test]
    fn empty_storage_and_failed_reads_never_become_zero_usage() {
        let key = account();
        let mut body = test_response(&key);
        body["storageAvailable"] = json!(false);
        body["data"] = json!([]);
        let parsed = AccountHistory::parse(&body.to_string(), &key).unwrap();
        assert!(parsed.days.iter().all(|day| day.cost_usd.is_none()));
        let mut state = HistoryState::new(key.clone());
        state.complete(Ok(parsed));
        let empty = render(&state, 90, 20);
        assert!(empty.contains("storage is unavailable"));
        assert!(!empty.contains("0.00"));
        state.complete(AccountHistory::parse(
            &test_response(&key).to_string(),
            &key,
        ));
        state.complete(Err(CautError::Config("connection refused".into())));
        let previous_read = render(&state, 90, 22);
        assert!(previous_read.contains("older saved read"));
        assert!(previous_read.contains("connection refused"));
        assert!(previous_read.contains("5.75"));
        state.complete(AccountHistory::parse(
            &test_response(&key).to_string(),
            &key,
        ));
        assert!(!render(&state, 90, 20).contains("older saved read"));

        let mut unavailable = HistoryState::new(key);
        unavailable.complete(Err(CautError::Config("connection refused".into())));
        let text = render(&unavailable, 80, 17);
        assert!(text.contains("quota and cost history are unknown"));
        assert!(!text.contains("0.0"));
    }
}
