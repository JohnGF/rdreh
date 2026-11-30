//! Trace ids, provider prompt-cache telemetry, and `/history` ledger back-fill.

use crate::prelude::*;
use crate::state::AppState;


pub(crate) fn generate_trace_id() -> String {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    let nanos = now.subsec_nanos();
    let secs = now.as_secs();
    let rand_val = (nanos ^ (nanos >> 16)) & 0xFFFF;
    format!("trc_{:x}_{:04x}", secs, rand_val)
}

/// Attaches prompt-cache telemetry headers to an outgoing response.
///
/// `x-rdr-cache` reports the *local* response cache (HIT/MISS). These headers
/// report the *provider* prompt cache, which is the number that actually
/// explains token spend. Absent when the provider reported no usage block.
pub(crate) fn insert_cache_telemetry_headers(
    response: &mut Response,
    usage: Option<&rdr_gateway::cache::CachedUsage>,
) {
    if let Some(u) = usage {
        if let Ok(v) = HeaderValue::from_str(&u.cached_tokens.to_string()) {
            response.headers_mut().insert("x-rdr-cached-tokens", v);
        }
        if let Ok(v) = HeaderValue::from_str(&u.prompt_tokens.to_string()) {
            response.headers_mut().insert("x-rdr-prompt-tokens", v);
        }
        if let Some(ratio) = u.hit_ratio() {
            if let Ok(v) = HeaderValue::from_str(&format!("{:.3}", ratio)) {
                response.headers_mut().insert("x-rdr-prompt-cache-hit", v);
            }
        }
    }
}

/// Fills in prompt-cache telemetry on the most recent `/history` entry for this turn.
///
/// The record is written before the upstream response exists, so usage has to be
/// back-filled once the body has been read.
pub(crate) fn record_turn_usage(
    state: &AppState,
    trace_id: &str,
    usage: Option<&rdr_gateway::cache::CachedUsage>,
) {
    let Some(u) = usage else { return };
    let mut hist = state.history.lock().unwrap();
    if let Some(rec) = hist.iter_mut().find(|r| r.trace_id == trace_id) {
        rec.prompt_tokens = u.prompt_tokens;
        rec.cached_tokens = u.cached_tokens;
        rec.cache_hit_ratio = u.hit_ratio();
    }
}

/// Starts tracking a turn's provider-cache window; the TTL runs from dispatch.
///
/// `client_payload` is the body as the client sent it, which is what decides
/// whether the next turn can reuse this one's cache.
pub(crate) fn begin_cache_turn(
    state: &AppState,
    trace_id: &str,
    client_payload: &Value,
    headers: &HeaderMap,
) {
    let label = crate::handlers::tool_filter::display_label(headers);
    state
        .cache_sessions
        .begin_turn(trace_id, client_payload, &label, std::time::Instant::now());
}

/// Folds a finished turn into its cache session, notes any miss in `/history`,
/// and logs one `cache:` line per turn (hit, miss with its cause, or no usage).
///
/// `replay_body` is the exact upstream body on the Anthropic direct path, the
/// only path whose cache a keepalive can refresh.
pub(crate) fn observe_cache_turn(
    state: &AppState,
    trace_id: &str,
    backend: &BackendTarget,
    usage: Option<&rdr_gateway::cache::CachedUsage>,
    replay_body: Option<&Value>,
) {
    use rdr_gateway::cache::sessions::{MissReason, TurnOutcome};
    let outcome = TurnOutcome { backend, usage, replay_body };
    let report = state.cache_sessions.finish_turn(trace_id, outcome, &state.cache_watch);
    crate::cache_stats::record(state, backend, usage, report.as_ref().and_then(|r| r.miss));
    let Some(report) = report else {
        return;
    };
    log_model_switch(state, trace_id, backend, &report);
    let Some(u) = usage else {
        debug!("[{}] cache: {} reported no usage for {} (hit rate unmeasured)", trace_id, backend.provider, report.label);
        return;
    };
    match report.miss {
        None => info!(
            "[{}] cache: hit {} of {} prompt tokens ({:.0}%) on {} [{}]",
            trace_id,
            u.cached_tokens,
            u.prompt_tokens,
            u.hit_ratio().unwrap_or(0.0) * 100.0,
            backend.model,
            report.label
        ),
        Some(reason) => {
            let mut hist = state.history.lock().unwrap();
            if let Some(rec) = hist.iter_mut().find(|r| r.trace_id == trace_id) {
                rec.cache_miss = Some(reason);
            }
            drop(hist);
            let from = report.previous_model.map(|m| format!(" (was {})", m)).unwrap_or_default();
            match reason {
                // Avoidable: something changed the prefix mid-conversation.
                MissReason::ModelChanged | MissReason::ToolsChanged | MissReason::PrefixChanged | MissReason::TtlExpired => warn!(
                    "[{}] cache: MISS {:?} on {}{} [{}]: {} prompt tokens re-cached",
                    trace_id, reason, backend.model, from, report.label, u.prompt_tokens
                ),
                _ => info!(
                    "[{}] cache: miss {:?} on {} [{}]: {} prompt tokens, {} written",
                    trace_id, reason, backend.model, report.label, u.prompt_tokens, u.cache_write_tokens
                ),
            }
        }
    }
}

/// Logs one `route: switch` line when a conversation lands on a different
/// model than its previous turn. A new model re-reads the whole transcript
/// cold, which is what an agent "re-thinking" mid-task looks like, so each
/// switch says why the previous backend was not used: its current block
/// (cooldown, disabled key, no credits, budget) or, when it is usable, the
/// router's own choice (tier change, hedge, affinity not applied).
fn log_model_switch(
    state: &AppState,
    trace_id: &str,
    backend: &BackendTarget,
    report: &rdr_gateway::cache::sessions::TurnReport,
) {
    let Some(prev) = report.previous_model.as_deref() else {
        return;
    };
    let why = report
        .previous_backend
        .as_ref()
        .and_then(|b| crate::circuit::backend_status(state, b, 0))
        .map(|block| format!("previous backend blocked: {block}"))
        .unwrap_or_else(|| "router choice; previous backend was usable".to_string());
    warn!(
        "[{}] route: switch #{} for [{}] session {}: {} -> {} ({})",
        trace_id,
        report.model_switches,
        report.label,
        &report.session[..report.session.len().min(8)],
        prev,
        backend.model,
        why
    );
}

/// Back-fills a streamed turn's `/history` record and cache session once its stream finishes.
pub(crate) fn turn_usage_sink(
    state: &AppState,
    trace_id: &str,
    backend: &BackendTarget,
    replay_body: Option<Value>,
) -> rdr_gateway::routing::stream::UsageSink {
    let state = state.clone();
    let trace_id = trace_id.to_string();
    let backend = backend.clone();
    Box::new(move |usage| {
        record_turn_usage(&state, &trace_id, usage.as_ref());
        observe_cache_turn(&state, &trace_id, &backend, usage.as_ref(), replay_body.as_ref());
    })
}
