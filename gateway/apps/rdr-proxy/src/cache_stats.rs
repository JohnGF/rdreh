//! Proxy side of the daily prompt-cache totals: one record per finished turn,
//! flushed to disk at most once a minute.

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::cache::sessions::MissReason;
use rdr_gateway::cache::stats::{stats_path, CacheStats};
use rdr_gateway::cache::CachedUsage;
use rdr_gateway::clock::UtcParts;
use std::sync::Mutex;
use std::time::Duration;

/// How often the totals are flushed to disk at most.
const SAVE_EVERY: Duration = Duration::from_secs(60);

pub(crate) struct CacheStatsStore {
    pub(crate) stats: Mutex<CacheStats>,
    last_save: Mutex<Instant>,
    path: Option<std::path::PathBuf>,
}

impl CacheStatsStore {
    pub(crate) fn load() -> Self {
        let path = stats_path();
        let stats = path.as_deref().map(CacheStats::load).unwrap_or_default();
        Self { stats: Mutex::new(stats), last_save: Mutex::new(Instant::now()), path }
    }
}

/// Counts one finished turn under today's UTC date.
pub(crate) fn record(state: &AppState, b: &BackendTarget, usage: Option<&CachedUsage>, miss: Option<MissReason>) {
    let s = &state.cache_stats;
    let snapshot = {
        let mut stats = s.stats.lock().unwrap();
        stats.record(&UtcParts::now().date(), &b.provider, usage, miss);
        let mut last = s.last_save.lock().unwrap();
        (last.elapsed() >= SAVE_EVERY).then(|| {
            *last = Instant::now();
            stats.clone()
        })
    };
    if let (Some(stats), Some(path)) = (snapshot, s.path.clone()) {
        tokio::task::spawn_blocking(move || {
            if let Err(e) = stats.save(&path) {
                warn!("cache stats: could not save {}: {e}", path.display());
            }
        });
    }
}
