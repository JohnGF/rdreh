//! OpenAI-compatible `/v1/chat/completions`: parse, route, then hand the
//! failover chain to the streaming or unary executor.

use crate::handlers::{chat_stream, chat_unary};
use crate::prelude::*;
use crate::state::AppState;
use crate::telemetry::{generate_trace_id, insert_cache_telemetry_headers, record_turn_usage};

pub(crate) async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Response, (StatusCode, String)> {
    let turn_start = std::time::Instant::now();
    let trace_id = generate_trace_id();
    let stream = payload.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let requested_model = payload.get("model").and_then(|m| m.as_str()).unwrap_or("auto").to_lowercase();

    // Exact SHA-256 Response Cache Layer
    let bypass_cache = headers
        .get("x-rdr-cache")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("no-cache"))
        .unwrap_or(false)
        || headers
            .get("cache-control")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("no-cache"))
            .unwrap_or(false);

    let mut payload = payload;
    let messages = payload.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let prompt = extract_prompt(&messages);
    let total_chars = context_chars(&messages);

    // Tool filtering must run before the cache key so an enforced tool set is
    // part of the key. Shadow mode only records the decision.
    let _ = state.tool_filter.apply(&headers, &prompt, &mut payload);

    let cache_key = if bypass_cache {
        None
    } else {
        ResponseCache::compute_key(&requested_model, &payload)
    };

    if let Some(ref key) = cache_key {
        if let Some(cached) = state.cache.get(key) {
            info!("[{}] Response Cache HIT ({}) for model [{}] in 0ms ($0.00)", trace_id, key, cached.model);
            if stream {
                if let Some(resp) = ResponseCache::to_sse_stream(&cached, &trace_id) {
                    return Ok(resp);
                }
            } else {
                let mut resp = ResponseCache::to_unary_response(&cached, &trace_id);
                // A replayed body must carry the usage captured at insert time,
                // otherwise the turn reads as "zero cached tokens" in /history.
                insert_cache_telemetry_headers(&mut resp, cached.usage.as_ref());
                record_turn_usage(&state, &trace_id, cached.usage.as_ref());
                return Ok(resp);
            }
        }
    }

    // Auto-sync MCP tool profile and log route activations
    if !prompt.is_empty() {
        if let Some(prompt_path) = crate::handlers::prompt_path::prompt_channel(&headers) {
            let p_clone = prompt.clone();
            tokio::spawn(async move {
                crate::handlers::prompt_path::write_prompt(prompt_path, p_clone).await;
            });
        }
        let active_cats = filter_tools_by_prompt(&prompt);
        record_route_activation("rdr_proxy", &active_cats, Some(&prompt));
    }

    // Architectural Safeguard: Runaway Agent Self-Correction Loop Breaker
    if let Some(loop_reason) = check_runaway_loop(&messages) {
        warn!("[{}] Runaway agent loop tripped: {}", trace_id, loop_reason);
        let notice = format!(
            "⚡ [Laya Safeguard — Runaway Loop Breaker]:\n\
            Execution halted to prevent token burn. An agent self-correction loop was detected:\n\
            > {}\n\n\
            If you wish to force execution, reply with 'force' or 'retry', or clarify instructions.",
            loop_reason
        );

        if stream {
            let chunk = json!({
                "id": format!("chatcmpl-{}", trace_id),
                "object": "chat.completion.chunk",
                "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                "model": "rdr-safeguard",
                "choices": [{
                    "index": 0,
                    "delta": { "content": notice },
                    "finish_reason": "stop"
                }]
            });
            let sse = format!("data: {}\n\ndata: [DONE]\n\n", serde_json::to_string(&chunk).unwrap_or_default());
            let mut response = Response::new(Body::from(sse));
            response.headers_mut().insert("Content-Type", HeaderValue::from_static("text/event-stream"));
            if let Ok(val) = HeaderValue::from_str(&trace_id) {
                response.headers_mut().insert("x-rdr-trace-id", val);
            }
            response.headers_mut().insert("x-rdr-safeguard", HeaderValue::from_static("runaway-loop-breaker"));
            return Ok(response);
        } else {
            let completion = json!({
                "id": format!("chatcmpl-{}", trace_id),
                "object": "chat.completion",
                "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                "model": "rdr-safeguard",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": notice },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 }
            });
            let mut response = Response::new(Body::from(serde_json::to_vec(&completion).unwrap_or_default()));
            response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
            if let Ok(val) = HeaderValue::from_str(&trace_id) {
                response.headers_mut().insert("x-rdr-trace-id", val);
            }
            response.headers_mut().insert("x-rdr-safeguard", HeaderValue::from_static("runaway-loop-breaker"));
            return Ok(response);
        }
    }

    let req_clean = requested_model.trim_start_matches("laya/").to_string();

    // 1. Determine the tier, and the backend when the client named a model.
    // `router_chose`: the classifier picked the tier, so cache affinity may override it.
    let direct_only = req_clean.starts_with("direct/");
    let req_effective = req_clean.strip_prefix("direct/").unwrap_or(&req_clean).to_string();
    let (tier, named, router_chose) = match req_effective.as_str() {
        "auto" | "" => {
            let p_lower = prompt.to_lowercase();
            let t = if p_lower.contains("cheapest") || p_lower.contains("free model") || p_lower.contains("zero cost") {
                "free".to_string()
            } else {
                crate::tier::pick(&state, &trace_id, &payload, &prompt, total_chars).await
            };
            (t, None, true)
        }
        "local" | "free" | "normal" | "flash" | "flash_lite" | "brain" | "reasoning" | "thinking" | "heavy" | "pro" => {
            (req_effective.clone(), None, false)
        }
        explicit => match resolve_explicit_model(explicit, &state.credentials) {
            Some(target) => ("explicit".to_string(), Some(target), false),
            None => (crate::tier::pick(&state, &trace_id, &payload, &prompt, total_chars).await, None, true),
        },
    };

    // Failover chain from the model roster: the tier's class first (free before
    // paid, then quality), other classes after, any provider. A named model
    // leads it. Quota and cooldown filtering happen in filter_chain.
    let mut backends: Vec<BackendTarget> = named.into_iter().collect();
    if !(direct_only && !backends.is_empty()) {
        let needs = rdr_gateway::routing::free_pool::Needs::of(&payload);
        let policy = state.model_policy.read().unwrap().clone();
        let (roster, skipped) =
            rdr_gateway::routing::free_pool::tier_chain_with_policy(&tier, &state.credentials, needs, &policy);
        // Missing keys are permanent and listed by GET /free-pool; log only the
        // entries this request ruled out.
        let skipped: Vec<_> = skipped.into_iter().filter(|s| !s.ends_with("(no credentials)")).collect();
        if !skipped.is_empty() {
            info!("[{}] Roster skipped: {}", trace_id, skipped.join(", "));
        }
        for target in roster {
            if !backends.iter().any(|b| backend_cooldown_key(b) == backend_cooldown_key(&target)) {
                backends.push(target);
            }
        }
    }

    // IAedu has no tool-calling surface. Picked explicitly, it answers alone and
    // chat-only (tools dropped, no silent fallback); otherwise agent turns skip it.
    let iaedu_pick = tier == "explicit" && backends.first().is_some_and(rdr_gateway::providers::iaedu::is_iaedu);
    if iaedu_pick {
        if !rdr_gateway::providers::iaedu::supports_payload(&payload) {
            info!("[{}] IAedu picked explicitly: tools dropped, answering chat-only", trace_id);
            rdr_gateway::providers::iaedu::make_chat_only(&mut payload);
        }
        backends.retain(rdr_gateway::providers::iaedu::is_iaedu);
    } else if !rdr_gateway::providers::iaedu::supports_payload(&payload) && backends.len() > 1 {
        backends.retain(|b| !rdr_gateway::providers::iaedu::is_iaedu(b));
    }

    // Peak-priced backends yield to their substitutes; busy-at-this-hour ones go last.
    crate::congestion::shape_chain(&state, &trace_id, &mut backends);

    // Keep a warm conversation on the backend holding its prompt cache.
    let affinity = crate::cache_affinity::apply(
        &state, &trace_id, &payload, &tier, router_chose, total_chars, &mut backends,
    );

    let est_tokens = rdr_gateway::credentials::budget::estimate_tokens(&payload);

    // A warm backend briefly cooling down is worth a short wait: paid ones to avoid
    // a billed re-cache, free ones to keep the session on its model.
    crate::cache_affinity::wait_for_warm(&state, &trace_id, affinity.as_ref(), est_tokens).await;
    // In-memory circuit breaker: never dispatch to a backend already known to be dead.
    if let Err(blocked) = crate::circuit::filter_chain(&state, &trace_id, &mut backends, est_tokens) {
        return Ok(crate::circuit::blocked_response(&blocked, |kind, message| {
            json!({ "error": { "message": message, "type": kind, "code": kind } })
        }));
    }
    crate::cache_affinity::check_survived(&trace_id, affinity.as_ref(), &backends);

    info!("[{}] Routed [{}] (requested '{}') to [{}] model '{}' ({} backends in chain)", trace_id, tier, req_clean, backends[0].provider, backends[0].model, backends.len());

    // Render the history exactly once for the whole turn so every backend in the
    // failover chain sees an identical prefix (prompt-cache stability).
    let sanitized_chain = rdr_gateway::routing::render_history_once(&backends, payload.clone());
    let sanitized_first = sanitized_chain.first().cloned().unwrap_or_else(|| payload.clone());

    // Record turn for /history
    {
        let mut hist = state.history.lock().unwrap();
        let now = std::time::SystemTime::now();
        let datetime = format!("{:02}:{:02}:{:02}", 
            (now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 3600 % 24),
            (now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() / 60 % 60),
            (now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() % 60)
        );
        hist.insert(0, CallRecord {
            trace_id: trace_id.clone(),
            time_str: datetime,
            prompt_snippet: prompt.chars().take(80).collect(),
            context_chars: total_chars,
            latency_ms: turn_start.elapsed().as_millis() as u64,
            requested_model: requested_model.clone(),
            chosen_tier: tier.clone(),
            dispatched_model: backends[0].model.clone(),
            provider: backends[0].provider.clone(),
            prompt_tokens: 0,
            cached_tokens: 0,
            cache_hit_ratio: None,
            cache_miss: None,
        });
        if hist.len() > 50 {
            hist.truncate(50);
        }
    }

    crate::telemetry::begin_cache_turn(&state, &trace_id, &payload, &headers);
    if router_chose {
        state.cache_sessions.note_tier(&trace_id, &tier);
    }

    if stream {
        chat_stream::try_stream(
            state, trace_id, tier, backends, est_tokens, sanitized_chain, sanitized_first, payload, cache_key,
            affinity.as_ref().map(|a| backend_cooldown_key(&a.backend)),
        )
        .await
    } else {
        chat_unary::try_unary(
            state, trace_id, tier, backends, est_tokens, sanitized_chain, sanitized_first,
            cache_key,
        )
        .await
    }
}

