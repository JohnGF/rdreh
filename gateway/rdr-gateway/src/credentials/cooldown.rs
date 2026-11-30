//! Cooldown classification and application for backend failures.
//!
//! Pure classification ([`classify_backend_error`]) is kept separate from the
//! side effects in [`handle_backend_error`] so the ordering rules are unit
//! testable without a running proxy. Precedence is auth -> billing ->
//! misconfigured model -> rate limit -> transient server error -> none.
//!
//! Transient failures (5xx, overload, timeouts, dropped connections) only cool
//! a backend down after [`TRANSIENT_ALLOWED_FAILS`] within
//! [`TRANSIENT_WINDOW`], mirroring LiteLLM's `allowed_fails`: one blip should
//! not drop a backend, a dead one should stop eating every request's timeout.

use super::{
    backend_cooldown_key, extract_error_detail, persist_account_states, record_account_state,
    unix_now, AccountState,
};
use crate::providers::BackendTarget;
use axum::http::{HeaderMap, StatusCode};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tracing::{info, warn};

/// Borrowed view of a proxy's credential bookkeeping.
///
/// The app owns the `Arc<Mutex<..>>` values; this module only needs to borrow
/// them, which keeps cooldown policy independent of the app state type.
pub struct CredentialTracking<'a> {
    pub disabled_keys: &'a Mutex<super::DisabledKeys>,
    pub account_states: &'a Mutex<HashMap<String, AccountState>>,
    pub cooldowns: &'a Mutex<HashMap<String, Instant>>,
    /// Recent transient failure times per [`backend_cooldown_key`].
    pub transient_failures: &'a Mutex<HashMap<String, Vec<Instant>>>,
    /// Limit pools from `providers.toml`; a rate limit on one member cools
    /// the whole pool ([`super::Budgets::pool_key`]).
    pub budgets: &'a super::Budgets,
}

pub const TRANSIENT_WINDOW: Duration = Duration::from_secs(60);
pub const TRANSIENT_ALLOWED_FAILS: usize = 3;
pub const TRANSIENT_COOLDOWN_SECS: u64 = 30;
/// A missing or misspelled model fails every request until config changes.
const MISCONFIGURED_COOLDOWN_SECS: u64 = 3600;
/// A dead BYOK key stays dead until the user fixes it at the aggregator.
const UPSTREAM_BYOK_AUTH_COOLDOWN_SECS: u64 = 3600;
/// The aggregator's own upstream credential failed; it usually rotates away.
const UPSTREAM_AUTH_COOLDOWN_SECS: u64 = 300;

/// The provider behind an aggregator, when the error was relayed from it.
///
/// OpenRouter wraps upstream failures as
/// `{"error":{"message":"Provider returned error","metadata":{"provider_name":..,"is_byok":..,"raw":..}}}`.
/// Returns `(provider_name, is_byok)`.
pub fn relayed_upstream(text: &str) -> Option<(String, bool)> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let meta = v.get("error")?.get("metadata")?;
    let provider = meta.get("provider_name")?.as_str()?.to_string();
    let byok = meta.get("is_byok").and_then(|b| b.as_bool()).unwrap_or(false);
    Some((provider, byok))
}

/// Longest cooldown for a spent per-day quota; a day's window always resets
/// within this.
const DAILY_QUOTA_MAX_SECS: u64 = 24 * 60 * 60;
/// Per-day quota spent but no retry hint given: re-probe hourly.
const DAILY_QUOTA_DEFAULT_SECS: u64 = 3600;

/// The 429 is for a per-day quota, not a per-minute window. Wordings seen:
/// Google `...PerDay...` quota ids and "per day" descriptions, Groq "tokens
/// per day (TPD)", OpenRouter "free-models-per-day".
fn is_daily_quota(lower: &str) -> bool {
    lower.contains("perday") || lower.contains("per day") || lower.contains("per-day")
}

fn looks_like_auth_failure(status: StatusCode, lower: &str) -> bool {
    status == StatusCode::UNAUTHORIZED
        || lower.contains("account_state_invalid")
        || lower.contains("unauthenticated")
        || lower.contains("api key not valid")
        || lower.contains("api_key_invalid")
        || (lower.contains("disabled") && (lower.contains("key") || lower.contains("account")))
}

pub fn extract_retry_after(headers: &HeaderMap, body: &str) -> Option<u64> {
    // 1. Check standard Retry-After header (seconds)
    if let Some(val) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        if let Ok(secs) = val.trim().parse::<u64>() {
            return Some(secs);
        }
    }

    // 2. Check Google RPC RetryInfo in JSON body: "retryDelay": "30s"
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
        // Top-level or error-scoped retryDelay (Google quota errors put it next to the status).
        for candidate in [
            val.get("retryDelay"),
            val.get("error").and_then(|e| e.get("retryDelay")),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(delay_str) = candidate.as_str() {
                if let Some(secs_str) = delay_str.trim().strip_suffix('s') {
                    if let Ok(secs) = secs_str.parse::<u64>() {
                        return Some(secs);
                    }
                }
            }
        }

        if let Some(details) = val.get("error").and_then(|e| e.get("details")).and_then(|d| d.as_array()) {
            for d in details {
                if let Some(delay_str) = d.get("retryDelay").and_then(|s| s.as_str()) {
                    if let Some(secs_str) = delay_str.trim().strip_suffix('s') {
                        if let Ok(secs) = secs_str.parse::<u64>() {
                            return Some(secs);
                        }
                    }
                }
            }
        }
    }

    // 3. Fallback scan for "retryDelay": "<N>s"
    if let Some(idx) = body.find("\"retryDelay\"") {
        let snippet = &body[idx..body.len().min(idx + 60)];
        for token in snippet.split(|c: char| !c.is_numeric() && c != 's') {
            if let Some(num) = token.strip_suffix('s') {
                if let Ok(secs) = num.parse::<u64>() {
                    return Some(secs);
                }
            }
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CooldownClass {
    /// Credential is dead; disable it for the lifetime of the process.
    DisabledKey,
    /// Account-level billing exhaustion; long terminal cooldown.
    Terminal(u64),
    /// Transient rate limit or quota window; short retryable cooldown.
    Retryable(u64),
    /// The backend's model does not exist for this key; long cooldown, no
    /// account state (the credential itself is fine).
    Misconfigured(u64),
    /// An aggregator (OpenRouter) relayed an auth failure from the provider
    /// behind it, e.g. a dead BYOK key. The aggregator key is fine, so only
    /// this backend cools down.
    UpstreamAuth(u64),
    /// Server-side failure; counts toward [`TRANSIENT_ALLOWED_FAILS`].
    Transient,
    /// No cooldown applies.
    None,
}

impl CooldownClass {
    /// Stable name used in logs and incident fixtures.
    pub fn name(self) -> &'static str {
        match self {
            CooldownClass::DisabledKey => "disabled-key",
            CooldownClass::Terminal(_) => "terminal-billing",
            CooldownClass::Retryable(_) => "retryable-rate-limit",
            CooldownClass::Misconfigured(_) => "misconfigured-model",
            CooldownClass::UpstreamAuth(_) => "upstream-auth",
            CooldownClass::Transient => "transient",
            CooldownClass::None => "none",
        }
    }

    fn cooldown_secs(self) -> Option<u64> {
        match self {
            CooldownClass::Terminal(secs)
            | CooldownClass::Retryable(secs)
            | CooldownClass::Misconfigured(secs)
            | CooldownClass::UpstreamAuth(secs) => Some(secs),
            CooldownClass::DisabledKey | CooldownClass::Transient | CooldownClass::None => None,
        }
    }
}

/// Single decision point for backend error handling. Pure so it can be unit tested
/// without `AppState`; precedence is auth -> billing -> misconfigured ->
/// rate limit -> transient -> none.
pub fn classify_backend_error(status: StatusCode, headers: &HeaderMap, text: &str) -> CooldownClass {
    let lower = text.to_ascii_lowercase();

    // 0. Auth failure relayed from the provider behind an aggregator. The
    // aggregator key still works for every other model, so disabling it
    // would take down the whole aggregator (seen 2026-11-03: a dead BYOK
    // Google key behind `openrouter/free` disabled every OpenRouter model).
    if let Some((_, byok)) = relayed_upstream(text).filter(|_| looks_like_auth_failure(status, &lower)) {
        return CooldownClass::UpstreamAuth(if byok {
            UPSTREAM_BYOK_AUTH_COOLDOWN_SECS
        } else {
            UPSTREAM_AUTH_COOLDOWN_SECS
        });
    }

    // 1. Permanent authentication failure.
    if looks_like_auth_failure(status, &lower)
        // Anthropic 400 for an org-level key without anthropic-workspace-id:
        // every request fails identically until the config changes.
        || lower.contains("not scoped to a workspace")
    {
        return CooldownClass::DisabledKey;
    }

    // 2. Terminal billing / prepayment exhaustion. Must win over any
    // RESOURCE_EXHAUSTED text Google puts in the same payload.
    // NOTE: a bare "billing" match is wrong here. Ordinary free-tier 429
    // bodies say "check your plan and billing details", which is a
    // retryable quota window, not a depleted account.
    if status == StatusCode::PAYMENT_REQUIRED
        || lower.contains("prepayment credits")
        || lower.contains("credits are depleted")
        || lower.contains("insufficient credits")
        || lower.contains("insufficient_quota")
        || lower.contains("payment_required")
        // OpenRouter 403 when a key hits its spend cap ("total limit").
        || lower.contains("key limit exceeded")
        || (lower.contains("billing") && (lower.contains("depleted") || lower.contains("prepay")))
    {
        return CooldownClass::Terminal(3600);
    }

    // 3. Model not served for this key (OpenRouter "No endpoints found",
    // OpenAI-style model_not_found). Request-independent, so cool it long.
    if status == StatusCode::NOT_FOUND
        && (lower.contains("model") || lower.contains("endpoints found"))
    {
        return CooldownClass::Misconfigured(MISCONFIGURED_COOLDOWN_SECS);
    }

    // 4. Retryable rate limit / quota window.
    if status == StatusCode::TOO_MANY_REQUESTS
        || lower.contains("resource_exhausted")
        || lower.contains("quota")
        || lower.contains("rate limit")
        || lower.contains("rate_limit_exceeded")
        || lower.contains("quota_value")
    {
        // A per-day quota will not refill in minutes: honour the provider's
        // wait (Google sends e.g. 51885s) instead of re-probing every 10 min
        // (seen 2026-11-03: a spent 20-RPD Gemini key was retried all day).
        let (default, max) = if is_daily_quota(&lower) {
            (DAILY_QUOTA_DEFAULT_SECS, DAILY_QUOTA_MAX_SECS)
        } else {
            (30, 600)
        };
        let secs = extract_retry_after(headers, text)
            .unwrap_or(default)
            .clamp(15, max);
        return CooldownClass::Retryable(secs);
    }

    // 5. Server-side failure. Anthropic signals overload with 529.
    if status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || lower.contains("overloaded")
    {
        return CooldownClass::Transient;
    }

    CooldownClass::None
}

/// What the failover loop should do after a backend error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failover {
    /// Try the next backend in the chain.
    Next,
    /// The prompt does not fit this backend; only a backend with a larger
    /// context window can succeed, so skip the rest.
    NeedsLargerContext,
}

/// Provider wordings for "prompt exceeds the context window", collected from
/// LiteLLM's exception mapping. Gemini, Anthropic, OpenAI-compatible and
/// OpenRouter each phrase it differently, and most send a plain 400.
pub fn is_context_overflow(status: StatusCode, text: &str) -> bool {
    if status == StatusCode::PAYLOAD_TOO_LARGE && !text.to_ascii_lowercase().contains("per minute") {
        return true;
    }
    if !status.is_client_error() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "too many input tokens",
        "exceeds the maximum number of tokens",
        "exceeds the context window",
        "maximum input length",
        "input is too long",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// Keep the later expiry so a short retryable cooldown can never shorten a
/// terminal billing cooldown already in place.
pub fn merge_cooldown(existing: Option<Instant>, new_expiry: Instant) -> Instant {
    match existing {
        Some(current) if current > new_expiry => current,
        _ => new_expiry,
    }
}

pub fn handle_backend_error(
    trace_id: &str,
    b: &BackendTarget,
    status: StatusCode,
    headers: &HeaderMap,
    text: &str,
    tracking: &CredentialTracking<'_>,
) -> Failover {
    warn!("[{}] Backend [{}] error {}: {}", trace_id, b.name, status, text);

    if is_context_overflow(status, text) {
        info!(
            "[{}] Backend [{}] rejected the prompt as too long; skipping to a larger context window.",
            trace_id, b.name
        );
        return Failover::NeedsLargerContext;
    }

    let class = classify_backend_error(status, headers, text);
    match class {
        CooldownClass::DisabledKey => {
            let tag = super::credential_tag(&b.headers);
            let wait = tracking.disabled_keys.lock().unwrap().disable(
                &tag,
                &b.name,
                &extract_error_detail(text),
                Instant::now(),
            );
            warn!(
                "[{}] Backend [{}] classified (class=disabled-key): credential {} off for {}s, then re-probed.",
                trace_id, b.name, tag, wait.as_secs()
            );
        }
        CooldownClass::Transient => record_transient_failure(trace_id, b, tracking),
        CooldownClass::UpstreamAuth(secs) => {
            apply_cooldown(tracking, b, secs);
            let (provider, byok) = relayed_upstream(text).unwrap_or_default();
            warn!(
                "[{}] Backend [{}] classified (class=upstream-auth, seconds={}): {} rejected {}; the aggregator key stays enabled.",
                trace_id,
                b.name,
                secs,
                provider,
                if byok { "your BYOK key (fix it in the aggregator's integrations settings)" } else { "the aggregator's credential" }
            );
        }
        CooldownClass::Terminal(_) | CooldownClass::Retryable(_) | CooldownClass::Misconfigured(_) => {
            if matches!(class, CooldownClass::Terminal(_)) {
                let detail = extract_error_detail(text);
                if let Some(tag) =
                    record_account_state(tracking.account_states, b, &detail, unix_now())
                {
                    let (stored_detail, snapshot) = {
                        let map = tracking.account_states.lock().unwrap();
                        let stored = map
                            .get(&tag)
                            .map(|s| s.detail.clone())
                            .unwrap_or(detail);
                        (stored, map.clone())
                    };
                    warn!(
                        "[{}] Credential {} for [{}] marked no_credits ({}) - excluded from chains until POST /v1/laya/credentials/reset",
                        trace_id, tag, b.name, stored_detail
                    );
                    persist_account_states(&snapshot);
                }
            }
            let secs = class.cooldown_secs().unwrap_or(0);
            apply_cooldown(tracking, b, secs);
            let class_name = class.name();
            warn!(
                "[{}] Backend [{}] classified (class={}, seconds={}).",
                trace_id, b.name, class_name, secs
            );
            // A limit shared by the pool is spent for every member. A 429
            // relayed from the provider behind an aggregator is about that
            // one model's upstream, so it stays on the model alone.
            if matches!(class, CooldownClass::Retryable(_))
                && relayed_upstream(text).is_none()
                && let Some(pool) = tracking.budgets.pool_key(b)
            {
                apply_cooldown_key(tracking, pool.clone(), secs);
                warn!(
                    "[{}] Backend [{}] shares limit pool {}; the whole pool cools for {}s.",
                    trace_id, b.name, pool, secs
                );
            }
        }
        CooldownClass::None => {}
    }
    Failover::Next
}

/// Timeouts, refused connections and empty or broken streams: no HTTP status
/// to classify, but the same signal as a 5xx.
pub fn handle_transport_failure(trace_id: &str, b: &BackendTarget, tracking: &CredentialTracking<'_>) {
    record_transient_failure(trace_id, b, tracking);
}

fn record_transient_failure(trace_id: &str, b: &BackendTarget, tracking: &CredentialTracking<'_>) {
    let now = Instant::now();
    let b_key = backend_cooldown_key(b);
    let tripped = {
        let mut failures = tracking.transient_failures.lock().unwrap();
        let recent = failures.entry(b_key.clone()).or_default();
        recent.retain(|t| now.duration_since(*t) < TRANSIENT_WINDOW);
        recent.push(now);
        let tripped = recent.len() >= TRANSIENT_ALLOWED_FAILS;
        if tripped {
            failures.remove(&b_key);
        }
        tripped
    };
    if tripped {
        apply_cooldown(tracking, b, TRANSIENT_COOLDOWN_SECS);
        warn!(
            "[{}] Backend [{}] classified (class=transient, seconds={}) after {} failures in {}s.",
            trace_id, b.name, TRANSIENT_COOLDOWN_SECS, TRANSIENT_ALLOWED_FAILS, TRANSIENT_WINDOW.as_secs()
        );
    }
}

fn apply_cooldown(tracking: &CredentialTracking<'_>, b: &BackendTarget, secs: u64) {
    apply_cooldown_key(tracking, backend_cooldown_key(b), secs);
}

fn apply_cooldown_key(tracking: &CredentialTracking<'_>, key: String, secs: u64) {
    let expires_at = Instant::now() + Duration::from_secs(secs);
    tracking
        .cooldowns
        .lock()
        .unwrap()
        .entry(key)
        .and_modify(|current| *current = merge_cooldown(Some(*current), expires_at))
        .or_insert(expires_at);
}

