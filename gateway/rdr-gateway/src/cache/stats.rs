//! Daily provider prompt-cache totals, per provider, kept across restarts.
//!
//! `/cache` shows live sessions only; this answers "how well is caching doing
//! over days": the token-weighted hit rate (cached / prompt tokens) and why
//! turns missed. A turn whose provider reported no usage counts as unmeasured.
//!
//! State persists in `$XDG_DATA_HOME/laya/cache_stats.json` (`~/.local/share`
//! fallback); days older than [`KEEP_DAYS`] are dropped.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::sessions::MissReason;
use super::usage::CachedUsage;

/// Days of history kept on disk.
pub const KEEP_DAYS: usize = 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    pub turns: u64,
    /// Turns whose provider reported no usage block.
    pub unmeasured: u64,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    /// Miss reason (`Cold`, `ModelChanged`, ...) → turns.
    pub misses: BTreeMap<String, u64>,
}

impl Counts {
    /// Cached share of measured prompt tokens.
    pub fn hit_rate(&self) -> Option<f64> {
        (self.prompt_tokens > 0).then(|| self.cached_tokens as f64 / self.prompt_tokens as f64)
    }

    fn add(&mut self, other: &Counts) {
        self.turns += other.turns;
        self.unmeasured += other.unmeasured;
        self.prompt_tokens += other.prompt_tokens;
        self.cached_tokens += other.cached_tokens;
        for (k, n) in &other.misses {
            *self.misses.entry(k.clone()).or_default() += n;
        }
    }
}

/// Date (`YYYY-MM-DD`, UTC) → provider → counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheStats {
    pub days: BTreeMap<String, BTreeMap<String, Counts>>,
}

impl CacheStats {
    pub fn record(&mut self, date: &str, provider: &str, usage: Option<&CachedUsage>, miss: Option<MissReason>) {
        let c = self.days.entry(date.to_string()).or_default().entry(provider.to_string()).or_default();
        c.turns += 1;
        match usage {
            Some(u) => {
                c.prompt_tokens += u.prompt_tokens;
                c.cached_tokens += u.cached_tokens;
            }
            None => c.unmeasured += 1,
        }
        if let Some(reason) = miss {
            *c.misses.entry(format!("{reason:?}")).or_default() += 1;
        }
        while self.days.len() > KEEP_DAYS {
            self.days.pop_first();
        }
    }

    /// Per-provider totals over the latest `days` recorded dates (UTC).
    pub fn totals(&self, days: usize) -> BTreeMap<String, Counts> {
        let mut out: BTreeMap<String, Counts> = BTreeMap::new();
        for providers in self.days.values().rev().take(days) {
            for (p, c) in providers {
                out.entry(p.clone()).or_default().add(c);
            }
        }
        out
    }

    /// All providers folded together.
    pub fn overall(totals: &BTreeMap<String, Counts>) -> Counts {
        let mut all = Counts::default();
        for c in totals.values() {
            all.add(c);
        }
        all
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)
    }
}

/// `LAYA_CACHE_STATS_FILE`, else `$XDG_DATA_HOME/laya/cache_stats.json` (`~/.local/share` fallback).
pub fn stats_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_CACHE_STATS_FILE") {
        return (!p.is_empty()).then(|| p.into());
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("laya/cache_stats.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(prompt: u64, cached: u64) -> CachedUsage {
        CachedUsage { prompt_tokens: prompt, cached_tokens: cached, cache_write_tokens: 0, completion_tokens: 0 }
    }

    #[test]
    fn hit_rate_is_token_weighted_across_days() {
        let mut s = CacheStats::default();
        s.record("2026-10-27", "OpenRouter", Some(&usage(10_000, 0)), Some(MissReason::Cold));
        s.record("2026-10-28", "OpenRouter", Some(&usage(10_000, 9_000)), None);
        s.record("2026-10-28", "OpenRouter", None, None);
        let t = s.totals(7);
        let or = &t["OpenRouter"];
        assert_eq!((or.turns, or.unmeasured), (3, 1));
        assert_eq!(or.hit_rate(), Some(0.45));
        assert_eq!(or.misses["Cold"], 1);
        // Only the latest day.
        assert_eq!(s.totals(1)["OpenRouter"].hit_rate(), Some(0.9));
    }

    #[test]
    fn old_days_are_dropped() {
        let mut s = CacheStats::default();
        for d in 1..=(KEEP_DAYS as u32 + 5) {
            s.record(&format!("2026-01-{d:02}"), "G", None, None);
        }
        assert_eq!(s.days.len(), KEEP_DAYS);
        assert!(!s.days.contains_key("2026-01-01"));
    }

    #[test]
    fn survives_a_save_and_load() {
        let dir = std::env::temp_dir().join(format!("rdr-cache-stats-{}", std::process::id()));
        let path = dir.join("s.json");
        let mut s = CacheStats::default();
        s.record("2026-10-28", "Groq", Some(&usage(500, 100)), Some(MissReason::ModelChanged));
        s.save(&path).unwrap();
        assert_eq!(CacheStats::load(&path), s);
        let _ = std::fs::remove_dir_all(dir);
    }
}
