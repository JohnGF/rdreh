use axum::body::Bytes;
use futures_util::Stream;
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use tracing::{info, warn};

use crate::cache::{merge_usage, parse_usage, CachedUsage};

/// Receives a stream's final prompt-cache usage once the stream is dropped.
///
/// Response headers are already sent by then, so this is how a streamed turn
/// reports its cache hit counts. `None` means the upstream sent no usage block.
pub type UsageSink = Box<dyn FnOnce(Option<CachedUsage>) + Send + Sync>;

pub struct ManagedStream<S> {
    inner: S,
    trace_id: String,
    provider: String,
    permit: Option<OwnedSemaphorePermit>,
    last_chunk_at: Instant,
    stall_timeout: Duration,
    completed: bool,
    cache_meta: Option<(Arc<crate::cache::ResponseCache>, String, String, String, String)>, // (cache, key, model, provider, tier)
    accumulated_content: String,
    tripped_circuit_breaker: bool,
    breaker_bytes: Option<Bytes>,
    buffering_tool_call: bool,
    buffered_chunks: Vec<Bytes>,
    synthesized_tool_bytes: Option<Bytes>,
    /// Tool names declared by the client in this request.
    declared_tools: Vec<String>,
    /// Reasoning text streamed so far, used to suppress duplicated pre-text.
    reasoning_text: String,
    /// True once an upstream delta carried a native structured tool call.
    saw_native_tool_call: bool,
    /// Last non-null finish_reason observed upstream.
    upstream_finish_reason: Option<String>,
    /// True once the upstream sent its end-of-stream marker (`data: [DONE]`
    /// or Anthropic `message_stop`). Some providers (DigitalOcean) keep the
    /// connection open afterwards, so clients hang up before upstream EOF.
    saw_end_marker: bool,
    /// Normalised prompt-cache accounting, accumulated across usage-bearing chunks.
    pub usage: Option<CachedUsage>,
    usage_sink: Option<UsageSink>,
    /// Moves leading `<thought>` text out of `content` before anything reads it.
    thoughts: crate::routing::thought_tags::ThoughtFilter,
}

/// Returns true when LAYA_CAPTURE_RAW=1 is set. Evaluated once per process.
pub fn raw_capture_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("LAYA_CAPTURE_RAW").map(|v| v == "1").unwrap_or(false))
}

/// Directory for raw upstream SSE captures: ~/.local/share/laya/compat/raw/
pub fn raw_capture_dir() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join(".local/share/laya/compat/raw"))
}

fn sanitize_label(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_' { c } else { '_' })
        .take(96)
        .collect()
}

/// Opens a capture file `<unix_millis>_<trace_id>_<model>.sse`. Only response body bytes
/// are ever written to it; request headers and credentials are never captured.
fn open_raw_capture(trace_id: &str, model: &str) -> Option<std::fs::File> {
    let dir = raw_capture_dir()?;
    if let Err(e) = std::fs::create_dir_all(&dir) {
        warn!("[{}] LAYA_CAPTURE_RAW: cannot create {}: {}", trace_id, dir.display(), e);
        return None;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let path = dir.join(format!("{}_{}_{}.sse", ts, sanitize_label(trace_id), sanitize_label(model)));
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => {
            info!("[{}] LAYA_CAPTURE_RAW: capturing upstream SSE to {}", trace_id, path.display());
            Some(f)
        }
        Err(e) => {
            warn!("[{}] LAYA_CAPTURE_RAW: cannot open {}: {}", trace_id, path.display(), e);
            None
        }
    }
}

/// Pass-through stream adapter that tees raw upstream body bytes into a capture file
/// when LAYA_CAPTURE_RAW=1. When the flag is unset, `sink` is None and polling is a
/// plain delegation (no allocation, no I/O).
pub struct RawCaptureTap<S> {
    inner: S,
    sink: Option<std::fs::File>,
}

impl<S> RawCaptureTap<S> {
    pub fn new(inner: S, trace_id: &str, model: &str) -> Self {
        let sink = if raw_capture_enabled() { open_raw_capture(trace_id, model) } else { None };
        Self { inner, sink }
    }
}

impl<S, E> Stream for RawCaptureTap<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    type Item = Result<Bytes, E>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let res = Pin::new(&mut self.inner).poll_next(cx);
        if let Poll::Ready(Some(Ok(ref bytes))) = res {
            if let Some(f) = self.sink.as_mut() {
                use std::io::Write;
                if f.write_all(bytes).is_err() {
                    self.sink = None;
                }
            }
        }
        res
    }
}

impl<S> ManagedStream<S> {

    pub fn new(
        inner: S,
        trace_id: String,
        provider: String,
        permit: Option<OwnedSemaphorePermit>,
        stall_timeout_secs: u64,
        cache_meta: Option<(Arc<crate::cache::ResponseCache>, String, String, String, String)>,
    ) -> Self {
        Self {
            inner,
            trace_id,
            provider,
            permit,
            last_chunk_at: Instant::now(),
            stall_timeout: Duration::from_secs(stall_timeout_secs),
            completed: false,
            cache_meta,
            accumulated_content: String::new(),
            tripped_circuit_breaker: false,
            breaker_bytes: None,
            buffering_tool_call: false,
            buffered_chunks: Vec::new(),
            synthesized_tool_bytes: None,
            declared_tools: Vec::new(),
            reasoning_text: String::new(),
            saw_native_tool_call: false,
            upstream_finish_reason: None,
            saw_end_marker: false,
            usage: None,
            usage_sink: None,
            thoughts: Default::default(),
        }
    }

    /// Registers a callback that receives the final usage when the stream drops.
    pub fn with_usage_sink(mut self, sink: UsageSink) -> Self {
        self.usage_sink = Some(sink);
        self
    }

    /// Registers the tool names the client declared for this request.
    pub fn with_declared_tools(mut self, declared: Vec<String>) -> Self {
        self.declared_tools = declared;
        self
    }

    /// Clears pre-text that was already delivered to the client as content,
    /// while preserving prose that only existed inside the reasoning channel.
    fn already_streamed_pretext(&self, calls: &mut [crate::routing::ExtractedToolCall]) {
        let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let reasoning = norm(&self.reasoning_text);
        for call in calls.iter_mut() {
            if let Some(pre) = &call.pre_text {
                let pre_norm = norm(pre);
                if !pre_norm.is_empty() && reasoning.contains(&pre_norm) {
                    // Delivered as reasoning, not content: keep it as content now.
                    continue;
                }
            }
            call.pre_text = None;
        }
    }

    /// Extracts tool calls with client-aware naming and reasoning-aware pre-text.
    fn extract_calls(&self) -> Vec<crate::routing::ExtractedToolCall> {
        crate::routing::extract_all_tool_calls_for_client(
            &self.accumulated_content,
            &self.declared_tools,
            &self.reasoning_text,
        )
    }

    fn record_chunk(&mut self, bytes: &Bytes) {
        if self.tripped_circuit_breaker {
            return;
        }

        let mut delta_content = String::new();
        let mut delta_reasoning = String::new();
        if let Ok(text) = std::str::from_utf8(bytes) {
            for line in text.lines() {
                let trimmed = line.trim();
                let json_str = if let Some(rest) = trimmed.strip_prefix("data:") {
                    rest.trim()
                } else {
                    continue;
                };

                if json_str == "[DONE]" {
                    self.saw_end_marker = true;
                    continue;
                }
                if json_str.is_empty() {
                    continue;
                }

                if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
                    if val.get("type").and_then(|t| t.as_str()) == Some("message_stop") {
                        self.saw_end_marker = true;
                    }
                    // Usage may arrive in any chunk — including a trailing chunk
                    // after the final content delta — so merge rather than overwrite.
                    // Anthropic SSE carries input and cache counts in
                    // `message_start.message.usage`, output in `message_delta.usage`.
                    let usage = val.get("usage").or_else(|| val.get("message").and_then(|m| m.get("usage")));
                    if let Some(u) = parse_usage(usage) {
                        self.usage = Some(merge_usage(self.usage.take(), u));
                    }
                    if let Some(d) = val.get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("delta")) {
                        if let Some(c) = d.get("content").and_then(|c| c.as_str()) {
                            delta_content.push_str(c);
                        }
                        // Reasoning is tracked separately so it never counts as
                        // assistant prose and never leaks into the visible content,
                        // but we still remember it to suppress duplicated pre-text.
                        for key in ["reasoning", "reasoning_content", "thinking"] {
                            if let Some(r) = d.get(key).and_then(|r| r.as_str()) {
                                delta_reasoning.push_str(r);
                            }
                        }
                        // Native structured tool calls: they arrive already
                        // well-formed, but providers frequently mislabel the
                        // terminal finish_reason. Track them so we can fix it.
                        if let Some(tcs) = d.get("tool_calls").and_then(|t| t.as_array()) {
                            for tc in tcs {
                                if tc.get("function").is_some() || tc.get("id").is_some() {
                                    self.saw_native_tool_call = true;
                                }
                            }
                        }
                    }
                    if let Some(fr) = val.get("choices")
                        .and_then(|c| c.as_array())
                        .and_then(|c| c.first())
                        .and_then(|c| c.get("finish_reason"))
                        .and_then(|f| f.as_str())
                    {
                        if !fr.is_empty() && fr != "null" {
                            self.upstream_finish_reason = Some(fr.to_string());
                        }
                    }
                }
            }
        }

        if !delta_reasoning.is_empty() {
            self.reasoning_text.push_str(&delta_reasoning);
        }

        if !delta_content.is_empty() {
            self.accumulated_content.push_str(&delta_content);

            // Circuit breaker check for runaway autoregressive degeneration
            if let Some(pattern) = detect_repetition(&self.accumulated_content) {
                let pattern_snippet = crate::routing::safe_head(&pattern, 45);
                warn!(
                    "[{}] Runaway degeneration loop detected from [{}] (repeating: '{}...'). Tripping circuit breaker.",
                    self.trace_id, self.provider, pattern_snippet
                );
                self.tripped_circuit_breaker = true;
                self.completed = true;
                drop(self.permit.take());

                let warning_msg = format!(
                    "\n\n[Laya Circuit Breaker: Stream halted due to repetitive generation loop: \"{}...\"]",
                    pattern_snippet
                );
                let term_json = serde_json::json!({
                    "id": format!("chatcmpl-{}", self.trace_id),
                    "object": "chat.completion.chunk",
                    "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                    "model": &self.provider,
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "content": warning_msg
                        },
                        "finish_reason": "stop"
                    }]
                });
                let term_sse = format!("data: {}\n\ndata: [DONE]\n\n", serde_json::to_string(&term_json).unwrap_or_default());
                self.breaker_bytes = Some(Bytes::from(term_sse));
            }
        }
    }

    fn finalize_cache(&mut self) {
        if self.tripped_circuit_breaker {
            return;
        }
        if let Some((cache, key, model, provider, tier)) = self.cache_meta.take() {
            if !self.accumulated_content.is_empty() {
                let completion = serde_json::json!({
                    "id": format!("chatcmpl-{}", self.trace_id),
                    "object": "chat.completion",
                    "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
                    "model": model,
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": self.accumulated_content
                        },
                        "finish_reason": "stop"
                    }],
                    "usage": {
                        "prompt_tokens": self.usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0),
                        "completion_tokens": self.usage.as_ref().map(|u| u.completion_tokens).unwrap_or(0),
                        "total_tokens": self.usage.as_ref().map(|u| u.prompt_tokens + u.completion_tokens).unwrap_or(0)
                    }
                });

                if let Ok(body_bytes) = serde_json::to_vec(&completion) {
                    info!("[{}] Stored streaming completion into Response Cache ({})", self.trace_id, key);
                    cache.insert(
                        key,
                        crate::cache::CachedResponse {
                            body_bytes,
                            model,
                            provider,
                            tier,
                            created_at: Instant::now(),
                            usage: self.usage.clone(),
                        },
                    );
                }
            }
        }
    }
}

impl<S, E> Stream for ManagedStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // 1. Drain synthesized tool bytes if ready
        if let Some(tool_bytes) = self.synthesized_tool_bytes.take() {
            return Poll::Ready(Some(Ok(tool_bytes)));
        }

        // 2. Drain circuit breaker message if tripped
        if let Some(breaker) = self.breaker_bytes.take() {
            return Poll::Ready(Some(Ok(breaker)));
        }

        if self.tripped_circuit_breaker {
            return Poll::Ready(None);
        }

        // 3. Drain buffered fallback chunks if buffering was abandoned.
        //    While buffering we deliberately hold back the last chunk: the first
        //    complete call may be followed by further parallel calls in the next
        //    chunk, so flushing immediately would truncate the turn.
        if !self.buffering_tool_call && !self.buffered_chunks.is_empty() {
            let next_bytes = self.buffered_chunks.remove(0);
            return Poll::Ready(Some(Ok(next_bytes)));
        }

        // 3b. If buffering is active and the buffered text already contains a
        //     complete tool call, emit synthesized tool_calls now instead of
        //     waiting for EOF. Many providers end the turn immediately after the
        //     tool block; deferring to EOF previously dropped or delayed calls.
        if self.buffering_tool_call {
            let mut calls = self.extract_calls();
            if !calls.is_empty() {
                // Prose before the marker was already streamed; do not repeat it.
                self.already_streamed_pretext(&mut calls);
                info!(
                    "[{}] On-the-fly streaming tool transformation: converted {} pseudo call(s) (first: '{}') from [{}]",
                    self.trace_id, calls.len(), calls[0].name, self.provider
                );
                self.buffering_tool_call = false;
                self.buffered_chunks.clear();
                self.completed = true;
                drop(self.permit.take());

                let sse = crate::routing::synthesize_tool_calls_sse(&self.trace_id, &self.provider, &calls);
                return Poll::Ready(Some(Ok(Bytes::from(sse))));
            }
        }

        if self.completed {
            return Poll::Ready(None);
        }

        // 3b. Resolve a fully-buffered tool call before waiting on the upstream.
        //     Providers frequently end the turn right after the tool block, and
        //     deferring synthesis to EOF delayed or dropped the call.
        if self.buffering_tool_call && self.upstream_finish_reason.is_some() {
            let mut calls = self.extract_calls();
            if !calls.is_empty() {
                self.already_streamed_pretext(&mut calls);
                info!(
                    "[{}] On-the-fly streaming tool transformation (buffered): converted {} pseudo call(s) (first: '{}')",
                    self.trace_id, calls.len(), calls[0].name
                );
                self.buffering_tool_call = false;
                self.buffered_chunks.clear();
                self.completed = true;
                drop(self.permit.take());
                let sse = crate::routing::synthesize_tool_calls_sse(&self.trace_id, &self.provider, &calls);
                return Poll::Ready(Some(Ok(Bytes::from(sse))));
            }
        }

        // 4. Mid-stream stall check
        if self.last_chunk_at.elapsed() > self.stall_timeout {
            warn!(
                "[{}] Mid-stream stall detected (>{}s) on [{}]. Terminating stream.",
                self.trace_id,
                self.stall_timeout.as_secs(),
                self.provider
            );
            self.completed = true;
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Mid-stream generation stalled",
            ))));
        }

        loop {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    self.last_chunk_at = Instant::now();
                    let bytes = self.thoughts.feed(bytes);
                    if bytes.is_empty() {
                        continue;
                    }
                    self.record_chunk(&bytes);

                    // Check if pseudo tool-call marker appeared
                    if !self.buffering_tool_call && crate::routing::is_potential_tool_call_start(&self.accumulated_content) {
                        info!(
                            "[{}] Detected potential pseudo tool-call start from [{}]. Buffering stream for on-the-fly transformation...",
                            self.trace_id, self.provider
                        );
                        self.buffering_tool_call = true;
                    }

                    // A native structured tool call ended with a non-tool finish
                    // reason ("stop"): rewrite that terminal chunk so the client
                    // does not treat the turn as plain text.
                    if self.saw_native_tool_call
                        && self.upstream_finish_reason.as_deref() == Some("stop")
                        && !self.buffering_tool_call
                    {
                        if let Some(rewritten) = rewrite_finish_reason(&bytes, "tool_calls") {
                            self.saw_native_tool_call = false;
                            return Poll::Ready(Some(Ok(Bytes::from(rewritten))));
                        }
                    }

                    // A finish_reason containing MALFORMED_FUNCTION_CALL from upstream
                    // (e.g. Gemini's "function_call_filter: MALFORMED_FUNCTION_CALL") must be sanitized
                    // so downstream clients (Pi, Claude, etc.) do not crash with an unhandled provider error.
                    if let Some(reason) = self.upstream_finish_reason.as_deref() {
                        if reason.contains("MALFORMED_FUNCTION_CALL") && !self.buffering_tool_call {
                            let (target_reason, fallback) = if self.saw_native_tool_call {
                                ("tool_calls", None)
                            } else if self.accumulated_content.is_empty() {
                                ("stop", Some("[Upstream provider error: MALFORMED_FUNCTION_CALL. Please retry.]"))
                            } else {
                                ("stop", None)
                            };
                            if let Some(rewritten) = rewrite_sse_finish_reason(
                                &bytes,
                                |r| r.contains("MALFORMED_FUNCTION_CALL"),
                                target_reason,
                                fallback,
                            ) {
                                self.saw_native_tool_call = false;
                                self.upstream_finish_reason = Some(target_reason.to_string());
                                return Poll::Ready(Some(Ok(Bytes::from(rewritten))));
                            }
                        }
                    }

                    if self.buffering_tool_call {
                        self.buffered_chunks.push(bytes);
                        // Emit as soon as the upstream has terminated and at least
                        // one complete call is buffered. Waiting for termination
                        // keeps trailing parallel calls in the same turn.
                        if self.upstream_finish_reason.is_some() {
                            let mut calls = self.extract_calls();
                            if !calls.is_empty() {
                                info!(
                                    "[{}] On-the-fly streaming tool transformation: converted {} pseudo call(s) (first: '{}')",
                                    self.trace_id, calls.len(), calls[0].name
                                );
                                // Prose before the marker was already streamed as
                                // content deltas; do not repeat it.
                                self.already_streamed_pretext(&mut calls);
                                self.buffering_tool_call = false;
                                self.buffered_chunks.clear();
                                self.completed = true;
                                drop(self.permit.take());

                                let sse = crate::routing::synthesize_tool_calls_sse(&self.trace_id, &self.provider, &calls);
                                return Poll::Ready(Some(Ok(Bytes::from(sse))));
                            }
                        }
                        // Continue loop to poll next chunk immediately if ready
                        continue;
                    }

                    return Poll::Ready(Some(Ok(bytes)));
                }
                Poll::Ready(Some(Err(e))) => {
                    warn!(
                        "[{}] Upstream stream error from [{}]: {}",
                        self.trace_id, self.provider, e
                    );
                    self.completed = true;
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        e.to_string(),
                    ))));
                }
                Poll::Ready(None) => {
                    self.completed = true;
                    let held = self.thoughts.finish();
                    if !held.is_empty() {
                        self.record_chunk(&held);
                    }
                    self.finalize_cache();
                    if !held.is_empty() {
                        if !self.buffering_tool_call {
                            return Poll::Ready(Some(Ok(held)));
                        }
                        self.buffered_chunks.push(held);
                    }

                    // If stream closed while buffering, check if a full tool call was completed at EOF
                    if self.buffering_tool_call {
                        let mut calls = self.extract_calls();
                        if !calls.is_empty() {
                            // Prose before the marker was already streamed; do not repeat it.
                            self.already_streamed_pretext(&mut calls);
                            info!(
                                "[{}] On-the-fly streaming tool transformation at EOF: converted {} pseudo call(s) (first: '{}')",
                                self.trace_id, calls.len(), calls[0].name
                            );
                            self.buffering_tool_call = false;
                            self.buffered_chunks.clear();
                            let sse = crate::routing::synthesize_tool_calls_sse(&self.trace_id, &self.provider, &calls);
                            return Poll::Ready(Some(Ok(Bytes::from(sse))));
                        }
                        // False alarm: flush first buffered chunk
                        self.buffering_tool_call = false;
                        if !self.buffered_chunks.is_empty() {
                            let mut next_bytes = self.buffered_chunks.remove(0);
                            if let Some(reason) = self.upstream_finish_reason.as_deref() {
                                if reason.contains("MALFORMED_FUNCTION_CALL") {
                                    let target_reason = if self.saw_native_tool_call { "tool_calls" } else { "stop" };
                                    if let Some(rewritten) = rewrite_sse_finish_reason(
                                        &next_bytes,
                                        |r| r.contains("MALFORMED_FUNCTION_CALL"),
                                        target_reason,
                                        None,
                                    ) {
                                        next_bytes = Bytes::from(rewritten);
                                    }
                                }
                            }
                            return Poll::Ready(Some(Ok(next_bytes)));
                        }
                    }

                    return Poll::Ready(None);
                }
                Poll::Pending => {
                    return Poll::Pending;
                }
            }
        }
    }
}

impl<S> ManagedStream<S> {
    /// The client hung up after the upstream's end marker reached it: the turn
    /// is complete even though upstream EOF never arrived. A tool call still
    /// being buffered never reached the client, so that case is a real abort.
    fn finished_at_end_marker(&self) -> bool {
        !self.completed && self.saw_end_marker && !self.buffering_tool_call
    }
}

impl<S> Drop for ManagedStream<S> {
    fn drop(&mut self) {
        if self.finished_at_end_marker() {
            self.completed = true;
            self.finalize_cache();
            info!(
                "[{}] Stream completed for [{}] (client closed after end marker, before upstream EOF). Released semaphore permit.",
                self.trace_id, self.provider
            );
        } else if self.tripped_circuit_breaker {
            info!(
                "[{}] Stream terminated cleanly by Degeneration Circuit Breaker for [{}].",
                self.trace_id, self.provider
            );
        } else if !self.completed {
            warn!(
                "[{}] Client disconnected prematurely. Aborted upstream connection to [{}] and released semaphore.",
                self.trace_id, self.provider
            );
        } else {
            info!(
                "[{}] Stream completed successfully for [{}]. Released semaphore permit.",
                self.trace_id, self.provider
            );
        }
        self.permit.take();
        if let Some(sink) = self.usage_sink.take() {
            sink(self.usage.take());
        }
    }
}

/// Rewrites `finish_reason` in an SSE chunk matching a predicate, leaving all other fields intact.
/// If `fallback_content` is provided and the choice's delta has no content, injects it.
pub fn rewrite_sse_finish_reason(
    bytes: &Bytes,
    from_predicate: impl Fn(&str) -> bool,
    new_reason: &str,
    fallback_content: Option<&str>,
) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut out = String::with_capacity(text.len() + 32);
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n').trim_end_matches('\r');
        let Some(rest) = body.strip_prefix("data:") else {
            out.push_str(line);
            continue;
        };
        let Ok(mut val) = serde_json::from_str::<serde_json::Value>(rest.trim()) else {
            out.push_str(line);
            continue;
        };
        if let Some(choices) = val.get_mut("choices").and_then(|c| c.as_array_mut()) {
            for choice in choices.iter_mut() {
                let should_rewrite = choice
                    .get("finish_reason")
                    .and_then(|f| f.as_str())
                    .map(&from_predicate)
                    .unwrap_or(false);
                if should_rewrite {
                    choice["finish_reason"] = serde_json::Value::String(new_reason.to_string());
                    if let Some(fb) = fallback_content {
                        let has_content = choice
                            .get("delta")
                            .and_then(|d| d.get("content"))
                            .and_then(|c| c.as_str())
                            .is_some_and(|s| !s.is_empty());
                        if !has_content {
                            if let Some(delta) = choice.get_mut("delta").and_then(|d| d.as_object_mut()) {
                                delta.insert("content".into(), serde_json::Value::String(fb.to_string()));
                            }
                        }
                    }
                    changed = true;
                }
            }
        }
        if changed {
            out.push_str("data: ");
            out.push_str(&serde_json::to_string(&val).unwrap_or_default());
            out.push_str(line.strip_prefix(body).unwrap_or("\n"));
        } else {
            out.push_str(line);
        }
    }
    changed.then(|| out.into_bytes())
}

/// Rewrites `finish_reason` in an SSE chunk, leaving all other fields intact.
/// Returns `None` when the chunk does not carry the given value.
fn rewrite_finish_reason(bytes: &Bytes, new_reason: &str) -> Option<Vec<u8>> {
    rewrite_sse_finish_reason(bytes, |r| r == "stop", new_reason, None)
}

/// Checks whether an SSE chunk carries a finish reason indicating a malformed function call.
pub fn chunk_has_malformed_function_call(bytes: &[u8]) -> bool {
    let s = String::from_utf8_lossy(bytes);
    s.contains("MALFORMED_FUNCTION_CALL")
}

/// Checks whether an SSE chunk carries visible content, reasoning, or tool calls.
pub fn chunk_has_visible_tokens(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    for line in text.split('\n') {
        let body = line.trim();
        let Some(rest) = body.strip_prefix("data:") else {
            continue;
        };
        let rest = rest.trim();
        if rest == "[DONE]" || rest.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(rest) else {
            continue;
        };
        if let Some(choices) = val.get("choices").and_then(|c| c.as_array()) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if delta.get("content").and_then(|c| c.as_str()).is_some_and(|s| !s.is_empty()) {
                        return true;
                    }
                    if delta.get("tool_calls").and_then(|t| t.as_array()).is_some_and(|a| !a.is_empty()) {
                        return true;
                    }
                    for key in ["reasoning", "reasoning_content", "thinking"] {
                        if delta.get(key).and_then(|r| r.as_str()).is_some_and(|s| !s.is_empty()) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Checks whether an SSE chunk carries a non-empty, non-null finish reason.
pub fn chunk_has_finish_reason(bytes: &[u8]) -> Option<String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return None;
    };
    for line in text.split('\n') {
        let body = line.trim();
        let Some(rest) = body.strip_prefix("data:") else {
            continue;
        };
        let rest = rest.trim();
        if rest == "[DONE]" || rest.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(rest) else {
            continue;
        };
        if let Some(choice) = val.get("choices").and_then(|c| c.as_array()).and_then(|c| c.first()) {
            if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                if !fr.is_empty() && fr != "null" {
                    return Some(fr.to_string());
                }
            }
        }
    }
    None
}

/// Scans the trailing window of accumulated text to detect runaway autoregressive repetition loops.
/// Returns Some(pattern) if a repeating sequence is detected, otherwise None.
pub fn detect_repetition(text: &str) -> Option<String> {
    if text.len() < 80 {
        return None;
    }

    // Inspect the tail window up to 1500 bytes safely without splitting UTF-8 characters
    let tail_window = if text.len() > 1500 {
        let mut start = text.len() - 1500;
        while start < text.len() && !text.is_char_boundary(start) {
            start += 1;
        }
        &text[start..]
    } else {
        text
    };
    let bytes = tail_window.as_bytes();
    let n = bytes.len();

    // Check candidate pattern lengths from 20 up to 350 characters
    let max_len = (n / 3).min(350);
    for len in (20..=max_len).rev() {
        // Test with offset 0..=120 in case there is trailing partial generation
        let max_offset = 120.min(n.saturating_sub(len * 3));
        for offset in 0..=max_offset {
            let end = n - offset;
            if end < len * 3 {
                break;
            }

            let slice1 = &bytes[end - len..end];
            let slice2 = &bytes[end - 2 * len..end - len];
            let slice3 = &bytes[end - 3 * len..end - 2 * len];

            // If pattern length < 40, require at least 4 repetitions for higher confidence
            let is_match = if len < 40 {
                if end >= len * 4 {
                    let slice4 = &bytes[end - 4 * len..end - 3 * len];
                    slice1 == slice2 && slice2 == slice3 && slice3 == slice4
                } else {
                    false
                }
            } else {
                slice1 == slice2 && slice2 == slice3
            };

            if is_match {
                // Ensure pattern is not just whitespace or repeated single characters (e.g. delimiters)
                let sample = &tail_window[end - len..end];
                let alphanumeric_count = sample.chars().filter(|c| c.is_alphanumeric()).count();
                let unique_chars: std::collections::HashSet<char> = sample.chars().collect();

                // Real language/code degeneration has varied alphanumeric characters
                if alphanumeric_count >= 10 && unique_chars.len() >= 6 {
                    return Some(sample.to_string());
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_repetition_catches_runaway_loop() {
        let repeated = "I'll now write the complete app/main.py FastAPI app with all endpoints and initialization:".repeat(5);
        let res = detect_repetition(&repeated);
        assert!(res.is_some());
        assert!(res.unwrap().contains("FastAPI app with all endpoints"));
    }

    #[test]
    fn test_detect_repetition_user_string() {
        let s = "... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git/bci_projects/nautilus_bci/ and /home/john/git/bci_projects/gpype/ ... could use it on /home/john/git";
        let res = detect_repetition(s);
        println!("User string result: {:?}", res);
        assert!(res.is_some());
    }

    #[test]
    fn test_detect_repetition_ignores_normal_code() {
        let code = r#"
            def fetch_user(user_id: int):
                user = db.get_user(user_id)
                if not user:
                    raise HTTPException(status_code=404, detail="User not found")
                return user

            def update_user(user_id: int, data: UserUpdate):
                user = db.update_user(user_id, data)
                return user
        "#;
        assert!(detect_repetition(code).is_none());
    }

    #[test]
    fn test_detect_repetition_ignores_comment_separators() {
        let text = "// ----------------------------------------\n// ----------------------------------------\n// ----------------------------------------\n";
        assert!(detect_repetition(text).is_none());
    }

    #[tokio::test]
    async fn test_raw_capture_tap_tees_bytes_unchanged() {
        use futures_util::StreamExt;
        let path = std::env::temp_dir().join(format!("rdr_tap_test_{}.sse", std::process::id()));
        let sink = std::fs::OpenOptions::new().create(true).write(true).truncate(true).open(&path).unwrap();
        let items: Vec<Result<Bytes, std::io::Error>> =
            vec![Ok(Bytes::from_static(b"data: {\"a\":1}\n\n")), Ok(Bytes::from_static(b"data: [DONE]\n\n"))];
        let mut tap = RawCaptureTap { inner: futures_util::stream::iter(items), sink: Some(sink) };
        let mut out = Vec::new();
        while let Some(Ok(b)) = tap.next().await {
            out.extend_from_slice(&b);
        }
        drop(tap);
        let captured = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(out, b"data: {\"a\":1}\n\ndata: [DONE]\n\n");
        assert_eq!(captured, out);
    }

    type Chunks = futures_util::stream::Chain<
        futures_util::stream::Iter<std::vec::IntoIter<Result<Bytes, std::io::Error>>>,
        futures_util::stream::Pending<Result<Bytes, std::io::Error>>,
    >;

    /// An upstream that sends `chunks` and then keeps the connection open,
    /// as DigitalOcean's inference-router does after `[DONE]`.
    fn held_open(chunks: &[&'static str], cache: Option<Arc<crate::cache::ResponseCache>>) -> ManagedStream<Chunks> {
        use futures_util::StreamExt;
        let items: Vec<Result<Bytes, std::io::Error>> =
            chunks.iter().map(|c| Ok(Bytes::from_static(c.as_bytes()))).collect();
        let inner = futures_util::stream::iter(items).chain(futures_util::stream::pending());
        let meta = cache.map(|c| (c, "k".to_string(), "m".to_string(), "p".to_string(), "t".to_string()));
        ManagedStream::new(inner, "trc_test".into(), "DigitalOcean".into(), None, 60, meta)
    }

    async fn read_n(stream: &mut ManagedStream<Chunks>, n: usize) {
        use futures_util::StreamExt;
        for _ in 0..n {
            stream.next().await.expect("chunk").expect("ok");
        }
    }

    /// 2026-11-05: thoughts stay out of the visible text and the response cache,
    /// so a thought-only reply can never be replayed from it.
    #[tokio::test]
    async fn test_thoughts_become_reasoning_and_skip_the_cache() {
        use futures_util::StreamExt;
        let cache = Arc::new(crate::cache::ResponseCache::new(8, 60));
        let mut stream = held_open(
            &[
                "data: {\"choices\":[{\"delta\":{\"content\":\"<thought>check x</thought>\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            Some(cache.clone()),
        );
        let first = stream.next().await.expect("chunk").expect("ok");
        let first = std::str::from_utf8(&first).unwrap().to_string();
        assert!(first.contains("\"reasoning_content\":\"check x\""), "{first}");
        assert!(!first.contains("<thought>"), "{first}");
        read_n(&mut stream, 1).await;
        drop(stream);
        assert!(cache.get("k").is_none());
    }

    #[tokio::test]
    async fn test_hangup_after_done_counts_as_completed_and_caches() {
        let cache = Arc::new(crate::cache::ResponseCache::new(8, 60));
        let mut stream = held_open(
            &[
                "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":1}}\n\n",
                "data: [DONE]\n\n",
            ],
            Some(cache.clone()),
        );
        read_n(&mut stream, 3).await;
        assert!(stream.finished_at_end_marker());
        drop(stream);
        assert!(cache.get("k").is_some(), "finished turn should reach the response cache");
    }

    #[tokio::test]
    async fn test_anthropic_message_stop_is_an_end_marker() {
        let mut stream = held_open(&["event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"], None);
        read_n(&mut stream, 1).await;
        assert!(stream.finished_at_end_marker());
    }

    #[tokio::test]
    async fn test_hangup_mid_stream_is_still_an_abort() {
        let cache = Arc::new(crate::cache::ResponseCache::new(8, 60));
        let mut stream = held_open(
            &["data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"],
            Some(cache.clone()),
        );
        read_n(&mut stream, 1).await;
        assert!(!stream.finished_at_end_marker());
        drop(stream);
        assert!(cache.get("k").is_none(), "a cut-off answer must not be cached");
    }

    #[test]
    fn test_sanitize_label() {
        assert_eq!(sanitize_label("google/gemma-4-31b-it:free"), "google_gemma-4-31b-it_free");
    }

    #[test]
    fn test_malformed_function_call_chunk_detection() {
        let malformed = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"function_call_filter: MALFORMED_FUNCTION_CALL\"}]}\n\n";
        assert!(chunk_has_malformed_function_call(malformed));
        assert_eq!(
            chunk_has_finish_reason(malformed).as_deref(),
            Some("function_call_filter: MALFORMED_FUNCTION_CALL")
        );
        assert!(!chunk_has_visible_tokens(malformed));

        let role_only = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n";
        assert!(!chunk_has_malformed_function_call(role_only));
        assert!(!chunk_has_visible_tokens(role_only));
        assert_eq!(chunk_has_finish_reason(role_only), None);

        let content_chunk = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n";
        assert!(!chunk_has_malformed_function_call(content_chunk));
        assert!(chunk_has_visible_tokens(content_chunk));

        let tool_chunk = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_1\"}]},\"finish_reason\":null}]}\n\n";
        assert!(chunk_has_visible_tokens(tool_chunk));
    }

    #[test]
    fn test_rewrite_sse_finish_reason_injects_fallback_when_empty() {
        let chunk = Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"function_call_filter: MALFORMED_FUNCTION_CALL\"}]}\n\n");
        let rewritten = rewrite_sse_finish_reason(
            &chunk,
            |r| r.contains("MALFORMED_FUNCTION_CALL"),
            "stop",
            Some("Fallback notice"),
        );
        assert!(rewritten.is_some());
        let text = String::from_utf8(rewritten.unwrap()).unwrap();
        assert!(text.contains("\"finish_reason\":\"stop\""), "{text}");
        assert!(text.contains("\"content\":\"Fallback notice\""), "{text}");
    }

    #[test]
    fn test_rewrite_sse_finish_reason_preserves_existing_content() {
        let chunk = Bytes::from_static(b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Some text\"},\"finish_reason\":\"function_call_filter: MALFORMED_FUNCTION_CALL\"}]}\n\n");
        let rewritten = rewrite_sse_finish_reason(
            &chunk,
            |r| r.contains("MALFORMED_FUNCTION_CALL"),
            "stop",
            Some("Fallback notice"),
        );
        assert!(rewritten.is_some());
        let text = String::from_utf8(rewritten.unwrap()).unwrap();
        assert!(text.contains("\"finish_reason\":\"stop\""), "{text}");
        assert!(text.contains("\"content\":\"Some text\""), "{text}");
        assert!(!text.contains("Fallback notice"), "{text}");
    }

    #[tokio::test]
    async fn test_managed_stream_sanitizes_malformed_finish_reason() {
        use futures_util::StreamExt;
        let mut stream = held_open(
            &[
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"function_call_filter: MALFORMED_FUNCTION_CALL\"}]}\n\n",
                "data: [DONE]\n\n",
            ],
            None,
        );
        let first = stream.next().await.expect("chunk 1").expect("ok");
        let first_str = std::str::from_utf8(&first).unwrap();
        assert!(first_str.contains("\"role\":\"assistant\""));

        let second = stream.next().await.expect("chunk 2").expect("ok");
        let second_str = std::str::from_utf8(&second).unwrap();
        assert!(second_str.contains("\"finish_reason\":\"stop\""), "{second_str}");
        assert!(!second_str.contains("\"finish_reason\":\"function_call_filter: MALFORMED_FUNCTION_CALL\""), "{second_str}");
        assert!(second_str.contains("MALFORMED_FUNCTION_CALL. Please retry"), "{second_str}");
    }
}

