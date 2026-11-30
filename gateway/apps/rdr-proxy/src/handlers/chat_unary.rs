//! Buffered (non-streaming) failover path for `/v1/chat/completions`.

use crate::state::AppState;
use crate::prelude::*;
use crate::telemetry::{insert_cache_telemetry_headers, record_turn_usage};

/// Tries each backend in order until one answers with a complete body.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_unary(
    state: AppState,
    trace_id: String,
    tier: String,
    backends: Vec<BackendTarget>,
    est_tokens: u64,
    sanitized_chain: Vec<Value>,
    sanitized_first: Value,
    cache_key: Option<String>,
) -> Result<Response, (StatusCode, String)> {
    // Set once a backend rejects the prompt as too long: only backends with a
    // larger window are worth trying, and that error is the honest answer.
    let mut min_context: Option<usize> = None;
    let mut overflow_err: Option<(StatusCode, String)> = None;
    for (i, b) in backends.iter().enumerate() {
        if min_context.is_some_and(|min| context_window(b, &state.credentials) <= min) {
            info!("[{}] Skipping [{}]: context window no larger than the one that overflowed", trace_id, b.name);
            continue;
        }
        // Provider Concurrency Limiter:
        let permit = if i < backends.len() - 1 {
            match state.limiter.acquire_timeout(&b.provider, std::time::Duration::from_millis(50)).await {
                Ok(p) => p,
                Err(_) => {
                    warn!("[{}] Concurrency limit reached for provider [{}]. Failing over...", trace_id, b.provider);
                    continue;
                }
            }
        } else {
            match state.limiter.acquire_timeout(&b.provider, std::time::Duration::from_secs(10)).await {
                Ok(p) => p,
                Err(_) => {
                    warn!("[{}] Concurrency limit timeout on terminal provider [{}]", trace_id, b.provider);
                    return Err((StatusCode::TOO_MANY_REQUESTS, "Provider concurrency limit reached".into()));
                }
            }
        };

        let sanitized = if i == 0 {
            sanitized_first.clone()
        } else {
            sanitized_chain.get(i).cloned().unwrap_or_else(|| sanitized_first.clone())
        };
        let mut iaedu_pending = None;
        let mut req = if rdr_gateway::providers::iaedu::is_iaedu(b) {
            let (content_type, form, pending) = rdr_gateway::providers::iaedu::form_body(&state.credentials, &sanitized);
            iaedu_pending = Some(pending);
            state.client.post(rdr_gateway::providers::upstream_url(&b.url)).header("Content-Type", content_type).body(form)
        } else {
            state.client.post(rdr_gateway::providers::upstream_url(&b.url)).json(&sanitized)
        };
        // `headers()` replaces rather than appends: `.json()` already set
        // Content-Type, and a duplicate makes Mistral read the body as a string (422).
        // IAedu's multipart Content-Type is set explicitly and must win.
        let mut extra = b.headers.clone();
        extra.remove(axum::http::header::CONTENT_TYPE);
        req = req.headers(extra);

        let is_reasoning = b.model.contains("reasoner") || b.model.contains("r1") || b.model == "inference-router" || tier == "brain" || tier == "heavy";
        let unary_limit = if is_reasoning {
            std::time::Duration::from_secs(60)
        } else {
            std::time::Duration::from_millis(4000)
        };

        state.budgets.record(b, est_tokens);
        let send_res = tokio::time::timeout(unary_limit, req.send()).await;
        match send_res {
            Ok(Ok(resp)) => {
                let status = resp.status();
                if status.is_client_error() || status.is_server_error() {
                    let headers = resp.headers().clone();
                    let text = resp.text().await.unwrap_or_default();
                    let decision = handle_backend_error(&trace_id, b, status, &headers, &text, &state.tracking());
                    crate::congestion::record_status(&state, b, status);
                    drop(permit);
                    if decision == Failover::NeedsLargerContext {
                        min_context = Some(context_window(b, &state.credentials));
                        overflow_err = Some((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_REQUEST), text.clone()));
                    }
                    if i < backends.len() - 1 {
                        info!("[{}] Failing over unary to [{}]...", trace_id, backends[i + 1].name);
                        continue;
                    }
                    return Err((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), text));
                }

                let bytes = resp.bytes().await.map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()))?;
                crate::congestion::record(&state, b, false);
                let bytes = if rdr_gateway::providers::iaedu::is_iaedu(b) {
                    rdr_gateway::providers::iaedu::completion_bytes(&bytes, &b.model, iaedu_pending.take())
                } else {
                    bytes
                };

                // Before the cache, so a hit can't replay the tags.
                let bytes = rdr_gateway::routing::thought_tags::completion_without_thoughts(bytes);
                drop(permit);

                if let Ok(mut json_val) = serde_json::from_slice::<Value>(&bytes) {
                    // Blackflag reasoning-only responses (empty content + no tool_calls + reasoning present)
                    let empty_reasoning = json_val.get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("message"))
                        .is_some_and(|msg| {
                            let has_content = msg.get("content").and_then(|v| v.as_str()).is_some_and(|s| !s.trim().is_empty());
                            let has_tools = msg.get("tool_calls").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
                            let has_reasoning = msg.get("reasoning").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty())
                                || msg.get("reasoning_content").and_then(|v| v.as_str()).is_some_and(|s| !s.is_empty());
                            !has_content && !has_tools && has_reasoning
                        });
                    if empty_reasoning {
                        warn!("[{}] Blackflagging [{}] '{}' (reasoning-only response with empty content)", trace_id, b.provider, b.model);
                        state.cooldowns.lock().unwrap().insert(
                            backend_cooldown_key(b),
                            std::time::Instant::now() + std::time::Duration::from_secs(86400),
                        );
                        if i < backends.len() - 1 {
                            info!("[{}] Failing over unary to [{}]...", trace_id, backends[i + 1].name);
                            continue;
                        }
                    }
                    // On-the-fly pseudo tool call transformation for unary completions
                    if let Some(content) = json_val.get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("message"))
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_str()) {
                        if let Some(tool) = rdr_gateway::extract_pseudo_tool_call(content) {
                            info!("[{}] On-the-fly unary tool transformation: converted pseudo call to tool '{}' ({})", trace_id, tool.name, &tool.arguments);
                            if let Some(choice) = json_val.get_mut("choices").and_then(|c| c.as_array_mut()).and_then(|c| c.first_mut()) {
                                if let Some(msg) = choice.get_mut("message").and_then(|m| m.as_object_mut()) {
                                    msg.insert("content".into(), tool.pre_text.map(Value::String).unwrap_or(Value::Null));
                                    msg.insert("tool_calls".into(), json!([{
                                        "id": format!("call_{}", trace_id),
                                        "type": "function",
                                        "function": {
                                            "name": tool.name,
                                            "arguments": tool.arguments
                                        }
                                    }]));
                                }
                                choice["finish_reason"] = Value::String("tool_calls".into());
                            }
                        }
                    }
                    let is_malformed = json_val.get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("finish_reason"))
                        .and_then(|f| f.as_str())
                        .map(|f| f.contains("MALFORMED_FUNCTION_CALL"))
                        .unwrap_or(false);

                    if is_malformed {
                        warn!("[{}] Unary backend [{}] returned finish_reason 'MALFORMED_FUNCTION_CALL'", trace_id, b.name);
                        if i < backends.len() - 1 {
                            info!("[{}] Failing over unary to [{}] due to malformed function call...", trace_id, backends[i + 1].name);
                            continue;
                        }
                        if let Some(choice) = json_val.get_mut("choices").and_then(|c| c.as_array_mut()).and_then(|c| c.first_mut()) {
                            let has_tool_calls = choice.get("message")
                                .and_then(|m| m.get("tool_calls"))
                                .and_then(|t| t.as_array())
                                .is_some_and(|a| !a.is_empty());
                            choice["finish_reason"] = Value::String(if has_tool_calls { "tool_calls".into() } else { "stop".into() });
                            if !has_tool_calls {
                                let has_content = choice.get("message")
                                    .and_then(|m| m.get("content"))
                                    .and_then(|c| c.as_str())
                                    .is_some_and(|s| !s.is_empty());
                                if !has_content {
                                    if let Some(msg) = choice.get_mut("message").and_then(|m| m.as_object_mut()) {
                                        msg.insert("content".into(), Value::String("[Upstream provider error: MALFORMED_FUNCTION_CALL. Please retry.]".into()));
                                    }
                                }
                            }
                        }
                    }

                    // Serialized from `json_val` so the tool call conversion above is kept.
                    let final_bytes = serde_json::to_vec(&json_val).unwrap_or_else(|_| bytes.to_vec());
                    if let Some(ref key) = cache_key {
                        let cached_usage = rdr_gateway::cache::parse_usage(json_val.get("usage"));
                        info!("[{}] Stored unary completion into Response Cache ({})", trace_id, key);
                        state.cache.insert(
                            key.clone(),
                            CachedResponse {
                                body_bytes: final_bytes.clone(),
                                model: b.model.clone(),
                                provider: b.provider.clone(),
                                tier: tier.clone(),
                                created_at: std::time::Instant::now(),
                                usage: cached_usage,
                            },
                        );
                    }
                    let body = Body::from(final_bytes);

                    let mut response = Response::new(body);
                    response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
                    response.headers_mut().insert("x-rdr-cache", HeaderValue::from_static("MISS"));
                    // Surface provider prompt-cache savings for this turn.
                    let turn_usage = rdr_gateway::cache::parse_usage(json_val.get("usage"));
                    insert_cache_telemetry_headers(&mut response, turn_usage.as_ref());
                    record_turn_usage(&state, &trace_id, turn_usage.as_ref());
                    crate::telemetry::observe_cache_turn(&state, &trace_id, b, turn_usage.as_ref(), None);
                    if let Ok(val) = HeaderValue::from_str(&b.model) {
                        response.headers_mut().insert("x-rdr-dispatched-model", val);
                    }
                    if let Ok(val) = HeaderValue::from_str(&b.provider) {
                        response.headers_mut().insert("x-rdr-provider", val);
                    }
                    if let Ok(val) = HeaderValue::from_str(&tier) {
                        response.headers_mut().insert("x-rdr-tier", val);
                    }
                    if let Ok(val) = HeaderValue::from_str(&trace_id) {
                        response.headers_mut().insert("x-rdr-trace-id", val);
                    }
                    return Ok(response);
                } else {
                    let mut response = Response::new(Body::from(bytes));
                    response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
                    response.headers_mut().insert("x-rdr-cache", HeaderValue::from_static("MISS"));
                    if let Ok(val) = HeaderValue::from_str(&trace_id) {
                        response.headers_mut().insert("x-rdr-trace-id", val);
                    }
                    return Ok(response);
                }
            }
            Ok(Err(e)) => {
                warn!("[{}] Unary connection to [{}] failed: {}", trace_id, b.name, e);
                handle_transport_failure(&trace_id, b, &state.tracking());
                crate::congestion::record(&state, b, true);
                drop(permit);
                if i < backends.len() - 1 {
                    continue;
                }
                return Err((StatusCode::BAD_GATEWAY, e.to_string()));
            }
            Err(_) => {
                warn!("[{}] Unary connection timeout (>4.0s) to [{}]. Hedging to next backend...", trace_id, b.name);
                handle_transport_failure(&trace_id, b, &state.tracking());
                crate::congestion::record(&state, b, true);
                drop(permit);
                if i < backends.len() - 1 {
                    info!("[{}] Hedging failover unary to [{}]...", trace_id, backends[i + 1].name);
                    continue;
                }
                return Err((StatusCode::GATEWAY_TIMEOUT, "Request timeout on all backends".into()));
            }
        }
    }
    Err(overflow_err.unwrap_or((StatusCode::BAD_GATEWAY, "All backends exhausted".into())))
}
