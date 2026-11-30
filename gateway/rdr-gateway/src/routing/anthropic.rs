use axum::body::Bytes;
use futures_util::Stream;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::sync::OwnedSemaphorePermit;
use tracing::warn;

#[derive(Debug, PartialEq, Clone)]
pub enum ActiveBlock {
    Text,
    ToolUse,
}

#[derive(Debug, Clone)]
pub struct OpenAiToAnthropicStreamState {
    pub message_id: String,
    pub model: String,
    pub started: bool,
    pub finalized: bool,
    pub active_block: Option<ActiveBlock>,
    pub current_block_index: usize,
    pub current_tool_id: Option<String>,
    pub current_tool_name: Option<String>,
    pub stop_reason: Option<String>,
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub buffer: String,
    /// Normalised prompt-cache accounting from the upstream OpenAI-shaped usage.
    pub usage: Option<crate::cache::CachedUsage>,
}

impl OpenAiToAnthropicStreamState {
    pub fn new(trace_id: &str, model: &str) -> Self {
        Self {
            message_id: format!("msg_{}", trace_id),
            model: model.to_string(),
            started: false,
            finalized: false,
            active_block: None,
            current_block_index: 0,
            current_tool_id: None,
            current_tool_name: None,
            stop_reason: None,
            input_tokens: 0,
            output_tokens: 0,
            buffer: String::new(),
            usage: None,
        }
    }

    /// Processes an incoming raw chunk of SSE bytes from an OpenAI-compatible upstream.
    /// Returns the Anthropic-compatible SSE events formatted as strings.
    pub fn process_chunk(&mut self, chunk_str: &str) -> Vec<String> {
        let mut events = Vec::new();
        self.buffer.push_str(chunk_str);

        while let Some(pos) = self.buffer.find("\n\n") {
            let message_chunk = self.buffer[..pos].to_string();
            self.buffer = self.buffer[pos + 2..].to_string();

            for line in message_chunk.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with(':') {
                    continue;
                }
                if let Some(payload) = line.strip_prefix("data:") {
                    let payload = payload.trim();
                    if payload == "[DONE]" {
                        events.extend(self.finalize_stream());
                        return events;
                    }

                    if let Ok(val) = serde_json::from_str::<Value>(payload) {
                        events.extend(self.handle_openai_chunk(&val));
                    }
                }
            }
        }

        events
    }

    pub fn handle_openai_chunk(&mut self, chunk: &Value) -> Vec<String> {
        let mut events = Vec::new();

        // 1. Emit message_start if not yet emitted
        if !self.started {
            self.started = true;
            let start_evt = json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.input_tokens,
                        "output_tokens": 0
                    }
                }
            });
            events.push(format!("event: message_start\ndata: {}\n\n", serde_json::to_string(&start_evt).unwrap()));
        }

        // Track usage if provided by upstream, including prompt-cache accounting
        if let Some(p) = crate::cache::parse_usage(chunk.get("usage")) {
            self.usage = Some(crate::cache::merge_usage(self.usage.take(), p));
        }

        let choices = chunk.get("choices").and_then(|c| c.as_array());
        if let Some(choices) = choices {
            if let Some(choice) = choices.first() {
                // Check finish reason
                if let Some(reason) = choice.get("finish_reason").and_then(|r| r.as_str()) {
                    let mapped = match reason {
                        "tool_calls" => "tool_use",
                        "stop" => "end_turn",
                        "length" => "max_tokens",
                        r if r.contains("MALFORMED_FUNCTION_CALL") => "end_turn",
                        other => other,
                    };
                    self.stop_reason = Some(mapped.to_string());
                }

                // Check delta
                if let Some(delta) = choice.get("delta") {
                    // Text delta
                    if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                        if !content.is_empty() {
                            if self.active_block != Some(ActiveBlock::Text) {
                                if self.active_block.is_some() {
                                    // Stop prior block
                                    let stop_evt = json!({
                                        "type": "content_block_stop",
                                        "index": self.current_block_index
                                    });
                                    events.push(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_evt).unwrap()));
                                    self.current_block_index += 1;
                                }

                                // Start text block
                                let start_blk = json!({
                                    "type": "content_block_start",
                                    "index": self.current_block_index,
                                    "content_block": {
                                        "type": "text",
                                        "text": ""
                                    }
                                });
                                events.push(format!("event: content_block_start\ndata: {}\n\n", serde_json::to_string(&start_blk).unwrap()));
                                self.active_block = Some(ActiveBlock::Text);
                            }

                            // Emit text delta
                            let delta_evt = json!({
                                "type": "content_block_delta",
                                "index": self.current_block_index,
                                "delta": {
                                    "type": "text_delta",
                                    "text": content
                                }
                            });
                            events.push(format!("event: content_block_delta\ndata: {}\n\n", serde_json::to_string(&delta_evt).unwrap()));
                            self.output_tokens += 1;
                        }
                    }

                    // Tool call delta
                    if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tool_calls {
                            let tc_id = tc.get("id").and_then(|id| id.as_str());
                            let fn_name = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str());
                            let args_chunk = tc.get("function").and_then(|f| f.get("arguments")).and_then(|a| a.as_str());

                            if tc_id.is_some() || fn_name.is_some() {
                                if self.active_block.is_some() {
                                    let stop_evt = json!({
                                        "type": "content_block_stop",
                                        "index": self.current_block_index
                                    });
                                    events.push(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_evt).unwrap()));
                                    self.current_block_index += 1;
                                }

                                let call_id = tc_id.unwrap_or("toolu_call").to_string();
                                let tool_name = fn_name.unwrap_or("tool").to_string();
                                self.current_tool_id = Some(call_id.clone());
                                self.current_tool_name = Some(tool_name.clone());

                                let start_blk = json!({
                                    "type": "content_block_start",
                                    "index": self.current_block_index,
                                    "content_block": {
                                        "type": "tool_use",
                                        "id": call_id,
                                        "name": tool_name,
                                        "input": {}
                                    }
                                });
                                events.push(format!("event: content_block_start\ndata: {}\n\n", serde_json::to_string(&start_blk).unwrap()));
                                self.active_block = Some(ActiveBlock::ToolUse);
                            }

                            if let Some(args) = args_chunk {
                                if !args.is_empty() && self.active_block == Some(ActiveBlock::ToolUse) {
                                    let delta_evt = json!({
                                        "type": "content_block_delta",
                                        "index": self.current_block_index,
                                        "delta": {
                                            "type": "input_json_delta",
                                            "partial_json": args
                                        }
                                    });
                                    events.push(format!("event: content_block_delta\ndata: {}\n\n", serde_json::to_string(&delta_evt).unwrap()));
                                }
                            }
                        }
                    }
                }
            }
        }

        events
    }

    /// Emits finalization events (content_block_stop, message_delta, message_stop)
    pub fn finalize_stream(&mut self) -> Vec<String> {
        let mut events = Vec::new();

        if self.finalized {
            return events;
        }
        self.finalized = true;

        if !self.started {
            self.started = true;
            let start_evt = json!({
                "type": "message_start",
                "message": {
                    "id": self.message_id,
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "model": self.model,
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {
                        "input_tokens": self.input_tokens,
                        "output_tokens": 0
                    }
                }
            });
            events.push(format!("event: message_start\ndata: {}\n\n", serde_json::to_string(&start_evt).unwrap()));
        }

        if self.active_block.is_some() {
            let stop_evt = json!({
                "type": "content_block_stop",
                "index": self.current_block_index
            });
            events.push(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_evt).unwrap()));
            self.active_block = None;
        }

        let reason = self.stop_reason.clone().unwrap_or_else(|| "end_turn".to_string());
        let delta_evt = json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": reason,
                "stop_sequence": null
            },
            "usage": {
                "output_tokens": self.output_tokens,
                "cache_read_input_tokens": self.usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0),
                "cache_creation_input_tokens": self.usage.as_ref().map(|u| u.cache_write_tokens).unwrap_or(0)
            }
        });
        events.push(format!("event: message_delta\ndata: {}\n\n", serde_json::to_string(&delta_evt).unwrap()));

        let stop_evt = json!({
            "type": "message_stop"
        });
        events.push(format!("event: message_stop\ndata: {}\n\n", serde_json::to_string(&stop_evt).unwrap()));

        events
    }
}

pub struct ManagedAnthropicStream<S> {
    inner: S,
    state: OpenAiToAnthropicStreamState,
    trace_id: String,
    provider: String,
    permit: Option<OwnedSemaphorePermit>,
    last_chunk_at: Instant,
    stall_timeout: Duration,
    completed: bool,
    pending_events: VecDeque<Bytes>,
    usage_sink: Option<crate::routing::stream::UsageSink>,
    /// Keeps leading `<thought>` text out of the translated text blocks.
    thoughts: crate::routing::thought_tags::ThoughtFilter,
}

impl<S> ManagedAnthropicStream<S> {
    pub fn new(
        inner: S,
        state: OpenAiToAnthropicStreamState,
        trace_id: String,
        provider: String,
        permit: Option<OwnedSemaphorePermit>,
        stall_timeout_secs: u64,
    ) -> Self {
        Self {
            inner,
            state,
            trace_id,
            provider,
            permit,
            last_chunk_at: Instant::now(),
            stall_timeout: Duration::from_secs(stall_timeout_secs),
            completed: false,
            pending_events: VecDeque::new(),
            usage_sink: None,
            thoughts: Default::default(),
        }
    }

    /// Registers a callback that receives the final usage when the stream drops.
    pub fn with_usage_sink(mut self, sink: crate::routing::stream::UsageSink) -> Self {
        self.usage_sink = Some(sink);
        self
    }
}

impl<S, E> Stream for ManagedAnthropicStream<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // 1. Drain pending translated events first
        if let Some(event_bytes) = self.pending_events.pop_front() {
            return Poll::Ready(Some(Ok(event_bytes)));
        }

        if self.completed {
            return Poll::Ready(None);
        }

        // 2. Check stream stall timeout
        if self.last_chunk_at.elapsed() > self.stall_timeout {
            warn!("[{}] Anthropic Stream stalled (>{}s) on [{}]. Forcibly terminating.",
                self.trace_id, self.stall_timeout.as_secs(), self.provider);
            self.completed = true;
            drop(self.permit.take());
            return Poll::Ready(Some(Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Stream stalled",
            ))));
        }

        // 3. Poll inner stream
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.last_chunk_at = Instant::now();
                let bytes = self.thoughts.feed(bytes);
                let text = String::from_utf8_lossy(&bytes);
                let events = self.state.process_chunk(&text);
                for evt in events {
                    self.pending_events.push_back(Bytes::from(evt));
                }

                if let Some(first_evt) = self.pending_events.pop_front() {
                    Poll::Ready(Some(Ok(first_evt)))
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
            Poll::Ready(Some(Err(e))) => {
                warn!("[{}] Anthropic Stream error from [{}]: {}", self.trace_id, self.provider, e);
                self.completed = true;
                drop(self.permit.take());
                Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    e.to_string(),
                ))))
            }
            Poll::Ready(None) => {
                self.completed = true;
                drop(self.permit.take());
                let held = self.thoughts.finish();
                if !held.is_empty() {
                    let text = String::from_utf8_lossy(&held).into_owned();
                    for evt in self.state.process_chunk(&text) {
                        self.pending_events.push_back(Bytes::from(evt));
                    }
                }
                let final_events = self.state.finalize_stream();
                for evt in final_events {
                    self.pending_events.push_back(Bytes::from(evt));
                }

                if let Some(evt) = self.pending_events.pop_front() {
                    Poll::Ready(Some(Ok(evt)))
                } else {
                    Poll::Ready(None)
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<S> Drop for ManagedAnthropicStream<S> {
    fn drop(&mut self) {
        if let Some(p) = self.permit.take() {
            drop(p);
        }
        if let Some(sink) = self.usage_sink.take() {
            sink(self.state.usage.take());
        }
    }
}

/// Translates an incoming Anthropic `/v1/messages` request payload into an OpenAI `/v1/chat/completions` request.
pub fn anthropic_request_to_openai(req: &Value) -> Result<Value, String> {
    // `cache_control` breakpoints are meaningless in the OpenAI dialect and are
    // used here purely as a routing hint (see `CacheHints`). The field is dropped
    // rather than forwarded so backends never receive unknown keys.
    let hints = crate::cache::extract_cache_hints(req);
    if hints.has_breakpoints {
        tracing::debug!(
            "cache_control: {} breakpoint(s) ({} dropped, ttl={}) — flattened by OpenAI translation",
            hints.breakpoint_count,
            hints.dropped_count,
            hints.has_ttl
        );
    }

    let mut openai_payload = serde_json::Map::new();

    // 1. Model
    let model = req.get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("auto");
    openai_payload.insert("model".into(), Value::String(model.to_string()));

    // 2. Stream
    let stream = req.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    openai_payload.insert("stream".into(), Value::Bool(stream));

    // 3. Max Tokens
    if let Some(max_tokens) = req.get("max_tokens").and_then(|m| m.as_u64()) {
        openai_payload.insert("max_tokens".into(), Value::from(max_tokens));
    }

    // 4. Temperature & Top P
    if let Some(temp) = req.get("temperature").and_then(|t| t.as_f64()) {
        openai_payload.insert("temperature".into(), Value::from(temp));
    }
    if let Some(top_p) = req.get("top_p").and_then(|t| t.as_f64()) {
        openai_payload.insert("top_p".into(), Value::from(top_p));
    }

    // 5. Messages & System Prompt
    let mut openai_messages: Vec<Value> = Vec::new();

    // Extract system prompt if present
    if let Some(system_val) = req.get("system") {
        if let Some(sys_str) = system_val.as_str() {
            if !sys_str.is_empty() {
                openai_messages.push(json!({
                    "role": "system",
                    "content": sys_str
                }));
            }
        } else if let Some(sys_arr) = system_val.as_array() {
            let mut combined_text = String::new();
            for block in sys_arr {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    if !combined_text.is_empty() {
                        combined_text.push_str("\n\n");
                    }
                    combined_text.push_str(text);
                }
            }
            if !combined_text.is_empty() {
                openai_messages.push(json!({
                    "role": "system",
                    "content": combined_text
                }));
            }
        }
    }

    // Translate user / assistant messages
    if let Some(msgs) = req.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content_val = msg.get("content");

            match content_val {
                Some(Value::String(s)) => {
                    openai_messages.push(json!({
                        "role": role,
                        "content": s
                    }));
                }
                Some(Value::Array(blocks)) => {
                    if role == "user" {
                        let mut user_text = String::new();
                        for block in blocks {
                            let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                            if block_type == "text" {
                                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                    if !user_text.is_empty() {
                                        user_text.push_str("\n\n");
                                    }
                                    user_text.push_str(text);
                                }
                            } else if block_type == "tool_result" {
                                let tool_call_id = block.get("tool_use_id").and_then(|id| id.as_str()).unwrap_or("");
                                let is_error = block.get("is_error").and_then(|e| e.as_bool()).unwrap_or(false);
                                
                                let content_str = match block.get("content") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(Value::Array(inner_blocks)) => {
                                        let mut combined = String::new();
                                        for ib in inner_blocks {
                                            if let Some(t) = ib.get("text").and_then(|t| t.as_str()) {
                                                combined.push_str(t);
                                            }
                                        }
                                        combined
                                    }
                                    Some(other) => serde_json::to_string(other).unwrap_or_default(),
                                    None => String::new(),
                                };

                                let final_content = if is_error && !content_str.starts_with("Error:") {
                                    format!("Error: {}", content_str)
                                } else {
                                    content_str
                                };

                                openai_messages.push(json!({
                                    "role": "tool",
                                    "tool_call_id": tool_call_id,
                                    "content": final_content
                                }));
                            }
                        }
                        if !user_text.is_empty() {
                            openai_messages.push(json!({
                                "role": "user",
                                "content": user_text
                            }));
                        }
                    } else if role == "assistant" {
                        let mut assistant_text = String::new();
                        let mut tool_calls = Vec::new();

                        for block in blocks {
                            let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                            if block_type == "text" {
                                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                    assistant_text.push_str(text);
                                }
                            } else if block_type == "tool_use" {
                                let call_id = block.get("id").and_then(|id| id.as_str()).unwrap_or("");
                                let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("");
                                let input = block.get("input").unwrap_or(&Value::Null);
                                let args_str = serde_json::to_string(input).unwrap_or_else(|_| "{}".to_string());

                                tool_calls.push(json!({
                                    "id": call_id,
                                    "type": "function",
                                    "function": {
                                        "name": name,
                                        "arguments": args_str
                                    }
                                }));
                            }
                        }

                        let mut msg_obj = serde_json::Map::new();
                        msg_obj.insert("role".into(), Value::String("assistant".into()));
                        if !assistant_text.is_empty() {
                            msg_obj.insert("content".into(), Value::String(assistant_text));
                        } else {
                            msg_obj.insert("content".into(), Value::Null);
                        }
                        if !tool_calls.is_empty() {
                            msg_obj.insert("tool_calls".into(), Value::Array(tool_calls));
                        }
                        openai_messages.push(Value::Object(msg_obj));
                    }
                }
                _ => {}
            }
        }
    }
    openai_payload.insert("messages".into(), Value::Array(openai_messages));

    // 6. Tools Translation
    if let Some(tools) = req.get("tools").and_then(|t| t.as_array()) {
        let mut openai_tools = Vec::new();
        let default_schema = json!({"type": "object"});
        for t in tools {
            let name = t.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let desc = t.get("description").and_then(|d| d.as_str());
            let schema = t.get("input_schema").unwrap_or(&default_schema);

            let mut fn_obj = json!({
                "name": name,
                "parameters": schema
            });
            if let Some(d) = desc {
                fn_obj["description"] = Value::String(d.to_string());
            }

            openai_tools.push(json!({
                "type": "function",
                "function": fn_obj
            }));
        }
        if !openai_tools.is_empty() {
            openai_payload.insert("tools".into(), Value::Array(openai_tools));
        }
    }

    Ok(Value::Object(openai_payload))
}

/// Translates a unary OpenAI `/v1/chat/completions` response into an Anthropic `/v1/messages` response.
pub fn openai_response_to_anthropic(openai_resp: &Value, requested_model: &str, trace_id: &str) -> Value {
    let mut content_blocks = Vec::new();
    let mut stop_reason = "end_turn";

    if let Some(choices) = openai_resp.get("choices").and_then(|c| c.as_array()) {
        if let Some(choice) = choices.first() {
            if let Some(reason) = choice.get("finish_reason").and_then(|r| r.as_str()) {
                stop_reason = match reason {
                    "tool_calls" => "tool_use",
                    "stop" => "end_turn",
                    "length" => "max_tokens",
                    r if r.contains("MALFORMED_FUNCTION_CALL") => "end_turn",
                    other => other,
                };
            }

            if let Some(msg) = choice.get("message") {
                if let Some(text) = msg.get("content").and_then(|c| c.as_str()) {
                    if !text.is_empty() {
                        content_blocks.push(json!({
                            "type": "text",
                            "text": text
                        }));
                    }
                }

                if let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tool_calls {
                        let id = tc.get("id").and_then(|i| i.as_str()).unwrap_or("toolu_call");
                        let fn_name = tc.get("function").and_then(|f| f.get("name")).and_then(|n| n.as_str()).unwrap_or("");
                        let args_str = tc.get("function").and_then(|f| f.get("arguments")).and_then(|a| a.as_str()).unwrap_or("{}");
                        let parsed_input: Value = serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));

                        content_blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": fn_name,
                            "input": parsed_input
                        }));
                    }
                }
            }
        }
    }

    if content_blocks.is_empty() {
        content_blocks.push(json!({
            "type": "text",
            "text": ""
        }));
    }

    let usage = crate::cache::parse_usage(openai_resp.get("usage"));
    // Anthropic's `input_tokens` excludes cache reads and writes; clients add the
    // three back together, so reporting the full prompt here double-counts.
    let input_tokens = usage
        .as_ref()
        .map(|u| u.prompt_tokens.saturating_sub(u.cached_tokens + u.cache_write_tokens))
        .unwrap_or(0);
    let output_tokens = usage.as_ref().map(|u| u.completion_tokens).unwrap_or(0);

    json!({
        "id": format!("msg_{}", trace_id),
        "type": "message",
        "role": "assistant",
        "model": requested_model,
        "content": content_blocks,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "cache_read_input_tokens": usage.as_ref().map(|u| u.cached_tokens).unwrap_or(0),
            "cache_creation_input_tokens": usage.as_ref().map(|u| u.cache_write_tokens).unwrap_or(0)
        }
    })
}

#[cfg(test)]
mod tests {
    /// Text blocks must not carry a backend's `<thought>` tags.
    #[tokio::test]
    async fn test_managed_stream_filters_thoughts_before_translating() {
        use futures_util::StreamExt;
        let chunks: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"<thought>why</thought>\"}}]}\n\n")),
            Ok(Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n")),
        ];
        let stream = ManagedAnthropicStream::new(
            futures_util::stream::iter(chunks),
            OpenAiToAnthropicStreamState::new("trc", "m"),
            "trc".into(),
            "p".into(),
            None,
            10,
        );
        let out: Vec<_> = stream.collect().await;
        let text: String = out.into_iter().map(|b| String::from_utf8_lossy(&b.unwrap()).into_owned()).collect();
        assert!(text.contains("answer"), "{text}");
        assert!(!text.contains("thought") && !text.contains("why"), "{text}");
    }

    use super::*;

    #[test]
    fn test_anthropic_to_openai_request_basic() {
        let anthropic_req = json!({
            "model": "claude-3-5-sonnet-20241022",
            "system": "You are a test assistant",
            "messages": [
                {
                    "role": "user",
                    "content": "Hello Laya"
                }
            ],
            "max_tokens": 1024,
            "stream": false
        });

        let openai_req = anthropic_request_to_openai(&anthropic_req).unwrap();
        assert_eq!(openai_req["model"], "claude-3-5-sonnet-20241022");
        assert_eq!(openai_req["stream"], false);
        assert_eq!(openai_req["max_tokens"], 1024);

        let msgs = openai_req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "You are a test assistant");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "Hello Laya");
    }

    #[test]
    fn test_anthropic_to_openai_tools_and_results() {
        let anthropic_req = json!({
            "model": "claude-3-5-sonnet-20241022",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "What is the weather?" }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "toolu_123",
                            "name": "get_weather",
                            "input": { "city": "London" }
                        }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "toolu_123",
                            "content": "Rainy, 14C"
                        }
                    ]
                }
            ],
            "tools": [
                {
                    "name": "get_weather",
                    "description": "Fetch weather",
                    "input_schema": {
                        "type": "object",
                        "properties": {
                            "city": { "type": "string" }
                        }
                    }
                }
            ]
        });

        let openai_req = anthropic_request_to_openai(&anthropic_req).unwrap();
        let msgs = openai_req["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);

        // Assistant with tool_calls
        assert_eq!(msgs[1]["role"], "assistant");
        let tc = &msgs[1]["tool_calls"][0];
        assert_eq!(tc["id"], "toolu_123");
        assert_eq!(tc["function"]["name"], "get_weather");
        assert_eq!(tc["function"]["arguments"], "{\"city\":\"London\"}");

        // Tool result converted to tool role
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "toolu_123");
        assert_eq!(msgs[2]["content"], "Rainy, 14C");

        // Tools array converted
        let tools = openai_req["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "get_weather");
    }

    #[test]
    fn test_openai_to_anthropic_response() {
        let openai_resp = json!({
            "id": "chatcmpl-test",
            "choices": [
                {
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": "The weather is rainy.",
                        "tool_calls": [
                            {
                                "id": "call_abc",
                                "type": "function",
                                "function": {
                                    "name": "check_umbrella",
                                    "arguments": "{\"bring\":true}"
                                }
                            }
                        ]
                    },
                    "finish_reason": "tool_calls"
                }
            ],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 25
            }
        });

        let anthropic_resp = openai_response_to_anthropic(&openai_resp, "claude-3-5-sonnet", "trc_123");
        assert_eq!(anthropic_resp["id"], "msg_trc_123");
        assert_eq!(anthropic_resp["type"], "message");
        assert_eq!(anthropic_resp["stop_reason"], "tool_use");

        let content = anthropic_resp["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "The weather is rainy.");
        assert_eq!(content[1]["type"], "tool_use");
        assert_eq!(content[1]["name"], "check_umbrella");
        assert_eq!(content[1]["input"]["bring"], true);
    }

    #[test]
    fn test_streaming_sse_state_machine() {
        let mut state = OpenAiToAnthropicStreamState::new("test_stream", "claude-3-5-sonnet");

        // First chunk with content
        let chunk1 = "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n";
        let evts1 = state.process_chunk(chunk1);
        assert!(evts1.iter().any(|e| e.starts_with("event: message_start")));
        assert!(evts1.iter().any(|e| e.starts_with("event: content_block_start")));
        assert!(evts1.iter().any(|e| e.starts_with("event: content_block_delta")));

        // Second chunk with text delta
        let chunk2 = "data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\n";
        let evts2 = state.process_chunk(chunk2);
        assert_eq!(evts2.len(), 1);
        assert!(evts2[0].contains(" world"));

        // Third chunk [DONE]
        let chunk3 = "data: [DONE]\n\n";
        let evts3 = state.process_chunk(chunk3);
        assert!(evts3.iter().any(|e| e.starts_with("event: content_block_stop")));
        assert!(evts3.iter().any(|e| e.starts_with("event: message_delta")));
        assert!(evts3.iter().any(|e| e.starts_with("event: message_stop")));
    }
}
