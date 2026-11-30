//! Proxy side of learned congestion and peak pricing: records each dispatch
//! outcome and shapes a failover chain before the circuit breaker sees it.

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::clock::UtcParts;
use rdr_gateway::routing::{congestion, peak};
use std::sync::Mutex;
use std::time::Duration;

/// How often the learned map is flushed to disk at most.
const SAVE_EVERY: Duration = Duration::from_secs(60);

pub(crate) struct Congestion {
    map: Mutex<congestion::CongestionMap>,
    last_save: Mutex<Instant>,
    path: Option<std::path::PathBuf>,
}

impl Congestion {
    pub(crate) fn load() -> Self {
        let path = congestion::congestion_path();
        let map = path.as_deref().map(congestion::CongestionMap::load).unwrap_or_default();
        Self { map: Mutex::new(map), last_save: Mutex::new(Instant::now()), path }
    }

    pub(crate) fn slot(&self, b: &BackendTarget) -> Option<congestion::Slot> {
        self.map.lock().unwrap().slot(b, &UtcParts::now())
    }
}

/// Records one dispatch outcome; `bad` = slow, failed, rate-limited or 5xx.
pub(crate) fn record(state: &AppState, b: &BackendTarget, bad: bool) {
    let c = &state.congestion;
    let snapshot = {
        let mut map = c.map.lock().unwrap();
        map.record(b, bad, &UtcParts::now());
        let mut last = c.last_save.lock().unwrap();
        (last.elapsed() >= SAVE_EVERY).then(|| {
            *last = Instant::now();
            map.clone()
        })
    };
    if let (Some(map), Some(path)) = (snapshot, c.path.clone()) {
        tokio::task::spawn_blocking(move || {
            if let Err(e) = map.save(&path) {
                warn!("congestion: could not save {}: {e}", path.display());
            }
        });
    }
}

/// An HTTP error counts as congestion only when it is load-related.
pub(crate) fn record_status(state: &AppState, b: &BackendTarget, status: reqwest::StatusCode) {
    if status.as_u16() == 429 || status.is_server_error() {
        record(state, b, true);
    }
}

/// A streamed first token: slow when it used more than half its window.
pub(crate) fn record_first_token(state: &AppState, b: &BackendTarget, waited: Duration, window: Duration) {
    record(state, b, waited > window / 2);
}

/// Peak substitutes first, then busy-at-this-hour backends last.
pub(crate) fn shape_chain(state: &AppState, trace_id: &str, backends: &mut Vec<BackendTarget>) {
    for note in peak::apply(backends, &state.credentials) {
        info!("[{}] Peak: {}", trace_id, note);
    }
    let notes = state.congestion.map.lock().unwrap().demote(backends, &UtcParts::now());
    for note in notes {
        info!("[{}] Congestion: {}", trace_id, note);
    }
}

/// Time-to-first-token budget before a stream hedges to the next backend.
///
/// A flat 5s hedged long prompts that were merely still prefilling, and every
/// hedge is a model switch (plus a transient strike against the backend). The
/// base grows by 1s per 10k prompt tokens, a session's own warm backend gets at
/// least [`WARM_TTFT`] so it is not abandoned for a cold model, and reasoning
/// backends keep their 60s.
pub(crate) fn ttft_limit(b: &BackendTarget, tier: &str, est_tokens: u64, warm: bool) -> Duration {
    let is_reasoning = b.model.contains("reasoner")
        || b.model.contains("r1")
        || b.model == "inference-router"
        || tier == "brain"
        || tier == "heavy";
    if is_reasoning {
        return Duration::from_secs(60);
    }
    let scaled = Duration::from_millis(5_000 + est_tokens / 10);
    let limit = if warm { scaled.max(WARM_TTFT) } else { scaled };
    limit.min(Duration::from_secs(60))
}

/// Minimum first-token wait on the backend that holds a session's warm cache.
const WARM_TTFT: Duration = Duration::from_secs(20);

#[cfg(test)]
mod ttft_tests {
    use super::*;
    use axum::http::HeaderMap;

    fn b(model: &str) -> BackendTarget {
        BackendTarget { name: model.into(), provider: "OpenRouter".into(), url: "https://x".into(), model: model.into(), headers: HeaderMap::new() }
    }

    #[test]
    fn ttft_scales_with_prompt_and_favours_the_warm_backend() {
        let m = b("nvidia/nemotron-3.5-super-vl:free");
        assert_eq!(ttft_limit(&m, "free", 0, false), Duration::from_secs(5));
        assert_eq!(ttft_limit(&m, "free", 60_000, false), Duration::from_secs(11));
        assert_eq!(ttft_limit(&m, "free", 1_000, true), WARM_TTFT);
        assert_eq!(ttft_limit(&m, "free", 400_000, true), Duration::from_secs(45));
        assert_eq!(ttft_limit(&m, "free", 10_000_000, false), Duration::from_secs(60), "capped");
        assert_eq!(ttft_limit(&b("inference-router"), "free", 0, false), Duration::from_secs(60));
    }
}
