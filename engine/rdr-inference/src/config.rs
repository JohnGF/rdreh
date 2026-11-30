//! Parsing of `rl_agent_config.json` plus the temperature-clamping rule the
//! Python service applies at load time.

use crate::error::{Error, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

/// Python's `clamp_temperature` bounds (`common.py`).
pub const TEMP_MIN: f64 = 0.5;
pub const TEMP_MAX: f64 = 5.0;

#[derive(Debug, Clone)]
pub struct Config {
    /// One temperature per question type, in `QTYPES` order (choice, score, noul).
    pub temperature: [f64; 3],
    pub temperature_by_options: HashMap<String, f64>,
    pub max_len: usize,
    pub head_max_len: usize,
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    #[serde(default = "default_temperature")]
    temperature: Vec<f64>,
    #[serde(default)]
    temperature_by_options: HashMap<String, f64>,
    #[serde(default = "default_max_len")]
    max_len: usize,
    #[serde(default = "default_head_max_len")]
    head_max_len: usize,
}

fn default_temperature() -> Vec<f64> {
    vec![1.0, 1.0, 1.0]
}

fn default_max_len() -> usize {
    512
}

fn default_head_max_len() -> usize {
    192
}

/// `common.py:clamp_temperature`: NaN/inf fall back to 1.0, everything else is
/// confined to [0.5, 5.0]. The fitted `choice:11+` bucket is 0.1006 raw and must
/// become 0.5, exactly as the Python service does.
pub fn clamp_temperature(t: f64) -> f64 {
    if !t.is_finite() {
        return 1.0;
    }
    t.clamp(TEMP_MIN, TEMP_MAX)
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_json(&text).map_err(|message| Error::Config {
            path: path.to_path_buf(),
            message,
        })
    }

    pub fn from_json(text: &str) -> std::result::Result<Self, String> {
        let raw: RawConfig = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if raw.temperature.len() != 3 {
            return Err(format!(
                "temperature must have 3 entries (choice, score, noul), got {}",
                raw.temperature.len()
            ));
        }
        if raw.max_len == 0 {
            return Err("max_len must be positive".to_string());
        }
        if raw.head_max_len == 0 {
            return Err("head_max_len must be positive".to_string());
        }
        Ok(Config {
            temperature: [
                clamp_temperature(raw.temperature[0]),
                clamp_temperature(raw.temperature[1]),
                clamp_temperature(raw.temperature[2]),
            ],
            temperature_by_options: raw
                .temperature_by_options
                .into_iter()
                .map(|(k, v)| (k, clamp_temperature(v)))
                .collect(),
            max_len: raw.max_len,
            head_max_len: raw.head_max_len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_raw_bucket_values_like_python() {
        assert_eq!(clamp_temperature(0.10058280825614929), TEMP_MIN);
        assert_eq!(clamp_temperature(9.0), TEMP_MAX);
        assert_eq!(clamp_temperature(1.25), 1.25);
        assert_eq!(clamp_temperature(f64::NAN), 1.0);
        assert_eq!(clamp_temperature(f64::INFINITY), 1.0);
    }

    #[test]
    fn parses_the_shipped_config() {
        let path = crate::model_dir()
            .expect("assets are present in this checkout")
            .join("rl_agent_config.json");
        if !path.exists() {
            return;
        }
        let cfg = Config::load(&path).expect("config parses");
        assert_eq!(cfg.max_len, 512);
        assert_eq!(cfg.head_max_len, 192);
        assert_eq!(cfg.temperature[0], 1.6369030475616455);
        assert_eq!(cfg.temperature_by_options["choice:11+"], TEMP_MIN);
    }
}
