//! JSON arrays consumed by `CodexBar` clients. Native caut JSON has its own envelope.

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::core::models::{CostDailyEntry, CostPayload, ProviderPayload};
use crate::error::{CautError, Result};

type Object = Map<String, Value>;

fn optional<T: Serialize>(object: &mut Object, key: &str, value: Option<&T>) {
    if let Some(value) = value {
        object.insert(key.to_owned(), json!(value));
    }
}

fn usage_row(payload: &ProviderPayload) -> Value {
    let usage = &payload.usage;
    let mut snapshot = Object::from_iter([
        ("primary".into(), json!(usage.primary)),
        ("secondary".into(), json!(usage.secondary)),
        ("tertiary".into(), json!(usage.tertiary)),
        ("updatedAt".into(), json!(usage.updated_at)),
    ]);
    optional(&mut snapshot, "providerCost", usage.provider_cost.as_ref());
    if let Some(identity) = &usage.identity {
        let mut fields = Object::new();
        optional(&mut fields, "accountEmail", identity.account_email.as_ref());
        optional(
            &mut fields,
            "accountOrganization",
            identity.account_organization.as_ref(),
        );
        optional(&mut fields, "loginMethod", identity.login_method.as_ref());
        snapshot.extend(fields.clone());
        fields.insert("providerID".into(), json!(payload.provider));
        snapshot.insert("identity".into(), Value::Object(fields));
    }
    // Additive measurements have no faithful representation in the three legacy windows.
    if !usage.scoped.is_empty() {
        snapshot.insert("scoped".into(), json!(usage.scoped));
    }
    if !usage.balances.is_empty() {
        snapshot.insert("balances".into(), json!(usage.balances));
    }

    let mut row = Object::from_iter([
        ("provider".into(), json!(payload.provider)),
        ("source".into(), json!(payload.source)),
        ("usage".into(), Value::Object(snapshot)),
    ]);
    optional(&mut row, "account", payload.account.as_ref());
    optional(&mut row, "version", payload.version.as_ref());
    optional(&mut row, "status", payload.status.as_ref());
    if let Some(credits) = &payload.credits {
        // Native ledger events lack the service responsible for a CodexBar usage event.
        row.insert(
            "credits".into(),
            json!({"remaining": credits.remaining, "events": [], "updatedAt": credits.updated_at}),
        );
    }
    optional(
        &mut row,
        "antigravityPlanInfo",
        payload.antigravity_plan_info.as_ref(),
    );
    if let Some(dashboard) = &payload.openai_dashboard {
        let mut value = json!(dashboard);
        if let Some(fields) = value.as_object_mut() {
            if let Some(url) = fields.remove("creditsPurchaseUrl") {
                fields.insert("creditsPurchaseURL".into(), url);
            }
            // CodexBar requires service-level credits. Native rows measure dollars or tokens.
            for key in ["creditEvents", "dailyBreakdown", "usageBreakdown"] {
                fields.insert(key.into(), json!([]));
            }
        }
        row.insert("openaiDashboard".into(), value);
    }
    if let Some(cache) = &payload.cache {
        row.insert(
            "cache".into(),
            json!({
                "cachedAt": cache.cached_at,
                "ageSeconds": cache.age_seconds,
                "stale": cache.stale,
                "reason": cache.reason,
            }),
        );
    }
    Value::Object(row)
}

fn incomplete_day(day: &CostDailyEntry) -> bool {
    day.unpriced_tokens().is_some_and(|tokens| tokens > 0)
}

fn cost_row(payload: &CostPayload) -> Value {
    let today = payload.updated_at.date_naive().to_string();
    let mut complete_period = payload
        .totals
        .as_ref()
        .and_then(|totals| totals.unpriced_tokens)
        .is_none_or(|tokens| tokens == 0);
    let mut complete_session = true;
    let daily: Vec<_> = payload
        .daily
        .iter()
        .map(|day| {
            let mut entry = json!(day);
            if incomplete_day(day) {
                complete_period = false;
                if day.date == today {
                    complete_session = false;
                }
                if let Some(fields) = entry.as_object_mut() {
                    fields.remove("totalCost");
                }
            }
            if let Some(models) = &day.model_breakdowns {
                entry["modelBreakdowns"] = Value::Array(
                    models
                        .iter()
                        .filter(|model| model.unpriced_tokens.is_none_or(|tokens| tokens == 0))
                        .filter_map(|model| {
                            model
                                .cost
                                .map(|cost| json!({"modelName": model.model_name, "cost": cost}))
                        })
                        .collect(),
                );
            }
            entry
        })
        .collect();

    let mut row = Object::from_iter([
        ("provider".into(), json!(payload.provider)),
        ("source".into(), json!(payload.source)),
        ("updatedAt".into(), json!(payload.updated_at)),
        ("daily".into(), Value::Array(daily)),
    ]);
    optional(&mut row, "sessionTokens", payload.session_tokens.as_ref());
    optional(
        &mut row,
        "last30DaysTokens",
        payload.last_30_days_tokens.as_ref(),
    );
    if complete_session {
        optional(
            &mut row,
            "sessionCostUSD",
            payload.session_cost_usd.as_ref(),
        );
    }
    if complete_period {
        optional(
            &mut row,
            "last30DaysCostUSD",
            payload.last_30_days_cost_usd.as_ref(),
        );
    }
    if let Some(totals) = &payload.totals {
        let mut value = json!(totals);
        if let Some(fields) = value.as_object_mut() {
            fields.remove("unpricedTokens");
            if !complete_period {
                fields.remove("totalCost");
            }
        }
        row.insert("totals".into(), value);
    }
    Value::Object(row)
}

fn encode(rows: &[Value], pretty: bool) -> Result<String> {
    if pretty {
        serde_json::to_string_pretty(rows)
    } else {
        serde_json::to_string(rows)
    }
    .map_err(|err| CautError::Config(format!("Failed to serialize CodexBar JSON: {err}")))
}

/// Encode usage observations in the `CodexBar` array format.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn usage(payloads: &[ProviderPayload], pretty: bool) -> Result<String> {
    let rows: Vec<_> = payloads.iter().map(usage_row).collect();
    encode(&rows, pretty)
}

/// Encode local cost observations in the `CodexBar` array format.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn cost(payloads: &[CostPayload], pretty: bool) -> Result<String> {
    let rows: Vec<_> = payloads.iter().map(cost_row).collect();
    encode(&rows, pretty)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_preserves_legacy_identity_null_windows_and_dashboard_acronym() {
        let payload: ProviderPayload = serde_json::from_value(json!({
            "provider":"codex", "source":"oauth", "account":"work",
            "usage":{
                "updatedAt":"2026-04-01T09:00:00Z",
                "identity":{"accountEmail":"user@example.org", "accountOrganization":"team",
                            "loginMethod":"pro"}
            },
            "credits":{"remaining":4.0,"updatedAt":"2026-04-01T09:00:00Z",
                       "events":[{"amount":-1.0,"eventType":"usage","timestamp":"2026-04-01T09:00:00Z"}]},
            "openaiDashboard":{"updatedAt":"2026-04-01T09:00:00Z",
                               "dailyBreakdown":[{"date":"2026-04-01","cost":4.0,"tokens":12}],
                               "creditsPurchaseUrl":"https://example.org/billing"},
            "authWarning":"diagnostic, not measurement"
        }))
        .unwrap();
        let row = usage_row(&payload);
        for key in ["primary", "secondary", "tertiary"] {
            assert_eq!(row["usage"].get(key), Some(&Value::Null));
        }
        for key in ["accountEmail", "accountOrganization", "loginMethod"] {
            assert_eq!(row["usage"][key], row["usage"]["identity"][key]);
            assert!(row["usage"][key].is_string());
        }
        assert_eq!(row["usage"]["identity"]["providerID"], "codex");
        assert_eq!(
            row["openaiDashboard"]["creditsPurchaseURL"],
            "https://example.org/billing"
        );
        assert!(row["openaiDashboard"].get("creditsPurchaseUrl").is_none());
        assert!(row.get("authWarning").is_none());
        assert_eq!(row["credits"]["remaining"], 4.0);
        assert_eq!(row["credits"]["events"], json!([]));
        assert_eq!(row["openaiDashboard"]["dailyBreakdown"], json!([]));
        assert_eq!(row["openaiDashboard"]["usageBreakdown"], json!([]));
    }

    #[test]
    fn missing_prices_do_not_turn_subtotals_into_complete_costs() {
        let mut payload: CostPayload = serde_json::from_value(json!({
            "provider":"claude", "source":"local", "updatedAt":"2026-04-02T15:00:00Z",
            "last30DaysTokens":90, "last30DaysCostUsd":1.0, "sessionCostUsd":0.0,
            "daily":[{"date":"2026-04-01","totalTokens":90,"totalCost":1.0,
                      "modelsUsed":["known","unknown"],"modelBreakdowns":[
                          {"modelName":"known","totalTokens":80,"cost":1.0},
                          {"modelName":"unknown","totalTokens":10}
                      ]}],
            "totals":{"totalTokens":90,"totalCost":1.0,"unpricedTokens":10}
        }))
        .unwrap();
        let row = cost_row(&payload);
        assert_eq!(row["sessionCostUSD"], 0.0);
        assert!(row.get("last30DaysCostUSD").is_none());
        assert_eq!(row["totals"]["totalTokens"], 90);
        assert!(row["totals"].get("totalCost").is_none());
        assert!(row["daily"][0].get("totalCost").is_none());
        assert_eq!(row["daily"][0]["modelsUsed"], json!(["known", "unknown"]));
        assert_eq!(
            row["daily"][0]["modelBreakdowns"],
            json!([{"modelName":"known", "cost":1.0}])
        );
        payload.daily[0].date = "2026-04-02".into();
        assert!(cost_row(&payload).get("sessionCostUSD").is_none());
    }
}
