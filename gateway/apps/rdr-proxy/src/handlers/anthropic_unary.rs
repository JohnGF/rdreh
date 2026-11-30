//! Buffered failover path for `/v1/messages`, returned as an Anthropic message.

use crate::prelude::*;
use crate::state::AppState;
use crate::telemetry::{insert_cache_telemetry_headers, record_turn_usage};

/// Tries each backend in order until one answers with a complete body, then
/// translates the OpenAI response into the Anthropic message shape.
pub(crate) async fn try_unary(
    state: AppState,
    trace_id: String,
    tier: String,
    requested_model: String,
    backends: Vec<BackendTarget>,
    est_tokens: u64,
    sanitized_chain: Vec<Value>,
    sanitized_first: Value,
    payload: Value,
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

        let is_anthropic_direct = b.provider == "Anthropic Direct";
        let req_body = if is_anthropic_direct {
            let mut anthropic_direct_payload = payload.clone();
            if let Some(obj) = anthropic_direct_payload.as_object_mut() {
                obj.insert("model".into(), Value::String(b.model.clone()));
            }
            anthropic_direct_payload
        } else {
            if i == 0 {
                sanitized_first.clone()
            } else {
                sanitized_chain.get(i).cloned().unwrap_or_else(|| sanitized_first.clone())
            }
        };

        let mut req = state.client.post(rdr_gateway::providers::upstream_url(&b.url)).json(&req_body);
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
                drop(permit);

                let body_bytes = if is_anthropic_direct {
                    bytes.to_vec()
                } else {
                    let cleaned = rdr_gateway::routing::thought_tags::completion_without_thoughts(bytes.clone());
                    if let Ok(json_val) = serde_json::from_slice::<Value>(&cleaned) {
                        let anthropic_resp = openai_response_to_anthropic(&json_val, &requested_model, &trace_id);
                        serde_json::to_vec(&anthropic_resp).unwrap_or_else(|_| bytes.to_vec())
                    } else {
                        bytes.to_vec()
                    }
                };

                let mut response = Response::new(Body::from(body_bytes));
                response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
                // Anthropic clients read cache counters from the body, but mirror
                // them into headers for parity with the OpenAI endpoint.
                let an_usage = serde_json::from_slice::<Value>(&bytes).ok()
                    .and_then(|v| rdr_gateway::cache::parse_usage(v.get("usage")));
                insert_cache_telemetry_headers(&mut response, an_usage.as_ref());
                record_turn_usage(&state, &trace_id, an_usage.as_ref());
                crate::telemetry::observe_cache_turn(
                    &state,
                    &trace_id,
                    b,
                    an_usage.as_ref(),
                    is_anthropic_direct.then_some(&req_body),
                );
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
            }
            Ok(Err(e)) => {
                warn!("[{}] Anthropic API Unary connection to [{}] failed: {}", trace_id, b.name, e);
                handle_transport_failure(&trace_id, b, &state.tracking());
                crate::congestion::record(&state, b, true);
                drop(permit);
                if i < backends.len() - 1 {
                    continue;
                }
                return Err((StatusCode::BAD_GATEWAY, e.to_string()));
            }
            Err(_) => {
                warn!("[{}] Anthropic API Unary connection timeout (>4.0s) to [{}]. Hedging to next backend...", trace_id, b.name);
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
