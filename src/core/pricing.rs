//! Pricing data and cost calculation for session usage.
//!
//! This module provides model pricing information and calculates costs from
//! session token usage data parsed by the `session_logs` module.

use crate::core::session_logs::SessionUsage;
use crate::error::{CautError, Result};
use crate::storage::paths::AppPaths;
use chrono::{DateTime, NaiveDate, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

// Start of the month for which the embedded Claude rate table was reviewed.
const BUILTIN_EFFECTIVE_DATE: DateTime<Utc> = DateTime::from_timestamp(1_793_491_200, 0).unwrap();

/// Per-million token pricing for a specific model.
#[derive(Debug, Clone)]
pub struct ModelPricing {
    /// Model identifier (e.g., "claude-3-opus", "gpt-4").
    pub model: String,
    /// Cost per million input tokens (USD).
    pub input_per_million: f64,
    /// Cost per million output tokens (USD).
    pub output_per_million: f64,
    /// Cost per million cache read tokens (USD).
    pub cache_read_per_million: f64,
    /// Cost per million cache creation tokens (USD).
    pub cache_creation_per_million: f64,
    /// Explicit 1-hour cache-write rate, or twice the input rate when absent.
    pub cache_creation_1h_per_million: Option<f64>,
}

impl ModelPricing {
    /// Create a new pricing entry.
    #[must_use]
    pub const fn new(
        _model: &'static str,
        input_per_million: f64,
        output_per_million: f64,
        cache_read_per_million: f64,
        cache_creation_per_million: f64,
    ) -> Self {
        Self {
            model: String::new(), // Will be set via from_static
            input_per_million,
            output_per_million,
            cache_read_per_million,
            cache_creation_per_million,
            cache_creation_1h_per_million: None,
        }
    }

    fn from_static(
        model: &str,
        input_per_million: f64,
        output_per_million: f64,
        cache_read_per_million: f64,
        cache_creation_per_million: f64,
    ) -> Self {
        Self {
            model: model.to_string(),
            input_per_million,
            output_per_million,
            cache_read_per_million,
            cache_creation_per_million,
            cache_creation_1h_per_million: None,
        }
    }

    /// Cost per million 1-hour cache-write tokens. Built-in Claude prices use
    /// twice the base input rate; custom pricing may supply an explicit rate.
    #[must_use]
    pub fn cache_write_1h_per_million(&self) -> f64 {
        self.cache_creation_1h_per_million
            .unwrap_or(self.input_per_million * 2.0)
    }

    /// Calculate cost for given token counts.
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // token counts fit within f64 precision
    pub fn calculate_cost(
        &self,
        input: i64,
        output: i64,
        cache_read: i64,
        cache_creation: i64,
    ) -> TokenCostBreakdown {
        let input_cost = (input as f64 / 1_000_000.0) * self.input_per_million;
        let output_cost = (output as f64 / 1_000_000.0) * self.output_per_million;
        let cache_read_cost = (cache_read as f64 / 1_000_000.0) * self.cache_read_per_million;
        let cache_creation_cost =
            (cache_creation as f64 / 1_000_000.0) * self.cache_creation_per_million;

        TokenCostBreakdown {
            input_cost_usd: input_cost,
            output_cost_usd: output_cost,
            cache_read_cost_usd: cache_read_cost,
            cache_creation_cost_usd: cache_creation_cost,
            total_cost_usd: input_cost + output_cost + cache_read_cost + cache_creation_cost,
        }
    }
}

/// Cost breakdown by token type.
#[derive(Debug, Clone, Default)]
pub struct TokenCostBreakdown {
    pub input_cost_usd: f64,
    pub output_cost_usd: f64,
    pub cache_read_cost_usd: f64,
    pub cache_creation_cost_usd: f64,
    pub total_cost_usd: f64,
}

/// Collection of model pricing data with effective date.
#[derive(Debug, Clone)]
pub struct PricingTable {
    /// Model name to pricing mapping (normalized lowercase).
    models: HashMap<String, ModelPricing>,
    /// Higher rates a model charges when a request's prompt (input plus cache reads and
    /// writes) is over a threshold: canonical model id -> (threshold tokens, pricing).
    long_prompt: HashMap<String, (i64, ModelPricing)>,
    /// Exact family tariffs take precedence over broad pattern rules.
    exact_overrides: BTreeSet<String>,
    overrides: Vec<(Regex, ModelPricing)>,
    /// Complete tariffs applicable only to a concrete returned API service tier.
    service_tiers: BTreeMap<ConfigurableServiceTier, BTreeMap<String, CustomTariff>>,
    /// Authoritative dated tariffs for an exact model family and returned tier.
    historical: HistoricalTariffs,
    /// Identifies the exact user rates used to calculate a cached report.
    pub(crate) override_digest: Option<String>,
    /// When this pricing data became effective.
    pub effective_date: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PricingFile {
    updated_at: Option<NaiveDate>,
    #[serde(default)]
    model: Vec<PricingRule>,
    #[serde(default)]
    models: BTreeMap<String, PricingOverride>,
    #[serde(default)]
    service_tiers: BTreeMap<ConfigurableServiceTier, ServiceTierOverrides>,
    #[serde(default)]
    historical: Vec<HistoricalTariff>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServiceTierOverrides {
    models: BTreeMap<String, PricingOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoricalTariff {
    model: String,
    /// Inclusive UTC date or offset-qualified RFC 3339 timestamp.
    effective_from: String,
    /// Exclusive bound; an omitted bound ends at the next entry, if present.
    effective_until: Option<String>,
    /// Omit for Standard/unspecified returned tiers, as with ordinary models.
    service_tier: Option<ConfigurableServiceTier>,
    rates: PricingOverride,
}

#[derive(Debug, Clone)]
struct DatedTariff {
    start: DateTime<Utc>,
    end: Option<DateTime<Utc>>,
    rates: CustomTariff,
}

type HistoricalTariffs = BTreeMap<(String, Option<ConfigurableServiceTier>), Vec<DatedTariff>>;

fn tariff_boundary(value: &str) -> Result<DateTime<Utc>> {
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Ok(timestamp.with_timezone(&Utc));
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|timestamp| timestamp.and_utc())
        .ok_or_else(|| {
            CautError::Config(format!(
                "Invalid tariff boundary {value:?}; use a UTC YYYY-MM-DD date or an RFC 3339 timestamp with an offset"
            ))
        })
}

fn historical_tariffs(entries: Vec<HistoricalTariff>) -> Result<HistoricalTariffs> {
    let mut timelines = HistoricalTariffs::new();
    for entry in entries {
        let model = pricing_model_name(&entry.model)?;
        let start = tariff_boundary(&entry.effective_from)?;
        let end = entry
            .effective_until
            .as_deref()
            .map(tariff_boundary)
            .transpose()?;
        if end.is_some_and(|end| end <= start) {
            return Err(CautError::Config(format!(
                "Historical tariff for {model} must end after it starts"
            )));
        }
        let rates = CustomTariff::from_override(&model, entry.rates)?;
        timelines
            .entry((model, entry.service_tier))
            .or_default()
            .push(DatedTariff { start, end, rates });
    }
    for ((model, tier), entries) in &mut timelines {
        entries.sort_unstable_by_key(|entry| entry.start);
        for index in 1..entries.len() {
            let start = entries[index].start;
            let previous = &mut entries[index - 1];
            if previous.start == start || previous.end.is_some_and(|end| end > start) {
                return Err(CautError::Config(format!(
                    "Overlapping historical tariffs for {model} ({})",
                    tier.map_or("standard", ConfigurableServiceTier::name)
                )));
            }
            // An open-ended version is superseded by the next version. An
            // explicit earlier end preserves an intentional unpriced gap.
            if previous.end.is_none() {
                previous.end = Some(start);
            }
        }
    }
    Ok(timelines)
}

/// Only concrete observed tiers may select an applicable custom tariff. Keep
/// this configuration type separate from receipt metadata: an unknown or
/// conflicting observation must never become priceable through a catchall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ConfigurableServiceTier {
    Flex,
    Scale,
    Priority,
    Fast,
    Ultrafast,
    Batch,
}

impl ConfigurableServiceTier {
    const fn from_observed(tier: OpenAiServiceTier) -> Option<Self> {
        match tier {
            OpenAiServiceTier::Flex => Some(Self::Flex),
            OpenAiServiceTier::Scale => Some(Self::Scale),
            OpenAiServiceTier::Priority => Some(Self::Priority),
            OpenAiServiceTier::Fast => Some(Self::Fast),
            OpenAiServiceTier::Ultrafast => Some(Self::Ultrafast),
            OpenAiServiceTier::Batch => Some(Self::Batch),
            OpenAiServiceTier::Standard | OpenAiServiceTier::Auto | OpenAiServiceTier::Other => {
                None
            }
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Flex => "flex",
            Self::Scale => "scale",
            Self::Priority => "priority",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
            Self::Batch => "batch",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PricingRule {
    pattern: String,
    input_per_mtok: f64,
    output_per_mtok: f64,
    cache_read_per_mtok: Option<f64>,
    cache_write_per_mtok: Option<f64>,
    cache_write_1h_per_mtok: Option<f64>,
}

/// Each override describes the complete tariff for one normalized model family.
/// Requiring every ordinary rate avoids silently inventing cache discounts for
/// new models or inheriting stale rates when a model's tariff changes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PricingOverride {
    input_per_million: f64,
    output_per_million: f64,
    cache_read_per_million: f64,
    cache_creation_per_million: f64,
    cache_creation_1h_per_million: Option<f64>,
    long_prompt: Option<LongPromptOverride>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LongPromptOverride {
    threshold_tokens: i64,
    input_per_million: f64,
    output_per_million: f64,
    cache_read_per_million: f64,
    cache_creation_per_million: f64,
    cache_creation_1h_per_million: Option<f64>,
}

#[derive(Debug, Clone)]
struct CustomTariff {
    ordinary: ModelPricing,
    long_prompt: Option<(i64, ModelPricing)>,
}

impl CustomTariff {
    fn from_override(model: &str, rates: PricingOverride) -> Result<Self> {
        let ordinary = ModelPricing {
            model: model.to_owned(),
            input_per_million: rates.input_per_million,
            output_per_million: rates.output_per_million,
            cache_read_per_million: rates.cache_read_per_million,
            cache_creation_per_million: rates.cache_creation_per_million,
            cache_creation_1h_per_million: rates.cache_creation_1h_per_million,
        };
        validate_prices(&ordinary)?;
        let long_prompt = if let Some(long) = rates.long_prompt {
            if long.threshold_tokens <= 0 {
                return Err(CautError::Config(format!(
                    "Long-prompt threshold for {model} must be positive"
                )));
            }
            let pricing = ModelPricing {
                model: model.to_owned(),
                input_per_million: long.input_per_million,
                output_per_million: long.output_per_million,
                cache_read_per_million: long.cache_read_per_million,
                cache_creation_per_million: long.cache_creation_per_million,
                cache_creation_1h_per_million: long.cache_creation_1h_per_million,
            };
            validate_prices(&pricing)?;
            Some((long.threshold_tokens, pricing))
        } else {
            None
        };
        Ok(Self {
            ordinary,
            long_prompt,
        })
    }

    fn for_prompt(&self, prompt_tokens: i64) -> &ModelPricing {
        self.long_prompt
            .as_ref()
            .filter(|(threshold, _)| prompt_tokens > *threshold)
            .map_or(&self.ordinary, |(_, pricing)| pricing)
    }
}

fn normalize_overrides(
    models: BTreeMap<String, PricingOverride>,
) -> Result<BTreeMap<String, CustomTariff>> {
    let mut normalized = BTreeMap::new();
    let mut tariffs = BTreeMap::new();
    for (name, rates) in models {
        let model = pricing_model_name(&name)?;
        if let Some(previous) = normalized.insert(model.clone(), name.clone()) {
            return Err(CautError::Config(format!(
                "Duplicate pricing for model family {model}: {previous:?} and {name:?}"
            )));
        }
        let tariff = CustomTariff::from_override(&model, rates)?;
        tariffs.insert(model, tariff);
    }
    Ok(tariffs)
}

fn pricing_model_name(name: &str) -> Result<String> {
    let model = canonical_model_id(name);
    if model.is_empty()
        || model
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(CautError::Config(format!(
            "Invalid pricing model name {name:?}"
        )));
    }
    Ok(model)
}

fn validate_prices(pricing: &ModelPricing) -> Result<()> {
    for (field, rate) in [
        ("input_per_million", pricing.input_per_million),
        ("output_per_million", pricing.output_per_million),
        ("cache_read_per_million", pricing.cache_read_per_million),
        (
            "cache_creation_per_million",
            pricing.cache_creation_per_million,
        ),
        (
            "cache_creation_1h_per_million",
            pricing.cache_write_1h_per_million(),
        ),
    ] {
        if !rate.is_finite() || rate < 0.0 {
            return Err(CautError::Config(format!(
                "Invalid pricing for {}.{field}: rates must be finite and nonnegative",
                pricing.model
            )));
        }
    }
    Ok(())
}

/// Service tier observed on a returned `OpenAI` API response.
///
/// Requested tiers are not evidence of how a response was served. Unknown or
/// conflicting observed tiers stay unpriced until a matching tariff is supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiServiceTier {
    Standard,
    Auto,
    Flex,
    Scale,
    Priority,
    Fast,
    Ultrafast,
    Batch,
    #[serde(other)]
    Other,
}

/// Disjoint token counts of one billable response; output includes reasoning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseTokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    /// Cache writes with the 5-minute TTL (1.25x base input).
    pub cache_write_5m: i64,
    /// Cache writes with the 1-hour TTL (2x base input).
    pub cache_write_1h: i64,
    /// Served in fast mode (`usage.speed == "fast"`): 2x every token rate.
    pub fast: bool,
    /// Pinned to US-only inference (`usage.inference_geo == "us"`): 1.1x every token rate.
    pub us_only_inference: bool,
    /// Actual returned API service tier, if recorded. Absent tiers use standard
    /// API estimates; a requested tier is never copied into this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<OpenAiServiceTier>,
}

impl ResponseTokens {
    /// Every input-side token the request sent: what long-prompt pricing tiers count.
    #[must_use]
    pub const fn prompt_tokens(&self) -> i64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
    }

    /// All billable tokens, counting cached input and reasoning output once.
    #[must_use]
    pub const fn total_tokens(&self) -> i64 {
        self.prompt_tokens().saturating_add(self.output)
    }
}

/// Canonical form of a model id for pricing lookup.
///
/// Lowercases, drops a provider prefix (`anthropic.`, `us.anthropic.`), anything after a
/// Vertex `@` snapshot, a `:` revision or a `[1m]` context tag, a Bedrock `-v1` suffix and a
/// trailing `-YYYYMMDD` snapshot date, so `claude-opus-4-5-20251101`,
/// `us.anthropic.claude-opus-4-5-20251101-v1:0` and `claude-opus-4-5@20251101` all price
/// as `claude-opus-4-5`.
#[must_use]
pub fn canonical_model_id(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    let mut id = lower.as_str();
    if let Some(pos) = id.find("claude-") {
        id = &id[pos..];
    }
    if let Some(model) = id.strip_prefix("models/")
        && model.starts_with("gemini-")
    {
        id = model;
    }
    if let Some(pos) = id.find(['@', ':', '[']) {
        id = &id[..pos];
    }
    if let Some((head, tail)) = id.rsplit_once('-')
        && tail.len() > 1
        && tail.starts_with('v')
        && tail[1..].bytes().all(|b| b.is_ascii_digit())
    {
        id = head;
    }
    if let Some((head, tail)) = id.rsplit_once('-')
        && tail.len() == 8
        && tail.bytes().all(|b| b.is_ascii_digit())
    {
        id = head;
    }
    if id.len() > 11
        && id.as_bytes()[id.len() - 11] == b'-'
        && id
            .get(id.len() - 10..)
            .is_some_and(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok())
    {
        id = &id[..id.len() - 11];
    }
    // These spellings already occur as aliases in the built-in table. Keep
    // them in one family so an override cannot leave an older alias priced at
    // a different tariff simply because exact-match lookup happens first.
    match id {
        "claude-opus-4.5" => "claude-opus-4-5",
        "claude-4-opus" => "claude-opus-4",
        "claude-4-sonnet" => "claude-sonnet-4",
        "claude-3.5-sonnet" => "claude-3-5-sonnet",
        "claude-3.5-haiku" => "claude-3-5-haiku",
        "gpt-5.6" => "gpt-5.6-sol",
        _ => id,
    }
    .to_string()
}

impl Default for PricingTable {
    fn default() -> Self {
        Self::current()
    }
}

impl PricingTable {
    /// Load built-in prices plus `pricing.toml` in caut's config directory.
    /// `CAUT_PRICING_PATH` selects a different file; an explicitly selected
    /// missing file is an error, while an absent default file uses built-ins.
    ///
    /// # Errors
    /// Returns an error for an unreadable or invalid pricing file.
    pub fn configured() -> Result<Self> {
        let explicit = std::env::var_os("CAUT_PRICING_PATH")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        explicit.map_or_else(
            || Self::load(&AppPaths::new().config.join("pricing.toml")),
            |path| {
                Self::report_age("built-in", BUILTIN_EFFECTIVE_DATE.date_naive());
                Self::from_file(&path)
            },
        )
    }

    /// Load a required pricing file over the built-in model table.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or contains invalid rates.
    pub fn from_file(path: &Path) -> Result<Self> {
        let source = std::fs::read_to_string(path).map_err(|error| {
            CautError::Config(format!(
                "Cannot read pricing file {}: {error}",
                path.display()
            ))
        })?;
        Self::parse_file(&source, path)
    }

    fn parse_file(source: &str, path: &Path) -> Result<Self> {
        Self::with_overrides(source).map_err(|error| {
            CautError::Config(format!("Invalid pricing file {}: {error}", path.display()))
        })
    }

    /// Apply complete custom tariffs from TOML. Keys are normalized like model
    /// lookups, so dated and provider-prefixed aliases share the overridden
    /// rates. An override replaces a built-in long-prompt tier too: without a
    /// `long_prompt` section, its ordinary rates apply to every prompt size.
    /// `service_tiers.<tier>.models` supplies separate exact tariffs for concrete
    /// returned API tiers without changing the model's Standard estimate.
    /// `historical` entries select exact tariffs by the response timestamp;
    /// a configured timeline makes uncovered or undated responses unpriced.
    ///
    /// # Errors
    /// Returns an error for unknown fields, incomplete tariffs, duplicate model
    /// families, invalid rates or nonpositive long-prompt thresholds.
    pub fn with_overrides(source: &str) -> Result<Self> {
        let overrides: PricingFile = toml::from_str(source)
            .map_err(|error| CautError::Config(format!("Invalid pricing TOML: {error}")))?;
        let mut table = Self::current();
        for (model, tariff) in normalize_overrides(overrides.models)? {
            // Exact built-in snapshot aliases must not mask a family override.
            table
                .models
                .retain(|name, _| canonical_model_id(name) != model);
            table.models.insert(model.clone(), tariff.ordinary);
            table.exact_overrides.insert(model.clone());
            table.long_prompt.remove(&model);
            if let Some(long) = tariff.long_prompt {
                table.long_prompt.insert(model, long);
            }
        }
        for (tier, rates) in overrides.service_tiers {
            let tariffs = normalize_overrides(rates.models).map_err(|error| {
                CautError::Config(format!(
                    "Invalid {} service-tier pricing: {error}",
                    tier.name()
                ))
            })?;
            table.service_tiers.insert(tier, tariffs);
        }
        for rule in overrides.model {
            let pattern = rule.pattern.trim();
            if pattern.is_empty() {
                return Err(CautError::Config("Empty pricing model pattern".into()));
            }
            let matcher = Regex::new(&format!(r"\A(?:{pattern})\z")).map_err(|error| {
                CautError::Config(format!(
                    "Invalid pricing model pattern {pattern:?}: {error}"
                ))
            })?;
            let pricing = ModelPricing {
                model: pattern.to_owned(),
                input_per_million: rule.input_per_mtok,
                output_per_million: rule.output_per_mtok,
                cache_read_per_million: rule.cache_read_per_mtok.unwrap_or(rule.input_per_mtok),
                cache_creation_per_million: rule
                    .cache_write_per_mtok
                    .unwrap_or(rule.input_per_mtok),
                cache_creation_1h_per_million: rule.cache_write_1h_per_mtok,
            };
            validate_prices(&pricing)?;
            table.overrides.push((matcher, pricing));
        }
        table.historical = historical_tariffs(overrides.historical)?;
        if let Some(updated_at) = overrides.updated_at {
            Self::report_age("user-configured", updated_at);
        }
        table.override_digest = Some(table.fingerprint());
        Ok(table)
    }

    /// Stable identity of all effective rates, excluding the load timestamp.
    /// Cached costs must be recomputed whenever this identity changes.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        let models: BTreeMap<_, _> = self.models.iter().collect();
        let tiers: BTreeMap<_, _> = self.long_prompt.iter().collect();
        for (name, pricing) in models {
            hash.update(name.as_bytes());
            hash.update([0]);
            hash_prices(&mut hash, pricing);
        }
        hash.update(b"\0long_prompt\0");
        for (name, (threshold, pricing)) in tiers {
            hash.update(name.as_bytes());
            hash.update([0]);
            hash.update(threshold.to_le_bytes());
            hash_prices(&mut hash, pricing);
        }
        hash.update(b"\0exact_overrides\0");
        for name in &self.exact_overrides {
            hash.update(name.as_bytes());
            hash.update([0]);
        }
        hash.update(b"\0pattern_overrides\0");
        // Rule order is significant: the first matching pattern wins.
        for (matcher, pricing) in &self.overrides {
            hash.update(matcher.as_str().as_bytes());
            hash.update([0]);
            hash_prices(&mut hash, pricing);
        }
        hash.update(b"\0service_tier_overrides\0");
        for (tier, models) in &self.service_tiers {
            hash.update(tier.name().as_bytes());
            hash.update([0]);
            for (name, tariff) in models {
                hash.update(name.as_bytes());
                hash.update([0]);
                hash_prices(&mut hash, &tariff.ordinary);
                if let Some((threshold, pricing)) = &tariff.long_prompt {
                    hash.update([1]);
                    hash.update(threshold.to_le_bytes());
                    hash_prices(&mut hash, pricing);
                } else {
                    hash.update([0]);
                }
            }
            hash.update([0]);
        }
        hash.update(b"\0historical_tariffs\0");
        for ((model, tier), entries) in &self.historical {
            hash.update(model.as_bytes());
            hash.update([0]);
            hash.update(
                tier.map_or("standard", ConfigurableServiceTier::name)
                    .as_bytes(),
            );
            hash.update([0]);
            for entry in entries {
                hash.update(entry.start.timestamp().to_le_bytes());
                hash.update(entry.start.timestamp_subsec_nanos().to_le_bytes());
                if let Some(end) = entry.end {
                    hash.update([1]);
                    hash.update(end.timestamp().to_le_bytes());
                    hash.update(end.timestamp_subsec_nanos().to_le_bytes());
                } else {
                    hash.update([0]);
                }
                hash_prices(&mut hash, &entry.rates.ordinary);
                if let Some((threshold, pricing)) = &entry.rates.long_prompt {
                    hash.update([1]);
                    hash.update(threshold.to_le_bytes());
                    hash_prices(&mut hash, pricing);
                } else {
                    hash.update([0]);
                }
            }
            hash.update([0]);
        }
        hex::encode(hash.finalize())
    }

    /// Create a pricing table with current pricing.
    ///
    /// Pricing sources:
    /// - Anthropic (Claude API, first-party rates, November 2026):
    ///   <https://platform.claude.com/docs/en/about-claude/pricing>
    /// - `OpenAI` (standard API rates, December 2026):
    ///   <https://developers.openai.com/api/docs/pricing>
    /// - Google Gemini (standard text-token rates): <https://aistudio.google.com/docs/pricing>
    ///
    /// Claude entries are `(input, output, cache read, 5-minute cache write)` per million
    /// tokens; a 1-hour cache write is 2x base input on every Claude model
    /// ([`ModelPricing::cache_write_1h_per_million`]). Dated snapshots and provider-prefixed
    /// ids resolve through [`canonical_model_id`].
    #[must_use]
    #[allow(clippy::too_many_lines)] // one flat rate table reads best in one place
    pub fn current() -> Self {
        let mut models = HashMap::new();
        let mut long_prompt = HashMap::new();

        // Anthropic Claude models (November 2026).
        for (model, input, output, cache_read, cache_write) in [
            ("claude-fable-5-2", 8.0, 40.0, 0.20, 10.0),
            ("claude-mythos-5-2", 8.0, 40.0, 0.20, 10.0),
            ("claude-fable-5-1", 10.0, 50.0, 0.25, 12.5),
            ("claude-mythos-5-1", 10.0, 50.0, 0.25, 12.5),
            ("claude-fable-5", 10.0, 50.0, 1.0, 12.5),
            ("claude-mythos-5", 10.0, 50.0, 1.0, 12.5),
            ("claude-opus-5-5", 4.0, 20.0, 0.20, 5.0),
            ("claude-opus-5", 5.0, 25.0, 0.50, 6.25),
            ("claude-opus-4-8", 5.0, 25.0, 0.50, 6.25),
            ("claude-opus-4-7", 5.0, 25.0, 0.50, 6.25),
            ("claude-opus-4-6", 5.0, 25.0, 0.50, 6.25),
            ("claude-opus-4-5", 5.0, 25.0, 0.50, 6.25),
            ("claude-opus-4-1", 15.0, 75.0, 1.50, 18.75),
            ("claude-opus-4", 15.0, 75.0, 1.50, 18.75),
            ("claude-sonnet-5-5", 2.0, 10.0, 0.10, 2.5),
            ("claude-sonnet-5", 2.0, 10.0, 0.20, 2.5),
            ("claude-sonnet-4-6", 3.0, 15.0, 0.30, 3.75),
            ("claude-sonnet-4-5", 3.0, 15.0, 0.30, 3.75),
            // Claude Haiku 5.5, prompts up to 100,000 tokens (the long-prompt rates follow).
            ("claude-haiku-5-5", 0.10, 0.50, 0.01, 0.125),
            ("claude-haiku-4-5", 1.0, 5.0, 0.10, 1.25),
        ] {
            Self::add_model(&mut models, model, input, output, cache_read, cache_write);
        }
        // A Claude Haiku 5.5 request whose prompt is over 100,000 tokens pays these on
        // every token of that request.
        long_prompt.insert(
            "claude-haiku-5-5".to_string(),
            (
                100_000,
                ModelPricing::from_static("claude-haiku-5-5", 0.50, 2.50, 0.05, 0.625),
            ),
        );

        // Claude Opus 4.5 aliases kept from earlier versions of this table ($5/$25)
        Self::add_model(
            &mut models,
            "claude-opus-4-5-20251101",
            5.0,
            25.0,
            0.5,
            6.25,
        );
        Self::add_model(&mut models, "claude-opus-4.5", 5.0, 25.0, 0.5, 6.25);
        // Claude Opus 4: $15/$75 per million
        Self::add_model(&mut models, "claude-4-opus", 15.0, 75.0, 1.5, 18.75);

        // Claude Sonnet 4: $3/$15 per million
        Self::add_model(
            &mut models,
            "claude-sonnet-4-20250514",
            3.0,
            15.0,
            0.3,
            3.75,
        );
        Self::add_model(&mut models, "claude-sonnet-4", 3.0, 15.0, 0.3, 3.75);
        Self::add_model(&mut models, "claude-4-sonnet", 3.0, 15.0, 0.3, 3.75);

        // Claude 3.5 Sonnet: $3/$15 per million
        Self::add_model(
            &mut models,
            "claude-3-5-sonnet-20241022",
            3.0,
            15.0,
            0.3,
            3.75,
        );
        Self::add_model(&mut models, "claude-3.5-sonnet", 3.0, 15.0, 0.3, 3.75);
        Self::add_model(&mut models, "claude-3-5-sonnet", 3.0, 15.0, 0.3, 3.75);

        // Claude 3 Opus: $15/$75 per million
        Self::add_model(
            &mut models,
            "claude-3-opus-20240229",
            15.0,
            75.0,
            1.5,
            18.75,
        );
        Self::add_model(&mut models, "claude-3-opus", 15.0, 75.0, 1.5, 18.75);

        // Claude 3.5 Haiku: $0.80/$4 per million
        Self::add_model(
            &mut models,
            "claude-3-5-haiku-20241022",
            0.8,
            4.0,
            0.08,
            1.0,
        );
        Self::add_model(&mut models, "claude-3.5-haiku", 0.8, 4.0, 0.08, 1.0);
        Self::add_model(&mut models, "claude-3-5-haiku", 0.8, 4.0, 0.08, 1.0);

        // Claude 3 Haiku: $0.25/$1.25 per million
        Self::add_model(
            &mut models,
            "claude-3-haiku-20240307",
            0.25,
            1.25,
            0.03,
            0.30,
        );
        Self::add_model(&mut models, "claude-3-haiku", 0.25, 1.25, 0.03, 0.30);

        // OpenAI standard API rates (December 2026). These estimate API token
        // costs, not subscription charges or discounted/premium service tiers.
        // https://developers.openai.com/api/docs/pricing
        // Long-context rates apply to the whole response once input exceeds
        // 272,000 tokens, including cached input. The default cache-write rate
        // below is the 30-minute rate for rough session estimates only: native
        // Codex records do not distinguish 30-minute from 12-hour writes, so
        // response_breakdown requires a custom tariff to price those writes.
        for (model, input, output, cached, write) in [
            ("gpt-6.2-astra", 8.0, 40.0, 0.40, 10.0),
            ("gpt-6.2-sol", 2.0, 10.0, 0.10, 2.5),
            ("gpt-6.1-sol", 2.0, 10.0, 0.10, 2.5),
            ("gpt-6.1-terra", 1.0, 5.0, 0.05, 1.25),
            ("gpt-6-astra", 10.0, 50.0, 1.0, 12.5),
            ("gpt-6-sol", 2.0, 10.0, 0.20, 2.5),
            ("gpt-6-luna", 0.10, 0.50, 0.01, 0.125),
            ("gpt-5.6-sol", 5.0, 30.0, 0.50, 6.25),
            ("gpt-5.6-terra", 2.0, 12.0, 0.20, 2.5),
            ("gpt-5.6-luna", 0.20, 1.20, 0.02, 0.25),
            // These older models have no separately published write tariff.
            ("gpt-5.5", 5.0, 30.0, 0.50, 5.0),
            ("gpt-5.4", 2.5, 15.0, 0.25, 2.5),
        ] {
            Self::add_model(&mut models, model, input, output, cached, write);
            long_prompt.insert(
                model.to_string(),
                (
                    272_000,
                    ModelPricing::from_static(
                        model,
                        input * 2.0,
                        output * 1.5,
                        cached * 2.0,
                        write * 2.0,
                    ),
                ),
            );
        }

        // GPT-4o: $2.50/$10 per million
        Self::add_model(&mut models, "gpt-4o", 2.5, 10.0, 1.25, 2.5);
        Self::add_model(&mut models, "gpt-4o-2024-11-20", 2.5, 10.0, 1.25, 2.5);

        // GPT-4o mini: $0.15/$0.60 per million
        Self::add_model(&mut models, "gpt-4o-mini", 0.15, 0.60, 0.075, 0.15);
        Self::add_model(
            &mut models,
            "gpt-4o-mini-2024-07-18",
            0.15,
            0.60,
            0.075,
            0.15,
        );

        // https://developers.openai.com/api/docs/models/gpt-4.1
        Self::add_model(&mut models, "gpt-4.1", 2.0, 8.0, 0.5, 2.0);

        // https://developers.openai.com/api/docs/models/gpt-5
        // https://developers.openai.com/api/docs/models/gpt-5.2
        // https://developers.openai.com/api/docs/models/gpt-5-codex
        // https://developers.openai.com/api/docs/models/gpt-5.2-codex
        Self::add_model(&mut models, "gpt-5", 1.25, 10.0, 0.125, 1.25);
        Self::add_model(&mut models, "gpt-5.2", 1.75, 14.0, 0.175, 1.75);
        Self::add_model(&mut models, "gpt-5-codex", 1.25, 10.0, 0.125, 1.25);
        Self::add_model(&mut models, "gpt-5.2-codex", 1.75, 14.0, 0.175, 1.75);

        // Smaller models and earlier Codex models have no long-context tier.
        // Codex-specific prices: /api/docs/models/{model} on developers.openai.com.
        for (model, input, output, cached) in [
            ("gpt-5.4-mini", 0.75, 4.50, 0.075),
            ("gpt-5.4-nano", 0.20, 1.25, 0.02),
            ("gpt-5.3-codex", 1.75, 14.0, 0.175),
            ("gpt-5.1", 1.25, 10.0, 0.125),
            ("gpt-5.1-codex", 1.25, 10.0, 0.125),
            ("gpt-5.1-codex-max", 1.25, 10.0, 0.125),
            ("gpt-5.1-codex-mini", 0.25, 2.0, 0.025),
            ("gpt-5-mini", 0.25, 2.0, 0.025),
            ("gpt-5-nano", 0.05, 0.40, 0.005),
            ("gpt-4.1-mini", 0.40, 1.60, 0.10),
            ("codex-mini-latest", 1.50, 6.0, 0.375),
            ("o3", 2.0, 8.0, 0.50),
            ("o4-mini", 1.10, 4.40, 0.275),
        ] {
            Self::add_model(&mut models, model, input, output, cached, input);
        }

        // o1 reasoning models
        Self::add_model(&mut models, "o1", 15.0, 60.0, 7.5, 15.0);
        Self::add_model(&mut models, "o1-2024-12-17", 15.0, 60.0, 7.5, 15.0);
        Self::add_model(&mut models, "o1-preview", 15.0, 60.0, 7.5, 15.0);

        // https://developers.openai.com/api/docs/models/o1-mini
        Self::add_model(&mut models, "o1-mini", 1.1, 4.4, 0.55, 1.1);
        Self::add_model(&mut models, "o1-mini-2024-09-12", 1.1, 4.4, 0.55, 1.1);

        // o3-mini
        Self::add_model(&mut models, "o3-mini", 1.1, 4.4, 0.55, 1.1);
        Self::add_model(&mut models, "o3-mini-2025-01-31", 1.1, 4.4, 0.55, 1.1);

        // Google Gemini standard text-token estimates, including thinking output.
        // Session files do not identify audio rates, grounding charges, caching
        // storage time, discounts, or subscription invoices. Those are not inferred.
        // https://aistudio.google.com/docs/pricing
        Self::add_model(&mut models, "gemini-2.0-flash", 0.10, 0.40, 0.025, 0.10);
        Self::add_model(&mut models, "gemini-1.5-pro", 1.25, 5.0, 0.3125, 1.25);
        Self::add_model(&mut models, "gemini-1.5-flash", 0.075, 0.30, 0.01875, 0.075);
        for (model, input, output, cached) in [
            ("gemini-2.5-pro", 1.25, 10.0, 0.125),
            ("gemini-2.5-flash", 0.30, 2.50, 0.03),
            ("gemini-2.5-flash-lite", 0.10, 0.40, 0.01),
            ("gemini-3-pro-preview", 2.0, 12.0, 0.20),
            ("gemini-3-flash-preview", 0.50, 3.0, 0.05),
            ("gemini-3.1-pro-preview", 2.0, 12.0, 0.20),
            ("gemini-3.1-pro-preview-customtools", 2.0, 12.0, 0.20),
            ("gemini-3.1-flash-lite", 0.25, 1.50, 0.025),
            ("gemini-4-carbon", 4.0, 20.0, 0.20),
            ("gemini-4-argon", 4.0, 20.0, 0.20),
            ("gemini-4-neon", 3.0, 15.0, 0.15),
        ] {
            Self::add_model(&mut models, model, input, output, cached, input);
        }
        // The higher tariff applies to the entire request, including cache
        // reads, once its input context exceeds 200,000 tokens.
        for (model, input, output, cached) in [
            ("gemini-2.5-pro", 2.50, 15.0, 0.25),
            ("gemini-3-pro-preview", 4.0, 18.0, 0.40),
            ("gemini-3.1-pro-preview", 4.0, 18.0, 0.40),
            ("gemini-3.1-pro-preview-customtools", 4.0, 18.0, 0.40),
        ] {
            long_prompt.insert(
                model.to_string(),
                (
                    200_000,
                    ModelPricing::from_static(model, input, output, cached, input),
                ),
            );
        }

        Self {
            models,
            long_prompt,
            exact_overrides: BTreeSet::new(),
            overrides: Vec::new(),
            service_tiers: BTreeMap::new(),
            historical: BTreeMap::new(),
            override_digest: None,
            effective_date: BUILTIN_EFFECTIVE_DATE,
        }
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        let table = Self::current();
        Self::report_age("built-in", table.effective_date.date_naive());
        let contents = match std::fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(table),
            Err(error) => {
                return Err(CautError::Config(format!(
                    "Cannot read {}: {error}",
                    path.display()
                )));
            }
        };
        Self::parse_file(&contents, path)
    }

    fn report_age(source: &str, date: NaiveDate) {
        let days = (Utc::now().date_naive() - date).num_days();
        if days > 90 {
            tracing::warn!(source, %date, "Model pricing is over 90 days old; review the rates in pricing.toml");
        } else if days > 30 {
            tracing::info!(source, %date, "Model pricing is over 30 days old");
        }
    }

    fn add_model(
        models: &mut HashMap<String, ModelPricing>,
        model: &str,
        input: f64,
        output: f64,
        cache_read: f64,
        cache_creation: f64,
    ) {
        let pricing = ModelPricing::from_static(model, input, output, cache_read, cache_creation);
        models.insert(model.to_lowercase(), pricing);
    }

    /// Look up pricing for a model by name.
    ///
    /// Model names are normalized to lowercase for matching; a name with no exact entry
    /// is looked up again by its [`canonical_model_id`] (dated snapshots, provider prefixes).
    /// Returns None if the model is not in the pricing table.
    #[must_use]
    pub fn get(&self, model: &str) -> Option<&ModelPricing> {
        self.get_for_prompt(model, 0)
    }

    /// Pricing for one request with `prompt_tokens` of input (including cache reads and
    /// writes): a model's long-prompt rates when the prompt is over its threshold.
    #[must_use]
    pub fn get_for_prompt(&self, model: &str, prompt_tokens: i64) -> Option<&ModelPricing> {
        let id = canonical_model_id(model);
        if self.exact_overrides.contains(&id) {
            if let Some((threshold, pricing)) = self.long_prompt.get(&id)
                && prompt_tokens > *threshold
            {
                return Some(pricing);
            }
            return self.models.get(&id);
        }
        if let Some((_, pricing)) = self
            .overrides
            .iter()
            .find(|(matcher, _)| matcher.is_match(&id))
        {
            return Some(pricing);
        }
        if let Some((threshold, pricing)) = self.long_prompt.get(&id)
            && prompt_tokens > *threshold
        {
            return Some(pricing);
        }
        self.models
            .get(&model.trim().to_lowercase())
            .or_else(|| self.models.get(&id))
    }

    /// API-rate cost in USD without an observation date. A dated tariff requires
    /// [`Self::response_cost_at`]; absent date evidence cannot choose a version.
    #[must_use]
    pub fn response_cost(&self, model: &str, tokens: &ResponseTokens) -> Option<f64> {
        self.response_cost_at(model, tokens, None)
    }

    /// API-rate cost of a response at its recorded event time, or None when the
    /// applicable model, service tier or effective period has no known tariff.
    #[must_use]
    pub fn response_cost_at(
        &self,
        model: &str,
        tokens: &ResponseTokens,
        observed_at: Option<DateTime<Utc>>,
    ) -> Option<f64> {
        self.response_breakdown_at(model, tokens, observed_at)
            .map(|breakdown| breakdown.total_cost_usd)
    }

    /// Per-token cost without date evidence, respecting model, prompt size and cache TTL.
    #[must_use]
    pub fn response_breakdown(
        &self,
        model: &str,
        tokens: &ResponseTokens,
    ) -> Option<TokenCostBreakdown> {
        self.response_breakdown_at(model, tokens, None)
    }

    /// Per-token cost at the response's event time. Historical entries take
    /// precedence only within their exact model family and returned service tier.
    /// Once that timeline is configured, gaps and missing dates stay unpriced.
    #[must_use]
    pub fn response_breakdown_at(
        &self,
        model: &str,
        tokens: &ResponseTokens,
        observed_at: Option<DateTime<Utc>>,
    ) -> Option<TokenCostBreakdown> {
        let tier = match tokens.service_tier {
            None | Some(OpenAiServiceTier::Standard) => None,
            Some(tier) => Some(ConfigurableServiceTier::from_observed(tier)?),
        };
        if !self.historical.is_empty()
            && let Some(entries) = self.historical.get(&(canonical_model_id(model), tier))
        {
            let observed_at = observed_at?;
            let index = entries.partition_point(|entry| entry.start <= observed_at);
            let entry = entries.get(index.checked_sub(1)?)?;
            if entry.end.is_some_and(|end| observed_at >= end) {
                return None;
            }
            return Some(response_breakdown(
                entry.rates.for_prompt(tokens.prompt_tokens()),
                tokens,
            ));
        }
        // A generic model override cannot distinguish standard and priority
        // responses of the same model. Only an exact applicable tier tariff may
        // price other observed tiers; unresolved observations have no fallback.
        if let Some(tier) = tier {
            let tariff = self
                .service_tiers
                .get(&tier)?
                .get(&canonical_model_id(model))?;
            return Some(response_breakdown(
                tariff.for_prompt(tokens.prompt_tokens()),
                tokens,
            ));
        }
        if tokens.cache_write_5m > 0 || tokens.cache_write_1h > 0 {
            let id = canonical_model_id(model);
            let openai = ["gpt-", "codex-", "o1", "o3", "o4"]
                .iter()
                .any(|&prefix| id.starts_with(prefix));
            let custom = self.exact_overrides.contains(&id)
                || self
                    .overrides
                    .iter()
                    .any(|(matcher, _)| matcher.is_match(&id));
            // Codex's cache_write_input_tokens does not identify the retention
            // period. Treating it as a Claude 5-minute write would invent a
            // tariff, and could certify an incomplete budget as safe.
            if openai && !custom {
                return None;
            }
        }
        let pricing = self.get_for_prompt(model, tokens.prompt_tokens())?;
        Some(response_breakdown(pricing, tokens))
    }

    /// Get pricing for a model, falling back to a conservative estimate.
    ///
    /// If the model is unknown, returns mid-tier pricing as a fallback.
    #[must_use]
    pub fn get_or_estimate(&self, model: &str) -> (ModelPricing, bool) {
        let undated_tariff_known = !self.has_dated_standard_tariff(model);
        self.get(model).map_or_else(
            || {
                // Conservative mid-tier estimate for unknown models
                let estimated = ModelPricing::from_static(
                    model, 3.0,  // input: assume Sonnet-tier
                    15.0, // output: assume Sonnet-tier
                    0.3,  // cache read
                    3.75, // cache creation
                );
                (estimated, false)
            },
            |pricing| (pricing.clone(), undated_tariff_known),
        )
    }

    fn has_dated_standard_tariff(&self, model: &str) -> bool {
        self.historical
            .contains_key(&(canonical_model_id(model), None))
    }

    /// Get all known model names.
    #[must_use]
    pub fn known_models(&self) -> Vec<&str> {
        self.models.keys().map(String::as_str).collect()
    }
}

fn hash_prices(hash: &mut Sha256, pricing: &ModelPricing) {
    for rate in [
        pricing.input_per_million,
        pricing.output_per_million,
        pricing.cache_read_per_million,
        pricing.cache_creation_per_million,
        pricing.cache_write_1h_per_million(),
    ] {
        hash.update(rate.to_bits().to_le_bytes());
    }
}

#[allow(clippy::cast_precision_loss)] // token counts fit within f64 precision
fn response_breakdown(pricing: &ModelPricing, tokens: &ResponseTokens) -> TokenCostBreakdown {
    let multiplier =
        if tokens.fast { 2.0 } else { 1.0 } * if tokens.us_only_inference { 1.1 } else { 1.0 };
    let rate = |count: i64, per_million: f64| count as f64 / 1_000_000.0 * per_million * multiplier;
    let input_cost_usd = rate(tokens.input, pricing.input_per_million);
    let output_cost_usd = rate(tokens.output, pricing.output_per_million);
    let cache_read_cost_usd = rate(tokens.cache_read, pricing.cache_read_per_million);
    let cache_creation_cost_usd = rate(tokens.cache_write_5m, pricing.cache_creation_per_million)
        + rate(tokens.cache_write_1h, pricing.cache_write_1h_per_million());
    TokenCostBreakdown {
        input_cost_usd,
        output_cost_usd,
        cache_read_cost_usd,
        cache_creation_cost_usd,
        total_cost_usd: input_cost_usd
            + output_cost_usd
            + cache_read_cost_usd
            + cache_creation_cost_usd,
    }
}

/// Confidence level for cost calculations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostConfidence {
    /// Known model, complete session data.
    High,
    /// Known model but incomplete session or minor estimation.
    Medium,
    /// Unknown model or significant estimation involved.
    Low,
    /// Cannot calculate reliably.
    Unknown,
}

impl CostConfidence {
    /// Get a human-readable description.
    #[must_use]
    pub const fn description(&self) -> &'static str {
        match self {
            Self::High => "accurate",
            Self::Medium => "estimated",
            Self::Low => "rough estimate",
            Self::Unknown => "unknown",
        }
    }
}

/// Calculated cost for a session.
#[derive(Debug, Clone)]
pub struct SessionCost {
    /// Total cost in USD.
    pub total_usd: f64,
    /// Portion of the total priced with fallback rates for unknown models.
    pub fallback_cost_usd: f64,
    /// Cost breakdown by token type.
    pub breakdown: TokenCostBreakdown,
    /// Primary model used (most expensive or most tokens).
    pub model: String,
    /// Confidence in the calculation.
    pub confidence: CostConfidence,
    /// Whether the model pricing was known.
    pub model_known: bool,
}

/// Usage and attributed spend for one model in a detailed session report.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SessionModelCost {
    pub responses: usize,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub total_cost_usd: f64,
    pub fallback_cost_usd: f64,
}

impl SessionModelCost {
    fn add(&mut self, tokens: ResponseTokens, cost: f64, known: bool) {
        self.responses += 1;
        self.input_tokens = self.input_tokens.saturating_add(tokens.input);
        self.output_tokens = self.output_tokens.saturating_add(tokens.output);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(tokens.cache_read);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(tokens.cache_write_5m)
            .saturating_add(tokens.cache_write_1h);
        self.total_cost_usd += cost;
        if !known {
            self.fallback_cost_usd += cost;
        }
    }
}

/// Calculator for session costs.
pub struct SessionCostCalculator {
    pricing: PricingTable,
}

impl Default for SessionCostCalculator {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionCostCalculator {
    /// Create a calculator with current pricing.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pricing: PricingTable::current(),
        }
    }

    /// Create a calculator with custom pricing table.
    #[must_use]
    pub const fn with_pricing(pricing: PricingTable) -> Self {
        Self { pricing }
    }

    /// Calculate cost for a session.
    #[must_use]
    pub fn calculate(&self, usage: &SessionUsage) -> SessionCost {
        self.calculate_with_models(usage, None)
    }

    pub(crate) fn calculate_with_models(
        &self,
        usage: &SessionUsage,
        models: Option<&mut BTreeMap<String, SessionModelCost>>,
    ) -> SessionCost {
        if !usage.responses.is_empty() {
            return self.calculate_responses(usage, models);
        }

        // Determine the primary model (most expensive or first found)
        let primary_model = self.select_primary_model(usage);

        // Get pricing (known or estimated)
        let (pricing, model_known) = self.pricing.get_or_estimate(&primary_model);
        // Aggregate-only records cannot locate any represented model's tokens
        // within a dated tariff, even when a different model sets the estimate.
        let model_known = model_known
            && !usage
                .models_used
                .iter()
                .any(|model| self.pricing.has_dated_standard_tariff(model));

        // Calculate token costs
        let breakdown = pricing.calculate_cost(
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        );

        // Determine confidence level
        let confidence = self.calculate_confidence(usage, model_known);

        SessionCost {
            total_usd: breakdown.total_cost_usd,
            fallback_cost_usd: if model_known {
                0.0
            } else {
                breakdown.total_cost_usd
            },
            breakdown,
            model: primary_model,
            confidence,
            model_known,
        }
    }

    fn calculate_responses(
        &self,
        usage: &SessionUsage,
        mut models: Option<&mut BTreeMap<String, SessionModelCost>>,
    ) -> SessionCost {
        let mut breakdown = TokenCostBreakdown::default();
        let mut model_known = true;
        let mut fallback_cost_usd = 0.0;
        for response in &usage.responses {
            let priced = self.pricing.response_breakdown_at(
                &response.model,
                &response.tokens,
                response.timestamp,
            );
            let known = priced.is_some();
            let cost = priced.unwrap_or_else(|| {
                model_known = false;
                let (estimate, _) = self.pricing.get_or_estimate(&response.model);
                let cost = response_breakdown(&estimate, &response.tokens);
                fallback_cost_usd += cost.total_cost_usd;
                cost
            });
            if let Some(rows) = models.as_deref_mut() {
                rows.entry(response.model.clone()).or_default().add(
                    response.tokens,
                    cost.total_cost_usd,
                    known,
                );
            }
            breakdown.input_cost_usd += cost.input_cost_usd;
            breakdown.output_cost_usd += cost.output_cost_usd;
            breakdown.cache_read_cost_usd += cost.cache_read_cost_usd;
            breakdown.cache_creation_cost_usd += cost.cache_creation_cost_usd;
            breakdown.total_cost_usd += cost.total_cost_usd;
        }
        let confidence = if usage.responses.iter().all(|r| r.tokens.total_tokens() == 0) {
            CostConfidence::Unknown
        } else if !model_known {
            CostConfidence::Low
        } else if usage.responses.iter().all(|r| r.timestamp.is_some()) {
            CostConfidence::High
        } else {
            CostConfidence::Medium
        };
        SessionCost {
            total_usd: breakdown.total_cost_usd,
            fallback_cost_usd,
            breakdown,
            model: self.select_primary_model(usage),
            confidence,
            model_known,
        }
    }

    /// Select the primary model from a session.
    fn select_primary_model(&self, usage: &SessionUsage) -> String {
        // If no models recorded, use unknown
        if usage.models_used.is_empty() {
            return "unknown".to_string();
        }

        // If only one model, use it
        if usage.models_used.len() == 1 {
            return usage.models_used.iter().next().unwrap().clone();
        }

        // For multiple models, prefer the most expensive known model
        let mut best_model = None;
        let mut best_output_rate = 0.0;

        for model in &usage.models_used {
            if let Some(pricing) = self.pricing.get(model)
                && pricing.output_per_million > best_output_rate
            {
                best_output_rate = pricing.output_per_million;
                best_model = Some(model.clone());
            }
        }

        // Fall back to first model if none were priced
        best_model.unwrap_or_else(|| usage.models_used.iter().next().unwrap().clone())
    }

    /// Determine confidence level for a calculation.
    fn calculate_confidence(&self, usage: &SessionUsage, model_known: bool) -> CostConfidence {
        // Unknown model = low confidence
        if !model_known {
            return CostConfidence::Low;
        }

        // No tokens = unknown
        if usage.input_tokens == 0 && usage.output_tokens == 0 {
            return CostConfidence::Unknown;
        }

        // Multiple unknown models mixed with known = medium
        let known_count = usage
            .models_used
            .iter()
            .filter(|m| self.pricing.get(m).is_some())
            .count();

        if known_count < usage.models_used.len() {
            return CostConfidence::Medium;
        }

        // Complete session with timestamps = high
        if usage.started_at.is_some() && usage.ended_at.is_some() {
            return CostConfidence::High;
        }

        // Known model but incomplete session = medium
        CostConfidence::Medium
    }

    /// Get the underlying pricing table.
    #[must_use]
    pub const fn pricing(&self) -> &PricingTable {
        &self.pricing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_float_eq;
    use crate::core::session_logs::ResponseProject;
    use std::collections::HashSet;

    fn historical_rates(
        model: &str,
        from: &str,
        until: Option<&str>,
        tier: Option<&str>,
        rate: f64,
    ) -> String {
        let until = until.map_or_else(String::new, |value| {
            format!("effective_until = {value:?}\n")
        });
        let tier = tier.map_or_else(String::new, |value| format!("service_tier = {value:?}\n"));
        format!(
            "\n[[historical]]\nmodel = {model:?}\neffective_from = {from:?}\n{until}{tier}\
             [historical.rates]\ninput_per_million = {rate}\noutput_per_million = {rate}\n\
             cache_read_per_million = {rate}\ncache_creation_per_million = {rate}\n\
             cache_creation_1h_per_million = {rate}\n"
        )
    }

    fn historical_time(value: &str) -> DateTime<Utc> {
        value.parse().unwrap()
    }

    #[test]
    fn historical_tariffs_use_event_time_and_canonical_model_boundaries() {
        let old = historical_rates("GPT-5.6", "2026-11-01", None, None, 2.0);
        let new = historical_rates("gpt-5.6-sol", "2026-12-01", None, None, 4.0);
        // Configuration order does not choose the applicable version.
        let table = PricingTable::with_overrides(&format!("{new}{old}")).unwrap();
        let tokens = ResponseTokens {
            input: 1_000_000,
            ..ResponseTokens::default()
        };
        for (at, expected) in [
            ("2026-11-01T00:00:00Z", 2.0),
            ("2026-11-30T23:59:59.999999999Z", 2.0),
            ("2026-12-01T00:00:00Z", 4.0),
            ("2027-01-01T00:00:00Z", 4.0),
        ] {
            assert_float_eq!(
                table
                    .response_cost_at("gpt-5.6-sol-2026-12-01", &tokens, Some(historical_time(at)))
                    .unwrap(),
                expected
            );
        }
        assert!(
            table
                .response_cost_at(
                    "gpt-5.6",
                    &tokens,
                    Some(historical_time("2026-10-31T23:59:59Z"))
                )
                .is_none()
        );
        assert!(table.response_cost("gpt-5.6", &tokens).is_none());
        assert!(table.response_cost("gpt-4o", &tokens).is_some());
    }

    #[test]
    fn historical_gaps_never_fall_back_to_current_or_pattern_rates() {
        let old = historical_rates("gpt-4o", "2026-11-01", Some("2026-11-10"), None, 2.0);
        let new = historical_rates("gpt-4o", "2026-11-12", Some("2026-12-01"), None, 4.0);
        let table = PricingTable::with_overrides(&format!(
            "[[model]]\npattern = 'gpt-.*'\ninput_per_mtok = 99\noutput_per_mtok = 99\n{old}{new}"
        ))
        .unwrap();
        let tokens = ResponseTokens {
            input: 1_000_000,
            ..ResponseTokens::default()
        };
        for at in [
            "2026-10-31T23:59:59Z",
            "2026-11-10T00:00:00Z",
            "2026-11-11T12:00:00Z",
            "2026-12-01T00:00:00Z",
        ] {
            assert!(
                table
                    .response_cost_at("gpt-4o", &tokens, Some(historical_time(at)))
                    .is_none(),
                "{at}"
            );
        }
        assert!(table.response_cost("gpt-4o", &tokens).is_none());
        let aggregate = make_usage(1_000_000, 0, &["gpt-4o"]);
        let estimate = SessionCostCalculator::with_pricing(table).calculate(&aggregate);
        assert!(!estimate.model_known);
        assert_eq!(estimate.confidence, CostConfidence::Low);
        assert_float_eq!(estimate.total_usd, estimate.fallback_cost_usd);
    }

    #[test]
    fn aggregate_mixed_models_cannot_hide_a_non_primary_dated_tariff() {
        let source = historical_rates("gpt-4o", "2026-11-01", None, None, 2.0);
        let table = PricingTable::with_overrides(&source).unwrap();
        let usage = make_usage(1_000_000, 100_000, &["gpt-4o", "claude-3-opus"]);
        let estimate = SessionCostCalculator::with_pricing(table).calculate(&usage);
        assert_eq!(estimate.model, "claude-3-opus");
        assert!(!estimate.model_known);
        assert_eq!(estimate.confidence, CostConfidence::Low);
        assert!(estimate.total_usd > 0.0);
        assert_float_eq!(estimate.total_usd, estimate.fallback_cost_usd);
    }

    #[test]
    fn historical_service_tiers_have_independent_timelines_and_cache_tariffs() {
        let standard = historical_rates("gpt-4o", "2026-11-01", None, None, 2.0);
        let priority = historical_rates("gpt-4o", "2026-11-15", None, Some("priority"), 7.0);
        let table = PricingTable::with_overrides(&format!("{standard}{priority}")).unwrap();
        let mut tokens = ResponseTokens {
            input: 200_000,
            output: 300_000,
            cache_read: 400_000,
            cache_write_5m: 100_000,
            ..ResponseTokens::default()
        };
        let at = Some(historical_time("2026-11-20T12:00:00Z"));
        assert_float_eq!(table.response_cost_at("gpt-4o", &tokens, at).unwrap(), 2.0);
        tokens.service_tier = Some(OpenAiServiceTier::Priority);
        assert_float_eq!(table.response_cost_at("gpt-4o", &tokens, at).unwrap(), 7.0);
        assert!(
            table
                .response_cost_at(
                    "gpt-4o",
                    &tokens,
                    Some(historical_time("2026-11-10T12:00:00Z"))
                )
                .is_none()
        );
        for tier in [
            OpenAiServiceTier::Flex,
            OpenAiServiceTier::Auto,
            OpenAiServiceTier::Other,
        ] {
            tokens.service_tier = Some(tier);
            assert!(table.response_cost_at("gpt-4o", &tokens, at).is_none());
        }
    }

    #[test]
    fn historical_long_prompt_and_response_modifiers_apply_within_the_selected_version() {
        let rates = historical_rates("claude-opus-5-5", "2026-11-01", None, None, 2.0);
        let table = PricingTable::with_overrides(&format!(
            "{rates}[historical.rates.long_prompt]\nthreshold_tokens = 1000000\n\
             input_per_million = 4\noutput_per_million = 4\n\
             cache_read_per_million = 4\ncache_creation_per_million = 4\n\
             cache_creation_1h_per_million = 4\n"
        ))
        .unwrap();
        let at = Some(historical_time("2026-11-20T12:00:00Z"));
        let mut tokens = ResponseTokens {
            input: 500_000,
            cache_write_1h: 500_000,
            ..ResponseTokens::default()
        };
        assert_float_eq!(
            table
                .response_cost_at("claude-opus-5-5", &tokens, at)
                .unwrap(),
            2.0
        );
        tokens.input += 1;
        tokens.fast = true;
        tokens.us_only_inference = true;
        assert_float_eq!(
            table
                .response_cost_at("claude-opus-5-5", &tokens, at)
                .unwrap(),
            4.000_004 * 2.0 * 1.1,
            1e-10
        );
    }

    #[test]
    fn historical_pricing_rejects_ambiguous_intervals_and_invalid_boundaries() {
        let first = historical_rates("gpt-5.6", "2026-11-01", Some("2026-12-01"), None, 2.0);
        for second in [
            historical_rates("gpt-5.6-sol", "2026-11-01", None, None, 4.0),
            historical_rates("gpt-5.6-sol", "2026-11-30", None, None, 4.0),
        ] {
            assert!(PricingTable::with_overrides(&format!("{first}{second}")).is_err());
        }
        for (from, until) in [
            ("2026-11-01", Some("2026-11-01")),
            ("2026-11-02", Some("2026-11-01")),
            ("2026-02-30", None),
            ("2026-11-01T12:00:00", None),
            ("2026-11-01", Some("tomorrow")),
        ] {
            let source = historical_rates("gpt-4o", from, until, None, 1.0);
            assert!(PricingTable::with_overrides(&source).is_err(), "{source}");
        }
        for tier in ["standard", "default", "auto", "other", "unexpected"] {
            assert!(
                PricingTable::with_overrides(&historical_rates(
                    "gpt-4o",
                    "2026-11-01",
                    None,
                    Some(tier),
                    1.0
                ))
                .is_err()
            );
        }
    }

    #[test]
    fn historical_fingerprint_tracks_effective_rates_and_normalized_intervals() {
        let first = historical_rates("gpt-5.6", "2026-11-01", None, None, 2.0);
        let second = historical_rates("gpt-5.6-sol", "2026-12-01", None, None, 4.0);
        let table = PricingTable::with_overrides(&format!("{first}{second}")).unwrap();
        let equivalent = historical_rates(
            "GPT-5.6-SOL-2026-11-01",
            "2026-10-31T20:00:00-04:00",
            Some("2026-12-01T00:00:00Z"),
            None,
            2.0,
        );
        assert_eq!(
            table.fingerprint(),
            PricingTable::with_overrides(&format!("{second}{equivalent}"))
                .unwrap()
                .fingerprint()
        );
        for changed in [
            second.replace("2026-12-01", "2026-12-02"),
            second.replace("= 4", "= 5"),
            historical_rates("gpt-5.6-sol", "2026-12-01", None, Some("priority"), 4.0),
        ] {
            assert_ne!(
                table.fingerprint(),
                PricingTable::with_overrides(&format!("{first}{changed}"))
                    .unwrap()
                    .fingerprint()
            );
        }
    }

    #[test]
    fn gemini_prices_include_cached_input_and_thinking_output() {
        let table = PricingTable::current();
        let tokens = ResponseTokens {
            input: 800,
            cache_read: 200,
            output: 150,
            ..ResponseTokens::default()
        };
        assert_float_eq!(
            table
                .response_cost("models/gemini-2.5-flash", &tokens)
                .unwrap(),
            0.000_621,
            1e-12
        );
        assert_float_eq!(
            table
                .response_cost("gemini-3-pro-preview", &tokens)
                .unwrap(),
            0.003_44,
            1e-12
        );
        assert_float_eq!(
            table.response_cost("gemini-4-neon", &tokens).unwrap(),
            0.004_68,
            1e-12
        );
        assert!(
            table
                .response_cost("gemini-unknown-new-model", &tokens)
                .is_none()
        );
    }

    #[test]
    fn gemini_long_context_rates_use_each_responses_full_prompt() {
        let table = PricingTable::current();
        let mut tokens = ResponseTokens {
            input: 150_000,
            cache_read: 50_000,
            output: 1_000,
            ..ResponseTokens::default()
        };
        assert_float_eq!(
            table.response_cost("gemini-2.5-pro", &tokens).unwrap(),
            0.203_75,
            1e-12
        );
        tokens.cache_read += 1;
        assert_float_eq!(
            table.response_cost("gemini-2.5-pro", &tokens).unwrap(),
            0.402_500_25,
            1e-12
        );
        assert_float_eq!(
            table
                .response_cost("models/gemini-3.1-pro-preview", &tokens)
                .unwrap(),
            0.638_000_4,
            1e-12
        );
        let custom = PricingTable::with_overrides(
            r#"[models."gemini-2.5-pro"]
input_per_million = 1.0
output_per_million = 2.0
cache_read_per_million = 0.1
cache_creation_per_million = 1.0
"#,
        )
        .unwrap();
        assert_float_eq!(
            custom.response_cost("gemini-2.5-pro", &tokens).unwrap(),
            0.157_000_1,
            1e-12
        );
    }

    #[test]
    fn user_rates_override_snapshots_and_long_prompt_tiers_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pricing.toml");
        std::fs::write(
            &path,
            r#"
updated_at = "2026-11-01"
[[model]]
pattern = "claude-haiku-5-5"
input_per_mtok = 4.0
output_per_mtok = 6.0
cache_read_per_mtok = 0.5
cache_write_per_mtok = 5.0
[[model]]
pattern = "claude-haiku-.*"
input_per_mtok = 2.0
output_per_mtok = 3.0
"#,
        )
        .unwrap();
        let table = PricingTable::load(&path).unwrap();
        let tokens = ResponseTokens {
            input: 1_000_000,
            cache_read: 1_000_000,
            output: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..ResponseTokens::default()
        };
        let cost = table.response_cost("us.anthropic.claude-haiku-5-5-20261101-v1:0", &tokens);
        assert_eq!(cost, Some(23.5));
        assert_eq!(
            table.response_cost("claude-haiku-future", &tokens),
            Some(13.0)
        );
        assert!(table.get("custom-unknown").is_none());
        assert!(table.get("gpt-4o").is_some());
    }

    #[test]
    fn malformed_rates_are_rejected_as_configuration_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pricing.toml");
        for (pattern, rate) in [
            ("", "1.0"),
            ("[", "1.0"),
            ("model", "nan"),
            ("model", "-2.0"),
        ] {
            std::fs::write(&path, format!(
                "[[model]]\npattern = '{pattern}'\ninput_per_mtok = {rate}\noutput_per_mtok = 1.0"
            )).unwrap();
            let error = PricingTable::load(&path).unwrap_err().to_string();
            assert!(error.contains("pricing.toml"), "{error}");
        }
    }

    const CUSTOM_RATES: &str = r#"
[models."claude-custom-model"]
input_per_million = 2.0
output_per_million = 4.0
cache_read_per_million = 0.5
cache_creation_per_million = 3.0
cache_creation_1h_per_million = 7.0
"#;

    #[test]
    fn exact_tariffs_take_precedence_while_pattern_order_and_cache_ttl_are_preserved() {
        let broad = r#"
[[model]]
pattern = "claude-.*"
input_per_mtok = 10.0
output_per_mtok = 20.0
cache_write_1h_per_mtok = 7.0
"#;
        let narrow = r#"
[[model]]
pattern = "claude-team-model"
input_per_mtok = 5.0
output_per_mtok = 10.0
"#;
        let table =
            PricingTable::with_overrides(&format!("{broad}{narrow}{CUSTOM_RATES}")).unwrap();
        assert_float_eq!(
            table
                .get("claude-custom-model-20261130")
                .unwrap()
                .input_per_million,
            2.0
        );
        assert_float_eq!(
            table.get("claude-team-model").unwrap().input_per_million,
            10.0
        );
        assert_float_eq!(
            table
                .get("claude-team-model")
                .unwrap()
                .cache_write_1h_per_million(),
            7.0
        );
        let reordered =
            PricingTable::with_overrides(&format!("{narrow}{broad}{CUSTOM_RATES}")).unwrap();
        assert_float_eq!(
            reordered
                .get("claude-team-model")
                .unwrap()
                .input_per_million,
            5.0
        );
        assert_ne!(table.fingerprint(), reordered.fingerprint());
        let annotated =
            PricingTable::with_overrides(&format!("# reviewed\n{broad}{narrow}{CUSTOM_RATES}"))
                .unwrap();
        assert_eq!(table.override_digest, annotated.override_digest);
        let changed = PricingTable::with_overrides(&format!(
            "{}{}{CUSTOM_RATES}",
            broad.replace("7.0", "8.0"),
            narrow
        ))
        .unwrap();
        assert_ne!(table.override_digest, changed.override_digest);
    }

    #[test]
    fn custom_prices_cover_every_token_type_and_session_costs() {
        let table = PricingTable::with_overrides(CUSTOM_RATES).unwrap();
        let tokens = ResponseTokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 200_000,
            cache_write_5m: 50_000,
            cache_write_1h: 10_000,
            ..ResponseTokens::default()
        };
        let cost = table
            .response_breakdown("us.anthropic.claude-custom-model-20261130-v1:0", &tokens)
            .unwrap();
        assert!((cost.total_cost_usd - 2.72).abs() < 1e-12);
        assert!((cost.cache_creation_cost_usd - 0.22).abs() < 1e-12);
        let mut usage = make_usage(1_000_000, 100_000, &["claude-custom-model"]);
        usage
            .responses
            .push(crate::core::session_logs::SessionResponse {
                timestamp: Some(Utc::now()),
                model: "claude-custom-model".into(),
                tokens,
                project: ResponseProject::default(),
                dedup_key: None,
                dedup_aliases: Vec::new(),
            });
        let session = SessionCostCalculator::with_pricing(table).calculate(&usage);
        assert!((session.total_usd - 2.72).abs() < 1e-12);
        assert_float_eq!(session.fallback_cost_usd, 0.0);
        assert!(session.model_known);
        assert_eq!(session.confidence, CostConfidence::High);
    }

    #[test]
    fn family_overrides_replace_exact_snapshot_aliases_and_old_tiers() {
        let table =
            PricingTable::with_overrides(&CUSTOM_RATES.replace("claude-custom-model", "GPT-4O"))
                .unwrap();
        for model in ["gpt-4o", "GPT-4O-2024-11-20", " gpt-4o-2026-11-30 "] {
            assert_float_eq!(table.get(model).unwrap().input_per_million, 2.0);
        }
        assert_float_eq!(table.get("gpt-4o-mini").unwrap().input_per_million, 0.15);

        for (canonical, alias) in [
            ("claude-opus-4-5", "claude-opus-4.5"),
            ("claude-opus-4", "claude-4-opus"),
            ("claude-sonnet-4", "claude-4-sonnet"),
            ("claude-3-5-sonnet", "claude-3.5-sonnet"),
            ("claude-3-5-haiku", "claude-3.5-haiku"),
        ] {
            let table = PricingTable::with_overrides(
                &CUSTOM_RATES.replace("claude-custom-model", canonical),
            )
            .unwrap();
            assert_float_eq!(table.get(alias).unwrap().input_per_million, 2.0);
        }

        let table = PricingTable::with_overrides(
            &CUSTOM_RATES.replace("claude-custom-model", "claude-haiku-5-5"),
        )
        .unwrap();
        assert_float_eq!(
            table
                .get_for_prompt("claude-haiku-5-5", 200_000)
                .unwrap()
                .input_per_million,
            2.0
        );
    }

    #[test]
    fn configured_long_prompts_use_per_response_boundaries_and_cache_ttl() {
        let source = format!(
            r#"{CUSTOM_RATES}
[models."claude-custom-model".long_prompt]
threshold_tokens = 1000
input_per_million = 6
output_per_million = 12
cache_read_per_million = 1.5
cache_creation_per_million = 9
cache_creation_1h_per_million = 21
"#
        );
        let table = PricingTable::with_overrides(&source).unwrap();
        let mut tokens = ResponseTokens {
            input: 500,
            cache_read: 200,
            cache_write_5m: 200,
            cache_write_1h: 100,
            output: 100,
            ..ResponseTokens::default()
        };
        assert!(
            (table.response_cost("claude-custom-model", &tokens).unwrap() - 0.0028).abs() < 1e-12
        );
        tokens.input += 1;
        assert!(
            (table
                .response_cost("claude-custom-model@20261130", &tokens)
                .unwrap()
                - 0.008_406)
                .abs()
                < 1e-12
        );
        tokens.fast = true;
        tokens.us_only_inference = true;
        let expected = 0.008_406 * 2.2;
        assert!(
            (table.response_cost("claude-custom-model", &tokens).unwrap() - expected).abs() < 1e-12
        );
    }

    #[test]
    fn invalid_or_ambiguous_custom_prices_are_rejected() {
        for source in [
            "[unknown]\ninput_per_million=1".to_string(),
            "[models.test]\ninput_per_million=1".to_string(),
            CUSTOM_RATES.replace("2.0", "-1.0"),
            CUSTOM_RATES.replace("2.0", "nan"),
            CUSTOM_RATES.replace("2.0", "inf"),
            CUSTOM_RATES.replace("cache_read_per_million", "cache_read_per_millon"),
            CUSTOM_RATES.replace("claude-custom-model", "   "),
            format!(
                "{CUSTOM_RATES}{}",
                CUSTOM_RATES.replace("claude-custom-model", "CLAUDE-CUSTOM-MODEL-20261130")
            ),
            format!(
                "{CUSTOM_RATES}\n[models.\"claude-custom-model\".long_prompt]\nthreshold_tokens=0\ninput_per_million=2\noutput_per_million=4\ncache_read_per_million=0.5\ncache_creation_per_million=3"
            ),
        ] {
            assert!(PricingTable::with_overrides(&source).is_err(), "{source}");
        }
        let free = CUSTOM_RATES.replace("2.0", "0").replace("4.0", "0");
        assert!(PricingTable::with_overrides(&free).is_ok());
    }

    #[test]
    fn pricing_fingerprint_tracks_effective_rates_not_load_time_or_comments() {
        let first = PricingTable::with_overrides(CUSTOM_RATES).unwrap();
        let equivalent =
            PricingTable::with_overrides(&format!("# comment\n{CUSTOM_RATES}")).unwrap();
        assert_eq!(first.fingerprint(), equivalent.fingerprint());
        assert_ne!(first.fingerprint(), PricingTable::current().fingerprint());
        for changed in [
            CUSTOM_RATES.replace("2.0", "2.1"),
            CUSTOM_RATES.replace("7.0", "7.1"),
        ] {
            assert_ne!(
                first.fingerprint(),
                PricingTable::with_overrides(&changed)
                    .unwrap()
                    .fingerprint()
            );
        }
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("pricing.toml");
        assert!(PricingTable::from_file(&file).is_err());
        std::fs::write(&file, CUSTOM_RATES).unwrap();
        assert_eq!(
            first.fingerprint(),
            PricingTable::from_file(&file).unwrap().fingerprint()
        );
        std::fs::write(&file, "[models.bad]\ninput_per_million=-1").unwrap();
        assert!(
            PricingTable::from_file(&file)
                .unwrap_err()
                .to_string()
                .contains("pricing.toml")
        );
    }

    fn make_usage(input: i64, output: i64, models: &[&str]) -> SessionUsage {
        SessionUsage {
            session_id: "test".to_string(),
            project_path: None,
            started_at: Some(Utc::now()),
            ended_at: Some(Utc::now()),
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            models_used: models.iter().map(|s| (*s).to_string()).collect(),
            message_count: 1,
            responses: Vec::new(),
        }
    }

    #[test]
    fn pricing_table_has_claude_models() {
        let table = PricingTable::current();
        assert!(table.get("claude-3-opus").is_some());
        assert!(table.get("claude-3.5-sonnet").is_some());
        assert!(table.get("claude-opus-4.5").is_some());
    }

    #[test]
    fn pricing_table_has_openai_models() {
        let table = PricingTable::current();
        assert!(table.get("gpt-4o").is_some());
        assert!(table.get("gpt-4o-mini").is_some());
        assert!(table.get("o1").is_some());
    }

    #[test]
    fn pricing_is_case_insensitive() {
        let table = PricingTable::current();
        assert!(table.get("CLAUDE-3-OPUS").is_some());
        assert!(table.get("GPT-4O").is_some());
    }

    #[test]
    fn unknown_model_returns_estimate() {
        let table = PricingTable::current();
        let (pricing, known) = table.get_or_estimate("totally-fake-model");
        assert!(!known);
        assert!(pricing.input_per_million > 0.0);
    }

    #[test]
    fn calculate_cost_for_claude_opus() {
        let calc = SessionCostCalculator::new();
        let usage = make_usage(1_000_000, 100_000, &["claude-3-opus"]);
        let cost = calc.calculate(&usage);

        // 1M input @ $15/M = $15.00
        // 100K output @ $75/M = $7.50
        // Total = $22.50
        assert!((cost.total_usd - 22.5).abs() < 0.01);
        assert_eq!(cost.confidence, CostConfidence::High);
        assert!(cost.model_known);
    }

    #[test]
    fn calculate_cost_for_gpt4o() {
        let calc = SessionCostCalculator::new();
        let usage = make_usage(500_000, 200_000, &["gpt-4o"]);
        let cost = calc.calculate(&usage);

        // 500K input @ $2.50/M = $1.25
        // 200K output @ $10/M = $2.00
        // Total = $3.25
        assert!((cost.total_usd - 3.25).abs() < 0.01);
        assert_eq!(cost.confidence, CostConfidence::High);
    }

    #[test]
    fn calculate_cost_with_cache_tokens() {
        let calc = SessionCostCalculator::new();
        let mut usage = make_usage(100_000, 50_000, &["claude-3.5-sonnet"]);
        usage.cache_read_tokens = 200_000;
        usage.cache_creation_tokens = 50_000;
        let cost = calc.calculate(&usage);

        // 100K input @ $3/M = $0.30
        // 50K output @ $15/M = $0.75
        // 200K cache read @ $0.30/M = $0.06
        // 50K cache creation @ $3.75/M = $0.1875
        // Total = ~$1.2975
        assert!(cost.total_usd > 1.0);
        assert!(cost.total_usd < 2.0);
    }

    #[test]
    fn unknown_model_gives_low_confidence() {
        let calc = SessionCostCalculator::new();
        let usage = make_usage(100_000, 50_000, &["mystery-model-xyz"]);
        let cost = calc.calculate(&usage);

        assert_eq!(cost.confidence, CostConfidence::Low);
        assert!(!cost.model_known);
        assert!(cost.total_usd > 0.0);
    }

    #[test]
    fn empty_usage_gives_unknown_confidence() {
        let calc = SessionCostCalculator::new();
        let usage = make_usage(0, 0, &["claude-3-opus"]);
        let cost = calc.calculate(&usage);

        assert_eq!(cost.confidence, CostConfidence::Unknown);
        assert!((cost.total_usd - 0.0).abs() < 0.0001);
    }

    #[test]
    fn multiple_models_selects_most_expensive() {
        let calc = SessionCostCalculator::new();
        let usage = make_usage(100_000, 50_000, &["claude-3-haiku", "claude-3-opus"]);
        let cost = calc.calculate(&usage);

        // Should select opus as primary (most expensive)
        assert!(cost.model.contains("opus"));
    }

    #[test]
    fn no_models_uses_unknown() {
        let calc = SessionCostCalculator::new();
        let usage = SessionUsage {
            session_id: "test".to_string(),
            project_path: None,
            started_at: Some(Utc::now()),
            ended_at: Some(Utc::now()),
            input_tokens: 100_000,
            output_tokens: 50_000,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            models_used: HashSet::new(),
            message_count: 1,
            responses: Vec::new(),
        };
        let cost = calc.calculate(&usage);

        assert_eq!(cost.model, "unknown");
        assert!(!cost.model_known);
    }

    #[test]
    fn canonical_model_id_strips_snapshots_and_provider_prefixes() {
        for (raw, expected) in [
            ("claude-opus-5-5", "claude-opus-5-5"),
            ("claude-sonnet-4-5-20250929", "claude-sonnet-4-5"),
            (
                "us.anthropic.claude-opus-4-5-20251101-v1:0",
                "claude-opus-4-5",
            ),
            (
                "anthropic.claude-haiku-4-5-20251001-v1:0",
                "claude-haiku-4-5",
            ),
            ("claude-opus-4-5@20251101", "claude-opus-4-5"),
            ("claude-opus-4-6[1m]", "claude-opus-4-6"),
            ("  Claude-Fable-5-2  ", "claude-fable-5-2"),
            ("gpt-4o", "gpt-4o"),
        ] {
            assert_eq!(canonical_model_id(raw), expected, "{raw}");
        }
    }

    #[test]
    fn current_claude_models_are_priced_by_dated_and_prefixed_ids() {
        let table = PricingTable::current();
        let opus_55 = table.get("claude-opus-5-5").expect("Opus 5.5");
        assert!((opus_55.input_per_million - 4.0).abs() < 1e-9);
        assert!((opus_55.output_per_million - 20.0).abs() < 1e-9);
        assert!((opus_55.cache_read_per_million - 0.20).abs() < 1e-9);

        // Opus 4.5 is $5/$25, not the Opus 4.1 price.
        let opus_45 = table
            .get("us.anthropic.claude-opus-4-5-20251101-v1:0")
            .expect("Opus 4.5 via Bedrock id");
        assert!((opus_45.input_per_million - 5.0).abs() < 1e-9);
        assert!((opus_45.output_per_million - 25.0).abs() < 1e-9);

        let sonnet = table
            .get("claude-sonnet-4-6-20260217")
            .expect("dated Sonnet 4.6");
        assert!((sonnet.output_per_million - 15.0).abs() < 1e-9);
        assert!(table.get("claude-fable-5-2").is_some());
        assert!(table.get("claude-haiku-5-5").is_some());
    }

    #[test]
    fn response_cost_prices_cache_ttls_fast_mode_and_us_inference() {
        let table = PricingTable::current();
        let tokens = ResponseTokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            ..ResponseTokens::default()
        };
        // Opus 5.5: $4 + $20 + $0.20 + $5 + $8.
        let base = table.response_cost("claude-opus-5-5", &tokens).unwrap();
        assert!((base - 37.2).abs() < 1e-9, "{base}");

        let fast = ResponseTokens {
            fast: true,
            ..tokens
        };
        let fast_cost = table.response_cost("claude-opus-5-5", &fast).unwrap();
        assert!((fast_cost - 74.4).abs() < 1e-9, "{fast_cost}");

        let us = ResponseTokens {
            us_only_inference: true,
            ..tokens
        };
        let us_cost = table.response_cost("claude-opus-5-5", &us).unwrap();
        assert!((us_cost - 40.92).abs() < 1e-9, "{us_cost}");

        assert!(table.response_cost("claude-imaginary-9", &tokens).is_none());
    }

    #[test]
    fn haiku_5_5_long_prompts_use_the_higher_rates() {
        let table = PricingTable::current();
        let short = ResponseTokens {
            input: 100_000,
            output: 1_000,
            ..ResponseTokens::default()
        };
        // 100,000 x $0.10 + 1,000 x $0.50 (per million).
        let short_cost = table.response_cost("claude-haiku-5-5", &short).unwrap();
        assert!((short_cost - 0.0105).abs() < 1e-12, "{short_cost}");

        // One cache-read token tips the prompt over 100,000: every token pays the
        // long-prompt rates ($0.50 input, $2.50 output, $0.05 cache read).
        let long = ResponseTokens {
            cache_read: 1,
            ..short
        };
        let long_cost = table.response_cost("claude-haiku-5-5", &long).unwrap();
        let expected = 100_000.0 * 0.50 / 1e6 + 1_000.0 * 2.50 / 1e6 + 0.05 / 1e6;
        assert!((long_cost - expected).abs() < 1e-12, "{long_cost}");
    }

    #[test]
    fn model_pricing_calculates_correctly() {
        let pricing = ModelPricing::from_static("test", 10.0, 50.0, 1.0, 12.5);
        let breakdown = pricing.calculate_cost(2_000_000, 500_000, 100_000, 50_000);

        // 2M input @ $10/M = $20
        // 500K output @ $50/M = $25
        // 100K cache read @ $1/M = $0.10
        // 50K cache creation @ $12.5/M = $0.625
        // Total = $45.725
        assert!((breakdown.total_cost_usd - 45.725).abs() < 0.001);
    }

    #[test]
    fn openai_snapshots_use_verified_standard_rates() {
        let table = PricingTable::current();
        for (model, input, output, cached) in [
            ("gpt-4.1-2025-04-14", 2.0, 8.0, 0.5),
            ("gpt-5", 1.25, 10.0, 0.125),
            ("gpt-5-codex", 1.25, 10.0, 0.125),
            ("gpt-5.2", 1.75, 14.0, 0.175),
            ("gpt-5.2-codex", 1.75, 14.0, 0.175),
            ("gpt-5.3-codex", 1.75, 14.0, 0.175),
            ("gpt-5.4-2026-03-05", 2.5, 15.0, 0.25),
            ("gpt-5.4-mini-2026-03-17", 0.75, 4.50, 0.075),
            ("gpt-5.4-nano", 0.20, 1.25, 0.02),
            ("gpt-5.5-2026-04-23", 5.0, 30.0, 0.50),
            ("gpt-5.6", 5.0, 30.0, 0.50),
            ("gpt-5.6-sol", 5.0, 30.0, 0.50),
            ("gpt-5.6-terra", 2.0, 12.0, 0.20),
            ("gpt-5.6-luna", 0.20, 1.20, 0.02),
            ("gpt-6-astra", 10.0, 50.0, 1.0),
            ("gpt-6-sol", 2.0, 10.0, 0.20),
            ("gpt-6-luna", 0.10, 0.50, 0.01),
            ("gpt-6.1-sol", 2.0, 10.0, 0.10),
            ("gpt-6.1-terra", 1.0, 5.0, 0.05),
            ("gpt-6.2-astra", 8.0, 40.0, 0.40),
            ("gpt-6.2-sol", 2.0, 10.0, 0.10),
            ("gpt-5.1-codex", 1.25, 10.0, 0.125),
            ("gpt-5.1-codex-max", 1.25, 10.0, 0.125),
            ("gpt-5.1-codex-mini", 0.25, 2.0, 0.025),
            ("codex-mini-latest", 1.50, 6.0, 0.375),
            ("o1-mini-2024-09-12", 1.10, 4.40, 0.55),
            ("o3", 2.0, 8.0, 0.50),
            ("o4-mini-2025-04-16", 1.10, 4.40, 0.275),
        ] {
            let price = table.get(model).unwrap();
            assert!((price.input_per_million - input).abs() < 1e-12);
            assert!((price.output_per_million - output).abs() < 1e-12);
            assert!((price.cache_read_per_million - cached).abs() < 1e-12);
        }
        assert_eq!(canonical_model_id("unknown-model-ééé"), "unknown-model-ééé");
    }

    #[test]
    fn openai_long_context_prices_each_full_prompt_including_cache_reads() {
        let table = PricingTable::current();
        let short = ResponseTokens {
            input: 172_000,
            cache_read: 100_000,
            output: 1_000,
            ..ResponseTokens::default()
        };
        // Exactly 272K input tokens pays the short rate despite additional output.
        assert_float_eq!(
            table.response_cost("gpt-6.2-sol", &short).unwrap(),
            0.364,
            1e-12
        );
        // A single cache hit over the boundary raises every input and output rate.
        let long = ResponseTokens {
            cache_read: 100_001,
            ..short
        };
        assert_float_eq!(
            table.response_cost("gpt-6.2-sol", &long).unwrap(),
            0.723_000_2,
            1e-12
        );
        assert_float_eq!(
            table.response_cost("gpt-6.2-astra", &long).unwrap(),
            2.892_000_8,
            1e-12
        );
        assert_float_eq!(
            table.response_cost("gpt-5.6", &long).unwrap(),
            1.865_001,
            1e-12
        );
        // Smaller models do not inherit another family's long-context surcharge.
        assert_float_eq!(
            table.response_cost("gpt-5.4-mini", &long).unwrap(),
            0.141_000_075,
            1e-12
        );
    }

    #[test]
    fn openai_cache_writes_require_an_explicit_tariff() {
        let table = PricingTable::current();
        let tokens = ResponseTokens {
            input: 1_000,
            output: 100,
            cache_read: 400,
            cache_write_5m: 50,
            ..ResponseTokens::default()
        };
        for model in [
            "gpt-6.2-sol",
            "gpt-5.6",
            "gpt-4o",
            "o1",
            "o3",
            "o4-mini",
            "codex-mini-latest",
        ] {
            assert!(table.response_cost(model, &tokens).is_none(), "{model}");
        }
        let long_write = ResponseTokens {
            cache_write_5m: 0,
            cache_write_1h: 50,
            ..tokens
        };
        assert!(table.response_cost("gpt-6.2-sol", &long_write).is_none());

        let exact =
            PricingTable::with_overrides(&CUSTOM_RATES.replace("claude-custom-model", "gpt-5.6"))
                .unwrap();
        // The alias and canonical family share one complete override.
        for model in ["gpt-5.6", "gpt-5.6-sol"] {
            assert_float_eq!(
                exact.response_cost(model, &tokens).unwrap(),
                0.002_75,
                1e-12
            );
            assert_float_eq!(
                exact
                    .get_for_prompt(model, 300_000)
                    .unwrap()
                    .input_per_million,
                2.0
            );
        }
        let pattern = PricingTable::with_overrides(
            "[[model]]\npattern='gpt-.*'\ninput_per_mtok=2\noutput_per_mtok=4\ncache_read_per_mtok=0.5\ncache_write_per_mtok=3\n",
        )
        .unwrap();
        assert_float_eq!(
            pattern.response_cost("gpt-6.2-sol", &tokens).unwrap(),
            0.002_75,
            1e-12
        );
    }

    #[test]
    fn observed_nonstandard_tiers_cannot_use_generic_model_tariffs() {
        let exact = PricingTable::with_overrides(
            &CUSTOM_RATES.replace("claude-custom-model", "gpt-6.2-sol"),
        )
        .unwrap();
        let pattern = PricingTable::with_overrides(
            "[[model]]\npattern='gpt-.*'\ninput_per_mtok=2\noutput_per_mtok=4\n",
        )
        .unwrap();
        let tokens = ResponseTokens {
            input: 1_000,
            output: 100,
            ..ResponseTokens::default()
        };
        for table in [PricingTable::current(), exact, pattern] {
            assert!(table.response_cost("gpt-6.2-sol", &tokens).is_some());
            let standard = ResponseTokens {
                service_tier: Some(OpenAiServiceTier::Standard),
                ..tokens
            };
            assert_eq!(
                table.response_cost("gpt-6.2-sol", &tokens),
                table.response_cost("gpt-6.2-sol", &standard),
            );
            for tier in [
                OpenAiServiceTier::Auto,
                OpenAiServiceTier::Flex,
                OpenAiServiceTier::Scale,
                OpenAiServiceTier::Priority,
                OpenAiServiceTier::Fast,
                OpenAiServiceTier::Ultrafast,
                OpenAiServiceTier::Batch,
                OpenAiServiceTier::Other,
            ] {
                let observed = ResponseTokens {
                    service_tier: Some(tier),
                    ..tokens
                };
                assert!(table.response_cost("gpt-6.2-sol", &observed).is_none());
            }
        }
    }

    fn tier_rates(tier: &str, model: &str) -> String {
        CUSTOM_RATES.replace(
            "[models.\"claude-custom-model\"]",
            &format!("[service_tiers.{tier}.models.\"{model}\"]"),
        )
    }

    #[test]
    fn tier_tariffs_apply_only_to_the_matching_observed_tier_and_model_family() {
        let tokens = ResponseTokens {
            input: 1_000_000,
            output: 100_000,
            cache_read: 200_000,
            cache_write_5m: 50_000,
            cache_write_1h: 10_000,
            ..ResponseTokens::default()
        };
        let supported = [
            ("flex", OpenAiServiceTier::Flex),
            ("scale", OpenAiServiceTier::Scale),
            ("priority", OpenAiServiceTier::Priority),
            ("fast", OpenAiServiceTier::Fast),
            ("ultrafast", OpenAiServiceTier::Ultrafast),
            ("batch", OpenAiServiceTier::Batch),
        ];
        for (name, applicable) in supported {
            let table =
                PricingTable::with_overrides(&tier_rates(name, "GPT-5.6-2026-01-01")).unwrap();
            for (_, observed) in supported {
                let response = ResponseTokens {
                    service_tier: Some(observed),
                    ..tokens
                };
                for model in ["gpt-5.6", "gpt-5.6-sol", "GPT-5.6-SOL-2026-12-01"] {
                    let cost = table.response_cost(model, &response);
                    if observed == applicable {
                        assert_float_eq!(cost.unwrap(), 2.72, 1e-12);
                    } else {
                        assert!(cost.is_none());
                    }
                }
                assert!(table.response_cost("gpt-6.2-sol", &response).is_none());
            }
            for tier in [OpenAiServiceTier::Auto, OpenAiServiceTier::Other] {
                assert!(
                    table
                        .response_cost(
                            "gpt-5.6-sol",
                            &ResponseTokens {
                                service_tier: Some(tier),
                                ..tokens
                            }
                        )
                        .is_none()
                );
            }
            for service_tier in [None, Some(OpenAiServiceTier::Standard)] {
                let standard = ResponseTokens {
                    input: 1_000,
                    output: 100,
                    service_tier,
                    ..ResponseTokens::default()
                };
                assert_eq!(
                    table.response_cost("gpt-5.6-sol", &standard),
                    PricingTable::current().response_cost("gpt-5.6-sol", &standard)
                );
            }
        }
    }

    #[test]
    fn tier_tariffs_use_their_own_long_prompt_boundaries_and_cache_write_rates() {
        let source = format!(
            r#"{}
[service_tiers.priority.models."gpt-6.2-sol".long_prompt]
threshold_tokens = 1000
input_per_million = 6
output_per_million = 12
cache_read_per_million = 1.5
cache_creation_per_million = 9
cache_creation_1h_per_million = 21
"#,
            tier_rates("priority", "gpt-6.2-sol")
        );
        let table = PricingTable::with_overrides(&source).unwrap();
        let mut tokens = ResponseTokens {
            input: 500,
            cache_read: 200,
            cache_write_5m: 200,
            cache_write_1h: 100,
            output: 100,
            service_tier: Some(OpenAiServiceTier::Priority),
            ..ResponseTokens::default()
        };
        assert_float_eq!(
            table.response_cost("gpt-6.2-sol", &tokens).unwrap(),
            0.0028,
            1e-12
        );
        tokens.input += 1;
        assert_float_eq!(
            table
                .response_cost("gpt-6.2-sol-2026-12-01", &tokens)
                .unwrap(),
            0.008_406,
            1e-12
        );
        // A tier tariff cannot supply the missing Standard cache-write price.
        tokens.service_tier = None;
        assert!(table.response_cost("gpt-6.2-sol", &tokens).is_none());
        let changed_threshold =
            PricingTable::with_overrides(&source.replace("= 1000", "= 1001")).unwrap();
        let changed_long_rate =
            PricingTable::with_overrides(&source.replace("= 12", "= 13")).unwrap();
        assert_ne!(table.override_digest, changed_threshold.override_digest);
        assert_ne!(table.override_digest, changed_long_rate.override_digest);
    }

    #[test]
    fn tier_tariffs_reject_unresolved_scopes_invalid_rates_and_family_collisions() {
        for tier in [
            "auto", "other", "default", "standard", "Priority", "future", "*",
        ] {
            assert!(PricingTable::with_overrides(&tier_rates(tier, "gpt-6.2-sol")).is_err());
        }
        let source = tier_rates("priority", "gpt-5.6");
        for invalid in [
            source.replace("cache_read_per_million = 0.5\n", ""),
            source.replace("input_per_million = 2.0", "input_per_million = -1"),
            source.replace("input_per_million = 2.0", "input_per_million = nan"),
            source.replace(
                "cache_creation_1h_per_million = 7.0",
                "cache_creation_1h_per_million = inf",
            ),
            source.replace("input_per_million", "input_per_milion"),
            format!(
                "{source}{}",
                tier_rates("priority", "gpt-5.6-sol-2026-12-01")
            ),
            source.replace("gpt-5.6", "bad model"),
            format!("{source}\n[service_tiers.priority.model]\npattern='.*'"),
        ] {
            assert!(PricingTable::with_overrides(&invalid).is_err(), "{invalid}");
        }
        let long = format!(
            "{source}\n[service_tiers.priority.models.'gpt-5.6'.long_prompt]\nthreshold_tokens=0\ninput_per_million=2\noutput_per_million=4\ncache_read_per_million=0.5\ncache_creation_per_million=3\n"
        );
        assert!(PricingTable::with_overrides(&long).is_err());
        assert!(
            PricingTable::with_overrides(&long.replace("threshold_tokens=0", "threshold_tokens=1"))
                .is_ok()
        );
        // Different concrete tiers may price the same normalized model family.
        assert!(
            PricingTable::with_overrides(&format!("{source}{}", tier_rates("flex", "gpt-5.6-sol")))
                .is_ok()
        );
    }

    #[test]
    fn tier_tariff_fingerprints_track_applicability_and_rates_without_spelling_noise() {
        let source = tier_rates("priority", "gpt-5.6");
        let table = PricingTable::with_overrides(&source).unwrap();
        for equivalent in [
            format!("# reviewed rates\n{source}"),
            source.replace("gpt-5.6", "GPT-5.6-SOL-2026-12-01"),
        ] {
            assert_eq!(
                table.override_digest,
                PricingTable::with_overrides(&equivalent)
                    .unwrap()
                    .override_digest
            );
        }
        for changed in [
            String::new(),
            source.replace("priority", "flex"),
            source.replace("gpt-5.6", "gpt-6.2-sol"),
            source.replace("input_per_million = 2.0", "input_per_million = 3.0"),
            source.replace(
                "cache_creation_1h_per_million = 7.0",
                "cache_creation_1h_per_million = 8.0",
            ),
        ] {
            assert_ne!(
                table.override_digest,
                PricingTable::with_overrides(&changed)
                    .unwrap()
                    .override_digest
            );
        }
    }
}
