//! Streaming failover path for `/v1/messages`, emitted as Anthropic SSE.

use crate::prelude::*;
use crate::state::AppState;

/// Tries each backend in order until one yields a stream. OpenAI-shaped
/// streams are re-framed as Anthropic events on the way out.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn try_stream(
    state: AppState,
    trace_id: String,
    tier: String,
    requested_model: String,
    backends: Vec<BackendTarget>,
    est_tokens: u64,
    sanitized_chain: Vec<Value>,
    sanitized_first: Value,
    payload: Value,
    warm_backend: Option<String>,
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

        let warm = warm_backend.as_deref() == Some(backend_cooldown_key(b).as_str());
        let ttft_limit = crate::congestion::ttft_limit(b, &tier, est_tokens, warm);

        state.budgets.record(b, est_tokens);
        let sent_at = Instant::now();
        let send_res = tokio::time::timeout(ttft_limit, req.send()).await;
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
                        info!("[{}] Failing over stream to [{}]...", trace_id, backends[i + 1].name);
                        continue;
                    }
                    return Err((StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), text));
                }

                let mut stream_bytes = resp.bytes_stream();
                let first_chunk = tokio::time::timeout(ttft_limit, stream_bytes.next()).await;

                let (first_res, stream_bytes) = match first_chunk {
                    Ok(Some(chunk_res)) => (chunk_res, stream_bytes),
                    Ok(None) => {
                        warn!("[{}] Stream from [{}] closed without data", trace_id, b.name);
                        handle_transport_failure(&trace_id, b, &state.tracking());
                        crate::congestion::record(&state, b, true);
                        drop(permit);
                        if i < backends.len() - 1 {
                            continue;
                        }
                        return Err((StatusCode::BAD_GATEWAY, "Stream empty".into()));
                    }
                    Err(_) => {
                        warn!("[{}] Stream TTFT timeout (>{:.1}s) on [{}]. Hedging to next backend...", trace_id, ttft_limit.as_secs_f32(), b.name);
                        handle_transport_failure(&trace_id, b, &state.tracking());
                        crate::congestion::record(&state, b, true);
                        drop(permit);
                        if i < backends.len() - 1 {
                            info!("[{}] Hedging failover stream to [{}]...", trace_id, backends[i + 1].name);
                            continue;
                        }
                        return Err((StatusCode::GATEWAY_TIMEOUT, "TTFT timeout on all backends".into()));
                    }
                };

                match first_res {
                    Ok(first_bytes) => {
                    crate::congestion::record_first_token(&state, b, sent_at.elapsed(), ttft_limit);
                        let full_stream = futures_util::stream::iter(vec![Ok(first_bytes)]).chain(stream_bytes);
                        // Debug: tee raw upstream SSE body bytes to disk when LAYA_CAPTURE_RAW=1 (no-op otherwise).
                        let full_stream = rdr_gateway::routing::stream::RawCaptureTap::new(Box::pin(full_stream), &trace_id, &b.model);
                        let declared_tools = rdr_gateway::routing::declared_tool_names(&payload);
                        let body = if is_anthropic_direct {
                            let managed = ManagedStream::new(Box::pin(full_stream), trace_id.clone(), b.provider.clone(), Some(permit), super::STREAM_IDLE_TIMEOUT_SECS, None)
                                .with_declared_tools(declared_tools.clone())
                                .with_usage_sink(crate::telemetry::turn_usage_sink(&state, &trace_id, b, Some(req_body.clone())));
                            Body::from_stream(managed)
                        } else {
                            let managed = ManagedAnthropicStream::new(
                                Box::pin(full_stream),
                                OpenAiToAnthropicStreamState::new(&trace_id, &requested_model),
                                trace_id.clone(),
                                b.provider.clone(),
                                Some(permit),
                                super::STREAM_IDLE_TIMEOUT_SECS,
                            )
                            .with_usage_sink(crate::telemetry::turn_usage_sink(&state, &trace_id, b, None));
                            Body::from_stream(managed)
                        };

                        let mut response = Response::new(body);
                        response.headers_mut().insert("Content-Type", HeaderValue::from_static("text/event-stream"));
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
                    Err(e) => {
                        warn!("[{}] Stream reading error from [{}]: {}", trace_id, b.name, e);
                        handle_transport_failure(&trace_id, b, &state.tracking());
                        crate::congestion::record(&state, b, true);
                        drop(permit);
                        if i < backends.len() - 1 {
                            continue;
                        }
                        return Err((StatusCode::BAD_GATEWAY, e.to_string()));
                    }
                }
            }
            Ok(Err(e)) => {
                warn!("[{}] Stream connection to [{}] failed: {}", trace_id, b.name, e);
                handle_transport_failure(&trace_id, b, &state.tracking());
                crate::congestion::record(&state, b, true);
                drop(permit);
                if i < backends.len() - 1 {
                    continue;
                }
                return Err((StatusCode::BAD_GATEWAY, e.to_string()));
            }
            Err(_) => {
                warn!("[{}] Stream connection timeout (>{:.1}s) to [{}]. Hedging to next backend...", trace_id, ttft_limit.as_secs_f32(), b.name);
                handle_transport_failure(&trace_id, b, &state.tracking());
                crate::congestion::record(&state, b, true);
                drop(permit);
                if i < backends.len() - 1 {
                    info!("[{}] Hedging failover stream to [{}]...", trace_id, backends[i + 1].name);
                    continue;
                }
                return Err((StatusCode::GATEWAY_TIMEOUT, "Stream connection timeout on all backends".into()));
            }
        }
    }
    Err(overflow_err.unwrap_or((StatusCode::BAD_GATEWAY, "All backends exhausted".into())))
}
