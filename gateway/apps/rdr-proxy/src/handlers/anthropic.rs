//! Anthropic-compatible `/v1/messages`: translate to the internal OpenAI
//! payload, route, then execute the failover chain in the wire dialect.

use crate::handlers::{anthropic_stream, anthropic_unary};
use crate::prelude::*;
use crate::state::AppState;
use crate::telemetry::generate_trace_id;

pub(crate) async fn anthropic_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> Result<Response, (StatusCode, String)> {
    let turn_start = std::time::Instant::now();
    let trace_id = generate_trace_id();
    let stream = payload.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let requested_model = payload.get("model").and_then(|m| m.as_str()).unwrap_or("auto").to_lowercase();

    // 1. Translate inbound Anthropic payload to internal OpenAI payload
    let openai_payload = match anthropic_request_to_openai(&payload) {
        Ok(p) => p,
        Err(e) => return Err((StatusCode::BAD_REQUEST, format!("Malformed Anthropic request payload: {}", e))),
    };

    let mut openai_payload = openai_payload;
    let messages = openai_payload.get("messages").and_then(|m| m.as_array()).cloned().unwrap_or_default();
    let prompt = extract_prompt(&messages);
    let _ = state.tool_filter.apply(&headers, &prompt, &mut openai_payload);
    let total_chars = context_chars(&messages);

    // 2. Auto-sync MCP tool profile and log route activations
    if !prompt.is_empty() {
        if let Some(prompt_path) = crate::handlers::prompt_path::prompt_channel(&headers) {
            let p_clone = prompt.clone();
            tokio::spawn(async move {
                crate::handlers::prompt_path::write_prompt(prompt_path, p_clone).await;
            });
        }
        let active_cats = filter_tools_by_prompt(&prompt);
        record_route_activation("claude_code", &active_cats, Some(&prompt));
    }

    // 4. Architectural Safeguard: Runaway Agent Self-Correction Loop Breaker
    if let Some(loop_reason) = check_runaway_loop(&messages) {
        warn!("[{}] [Anthropic API] Runaway agent loop tripped: {}", trace_id, loop_reason);
        let notice = format!(
            "⚡ [Laya Safeguard — Runaway Loop Breaker]:\n\
            Execution halted to prevent token burn. An agent self-correction loop was detected:\n\
            > {}\n\n\
            If you wish to force execution, reply with 'force' or 'retry', or clarify instructions.",
            loop_reason
        );

        if stream {
            let mut state_m = OpenAiToAnthropicStreamState::new(&trace_id, &requested_model);
            let synthetic_chunk = json!({
                "choices": [{
                    "delta": { "content": notice },
                    "finish_reason": "stop"
                }]
            });
            let mut sse = String::new();
            for evt in state_m.handle_openai_chunk(&synthetic_chunk) {
                sse.push_str(&evt);
            }
            for evt in state_m.finalize_stream() {
                sse.push_str(&evt);
            }
            let mut response = Response::new(Body::from(sse));
            response.headers_mut().insert("Content-Type", HeaderValue::from_static("text/event-stream"));
            if let Ok(val) = HeaderValue::from_str(&trace_id) {
                response.headers_mut().insert("x-rdr-trace-id", val);
            }
            response.headers_mut().insert("x-rdr-safeguard", HeaderValue::from_static("runaway-loop-breaker"));
            return Ok(response);
        } else {
            let anthropic_resp = json!({
                "id": format!("msg_{}", trace_id),
                "type": "message",
                "role": "assistant",
                "model": "rdr-safeguard",
                "content": [{ "type": "text", "text": notice }],
                "stop_reason": "end_turn",
                "stop_sequence": null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            });
            let mut response = Response::new(Body::from(serde_json::to_vec(&anthropic_resp).unwrap_or_default()));
            response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
            if let Ok(val) = HeaderValue::from_str(&trace_id) {
                response.headers_mut().insert("x-rdr-trace-id", val);
            }
            response.headers_mut().insert("x-rdr-safeguard", HeaderValue::from_static("runaway-loop-breaker"));
            return Ok(response);
        }
    }

    let req_clean = requested_model.trim_start_matches("laya/").to_string();

    // 5. Determine the tier, and the backend when the client named a model.
    // `router_chose`: the classifier picked the tier, so cache affinity may override it.
    let (tier, named, router_chose) = match req_clean.as_str() {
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
            (req_clean.clone(), None, false)
        }
        explicit => match resolve_explicit_model(explicit, &state.credentials) {
            Some(target) => ("explicit".to_string(), Some(target), false),
            None => (crate::tier::pick(&state, &trace_id, &payload, &prompt, total_chars).await, None, true),
        },
    };

    // Failover chain from the model roster: the tier's class first (free before
    // paid, then quality), other classes after, any provider. A named model
    // leads it. Quota and cooldown filtering happen in filter_chain.
    let needs = rdr_gateway::routing::free_pool::Needs::of(&openai_payload);
    let policy = state.model_policy.read().unwrap().clone();
    let (roster, skipped) =
        rdr_gateway::routing::free_pool::tier_chain_with_policy(&tier, &state.credentials, needs, &policy);
    // Missing keys are permanent and listed by GET /free-pool; log only the
    // entries this request ruled out.
    let skipped: Vec<_> = skipped.into_iter().filter(|s| !s.ends_with("(no credentials)")).collect();
    if !skipped.is_empty() {
        info!("[{}] Roster skipped: {}", trace_id, skipped.join(", "));
    }
    let mut backends: Vec<BackendTarget> = named.into_iter().collect();
    for target in roster {
        if !backends.iter().any(|b| backend_cooldown_key(b) == backend_cooldown_key(&target)) {
            backends.push(target);
        }
    }

    // The Messages path posts OpenAI JSON; IAedu speaks neither, so never pick it here.
    if backends.len() > 1 {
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
            json!({ "type": "error", "error": { "type": if kind == "rate_limit" { "rate_limit_error" } else { "overloaded_error" }, "message": message } })
        }));
    }
    crate::cache_affinity::check_survived(&trace_id, affinity.as_ref(), &backends);

    info!("[{}] Anthropic API Routed [{}] (requested '{}') to [{}] model '{}' ({} backends in chain)", trace_id, tier, req_clean, backends[0].provider, backends[0].model, backends.len());

    // Render history once per turn (prefix-stable across failover).
    let sanitized_chain =
        rdr_gateway::routing::render_history_once(&backends, openai_payload.clone());
    let sanitized_first = sanitized_chain.first().cloned().unwrap_or_else(|| openai_payload.clone());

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
            provider: format!("Anthropic/{}", backends[0].provider),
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
        anthropic_stream::try_stream(
            state,
            trace_id,
            tier,
            requested_model,
            backends,
            est_tokens,
            sanitized_chain,
            sanitized_first,
            payload,
            affinity.as_ref().map(|a| backend_cooldown_key(&a.backend)),
        )
        .await
    } else {
        anthropic_unary::try_unary(
            state,
            trace_id,
            tier,
            requested_model,
            backends,
            est_tokens,
            sanitized_chain,
            sanitized_first,
            payload,
        )
        .await
    }
}

