//! Learned busy hours, per backend and hour of the week.
//!
//! Free tiers rarely publish when they are congested, so laya measures it:
//! every dispatch records whether the backend was slow or failing (timeout,
//! transport error, 429, 5xx, or a first token later than half its window).
//! Each `provider|model` keeps a bad-rate per UTC hour-of-week slot, and a
//! backend whose current slot is mostly bad is moved behind the rest of the
//! chain for that hour. It is never removed: if everything else fails it is
//! still tried.
//!
//! State persists in `$XDG_DATA_HOME/laya/congestion.json` (`~/.local/share`
//! fallback), so weeks of history survive restarts.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::clock::UtcParts;
use crate::providers::BackendTarget;

/// Samples a slot needs before it can demote anything.
pub const MIN_SAMPLES: u32 = 5;
/// Bad-rate at or above which a backend is demoted for that hour.
pub const DEMOTE_AT: f32 = 0.5;
/// Weight of each new sample once a slot has 1/ALPHA samples (an EWMA, so
/// old weeks fade and a provider that improves is trusted again).
const ALPHA: f32 = 0.2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    pub samples: u32,
    pub bad_rate: f32,
}

impl Slot {
    fn record(&mut self, bad: bool) {
        self.samples = self.samples.saturating_add(1);
        // Plain mean while young, EWMA after.
        let alpha = (1.0 / self.samples as f32).max(ALPHA);
        self.bad_rate += alpha * (f32::from(u8::from(bad)) - self.bad_rate);
    }

    pub fn congested(&self) -> bool {
        self.samples >= MIN_SAMPLES && self.bad_rate >= DEMOTE_AT
    }
}

/// `provider|model` → hour-of-week (0..168) → slot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CongestionMap {
    backends: HashMap<String, HashMap<u16, Slot>>,
}

pub fn backend_key(b: &BackendTarget) -> String {
    format!("{}|{}", b.provider, b.model)
}

impl CongestionMap {
    pub fn record(&mut self, b: &BackendTarget, bad: bool, t: &UtcParts) {
        self.backends.entry(backend_key(b)).or_default().entry(t.hour_of_week()).or_default().record(bad);
    }

    pub fn slot(&self, b: &BackendTarget, t: &UtcParts) -> Option<Slot> {
        self.backends.get(&backend_key(b))?.get(&t.hour_of_week()).copied()
    }

    /// Moves backends congested at `t` behind the others (stable); returns notes.
    pub fn demote(&self, chain: &mut Vec<BackendTarget>, t: &UtcParts) -> Vec<String> {
        if chain.len() < 2 {
            return Vec::new();
        }
        let (mut ok, mut busy) = (Vec::new(), Vec::new());
        let mut notes = Vec::new();
        for b in chain.drain(..) {
            match self.slot(&b, t).filter(Slot::congested) {
                Some(s) => {
                    notes.push(format!(
                        "{} busy at this hour ({:.0}% slow of {} samples)",
                        b.model,
                        s.bad_rate * 100.0,
                        s.samples
                    ));
                    busy.push(b);
                }
                None => ok.push(b),
            }
        }
        chain.extend(ok);
        chain.extend(busy);
        notes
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

/// `LAYA_CONGESTION_FILE`, else `$XDG_DATA_HOME/laya/congestion.json` (`~/.local/share` fallback).
pub fn congestion_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LAYA_CONGESTION_FILE") {
        return (!p.is_empty()).then(|| p.into());
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("laya/congestion.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{gemini, groq};

    fn creds() -> HashMap<String, String> {
        [("GEMINI_API_KEY", "g"), ("GROQ_API_KEY", "q")].into_iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    const WED_1400: i64 = 1_793_145_600 + 14 * 3_600;

    #[test]
    fn needs_enough_samples_before_demoting() {
        let gem = gemini::gemini_flash_free(&creds()).unwrap();
        let t = UtcParts::from_unix(WED_1400);
        let mut map = CongestionMap::default();
        for _ in 0..MIN_SAMPLES - 1 {
            map.record(&gem, true, &t);
        }
        assert!(!map.slot(&gem, &t).unwrap().congested());
        map.record(&gem, true, &t);
        assert!(map.slot(&gem, &t).unwrap().congested());
    }

    #[test]
    fn congested_backend_moves_last_only_in_its_hour() {
        let c = creds();
        let (gem, groq) = (gemini::gemini_flash_free(&c).unwrap(), groq::groq_free(&c).unwrap());
        let busy = UtcParts::from_unix(WED_1400);
        let calm = UtcParts::from_unix(WED_1400 + 3_600 * 5);
        let mut map = CongestionMap::default();
        for _ in 0..6 {
            map.record(&gem, true, &busy);
        }
        let mut chain = vec![gem.clone(), groq.clone()];
        let notes = map.demote(&mut chain, &busy);
        assert_eq!(chain[0].model, groq.model);
        assert!(notes[0].contains("100% slow of 6"), "{notes:?}");
        let mut chain = vec![gem.clone(), groq];
        assert!(map.demote(&mut chain, &calm).is_empty());
        assert_eq!(chain[0].model, gem.model);
    }

    #[test]
    fn recovery_fades_the_bad_rate() {
        let gem = gemini::gemini_flash_free(&creds()).unwrap();
        let t = UtcParts::from_unix(WED_1400);
        let mut map = CongestionMap::default();
        for _ in 0..10 {
            map.record(&gem, true, &t);
        }
        for _ in 0..4 {
            map.record(&gem, false, &t);
        }
        assert!(!map.slot(&gem, &t).unwrap().congested(), "{:?}", map.slot(&gem, &t));
    }

    #[test]
    fn single_backend_is_never_moved_and_state_roundtrips() {
        let gem = gemini::gemini_flash_free(&creds()).unwrap();
        let t = UtcParts::from_unix(WED_1400);
        let mut map = CongestionMap::default();
        for _ in 0..6 {
            map.record(&gem, true, &t);
        }
        let mut chain = vec![gem.clone()];
        assert!(map.demote(&mut chain, &t).is_empty());

        let dir = std::env::temp_dir().join(format!("rdr-congestion-{}", std::process::id()));
        let path = dir.join("congestion.json");
        map.save(&path).unwrap();
        assert_eq!(CongestionMap::load(&path).slot(&gem, &t), map.slot(&gem, &t));
        let _ = std::fs::remove_dir_all(dir);
    }
}
