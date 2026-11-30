//! `/cache`: provider prompt-cache windows per conversation, and keepalive control.

use crate::prelude::*;
use crate::state::AppState;
use axum::extract::Query;

#[derive(serde::Deserialize)]
pub(crate) struct StatusQuery {
    format: Option<String>,
}

/// `GET /cache` lists sessions as JSON; `?format=tmux` returns one short line
/// for a status bar (empty when nothing is counting down).
pub(crate) async fn cache_status(State(state): State<AppState>, Query(q): Query<StatusQuery>) -> Response {
    let views = state.cache_sessions.views(std::time::Instant::now());
    if q.format.as_deref() == Some("tmux") {
        let cfg = &state.cache_watch;
        let line = views
            .iter()
            .filter(|v| v.prefix_tokens >= cfg.min_prefix_tokens)
            .find(|v| v.expires_in_secs.is_some_and(|s| s > 0))
            .map(|v| {
                let secs = v.expires_in_secs.unwrap_or(0);
                let (icon, color) = if v.armed > 0 {
                    ("🔥", "#A3BE8C")
                } else if secs as u64 <= cfg.warn_lead.as_secs() {
                    ("⏳", "#EBCB8B")
                } else {
                    ("❄", "#81A1C1")
                };
                let ratio = v.hit_ratio.map(|r| format!(" {:.0}%", r * 100.0)).unwrap_or_default();
                format!("#[fg={}]{} {} {}{}#[default]", color, icon, v.label, crate::telegram::countdown(secs), ratio)
            })
            .unwrap_or_default();
        return line.into_response();
    }
    Json(json!({
        "policy": state.cache_watch.policy,
        "max_pings": state.cache_watch.max_pings,
        "warn_lead_secs": state.cache_watch.warn_lead.as_secs(),
        "min_prefix_tokens": state.cache_watch.min_prefix_tokens,
        "sessions": views,
    }))
    .into_response()
}

#[derive(serde::Deserialize, Default)]
pub(crate) struct ArmBody {
    pings: Option<u32>,
}

/// `POST /cache/{id}/keepalive` with optional `{"pings": n}`.
pub(crate) async fn arm_keepalive(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<ArmBody>>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let pings = body.and_then(|b| b.0.pings).unwrap_or(state.cache_watch.max_pings);
    state
        .cache_sessions
        .arm(&id, pings, std::time::Instant::now())
        .map(|v| Json(json!(v)))
        .map_err(|e| {
            let code = if e == "unknown session" { StatusCode::NOT_FOUND } else { StatusCode::CONFLICT };
            (code, e.to_string())
        })
}

/// `POST /cache/{id}/release`: let this idle stretch lapse without warnings.
pub(crate) async fn release_keepalive(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    state
        .cache_sessions
        .release(&id, std::time::Instant::now())
        .map(|v| Json(json!(v)))
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()))
}

#[derive(serde::Deserialize)]
pub(crate) struct StatsQuery {
    days: Option<usize>,
}

/// `GET /cache-stats?days=N` (default 7): prompt-cache hit rate per provider
/// over the latest N recorded days, token-weighted, with miss reasons.
pub(crate) async fn cache_stats(State(state): State<AppState>, Query(q): Query<StatsQuery>) -> Json<Value> {
    use rdr_gateway::cache::stats::{CacheStats, Counts};
    let days = q.days.unwrap_or(7).clamp(1, rdr_gateway::cache::stats::KEEP_DAYS);
    let stats = state.cache_stats.stats.lock().unwrap().clone();
    let totals = stats.totals(days);
    let row = |c: &Counts| {
        json!({
            "turns": c.turns,
            "unmeasured": c.unmeasured,
            "prompt_tokens": c.prompt_tokens,
            "cached_tokens": c.cached_tokens,
            "hit_rate": c.hit_rate(),
            "misses": c.misses,
        })
    };
    let mut providers: Vec<(&String, &Counts)> = totals.iter().collect();
    providers.sort_by(|a, b| b.1.prompt_tokens.cmp(&a.1.prompt_tokens));
    Json(json!({
        "days": days,
        "since": stats.days.keys().rev().take(days).last(),
        "overall": row(&CacheStats::overall(&totals)),
        "providers": providers.into_iter().map(|(p, c)| {
            let mut v = row(c);
            v["provider"] = json!(p);
            v
        }).collect::<Vec<_>>(),
    }))
}
