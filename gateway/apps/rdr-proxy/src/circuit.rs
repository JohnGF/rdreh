//! In-memory circuit breaker over a failover chain.
//!
//! Drops backends whose key is disabled or out of credits, that sit in a
//! rate-limit cooldown, or that would exceed their quota budget. When nothing
//! survives, the caller answers the client instead of dispatching anyway: a
//! backend already known to be dead only earns another 402.

use crate::prelude::*;
use crate::state::AppState;
use std::collections::HashMap;
use std::time::Duration;

/// Why a chain came out of [`filter_chain`] empty.
pub(crate) enum Blocked {
    /// Some backend frees up after this wait (cooldown or budget window).
    RetryAfter(Duration),
    /// Every backend is disabled, out of credits, or over a limit no wait fixes.
    Unavailable,
}

/// Why `b` cannot take a turn now (key disabled, out of credits, cooling
/// down, over budget), and how long until it might. `None` means usable.
fn block_reason(
    state: &AppState,
    disabled: &rdr_gateway::DisabledKeys,
    cooldowns: &HashMap<String, Instant>,
    account_states: &HashMap<String, rdr_gateway::AccountState>,
    b: &BackendTarget,
    est_tokens: u64,
    now: Instant,
) -> Option<(String, Option<Duration>)> {
    let left = credential_key(&b.headers).and_then(|_| disabled.blocked(&credential_tag(&b.headers), now));
    if let Some(left) = left {
        // No retry hint: waiting out an auth failure never helps a request.
        return Some((format!("key disabled, re-probe in {}s", left.as_secs()), None));
    }
    if credential_is_exhausted(account_states, b) {
        return Some((format!("credential {} no_credits", credential_tag(&b.headers)), None));
    }
    if let Some(expires_at) = cooldowns.get(&backend_cooldown_key(b)).filter(|e| **e > now) {
        let remaining = expires_at.saturating_duration_since(now);
        return Some((format!("cooldown {}s", remaining.as_secs()), Some(remaining)));
    }
    // Another member of b's limit pool hit the shared limit.
    if let Some(pool) = state.budgets.pool_key(b)
        && let Some(expires_at) = cooldowns.get(&pool).filter(|e| **e > now)
    {
        let remaining = expires_at.saturating_duration_since(now);
        let name = pool.trim_start_matches("pool:").rsplit_once(':').map_or(pool.as_str(), |(n, _)| n);
        return Some((format!("pool {name} cooldown {}s", remaining.as_secs()), Some(remaining)));
    }
    if rdr_gateway::providers::iaedu::is_iaedu(b) {
        if let Some(left) = rdr_gateway::providers::iaedu::cooldown_left(now) {
            return Some((format!("IAedu rate-limited, retry in {}s", left.as_secs()), Some(left)));
        }
    }
    if let Err(why) = state.budgets.check(b, est_tokens) {
        return Some((format!("budget: {why}"), state.budgets.retry_after(b, est_tokens)));
    }
    None
}

/// [`block_reason`] for one backend, taking the locks itself. Read-only.
pub(crate) fn backend_block(state: &AppState, b: &BackendTarget, est_tokens: u64) -> Option<(String, Option<Duration>)> {
    let disabled = state.disabled_keys.lock().unwrap();
    let cooldowns = state.cooldowns.lock().unwrap();
    let account_states = state.account_states.lock().unwrap();
    block_reason(state, &disabled, &cooldowns, &account_states, b, est_tokens, Instant::now())
}

/// [`backend_block`] without the retry hint.
pub(crate) fn backend_status(state: &AppState, b: &BackendTarget, est_tokens: u64) -> Option<String> {
    backend_block(state, b, est_tokens).map(|(why, _)| why)
}

pub(crate) fn filter_chain(
    state: &AppState,
    trace_id: &str,
    backends: &mut Vec<BackendTarget>,
    est_tokens: u64,
) -> Result<(), Blocked> {
    let disabled = state.disabled_keys.lock().unwrap();
    let mut cooldowns = state.cooldowns.lock().unwrap();
    let account_states = state.account_states.lock().unwrap();
    let now = Instant::now();
    cooldowns.retain(|_, expires_at| *expires_at > now);

    let mut wait: Option<Duration> = None;
    let mut soonest = |d: Duration| wait = Some(wait.map_or(d, |w| w.min(d)));
    let mut skipped = Vec::new();
    backends.retain(|b| match block_reason(state, &disabled, &cooldowns, &account_states, b, est_tokens, now) {
        None => true,
        Some((why, retry)) => {
            info!("[{}] Bypassing backend [{}]: {}", trace_id, b.name, why);
            if let Some(d) = retry {
                soonest(d);
            }
            skipped.push(format!("{} ({})", b.model, why));
            false
        }
    });

    if !backends.is_empty() {
        return Ok(());
    }
    warn!("[{}] No usable backend in the failover chain: {}", trace_id, skipped.join(", "));
    Err(match wait {
        Some(d) => Blocked::RetryAfter(d),
        None => Blocked::Unavailable,
    })
}

/// The client-facing answer for an empty chain: 429 with `Retry-After` when a
/// wait helps, 503 otherwise. `body` renders the endpoint's error shape.
pub(crate) fn blocked_response(blocked: &Blocked, body: impl Fn(&str, &str) -> Value) -> Response {
    let (status, kind, message, retry) = match blocked {
        Blocked::RetryAfter(d) => {
            // Round up so a client honouring the header never arrives early.
            let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
            let secs = secs.max(1);
            (
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit",
                format!("laya: every backend is rate-limited or over budget; retry in {secs}s"),
                Some(secs),
            )
        }
        Blocked::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "laya: every backend is disabled or out of credits; top up a provider or `POST /v1/laya/credentials/reset`".to_string(),
            None,
        ),
    };
    let mut resp = (status, Json(body(kind, &message))).into_response();
    if let Some(secs) = retry {
        resp.headers_mut().insert("retry-after", HeaderValue::from(secs));
    }
    resp
}
