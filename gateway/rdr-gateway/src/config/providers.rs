//! Per-provider switches, independent of which keys happen to be present.
//!
//! Keys live in the RAM vault or the environment so they are available when
//! wanted; this file decides whether laya may use them. A TOML file at
//! `LAYA_PROVIDERS_FILE` (default `$XDG_CONFIG_HOME/laya/providers.toml`):
//!
//! ```toml
//! [anthropic]
//! enabled = false   # keep CLAUDE_API_KEY in the vault, but never route to it
//! ```
//!
//! A missing file or section means enabled. Disabling a provider removes its
//! keys from the credential map, so every binary sees it as unconfigured.
//!
//! Optional `limits` declare a backend's published quota so laya can skip it
//! before it returns a 429 (see [`crate::credentials::budget`]):
//!
//! ```toml
//! [[gemini.limits]]
//! model = "gemini-3.5-flash-lite"
//! key = "GEMINI_API_KEY"   # optional: only backends using this credential
//! tpm = 250000             # input tokens per minute
//! rpm = 15                 # requests per minute
//! rpd = 1000               # requests per rolling 24h
//! ```

use serde::Deserialize;
use std::{collections::HashMap, path::{Path, PathBuf}};
use tracing::{info, warn};

/// Provider section names and the credential keys each one owns.
pub const PROVIDERS: &[(&str, &[&str])] = &[
    ("anthropic", &["CLAUDE_API_KEY", "CLAUDE_WORKSPACE_ID"]),
    ("openai", &["OPENAI_API_KEY"]),
    ("deepseek", &["DEEPSEEK_API_KEY"]),
    ("gemini", &["GEMINI_API_KEY", "GEMINI_API_KEY_PAID"]),
    ("groq", &["GROQ_API_KEY"]),
    ("openrouter", &["OPENROUTER_API_KEY", "OPENROUTER_MANAGEMENT_KEY"]),
    ("iaedu", &["IAEDU_API_KEY", "IAEDU_CHANNEL_ID", "IAEDU_ENDPOINT"]),
    ("digitalocean", &["DO_INFERENCE_KEY"]),
    ("mistral", &["MISTRAL_API_KEY"]),
    ("modelscope", &["MODELSCOPE_API", "MODELSCOPE_API_TOKEN", "MODELSCOPE_API_KEY"]),
];

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    pub enabled: bool,
    pub limits: Vec<LimitRule>,
    /// Time-of-use pricing windows (see [`super::peak`]).
    pub peak: Option<super::peak::PeakSchedule>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self { enabled: true, limits: Vec::new(), peak: None }
    }
}

/// Published quota of one model, optionally scoped to one credential.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitRule {
    /// Model id, or a pattern with `*` wildcards (e.g. `"*:free"`). Applies only
    /// to backends of the section it is declared under.
    pub model: String,
    /// Rules naming the same pool share one usage window per credential, for
    /// provider limits that span models (OpenRouter's free-model RPM).
    pub pool: Option<String>,
    pub key: Option<String>,
    pub tpm: Option<u64>,
    pub rpm: Option<u32>,
    pub rpd: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct ProvidersConfig(pub HashMap<String, ProviderConfig>);

impl ProvidersConfig {
    pub fn parse(text: &str) -> Result<Self, String> {
        let cfg: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if let Some(unknown) = cfg.0.keys().find(|k| !PROVIDERS.iter().any(|(p, _)| p == k)) {
            let known: Vec<&str> = PROVIDERS.iter().map(|(p, _)| *p).collect();
            return Err(format!("unknown provider [{unknown}] (known: {})", known.join(", ")));
        }
        for (provider, section) in &cfg.0 {
            if let Some(peak) = &section.peak {
                peak.validate().map_err(|e| format!("[{provider}] {e}"))?;
            }
            let keys = PROVIDERS.iter().find(|(p, _)| p == provider).map_or(&[][..], |(_, k)| *k);
            for rule in &section.limits {
                if let Some(key) = rule.key.as_deref().filter(|k| !keys.contains(k)) {
                    return Err(format!(
                        "[{provider}] limit for {} uses key {key}, not one of {}",
                        rule.model,
                        keys.join(", ")
                    ));
                }
            }
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn enabled(&self, provider: &str) -> bool {
        self.0.get(provider).map_or(true, |p| p.enabled)
    }

    /// Drops the keys of every disabled provider; returns the providers dropped.
    pub fn apply(&self, creds: &mut HashMap<String, String>) -> Vec<&'static str> {
        let mut disabled = Vec::new();
        for (provider, keys) in PROVIDERS {
            if !self.enabled(provider) {
                for k in *keys {
                    creds.remove(*k);
                }
                disabled.push(*provider);
            }
        }
        disabled
    }
}

/// `LAYA_PROVIDERS_FILE`, else `$XDG_CONFIG_HOME/laya/providers.toml` (`~/.config` fallback).
pub fn providers_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_PROVIDERS_FILE") {
        return (!p.is_empty()).then(|| p.into());
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("laya/providers.toml"))
}

/// Reads [`providers_path`]. A missing file enables everything; an invalid
/// one is logged and also enables everything, so a typo cannot take the
/// gateway down.
pub fn load_provider_config() -> ProvidersConfig {
    let Some(path) = providers_path().filter(|p| p.exists()) else { return ProvidersConfig::default() };
    ProvidersConfig::load(&path).unwrap_or_else(|e| {
        warn!("providers: {e}; all providers enabled");
        ProvidersConfig::default()
    })
}

/// Applies [`load_provider_config`] to the credential map.
pub fn apply_provider_config(creds: &mut HashMap<String, String>) {
    let disabled = load_provider_config().apply(creds);
    if !disabled.is_empty() {
        info!("providers: disabled: {}", disabled.join(", "));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds() -> HashMap<String, String> {
        ["CLAUDE_API_KEY", "CLAUDE_WORKSPACE_ID", "GEMINI_API_KEY", "PATH"]
            .iter()
            .map(|k| (k.to_string(), "x".to_string()))
            .collect()
    }

    #[test]
    fn disabled_provider_keys_are_removed() {
        let cfg = ProvidersConfig::parse("[anthropic]\nenabled = false\n").unwrap();
        let mut c = creds();
        assert_eq!(cfg.apply(&mut c), vec!["anthropic"]);
        assert!(!c.contains_key("CLAUDE_API_KEY") && !c.contains_key("CLAUDE_WORKSPACE_ID"));
        assert!(c.contains_key("GEMINI_API_KEY") && c.contains_key("PATH"));
    }

    #[test]
    fn missing_section_or_field_means_enabled() {
        let cfg = ProvidersConfig::parse("[gemini]\n").unwrap();
        assert!(cfg.enabled("gemini") && cfg.enabled("anthropic"));
        let mut c = creds();
        assert!(cfg.apply(&mut c).is_empty());
        assert_eq!(c.len(), 4);
    }

    #[test]
    fn limits_parse_and_key_must_belong_to_provider() {
        let cfg = ProvidersConfig::parse(
            "[[gemini.limits]]\nmodel = \"gemini-3.5-flash-lite\"\nkey = \"GEMINI_API_KEY\"\ntpm = 250000\nrpd = 1000\n",
        )
        .unwrap();
        let rule = &cfg.0["gemini"].limits[0];
        assert_eq!((rule.tpm, rule.rpm, rule.rpd), (Some(250_000), None, Some(1000)));
        assert!(cfg.enabled("gemini"));
        assert!(ProvidersConfig::parse("[[gemini.limits]]\nmodel = \"m\"\nkey = \"GROQ_API_KEY\"\n").is_err());
        assert!(ProvidersConfig::parse("[[gemini.limits]]\nmodel = \"m\"\ntmp = 1\n").is_err());
    }

    #[test]
    fn unknown_provider_or_field_is_rejected() {
        assert!(ProvidersConfig::parse("[antropic]\nenabled = false\n").is_err());
        assert!(ProvidersConfig::parse("[anthropic]\nenable = false\n").is_err());
    }
}
