//! Streaming failover path for `/v1/chat/completions`.

use crate::prelude::*;
use crate::state::AppState;

/// Tries each backend in order until one yields a stream, hedging on a
/// time-to-first-token timeout. Every failure is classified and cooled down.
pub(crate) async fn try_stream(
    state: AppState,
    trace_id: String,
    tier: String,
    backends: Vec<BackendTarget>,
    est_tokens: u64,
    sanitized_chain: Vec<Value>,
    sanitized_first: Value,
    payload: Value,
    cache_key: Option<String>,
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

        // TTFT protection: see `congestion::ttft_limit`.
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

                // Await first chunk under TTFT limit
                let mut stream_bytes: std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<axum::body::Bytes>> + Send>> =
                    if rdr_gateway::providers::iaedu::is_iaedu(b) {
                        Box::pin(rdr_gateway::providers::iaedu::translate_stream(resp.bytes_stream(), b.model.clone(), iaedu_pending.take()))
                    } else {
                        Box::pin(resp.bytes_stream())
                    };
                let first_chunk = tokio::time::timeout(ttft_limit, stream_bytes.next()).await;

                let (first_res, mut stream_bytes) = match first_chunk {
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
                        let mut initial_chunks = vec![first_bytes];
                        let mut permit = Some(permit);

                        if chunk_has_malformed_function_call(&initial_chunks[0]) {
                            warn!("[{}] Stream backend [{}] returned finish_reason 'MALFORMED_FUNCTION_CALL' on first chunk", trace_id, b.name);
                            handle_transport_failure(&trace_id, b, &state.tracking());
                            crate::congestion::record(&state, b, true);
                            drop(permit.take());
                            if i < backends.len() - 1 {
                                info!("[{}] Failing over stream to [{}] due to malformed function call...", trace_id, backends[i + 1].name);
                                continue;
                            }
                        }

                        if !chunk_has_visible_tokens(&initial_chunks[0]) && chunk_has_finish_reason(&initial_chunks[0]).is_none() {
                            if let Ok(Some(Ok(next_bytes))) = tokio::time::timeout(std::time::Duration::from_millis(500), stream_bytes.next()).await {
                                if chunk_has_malformed_function_call(&next_bytes) {
                                    warn!("[{}] Stream backend [{}] returned finish_reason 'MALFORMED_FUNCTION_CALL' on initial chunk sequence", trace_id, b.name);
                                    handle_transport_failure(&trace_id, b, &state.tracking());
                                    crate::congestion::record(&state, b, true);
                                    drop(permit.take());
                                    if i < backends.len() - 1 {
                                        info!("[{}] Failing over stream to [{}] due to malformed function call...", trace_id, backends[i + 1].name);
                                        continue;
                                    }
                                }
                                initial_chunks.push(next_bytes);
                            }
                        }

                        crate::congestion::record_first_token(&state, b, sent_at.elapsed(), ttft_limit);
                        let declared_tools = rdr_gateway::routing::declared_tool_names(&payload);
                        let full_stream = futures_util::stream::iter(initial_chunks.into_iter().map(Ok)).chain(stream_bytes);
                        // Debug: tee raw upstream SSE body bytes to disk when LAYA_CAPTURE_RAW=1 (no-op otherwise).
                        let full_stream = rdr_gateway::routing::stream::RawCaptureTap::new(Box::pin(full_stream), &trace_id, &b.model);
                        let cache_meta = cache_key.as_ref().map(|k| (state.cache.clone(), k.clone(), b.model.clone(), b.provider.clone(), tier.clone()));
                        let managed = ManagedStream::new(Box::pin(full_stream), trace_id.clone(), b.provider.clone(), permit.take(), super::STREAM_IDLE_TIMEOUT_SECS, cache_meta)
                            .with_declared_tools(declared_tools.clone())
                            .with_usage_sink(crate::telemetry::turn_usage_sink(&state, &trace_id, b, None));
                        let body = Body::from_stream(managed);
                        let mut response = Response::new(body);
                        response.headers_mut().insert("Content-Type", HeaderValue::from_static("text/event-stream"));
                        response.headers_mut().insert("x-rdr-cache", HeaderValue::from_static("MISS"));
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
                            info!("[{}] Failing over stream to [{}]...", trace_id, backends[i + 1].name);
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
                return Err((StatusCode::GATEWAY_TIMEOUT, "Connection timeout".into()));
            }
        }
    }
    Err(overflow_err.unwrap_or((StatusCode::BAD_GATEWAY, "All backends exhausted".into())))
}
