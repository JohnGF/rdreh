//! Keeps a conversation on the backend that holds its warm prompt cache.
//!
//! Caches are per provider and model, so a mid-task switch (a different tier
//! pick, a failover, a hedge) makes the next turn re-cache the whole prompt.
//! Before the circuit breaker filters the chain, the backend that served the
//! previous turn is moved to the front when its cache is still warm and large.
//! An explicit model or tier in the request is the user's choice and wins; the
//! switch is logged with what it costs.
//!
//! Every decision logs under `cache affinity:` so `journalctl --user -u
//! rdr-proxy | grep 'cache affinity'` shows whether it holds.

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::cache::sessions::Affinity;

/// Groq's free tier only fits prompts up to ~28k chars (8k TPM); see the chain builders.
const GROQ_FREE_MAX_CHARS: usize = 28_000;

/// Whether the warm backend is Groq's free tier and the prompt no longer fits it.
pub(crate) fn outgrew_groq(aff: &Affinity, total_chars: usize) -> bool {
    aff.backend.provider.to_lowercase().contains("groq") && total_chars > GROQ_FREE_MAX_CHARS
}

fn same_backend(a: &BackendTarget, b: &BackendTarget) -> bool {
    a.url == b.url && a.model == b.model
}

fn ktok(n: u64) -> String {
    format!("{}k", n / 1000)
}

fn expiry(a: &Affinity) -> String {
    a.expires_in.map(|d| format!("expires in {}s", d.as_secs())).unwrap_or_else(|| "no stated TTL".into())
}

/// Moves the warm backend to the front of `backends` when the router was free
/// to choose (`auto` or a classifier fallback). Returns the affinity in force,
/// for [`check_survived`] after the circuit breaker runs.
pub(crate) fn apply(
    state: &AppState,
    trace_id: &str,
    client_payload: &Value,
    tier: &str,
    router_chose: bool,
    total_chars: usize,
    backends: &mut Vec<BackendTarget>,
) -> Option<Affinity> {
    let aff = state
        .cache_sessions
        .affinity(client_payload, std::time::Instant::now(), &state.cache_watch)?;
    let picked = backends.first()?.clone();

    if same_backend(&picked, &aff.backend) {
        debug!(
            "[{}] cache affinity: {} already routed to {} ({} tokens warm, {})",
            trace_id, aff.label, aff.backend.model, ktok(aff.at_risk_tokens), expiry(&aff)
        );
        return Some(aff);
    }
    if !router_chose {
        info!(
            "[{}] cache affinity: {} explicitly asked for '{}' ({}); leaving {} costs a re-cache of ~{} tokens",
            trace_id, aff.label, picked.model, tier, aff.backend.model, ktok(aff.at_risk_tokens)
        );
        return None;
    }
    if outgrew_groq(&aff, total_chars) {
        info!(
            "[{}] cache affinity: {} outgrew Groq's free limit ({} chars); moving to {} re-caches ~{} tokens",
            trace_id, aff.label, total_chars, picked.model, ktok(aff.at_risk_tokens)
        );
        return None;
    }
    backends.retain(|b| !same_backend(b, &aff.backend));
    backends.insert(0, aff.backend.clone());
    info!(
        "[{}] cache affinity: kept {} on {} over tier '{}' pick {} ({} tokens warm, {})",
        trace_id, aff.label, aff.backend.model, tier, picked.model, ktok(aff.at_risk_tokens), expiry(&aff)
    );
    Some(aff)
}

/// Below this many warm tokens a re-cache costs less than making the client wait.
const WAIT_MIN_TOKENS: u64 = 20_000;
/// Longest block worth sitting out to keep a paid cache warm.
const WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(8);
/// Default for [`free_wait_max`].
const FREE_WAIT_DEFAULT_SECS: u64 = 60;

/// Longest block worth sitting out to keep a conversation on its free model
/// (`LAYA_FREE_WAIT_SECS`, default 60; 0 hops immediately as before).
///
/// Free re-caching costs nothing, but a different model re-reads the whole
/// transcript cold and re-plans: with several agents on the free pool, hopping
/// on every rate limit made sessions visibly "re-think" mid-task. Free-tier
/// windows are usually under a minute (OpenRouter per-minute caps, Google's
/// `retryDelay`), so waiting one out keeps the session on its model.
fn free_wait_max() -> std::time::Duration {
    static SECS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let secs = *SECS.get_or_init(|| {
        std::env::var("LAYA_FREE_WAIT_SECS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(FREE_WAIT_DEFAULT_SECS)
    });
    std::time::Duration::from_secs(secs)
}

/// Whether re-caching on another backend would be billed. Free tiers and the
/// IAedu grant re-cache at no cost, so they fail over instead of waiting.
fn is_paid(b: &BackendTarget) -> bool {
    if b.provider.contains("(Free)") || rdr_gateway::providers::iaedu::is_iaedu(b) {
        return false;
    }
    !b.url.contains("openrouter.ai") || rdr_gateway::providers::openrouter::is_paid(b)
}

/// How long to wait for the warm backend when a cooldown or budget window
/// blocks it. A paid backend waits up to [`WAIT_MAX`] when it holds a large
/// cache (re-caching is billed); a free one waits up to `free_max` to keep the
/// conversation on its model (see [`free_wait_max`]). Disabled keys, exhausted
/// credits and longer waits fail over as before.
fn wait_plan(
    state: &AppState,
    aff: &Affinity,
    est_tokens: u64,
    free_max: std::time::Duration,
) -> Option<(String, std::time::Duration)> {
    let limit = if is_paid(&aff.backend) {
        if aff.at_risk_tokens < WAIT_MIN_TOKENS {
            return None;
        }
        WAIT_MAX
    } else {
        free_max
    };
    match crate::circuit::backend_block(state, &aff.backend, est_tokens)? {
        (why, Some(wait)) if wait <= limit => Some((why, wait)),
        _ => None,
    }
}

/// Sits out a short block on the warm backend so the circuit breaker keeps
/// it, rather than moving the conversation to another model. Call right before
/// `circuit::filter_chain`.
///
/// Several sessions often wait on the same window (a shared budget pool, one
/// provider's cooldown). Each wakes with its own jitter and re-checks, so they
/// take the freed slots one by one instead of re-tripping the limit together.
pub(crate) async fn wait_for_warm(state: &AppState, trace_id: &str, aff: Option<&Affinity>, est_tokens: u64) {
    let Some(aff) = aff else { return };
    let free_max = free_wait_max();
    let started = std::time::Instant::now();
    for attempt in 0..WAIT_ATTEMPTS {
        let Some((why, wait)) = wait_plan(state, aff, est_tokens, free_max) else { return };
        let total = started.elapsed() + wait;
        if attempt > 0 && total > free_max.max(WAIT_MAX) {
            return;
        }
        let jitter = jitter(trace_id, attempt);
        info!(
            "[{}] cache affinity: waiting {}ms for {} ({}) to keep {} on its model, ~{} tokens warm",
            trace_id, (wait + jitter).as_millis(), aff.backend.model, why, aff.label, ktok(aff.at_risk_tokens)
        );
        tokio::time::sleep(wait + jitter).await;
    }
}

/// Re-checks after waking, for when another session took the freed slot.
const WAIT_ATTEMPTS: u32 = 3;

/// 50–1550ms, stable per request and attempt, so concurrent waiters spread out.
fn jitter(trace_id: &str, attempt: u32) -> std::time::Duration {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (trace_id, attempt).hash(&mut h);
    std::time::Duration::from_millis(50 + h.finish() % 1500)
}

/// Warns when the circuit breaker removed the warm backend from the chain.
pub(crate) fn check_survived(trace_id: &str, aff: Option<&Affinity>, backends: &[BackendTarget]) {
    let Some(aff) = aff else { return };
    if backends.first().is_some_and(|b| same_backend(b, &aff.backend)) {
        return;
    }
    warn!(
        "[{}] cache affinity: lost for {}: {} is in cooldown or out of credits; {} re-caches ~{} tokens",
        trace_id,
        aff.label,
        aff.backend.model,
        backends.first().map(|b| b.model.as_str()).unwrap_or("?"),
        ktok(aff.at_risk_tokens)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdr_gateway::cache::sessions::TurnOutcome;
    use rdr_gateway::cache::CachedUsage;

    fn backend(provider: &str, model: &str) -> BackendTarget {
        BackendTarget {
            name: model.into(),
            provider: provider.into(),
            url: format!("https://{}.example/v1", model),
            model: model.into(),
            headers: HeaderMap::new(),
        }
    }

    fn convo(turns: usize) -> Value {
        let mut messages = vec![json!({ "role": "system", "content": "be careful" }), json!({ "role": "user", "content": "fix it" })];
        for i in 0..turns {
            messages.push(json!({ "role": "assistant", "content": format!("step {i}") }));
            messages.push(json!({ "role": "user", "content": format!("more {i}") }));
        }
        json!({ "model": "auto", "messages": messages })
    }

    /// A state whose conversation last ran on `served` with a 30k-token prompt.
    fn warm_state(served: &BackendTarget) -> AppState {
        let state = AppState::new(std::sync::Arc::new(std::collections::HashMap::new()), None);
        state.cache_sessions.begin_turn("t0", &convo(0), "aider", std::time::Instant::now());
        let u = CachedUsage { prompt_tokens: 30_000, cached_tokens: 0, cache_write_tokens: 0, completion_tokens: 10 };
        state.cache_sessions.finish_turn(
            "t0",
            TurnOutcome { backend: served, usage: Some(&u), replay_body: None },
            &state.cache_watch,
        );
        state
    }

    fn models(chain: &[BackendTarget]) -> Vec<&str> {
        chain.iter().map(|b| b.model.as_str()).collect()
    }

    #[test]
    fn auto_routing_stays_on_the_warm_backend() {
        let ds = backend("DeepSeek Direct", "deepseek-chat");
        let state = warm_state(&ds);
        let mut chain = vec![backend("Google AI Studio (Free)", "gemini-flash"), ds.clone()];
        let aff = apply(&state, "t1", &convo(1), "free", true, 1_000, &mut chain);
        assert!(aff.is_some());
        assert_eq!(models(&chain), vec!["deepseek-chat", "gemini-flash"], "moved to front, not duplicated");

        // Not in the tier's chain at all: inserted.
        let mut chain = vec![backend("Groq Cloud (Free)", "llama")];
        apply(&state, "t2", &convo(1), "free", true, 1_000, &mut chain);
        assert_eq!(models(&chain), vec!["deepseek-chat", "llama"]);
    }

    fn cool_down(state: &AppState, b: &BackendTarget, secs: u64) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        state.cooldowns.lock().unwrap().insert(backend_cooldown_key(b), until);
    }

    fn warm_affinity(state: &AppState) -> Affinity {
        state.cache_sessions.affinity(&convo(1), std::time::Instant::now(), &state.cache_watch).expect("warm")
    }

    #[test]
    fn paid_backends_are_told_apart_from_free_ones() {
        assert!(is_paid(&backend("DeepSeek Direct", "deepseek-chat")));
        assert!(is_paid(&backend("DigitalOcean Gradient AI", "inference-router")));
        assert!(!is_paid(&backend("Groq Cloud (Free)", "llama")));
        let mut or_free = backend("OpenRouter", "thinkingmachines/inkling-small:free");
        or_free.url = "https://openrouter.ai/api/v1/chat/completions".into();
        assert!(!is_paid(&or_free));
        let mut or_paid = or_free.clone();
        or_paid.model = "anthropic/claude-sonnet-4.5".into();
        assert!(is_paid(&or_paid));
    }

    #[test]
    fn short_cooldown_on_paid_cache_is_waited_out() {
        let ds = backend("DeepSeek Direct", "deepseek-chat");
        let state = warm_state(&ds);
        assert!(wait_plan(&state, &warm_affinity(&state), 100, FREE).is_none(), "not blocked: nothing to wait for");

        cool_down(&state, &ds, 3);
        let (_, wait) = wait_plan(&state, &warm_affinity(&state), 100, FREE).expect("waits");
        assert!(wait <= std::time::Duration::from_secs(3));

        cool_down(&state, &ds, 60);
        assert!(wait_plan(&state, &warm_affinity(&state), 100, FREE).is_none(), "too long: fail over");
    }

    const FREE: std::time::Duration = std::time::Duration::from_secs(60);

    #[test]
    fn jitter_spreads_concurrent_waiters() {
        let js: std::collections::HashSet<_> = (0..8).map(|i| jitter(&format!("trc_{i}"), 0)).collect();
        assert!(js.len() > 4, "waiters wake at different times");
        assert!(js.iter().all(|j| *j >= std::time::Duration::from_millis(50) && *j < std::time::Duration::from_millis(1550)));
    }

    #[test]
    fn free_sessions_wait_out_short_limits_to_keep_their_model() {
        let groq = backend("Groq Cloud (Free)", "llama");
        let state = warm_state(&groq);
        cool_down(&state, &groq, 45);
        let (_, wait) = wait_plan(&state, &warm_affinity(&state), 100, FREE).expect("waits on a free model too");
        assert!(wait <= std::time::Duration::from_secs(45));

        cool_down(&state, &groq, 300);
        assert!(wait_plan(&state, &warm_affinity(&state), 100, FREE).is_none(), "too long: fail over");

        cool_down(&state, &groq, 45);
        let off = std::time::Duration::ZERO;
        assert!(wait_plan(&state, &warm_affinity(&state), 100, off).is_none(), "LAYA_FREE_WAIT_SECS=0 hops");
    }

    #[test]
    fn explicit_requests_and_limits_win() {
        let ds = backend("DeepSeek Direct", "deepseek-chat");
        let state = warm_state(&ds);
        let mut chain = vec![backend("OpenAI Direct", "gpt-x")];
        assert!(apply(&state, "t1", &convo(1), "explicit", false, 1_000, &mut chain).is_none());
        assert_eq!(models(&chain), vec!["gpt-x"], "explicit choice untouched");

        let groq = backend("Groq Cloud (Free)", "llama");
        let state = warm_state(&groq);
        let mut chain = vec![ds.clone()];
        assert!(apply(&state, "t1", &convo(1), "free", true, 40_000, &mut chain).is_none());
        assert_eq!(models(&chain), vec!["deepseek-chat"], "too big for Groq's free tier");
    }

    #[test]
    fn new_conversations_route_freely() {
        let state = warm_state(&backend("DeepSeek Direct", "deepseek-chat"));
        let other = json!({ "model": "auto", "messages": [{ "role": "user", "content": "a different task" }] });
        let mut chain = vec![backend("Google AI Studio (Free)", "gemini-flash")];
        assert!(apply(&state, "t1", &other, "free", true, 1_000, &mut chain).is_none());
        assert_eq!(models(&chain), vec!["gemini-flash"]);
    }
}
