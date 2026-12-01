//! Import the provider preferences shared by the `CodexBar` app and CLI.

use super::{Config, OutputFormat};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::{cache, token_accounts};
use serde::{Deserialize, Serialize};
#[cfg(any(target_os = "macos", test))]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, value};

#[derive(Deserialize)]
struct SourceConfig {
    version: u32,
    providers: Vec<SourceProvider>,
}

#[derive(Deserialize)]
struct SourceProvider {
    id: String,
    enabled: Option<bool>,
}

#[derive(Default)]
struct Preferences {
    providers: Vec<(Provider, bool)>,
    reset_absolute: Option<bool>,
    skipped: usize,
}

impl Preferences {
    fn add(&mut self, id: &str, enabled: Option<bool>) -> Result<()> {
        // CodexBar has separate OpenCode Zen and Go services. caut's
        // `opencode` adapter reads the Go subscription endpoint.
        let id = id.to_ascii_lowercase();
        let provider = match id.as_str() {
            "opencodego" => Some(Provider::OpenCode),
            "opencode" => None,
            name => Provider::from_cli_name(name).ok(),
        };
        let Some(provider) = provider else {
            self.skipped += 1;
            return Ok(());
        };
        if self.providers.iter().any(|(p, _)| *p == provider) {
            return Err(CautError::Config(format!(
                "Duplicate CodexBar provider {}",
                provider.cli_name()
            )));
        }
        self.providers
            .push((provider, enabled.unwrap_or(provider == Provider::Codex)));
        Ok(())
    }

    fn from_json(bytes: &[u8]) -> Result<Self> {
        // Never put serde's input-dependent messages in diagnostics: this
        // file can hold real tokens and cookie headers beside the preferences.
        let source: SourceConfig = serde_json::from_slice(bytes).map_err(|e| {
            CautError::Config(format!(
                "Invalid CodexBar config.json at line {}, column {} (expected version and providers)",
                e.line(), e.column()
            ))
        })?;
        if source.version != 1 {
            return Err(CautError::Config(format!(
                "Unsupported CodexBar config version {}",
                source.version
            )));
        }
        let mut prefs = Self::default();
        for row in source.providers {
            prefs.add(&row.id, row.enabled)?;
        }
        // CodexBar appends omitted providers with their descriptor defaults.
        // Codex is the only supported provider whose default is enabled.
        if !prefs.providers.iter().any(|(p, _)| *p == Provider::Codex) {
            prefs.add("codex", Some(true))?;
        }
        Ok(prefs)
    }

    #[cfg(any(target_os = "macos", test))]
    fn from_legacy(toggles: BTreeMap<String, bool>, reset_absolute: Option<bool>) -> Result<Self> {
        let mut prefs = Self {
            reset_absolute,
            ..Self::default()
        };
        for (id, enabled) in toggles {
            prefs.add(&id, Some(enabled))?;
        }
        // UserDefaults dictionaries do not encode order.
        prefs
            .providers
            .sort_by_key(|(p, _)| Provider::ALL.iter().position(|v| v == p));
        if prefs.providers.is_empty() && prefs.reset_absolute.is_none() {
            return Err(CautError::Config(
                "No supported CodexBar preferences to import".into(),
            ));
        }
        Ok(prefs)
    }

    fn merge(&self, existing: &str) -> Result<String> {
        let mut doc: DocumentMut = existing
            .parse()
            .map_err(|_| CautError::Config("Existing caut configuration is invalid TOML".into()))?;
        if !self.providers.is_empty() {
            let inline = doc.get("providers").is_some_and(Item::is_inline_table);
            let providers = table(doc.as_table_mut(), "providers", false)?;
            let mut order = Array::new();
            for &(provider, enabled) in &self.providers {
                let name = provider.cli_name();
                order.push(name);
                table(providers, name, inline)?.insert("enabled", value(enabled));
            }
            providers.insert("default_providers", value(order));
        }
        if let Some(absolute) = self.reset_absolute {
            let style = if absolute { "absolute" } else { "countdown" };
            table(doc.as_table_mut(), "display", false)?.insert("reset_time", value(style));
        }
        let result = doc.to_string();
        let config: Config = toml::from_str(&result).map_err(|_| {
            CautError::Config("Merged configuration is incompatible with caut".into())
        })?;
        config.validate()?;
        Ok(result)
    }
}

fn table<'a>(
    parent: &'a mut dyn TableLike,
    key: &str,
    inline: bool,
) -> Result<&'a mut dyn TableLike> {
    parent
        .entry(key)
        .or_insert_with(|| {
            if inline {
                value(InlineTable::new())
            } else {
                Item::Table(Table::new())
            }
        })
        .as_table_like_mut()
        .ok_or_else(|| {
            CautError::Config(format!(
                "Expected a table for {key} in the caut configuration"
            ))
        })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    enabled: Vec<&'static str>,
    disabled: Vec<&'static str>,
    skipped: usize,
    changed: bool,
}

pub(super) fn import(
    destination: &Path,
    source: Option<&Path>,
    format: OutputFormat,
    pretty: bool,
) -> Result<String> {
    let prefs = read_preferences(source)?;
    let changed = token_accounts::with_writer_lock(destination, |target| {
        let existing = match std::fs::read_to_string(target) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e.into()),
        };
        let merged = prefs.merge(&existing)?;
        if merged == existing {
            return Ok(false);
        }
        cache::write_atomic(target, merged.as_bytes())?;
        Ok(true)
    })?;
    let names = |enabled| {
        prefs
            .providers
            .iter()
            .filter(|(_, on)| *on == enabled)
            .map(|(p, _)| p.cli_name())
            .collect()
    };
    let report = Report {
        enabled: names(true),
        disabled: names(false),
        skipped: prefs.skipped,
        changed,
    };
    match format {
        OutputFormat::Json if pretty => Ok(serde_json::to_string_pretty(&report)?),
        OutputFormat::Json => Ok(serde_json::to_string(&report)?),
        OutputFormat::Human | OutputFormat::Md => Ok(format!(
            "Imported CodexBar preferences to {} ({} enabled, {} disabled, {} unsupported)",
            destination.display(),
            report.enabled.len(),
            report.disabled.len(),
            report.skipped,
        )),
    }
}

fn read_preferences(explicit: Option<&Path>) -> Result<Preferences> {
    let override_path = std::env::var_os("CODEXBAR_CONFIG")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    if let Some(path) = explicit.or(override_path.as_deref()) {
        return read_json(path);
    }
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_owned());
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    let preferred = xdg
        .or_else(|| home.as_ref().map(|p| p.join(".config")))
        .map(|p| p.join("codexbar/config.json"));
    let legacy = home.map(|p| p.join(".codexbar/config.json"));
    for path in [preferred, legacy].into_iter().flatten() {
        if path.try_exists()? {
            return read_json(&path);
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(prefs) = read_user_defaults()? {
        return Ok(prefs);
    }
    Err(CautError::Config(
        "No CodexBar preferences found. Use --file <config.json> to select a source.".into(),
    ))
}

fn read_json(path: &Path) -> Result<Preferences> {
    let bytes = std::fs::read(path).map_err(|e| {
        CautError::Config(format!(
            "Could not read CodexBar configuration {}: {e}",
            path.display()
        ))
    })?;
    if bytes.trim_ascii().is_empty() {
        return Err(CautError::Config(
            "CodexBar has no saved preferences in the selected file".into(),
        ));
    }
    Preferences::from_json(&bytes)
}

#[cfg(target_os = "macos")]
fn read_user_defaults() -> Result<Option<Preferences>> {
    use std::process::{Command, Stdio};
    for domain in ["com.steipete.codexbar", "com.steipete.codexbar.debug"] {
        let mut defaults = Command::new("/usr/bin/defaults")
            .args(["export", domain, "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        // Extract just the toggles. Other keys in a plist can contain data types
        // with no JSON equivalent or private user data.
        let toggles = Command::new("/usr/bin/plutil")
            .args(["-extract", "providerToggles", "json", "-o", "-", "-"])
            .stdin(defaults.stdout.take().expect("piped defaults output"))
            .output()?;
        if !defaults.wait()?.success() {
            continue;
        }
        let toggles = if toggles.status.success() {
            serde_json::from_slice(&toggles.stdout)
                .map_err(|_| CautError::Config("Invalid CodexBar providerToggles".into()))?
        } else {
            BTreeMap::new()
        };
        let reset = Command::new("/usr/bin/defaults")
            .args(["read", domain, "resetTimesShowAbsolute"])
            .output()?;
        let absolute = if reset.status.success() {
            match reset.stdout.trim_ascii() {
                b"1" | b"true" | b"YES" => Some(true),
                b"0" | b"false" | b"NO" => Some(false),
                _ => {
                    return Err(CautError::Config(
                        "Invalid CodexBar reset time preference".into(),
                    ));
                }
            }
        } else {
            None
        };
        if !toggles.is_empty() || absolute.is_some() {
            return Preferences::from_legacy(toggles, absolute).map(Some);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_tables_retain_unrelated_values() {
        let prefs = Preferences::from_json(
            br#"{"version":1,"providers":[{"id":"cursor","enabled":true}]}"#,
        )
        .unwrap();
        let merged = prefs
            .merge("providers = { cursor = { timeout_seconds = 16 } }\n")
            .unwrap();
        let config: Config = toml::from_str(&merged).unwrap();
        assert_eq!(config.providers.default_providers, ["cursor", "codex"]);
        assert_eq!(
            config.providers.get_settings("cursor").timeout_seconds,
            Some(16)
        );
    }

    #[test]
    fn legacy_toggles_and_reset_merge_independently() {
        let prefs = Preferences::from_legacy(
            BTreeMap::from([("gemini".into(), true), ("codex".into(), false)]),
            Some(true),
        )
        .unwrap();
        let merged = prefs
            .merge("# user note\n[output]\ncolor = false\n")
            .unwrap();
        let config: Config = toml::from_str(&merged).unwrap();
        assert_eq!(config.providers.default_providers, ["codex", "gemini"]);
        assert!(!config.providers.is_enabled("codex"));
        assert!(config.providers.is_enabled("gemini"));
        assert_eq!(
            config.display.reset_time,
            crate::storage::config::ResetTime::Absolute
        );
        assert!(merged.contains("# user note\n[output]\ncolor = false"));
        let prefs = Preferences::from_legacy(BTreeMap::new(), Some(false)).unwrap();
        let updated: Config = toml::from_str(&prefs.merge(&merged).unwrap()).unwrap();
        assert_eq!(
            updated.providers.default_providers,
            config.providers.default_providers
        );
        assert_eq!(
            updated.display.reset_time,
            crate::storage::config::ResetTime::Countdown
        );
    }
}
