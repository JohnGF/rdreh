pub mod anthropic;
pub mod catalog;
pub mod concurrency;
pub mod congestion;
pub mod free_pool;
pub mod peak;
pub mod heuristics;
pub mod neural;
pub mod rules;
pub mod stream;
pub mod thought_tags;
pub mod tool_adapter;
pub mod tool_repair;

pub use tool_adapter::{
    declared_tool_names, extract_all_pseudo_tool_calls, extract_all_tool_calls_for_client,
    extract_pseudo_tool_call, is_potential_tool_call_start,
    normalize_tool_name, synthesize_tool_call_sse, synthesize_tool_calls_sse, ExtractedToolCall,
};

use axum::http::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use crate::providers::BackendTarget;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallRecord {
    #[serde(default)]
    pub trace_id: String,
    pub time_str: String,
    pub prompt_snippet: String,
    pub context_chars: usize,
    #[serde(default)]
    pub latency_ms: u64,
    pub requested_model: String,
    pub chosen_tier: String,
    pub dispatched_model: String,
    pub provider: String,
    /// Total prompt tokens billed by the provider, when reported.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Prompt tokens served from the provider's prompt cache.
    #[serde(default)]
    pub cached_tokens: u64,
    /// Fraction of prompt tokens served from cache, `0.0..=1.0`.
    #[serde(default)]
    pub cache_hit_ratio: Option<f64>,
    /// Why this turn missed the provider cache, once its usage is known.
    #[serde(default)]
    pub cache_miss: Option<crate::cache::sessions::MissReason>,
}

// Single implementation lives with the MCP surface that truncates prompts for
// the route ledger; re-exported so `routing::safe_head` keeps resolving.
pub use rdr_mcp::gating::safe_head;

/// Renders tool-call arguments for *display inside a text transcript*.
///
/// `safe_head` alone is unsafe here: clipping mid-object leaves unbalanced
/// JSON, which downstream leniency (`{ "command": raw }`) turns into a
/// runnable-looking payload. This closes the brace or elides cleanly so the
/// result is never a partial command.
pub fn safe_args_for_transcript(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let head = safe_head(s, max_bytes);
    // Try to close whatever structure we cut through.
    let opens = head.matches('{').count() as i64 - head.matches('}').count() as i64;
    let brackets = head.matches('[').count() as i64 - head.matches(']').count() as i64;
    if opens >= 0 && brackets >= 0 && opens + brackets <= 4 {
        // Drop any trailing partial token, then close.
        let mut trimmed = head.trim_end();
        if let Some(pos) = trimmed.rfind([',', ':', '{', '[']) {
            // Keep the delimiter only when it opens a structure, not a pair.
            let ch = trimmed.as_bytes()[pos] as char;
            if ch == ',' || ch == ':' {
                trimmed = trimmed[..pos].trim_end();
            }
        }
        let mut out = String::with_capacity(trimmed.len() + 32);
        out.push_str(trimmed);
        out.push_str(&"_truncated\": true");
        for _ in 0..opens {
            out.push('}');
        }
        for _ in 0..brackets {
            out.push(']');
        }
        if serde_json::from_str::<Value>(&out).is_ok() {
            return out;
        }
    }
    // Fall back to an inert placeholder - never a partial command.
    format!("\"<{} bytes elided>\"", s.len())
}

pub fn safe_tail(s: &str, max_bytes: usize) -> &str {
    let target = s.len().saturating_sub(max_bytes);
    let idx = s.ceil_char_boundary(target);
    &s[idx..]
}

/// A message's text: its content as a plain string or, as Pi sends it, the text
/// parts of an array.
fn message_text(msg: &Value) -> Vec<&str> {
    match msg.get("content") {
        Some(Value::String(text)) => vec![text.as_str()],
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Characters of message text in a conversation, used to estimate its size.
pub fn context_chars(messages: &[Value]) -> usize {
    messages.iter().flat_map(message_text).map(str::len).sum()
}

pub fn extract_prompt(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
            continue;
        }
        let content = message_text(msg).join("\n");
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Clients inject synthetic updates as `role:user`. They contain tool
        // catalogs and unrelated domain words (board, schematic, PCB); never
        // let them drive tiering or MCP category selection.
        if trimmed.starts_with("<system-update>")
            || trimmed.contains("Code Mode tool catalog has changed")
        {
            continue;
        }
        return trimmed.to_string();
    }
    String::new()
}

/// Rewrites the *history* portion of a payload in a provider-independent way.
///
/// ## Why this exists
///
/// Prompt caches are keyed on an exact token prefix. If the gateway rendered the
/// history differently for each backend, then a mid-conversation failover would
/// produce a different prefix and cost a full re-cache — silently doubling spend
/// on every hedged request. Rendering once per turn removes that variance.
///
/// Backend-specific fields (`model`, `max_tokens` clamps, unsupported metadata
/// flags) are applied separately by [`sanitize_payload`]; none of them touch
/// message content, so a prefix produced here stays valid for every backend.
pub fn sanitize_history(mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        if let Some(msgs) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
            for m in msgs.iter_mut() {
                // Strip client-internal reasoning scratchpads (unsupported by Groq, Mistral, OpenAI)
                if let Some(m_obj) = m.as_object_mut() {
                    m_obj.remove("reasoning_details");
                }

                // Same rewrite on every turn, so the prefix stays stable; a session
                // with something to clean misses the prompt cache once.
                if m.get("role").and_then(|r| r.as_str()) == Some("assistant") {
                    strip_advisory_footer(m);
                    // A model switched to mid-conversation must have no tags to copy.
                    unwrap_message_thoughts(m);
                }
            }
        }
        // Layer 0a: Tool-result name backfill.
        // Gemini's OpenAI-compat bridge maps role:"tool" to function_response and
        // rejects the whole request with HTTP 400 when the name is empty
        // ("function_response.name: Name cannot be empty"). Backfill unconditionally,
        // including preserved prefixes: an empty name costs a retry, not a cache hit.
        backfill_tool_names(&mut body);
        // Layer 0: Data Leak Prevention (DLP) & Secret Scrubbing.
        // On by default; LAYA_REDACT / LAYA_REDACT_SKIP opt out at startup and
        // `rdr-redact off` pauses it at runtime.
        let redacted = crate::security::scrub_json_value_with(&mut body, &crate::security::RedactPolicy::effective());
        if redacted > 0 {
            tracing::info!("[DLP] Redacted {} sensitive secret(s) from outbound payload before egress", redacted);
        }
        // Layer 0b: tell the model placeholders are not real credentials, so it asks
        // for an env var instead of sending [REDACTED_*] to an API. Covers placeholders
        // from earlier turns too (the client keeps the raw history).
        let noticed = crate::security::append_redaction_notice(&mut body);
        if !noticed.is_empty() {
            tracing::info!("[DLP] Appended redaction notice ({})", noticed.join(","));
        }
    }
    body
}

/// Removes the `[Laya Advisory]` footer older proxy versions added to replies,
/// which sessions still carry in their history.
fn strip_advisory_footer(msg: &mut Value) {
    let Some(content) = msg.get("content").and_then(|c| c.as_str()) else {
        return;
    };
    if let Some((clean, _)) = content.split_once("\n\n---\n⚡ [Laya Advisory") {
        msg["content"] = Value::String(clean.to_string());
    }
}

/// Gives every `role:"tool"` message a non-empty `name`.
///
/// Gemini requires `function_response.name`, which the OpenAI-compat bridge
/// derives from the tool message's `name`. Resolution order, per tool message:
///
/// 1. An earlier `assistant` message whose `tool_calls` contains an entry with
///    `id == tool_call_id`; use that entry's `function.name`.
/// 2. The most recent preceding `tool_calls` entry (any assistant message).
/// 3. The literal placeholder `"tool"`.
///
/// An existing non-empty `name` is never rewritten, so KV-cache prefixes that
/// already carry a name stay byte-identical.
fn backfill_tool_names(body: &mut Value) {
    let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };

    for idx in 0..msgs.len() {
        let is_tool = msgs[idx].get("role").and_then(|r| r.as_str()) == Some("tool");
        if !is_tool {
            continue;
        }
        let has_name = msgs[idx]
            .get("name")
            .and_then(|n| n.as_str())
            .is_some_and(|n| !n.is_empty());
        if has_name {
            continue;
        }
        let call_id = msgs[idx]
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let mut matched: Option<String> = None;
        let mut latest: Option<String> = None;
        for prev in msgs[..idx].iter() {
            let Some(calls) = prev.get("tool_calls").and_then(|c| c.as_array()) else {
                continue;
            };
            for call in calls {
                let Some(name) = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|n| n.as_str())
                    .filter(|n| !n.is_empty())
                else {
                    continue;
                };
                latest = Some(name.to_string());
                if !call_id.is_empty()
                    && call.get("id").and_then(|v| v.as_str()) == Some(call_id.as_str())
                {
                    matched = Some(name.to_string());
                }
            }
        }

        let name = matched
            .or(latest)
            .unwrap_or_else(|| "tool".to_string());
        if let Some(obj) = msgs[idx].as_object_mut() {
            obj.insert("name".to_string(), Value::String(name));
        }
    }
}

/// Applies backend-specific adjustments on top of an already-rendered history.
///
/// Deliberately limited to fields that do not alter message content, so the
/// prefix produced by [`sanitize_history`] survives unchanged. Gemini's
/// thought-signature annotation only adds a sibling field to each tool call for
/// that reason: it is required to avoid HTTP 400 without breaking the prefix.
fn apply_backend_layer(backend: &BackendTarget, mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), Value::String(backend.model.clone()));

        // OpenRouter / Claude token budget clamp:
        // Clients (like Aider or OpenCode) often pass default max_tokens=32000 or 64000.
        // OpenRouter verifies that the user's key credit balance can cover prompt + max_tokens upfront.
        // If max_tokens exceeds 8192, clamp it down to 8192 so credit verification passes smoothly.
        if backend.url.contains("openrouter.ai") {
            for key in ["max_tokens", "max_completion_tokens"] {
                if let Some(tokens) = obj.get(key).and_then(|v| v.as_u64()) {
                    if tokens > 8192 {
                        obj.insert(key.into(), Value::from(8192));
                    }
                }
            }
        }

        // Groq token budget clamp:
        // Groq rejects the request with HTTP 400 ("max_tokens must be less than or
        // equal to 65536") when the client forwards a larger value. Clamp to the
        // documented 65536 ceiling; smaller values are left untouched.
        if backend.url.to_lowercase().contains("groq") {
            for key in ["max_tokens", "max_completion_tokens"] {
                if let Some(tokens) = obj.get(key).and_then(|v| v.as_u64()) {
                    if tokens > 65536 {
                        obj.insert(key.into(), Value::from(65536));
                    }
                }
            }
        }

        // Google Gemini rejects OpenAI metadata flags
        let is_google = backend.url.contains("googleapis.com");
        if is_google {
            obj.remove("store");
            obj.remove("metadata");
            obj.remove("parallel_tool_calls");
        }

        // Streamed usage: OpenAI-compatible backends only emit the final usage chunk
        // (and with it the prompt-cache hit counts) when asked. A caller's own
        // `stream_options` is left alone. Google is skipped until its bridge is
        // confirmed to accept the field. Request options sit outside `messages`, so
        // this does not touch the cached prefix.
        if !is_google
            && obj.get("stream").and_then(|v| v.as_bool()) == Some(true)
            && !obj.contains_key("stream_options")
        {
            obj.insert("stream_options".into(), serde_json::json!({ "include_usage": true }));
        }

        // DeepSeek Reasoner does not support temperature or top_p
        if backend.model == "deepseek-reasoner" {
            obj.remove("temperature");
            obj.remove("top_p");
        }

        // Google Gemini Thought-Signature Sanitization:
        // Gemini 3.x rejects any functionCall part whose signature is absent with
        // HTTP 400 INVALID_ARGUMENT. OpenCode never round-trips real signatures,
        // so annotate every outbound tool call with Google's documented escape
        // hatch. On the OpenAI-compatible endpoint the signature travels as
        // `tool_calls[*].extra_content.google.thought_signature`. This applies to
        // the current turn as well as history, and only adds a sibling field, so
        // message content (and therefore the prompt prefix) stays byte-identical.
        //
        // Gemma on the same endpoint accepts no signature at all: a conversation
        // that moved over from Gemini fails with "Request contains a
        // thought_signature from a previous model response", so strip them.
        if is_google {
            let gemma = backend.model.to_ascii_lowercase().starts_with("gemma");
            if let Some(msgs) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
                for m in msgs.iter_mut() {
                    if gemma {
                        strip_google_thought_signatures(m);
                    } else {
                        annotate_google_thought_signatures(m);
                    }
                }
            }
        }

        // Reasoning fields a previous model left on assistant history. Groq
        // rejects them with 400 "property 'reasoning_content' is unsupported",
        // so a conversation that switched to Groq failed over again.
        if rejects_reasoning_history(backend) {
            if let Some(msgs) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
                for m in msgs.iter_mut().filter(|m| m["role"] == "assistant") {
                    if let Some(o) = m.as_object_mut() {
                        for key in REASONING_HISTORY_FIELDS {
                            o.remove(*key);
                        }
                    }
                }
            }
        }
    }

    if rejects_cache_control(backend) {
        if let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
            msgs.iter_mut().for_each(strip_cache_control);
        }
    }

    if is_mistral(backend) {
        strip_mistral_rejected_fields(&mut body);
    }

    // Outbound JSON-Schema sanitisation. Runs last and only removes keywords the
    // target backend rejects; when nothing is stripped `body` is left byte-identical
    // and sibling key order is never disturbed.
    sanitize_tool_schemas(backend, &mut body);

    body
}

/// Which JSON-Schema keywords a backend cannot parse in a tool definition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SchemaCapabilities {
    /// Keywords removed from every schema object, recursively.
    strip_keywords: &'static [&'static str],
}

/// Backends that parse tool schemas verbatim; nothing is stripped.
const FULL_SCHEMA_CAPABILITIES: SchemaCapabilities = SchemaCapabilities {
    strip_keywords: &[],
};

/// DeepSeek V3 (`deepseek-chat`) and R1 (`deepseek-reasoner`) reject pattern
/// keywords with HTTP 400:
///   Invalid schema for function 'Artifact': "^[^\\0]*$" is not a "regex"
/// Regex validation on their side differs from OpenCode's `Artifact` tool, which
/// ships `"pattern": "^[^\\0]*$"`. Both keywords are dropped rather than rewritten
/// because the constraint is not needed for dispatch.
const DEEPSEEK_SCHEMA_CAPABILITIES: SchemaCapabilities = SchemaCapabilities {
    strip_keywords: &["pattern", "patternProperties"],
};

/// Resolves schema handling from the backend's provider label and URL host.
/// The free-text `name` is intentionally not consulted: it is display text and
/// not stable enough to gate protocol behaviour on.
fn schema_capabilities(backend: &BackendTarget) -> SchemaCapabilities {
    let provider = backend.provider.to_ascii_lowercase();
    let url = backend.url.to_ascii_lowercase();
    let is_deepseek = provider.contains("deepseek") || url.contains("deepseek.com");
    if is_deepseek {
        return DEEPSEEK_SCHEMA_CAPABILITIES;
    }
    // OpenAI, Anthropic (via OpenRouter direct), Gemini and OpenRouter all accept
    // `pattern` / `patternProperties` unchanged.
    FULL_SCHEMA_CAPABILITIES
}

/// Removes backend-rejected JSON-Schema keywords from `body["tools"][*].function.parameters`.
///
/// Only schemas are touched: message content and every surviving key value stay
/// exactly as supplied, so the prompt-cache prefix is unaffected. Containers that
/// contained no stripped keyword are left untouched entirely; containers that are
/// rebuilt keep their relative key order.
fn sanitize_tool_schemas(backend: &BackendTarget, body: &mut Value) {
    let caps = schema_capabilities(backend);
    if caps.strip_keywords.is_empty() {
        return;
    }
    let Some(tools) = body.get_mut("tools").and_then(|t| t.as_array_mut()) else {
        return;
    };
    for tool in tools.iter_mut() {
        if let Some(params) = tool
            .get_mut("function")
            .and_then(|f| f.get_mut("parameters"))
        {
            strip_schema_keywords(params, caps.strip_keywords);
        }
    }
}

/// Recursively visits objects and arrays inside a schema, deleting stripped keys.
/// Returns whether anything was removed.
///
/// Reconstruction is copy-on-write: the object is only rebuilt when a keyword is
/// actually removed (or a descendant changed), otherwise it is left untouched.
/// `serde_json::Map::remove` is `IndexMap::swap_remove` under `preserve_order`,
/// which would silently reorder every sibling key, so it is deliberately avoided.
fn strip_schema_keywords(node: &mut Value, keywords: &[&str]) -> bool {
    match node {
        Value::Object(map) => {
            let mut changed = false;
            for key in map.keys() {
                if keywords.contains(&key.as_str()) {
                    changed = true;
                }
            }
            if !changed {
                for value in map.values_mut() {
                    changed |= strip_schema_keywords(value, keywords);
                }
                if !changed {
                    return false;
                }
            }
            let old = std::mem::take(map);
            let mut rebuilt = serde_json::Map::with_capacity(old.len());
            for (key, mut value) in old {
                if keywords.contains(&key.as_str()) {
                    continue;
                }
                strip_schema_keywords(&mut value, keywords);
                rebuilt.insert(key, value);
            }
            *map = rebuilt;
            true
        }
        Value::Array(items) => {
            let mut changed = false;
            for item in items.iter_mut() {
                changed |= strip_schema_keywords(item, keywords);
            }
            changed
        }
        _ => false,
    }
}

/// Reasoning fields providers attach to assistant messages.
const REASONING_HISTORY_FIELDS: &[&str] = &["reasoning_content", "reasoning", "reasoning_details"];

/// Backends that reject reasoning fields on assistant history.
fn rejects_reasoning_history(backend: &BackendTarget) -> bool {
    let url = backend.url.to_ascii_lowercase();
    url.contains("groq") || url.contains("api.mistral.ai")
}

/// Backends whose message schema forbids extra fields. Mistral validates every
/// message strictly and answers 422 ("Extra inputs are not permitted") for
/// Anthropic-style `cache_control`, which OpenCode/Claude clients attach both to
/// messages and to content parts.
fn rejects_cache_control(backend: &BackendTarget) -> bool {
    backend.url.to_ascii_lowercase().contains("api.mistral.ai")
}

fn is_mistral(backend: &BackendTarget) -> bool {
    backend.url.to_ascii_lowercase().contains("api.mistral.ai")
}

/// Fields other clients and backends add that Mistral refuses. `store` (sent by
/// Pi) and `extra_content` (Gemini signatures left on history) give 422;
/// `reasoning_effort` gives 400 "not enabled for this model".
fn strip_mistral_rejected_fields(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.remove("store");
    obj.remove("reasoning_effort");
    let Some(msgs) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    for tool_calls in msgs.iter_mut().filter_map(|m| m.get_mut("tool_calls")?.as_array_mut()) {
        for call in tool_calls.iter_mut().filter_map(|c| c.as_object_mut()) {
            call.remove("extra_content");
        }
    }
}

/// Removes `<thought>` tags from one assistant message's text, as a plain
/// string or as the first text part.
fn unwrap_message_thoughts(msg: &mut Value) {
    let Some(content) = msg.get_mut("content") else {
        return;
    };
    let target = match content {
        Value::Array(parts) => parts
            .iter_mut()
            .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
            .and_then(|p| p.get_mut("text")),
        other => Some(other),
    };
    if let Some(target) = target {
        if let Some(clean) = target.as_str().and_then(thought_tags::unwrap_leading_thoughts) {
            *target = Value::String(clean);
        }
    }
}

/// Removes `cache_control` from a message and from each of its content parts.
fn strip_cache_control(msg: &mut Value) {
    if let Some(o) = msg.as_object_mut() {
        o.remove("cache_control");
        if let Some(parts) = o.get_mut("content").and_then(|c| c.as_array_mut()) {
            for part in parts.iter_mut().filter_map(|p| p.as_object_mut()) {
                part.remove("cache_control");
            }
        }
    }
}

/// Removes every Google thought signature from one message's tool calls, for
/// models that accept none (Gemma). Empty containers left behind are dropped.
fn strip_google_thought_signatures(msg: &mut Value) {
    let Some(tcs) = msg.get_mut("tool_calls").and_then(|t| t.as_array_mut()) else {
        return;
    };
    for tc in tcs.iter_mut().filter_map(|tc| tc.as_object_mut()) {
        let Some(extra) = tc.get_mut("extra_content").and_then(|e| e.as_object_mut()) else {
            continue;
        };
        if let Some(google) = extra.get_mut("google").and_then(|g| g.as_object_mut()) {
            google.remove("thought_signature");
            if google.is_empty() {
                extra.remove("google");
            }
        }
        if extra.is_empty() {
            tc.remove("extra_content");
        }
    }
}

/// Stamps `skip_thought_signature_validator` on every tool call of one message.
///
/// Existing real signatures are preserved, so a client that does round-trip
/// them keeps working unchanged.
fn annotate_google_thought_signatures(msg: &mut Value) {
    let Some(tcs) = msg.get_mut("tool_calls").and_then(|t| t.as_array_mut()) else {
        return;
    };
    for tc in tcs.iter_mut() {
        let Some(tc_obj) = tc.as_object_mut() else {
            continue;
        };
        let extra = tc_obj
            .entry("extra_content")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        let Some(extra_obj) = extra.as_object_mut() else {
            continue;
        };
        let google = extra_obj
            .entry("google")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        let Some(google_obj) = google.as_object_mut() else {
            continue;
        };
        google_obj
            .entry("thought_signature")
            .or_insert_with(|| Value::String("skip_thought_signature_validator".into()));
    }
}

/// Backend-aware payload sanitiser.
///
/// Prefer [`render_history_once`] in request paths: re-running this per backend
/// re-renders the history and destroys prefix stability across failover.
pub fn sanitize_payload(backend: &BackendTarget, body: Value) -> Value {
    apply_backend_layer(backend, sanitize_history(body))
}

/// Renders a request exactly once, then applies cheap backend overlays.
///
/// This is the prefix-safe entry point: every backend in a failover chain
/// receives a byte-identical history, so a mid-conversation switch does not
/// invalidate the provider's prompt cache.
///
/// Returns the per-backend payloads in the same order as `backends`.
pub fn render_history_once(backends: &[BackendTarget], body: Value) -> Vec<Value> {
    let history = sanitize_history(body);
    backends.iter().map(|b| apply_backend_layer(b, history.clone())).collect()
}

/// SOTA Model-Aware Context Fidelity Ceilings:
/// Returns (advisory_threshold_chars, hard_compact_chars) based on min(0.75 * N_model, 96k tokens).
pub fn get_model_context_thresholds(model: &str) -> (usize, usize) {
    let m = model.to_lowercase();
    if m.contains("deepseek") {
        // 64k native context: advisory at 36k tokens (144k chars), hard at 48k tokens (192k chars)
        (144_000, 192_000)
    } else if m.contains("claude") || m.contains("sonnet") {
        // 200k native context: advisory at 75k tokens (300k chars), hard at 120k tokens (480k chars)
        (300_000, 480_000)
    } else if m.contains("gemini") {
        // 1M+ native context: capped at SOTA fidelity ceiling 96k tokens (384k chars), hard at 160k (640k chars)
        (384_000, 640_000)
    } else {
        // Default (Llama 70B / 128k context): advisory at 50k tokens (200k chars)
        (200_000, 320_000)
    }
}

/// The best backend for `tier`: the head of its [`free_pool::tier_chain`].
/// Callers that dispatch build the whole chain instead, so failover sees
/// every model of the class; this is for a single pick (and its tests).
/// Never fails: with no usable credentials it returns the offline target.
pub fn resolve_tier_backend(
    tier: &str,
    creds: &HashMap<String, String>,
    context_chars: usize,
    _prompt_snippet: &str,
) -> BackendTarget {
    let needs = free_pool::Needs { tools: false, tokens: (context_chars / 4) as u64 };
    free_pool::tier_chain(tier, creds, needs).0.into_iter().next().unwrap_or_else(offline_backend)
}

fn offline_backend() -> BackendTarget {
    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", HeaderValue::from_static("application/json"));
    BackendTarget {
        name: "No Keys Available Fallback".into(),
        provider: "offline".into(),
        url: "http://127.0.0.1:4000/offline".into(),
        model: "offline".into(),
        headers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_context_thresholds() {
        let (ds_adv, ds_hard) = get_model_context_thresholds("deepseek-chat");
        assert_eq!(ds_adv, 144_000);
        assert_eq!(ds_hard, 192_000);

        let (claude_adv, claude_hard) = get_model_context_thresholds("claude-3-7-sonnet");
        assert_eq!(claude_adv, 300_000);
        assert_eq!(claude_hard, 480_000);

        let (gem_adv, gem_hard) = get_model_context_thresholds("gemini-3.8-flash");
        assert_eq!(gem_adv, 384_000);
        assert_eq!(gem_hard, 640_000);

        let (def_adv, def_hard) = get_model_context_thresholds("llama-3-70b");
        assert_eq!(def_adv, 200_000);
        assert_eq!(def_hard, 320_000);
    }

    #[test]
    fn test_old_advisory_footer_leaves_history() {
        let payload = json!({"messages": [
            {"role": "assistant", "content": "Working on it...\n\n---\n⚡ [Laya Advisory]: Session reached ~50k tokens"},
            {"role": "assistant", "content": "Footers look like --- and that is fine"}
        ]});
        let sanitized = sanitize_history(payload);
        assert_eq!(sanitized["messages"][0]["content"], "Working on it...");
        assert_eq!(sanitized["messages"][1]["content"], "Footers look like --- and that is fine");
    }

    /// Tool output stays verbatim however old it gets. Laya no longer shortens it.
    #[test]
    fn test_old_tool_output_is_never_shortened() {
        let long = "X".repeat(5000);
        let mut messages = vec![json!({"role": "tool", "content": long})];
        messages.extend((0..8).map(|_| json!({"role": "user", "content": "next"})));
        let sanitized = sanitize_history(json!({"messages": messages}));
        assert_eq!(sanitized["messages"][0]["content"].as_str().unwrap().len(), 5000);
    }

    /// 2026-11-05: Pi's array content counted as zero, so a long session looked
    /// small and could stay on a backend it no longer fit.
    #[test]
    fn test_context_chars_counts_array_content() {
        let messages = vec![
            json!({"role": "user", "content": "abcd"}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "ef"},
                {"type": "image_url", "image_url": {"url": "data:long-image-data"}}
            ]}),
            json!({"role": "assistant", "content": null}),
        ];
        assert_eq!(context_chars(&messages), 6);
    }

    #[test]
    fn test_strip_reasoning_details() {
        let dummy_backend = BackendTarget {
            name: "test".into(),
            provider: "groq".into(),
            url: "https://api.groq.com/openai/v1/chat/completions".into(),
            model: "llama-3.3-70b-versatile".into(),
            headers: HeaderMap::new(),
        };

        let payload = json!({
            "model": "test",
            "messages": [
                {"role": "system", "content": "You are a coding assistant."},
                {"role": "user", "content": "Write a function"},
                {
                    "role": "assistant",
                    "content": "Here is the code",
                    "reasoning_details": {
                        "thought": "Thinking step by step...",
                        "tokens": 42
                    }
                }
            ]
        });

        let sanitized = sanitize_payload(&dummy_backend, payload);
        let msgs = sanitized["messages"].as_array().unwrap();
        assert!(msgs[2].get("reasoning_details").is_none());
        assert_eq!(msgs[2]["content"], "Here is the code");
    }

    #[test]
    fn test_google_gemini_thought_signature_sanitization() {
        let google_backend = BackendTarget {
            name: "Google Gemini 3.5 Flash".into(),
            provider: "Google AI Studio".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash".into(),
            headers: HeaderMap::new(),
        };

        let payload = json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "You are a coding assistant."},
                {
                    "role": "assistant",
                    "content": "Let me write the file",
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "default_api:write",
                            "arguments": "{\"path\": \"test.py\", \"content\": \"print(1)\"}"
                        }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_123",
                    "name": "default_api:write",
                    "content": "File created successfully"
                },
                {"role": "user", "content": "Now run it"},
                {"role": "assistant", "content": "Running..."},
                {"role": "user", "content": "What is the status?"},
                {"role": "assistant", "content": "Status OK"},
                {"role": "user", "content": "All done"}
            ]
        });

        let sanitized = sanitize_payload(&google_backend, payload);
        let msgs = sanitized["messages"].as_array().unwrap();

        // Every outbound tool call carries Google's documented escape hatch, at the
        // path the OpenAI-compatible endpoint actually reads.
        assert_eq!(
            msgs[1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "skip_thought_signature_validator",
            "tool calls must be signature-annotated for Gemini"
        );
        // History is no longer flattened or role-rewritten: the assistant keeps its
        // tool_calls and the tool reply keeps role "tool", so the prefix is stable.
        assert!(
            msgs[1].get("tool_calls").is_some(),
            "tool_calls must be preserved"
        );
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("Let me write the file")
        );
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["tool_call_id"], "call_123");
        assert_eq!(msgs[2]["content"], "File created successfully");
    }

    #[test]
    fn test_google_thought_signature_applies_to_current_turn() {
        let google_backend = BackendTarget {
            name: "Google Gemini 3.5 Flash".into(),
            provider: "Google AI Studio".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash".into(),
            headers: HeaderMap::new(),
        };

        // Live turn: the assistant tool call is the final message, then its result.
        // This is the shape that produced `position 2` rejections.
        let payload = json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "You are a coding assistant."},
                {"role": "user", "content": "Run `ls`"},
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_a",
                            "type": "function",
                            "function": {"name": "shell", "arguments": "{\"command\": \"ls\"}"}
                        },
                        {
                            "id": "call_b",
                            "type": "function",
                            "function": {"name": "execute", "arguments": "{\"code\": \"1\"}"}
                        }
                    ]
                },
                {"role": "tool", "tool_call_id": "call_a", "content": "a.txt"},
                {"role": "tool", "tool_call_id": "call_b", "content": "1"}
            ]
        });

        let sanitized = sanitize_payload(&google_backend, payload);
        let calls = sanitized["messages"][2]["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 2);
        for call in calls {
            assert_eq!(
                call["extra_content"]["google"]["thought_signature"],
                "skip_thought_signature_validator",
                "current-turn tool call missing signature: {call}"
            );
        }
    }

    #[test]
    fn test_google_thought_signature_preserves_real_signature() {
        let google_backend = BackendTarget {
            name: "Google Gemini 3.5 Flash".into(),
            provider: "Google AI Studio".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash".into(),
            headers: HeaderMap::new(),
        };

        let payload = json!({
            "model": "auto",
            "messages": [{
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_real",
                    "type": "function",
                    "function": {"name": "shell", "arguments": "{}"},
                    "extra_content": {"google": {"thought_signature": "REAL_SIG"}}
                }]
            }]
        });

        let sanitized = sanitize_payload(&google_backend, payload);
        assert_eq!(
            sanitized["messages"][0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "REAL_SIG"
        );
    }

    fn backend(provider: &str, url: &str, model: &str) -> BackendTarget {
        BackendTarget { name: provider.into(), provider: provider.into(), url: url.into(), model: model.into(), headers: HeaderMap::new() }
    }

    /// 2026-11-03: a conversation moved from Gemini to Gemma carried signatures.
    #[test]
    fn test_gemma_gets_thought_signatures_stripped() {
        let gemma = backend("Google", "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions", "gemma-4-26b-a4b-it");
        let payload = json!({
            "model": "auto",
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "a", "type": "function", "function": {"name": "read", "arguments": "{}"},
                     "extra_content": {"google": {"thought_signature": "REAL_SIG"}}},
                    {"id": "b", "type": "function", "function": {"name": "read", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "a", "content": "x"},
                {"role": "tool", "tool_call_id": "b", "content": "y"}
            ]
        });
        let sanitized = sanitize_payload(&gemma, payload);
        let text = sanitized.to_string();
        assert!(!text.contains("thought_signature"), "gemma must see no signatures: {text}");
    }

    /// 2026-11-05: Pi's `store`, `reasoning_effort` and Gemini's `extra_content`
    /// made Mistral fail every turn, pushing the session onto another model.
    #[test]
    fn test_mistral_gets_rejected_fields_stripped() {
        let b = backend("Mistral AI", "https://api.mistral.ai/v1/chat/completions", "ministral-8b-latest");
        let body = json!({"store": false, "reasoning_effort": "low", "temperature": 0.2, "messages": [
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "bash", "arguments": "{}"},
                 "extra_content": {"google": {"thought_signature": "sig"}}}
            ]}
        ]});
        let out = apply_backend_layer(&b, body);
        assert!(out.get("store").is_none());
        assert!(out.get("reasoning_effort").is_none());
        assert_eq!(out["temperature"], 0.2);
        let call = &out["messages"][0]["tool_calls"][0];
        assert!(call.get("extra_content").is_none());
        assert_eq!(call["id"], "c1");

        // Other backends keep what they are sent.
        let other = backend("Google", "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions", "gemini-3.5-flash");
        let out = apply_backend_layer(&other, json!({"reasoning_effort": "low", "messages": []}));
        assert_eq!(out["reasoning_effort"], "low");
    }

    /// 2026-11-05: Gemini copied Gemma's tags from history and ended a Pi turn
    /// with nothing but a `<thought>` block.
    #[test]
    fn test_thought_tags_leave_assistant_history() {
        let body = json!({"messages": [
            {"role": "user", "content": "<thought>user text stays</thought>"},
            {"role": "assistant", "content": "<thought>check x</thought>"},
            {"role": "assistant", "content": [{"type": "text", "text": "<thought>a</thought>b"}]},
            {"role": "assistant", "content": "Models write <thought>x</thought> sometimes"}
        ]});
        let out = sanitize_history(body);
        let m = &out["messages"];
        assert_eq!(m[0]["content"], "<thought>user text stays</thought>");
        assert_eq!(m[1]["content"], "check x");
        assert_eq!(m[2]["content"][0]["text"], "a\n\nb");
        assert_eq!(m[3]["content"], "Models write <thought>x</thought> sometimes");
    }

    /// 2026-11-03: a conversation moved to Groq carried reasoning_content.
    #[test]
    fn test_mistral_gets_cache_control_and_reasoning_stripped() {
        let b = backend("Mistral AI", "https://api.mistral.ai/v1/chat/completions", "mistral-small-latest");
        let body = json!({"messages": [
            {"role": "system", "content": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}]},
            {"role": "user", "content": "hi", "cache_control": {"type": "ephemeral"}},
            {"role": "assistant", "content": "x", "reasoning_content": "r"},
            {"role": "user", "content": "again"}
        ]});
        let out = apply_backend_layer(&b, body);
        let m = &out["messages"];
        assert!(m[0]["content"][0].get("cache_control").is_none());
        assert_eq!(m[0]["content"][0]["text"], "sys");
        assert!(m[1].get("cache_control").is_none());
        assert!(m[2].get("reasoning_content").is_none());
        assert_eq!(out["model"], "mistral-small-latest");
    }

    #[test]
    fn test_groq_gets_reasoning_history_stripped() {
        let groq = backend("Groq Cloud", "https://api.groq.com/openai/v1/chat/completions", "openai/gpt-oss-120b");
        let payload = json!({
            "model": "auto",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "hello", "reasoning_content": "think", "reasoning": "think"},
                {"role": "user", "content": "again"}
            ]
        });
        let sanitized = sanitize_payload(&groq, payload.clone());
        let text = sanitized.to_string();
        assert!(!text.contains("reasoning"), "groq must see no reasoning fields: {text}");
        assert!(text.contains("hello"));

        // Other backends keep them (some need reasoning passed back).
        let or = backend("OpenRouter", "https://openrouter.ai/api/v1/chat/completions", "x/y:free");
        let kept = sanitize_payload(&or, payload);
        assert!(kept.to_string().contains("reasoning_content"));
    }

    #[test]
    fn test_non_google_backend_injects_no_thought_signature() {
        let deepseek_backend = BackendTarget {
            name: "DeepSeek V3".into(),
            provider: "DeepSeek".into(),
            url: "https://api.deepseek.com/chat/completions".into(),
            model: "deepseek-chat".into(),
            headers: HeaderMap::new(),
        };

        let payload = json!({
            "model": "auto",
            "messages": [{
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_x",
                    "type": "function",
                    "function": {"name": "shell", "arguments": "{}"}
                }]
            }]
        });

        let sanitized = sanitize_payload(&deepseek_backend, payload);
        let call = &sanitized["messages"][0]["tool_calls"][0];
        assert!(call.get("extra_content").is_none(), "non-Google backend must stay untouched");
    }

    /// Regression: the ping-chain bug.
    ///
    /// The Gemini sanitizer flattens historical tool calls into
    /// `[Executed tool X with arguments: {...}]` prose. Those strings used to
    /// flow back through `dialect::extract_all` and re-instantiate as live
    /// calls. Round-tripping sanitized history through the extractor must
    /// produce nothing.
    #[test]
    fn sanitized_history_roundtrip_yields_no_calls() {
        let google_backend = BackendTarget {
            name: "Google Gemini 3.5 Flash".into(),
            provider: "Google AI Studio".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into(),
            model: "gemini-3.5-flash".into(),
            headers: HeaderMap::new(),
        };

        let ping = "ping -c 5 192.168.2.1 && ping -c 5 192.168.1.254 && ping -c 5 1.1.1.1";
        let payload = json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "You are a coding assistant."},
                {
                    "role": "assistant",
                    "content": "Checking connectivity",
                    "tool_calls": [{
                        "id": "call_ping",
                        "type": "function",
                        "function": {
                            "name": "shell",
                            "arguments": json!({"command": ping}).to_string()
                        }
                    }]
                },
                {
                    "role": "tool",
                    "tool_call_id": "call_ping",
                    "name": "shell",
                    "content": "4 packets transmitted, 4 received"
                },
                {"role": "user", "content": "Now summarise"},
                {"role": "assistant", "content": "Summary follows"},
                {"role": "user", "content": "Anything else?"},
                {"role": "assistant", "content": "No"},
                {"role": "user", "content": "Done"}
            ]
        });

        let sanitized = sanitize_payload(&google_backend, payload);
        let msgs = sanitized["messages"].as_array().unwrap();

        // History is preserved structurally rather than flattened, so the assistant
        // tool call must survive with its tool_calls intact.
        assert!(
            msgs[1].get("tool_calls").is_some(),
            "history tool_calls must be preserved"
        );
        assert_eq!(msgs[2]["role"], "tool", "tool replies must stay role \"tool\"");
        // The signature annotation must reach this historical call too.
        assert_eq!(
            msgs[1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "skip_thought_signature_validator"
        );

        // No live call syntax may survive anywhere in the sanitized history.
        for (idx, m) in msgs.iter().enumerate() {
            let Some(c) = m.get("content").and_then(|c| c.as_str()) else { continue };
            for marker in ["<tool_call>", "[TOOL_CALLS]", "Executed tool ", "Tool Call:"] {
                assert!(
                    !c.contains(marker),
                    "message {idx} still carries live call syntax {marker:?}: {}",
                    &c[..c.len().min(120)]
                );
            }
        }

        // Every sanitized assistant message must be inert to the extractor.
        for (idx, m) in msgs.iter().enumerate() {
            if let Some(c) = m.get("content").and_then(|c| c.as_str()) {
                let calls = crate::routing::tool_repair::extract_history_safe(c);
                assert!(
                    calls.is_empty(),
                    "message {idx} re-materialised {:?} from sanitized history",
                    calls.iter().map(|c| (&c.name, &c.arguments)).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn transcript_args_are_never_partial_commands() {
        let ping = "{\"command\": \"ping -c 5 192.168.2.1 && ping -c 5 192.168.1.254 && ping -c 5 1.1.1.1\"}";
        for limit in [20usize, 40, 60, 80] {
            let out = safe_args_for_transcript(ping, limit);
            assert!(
                !out.trim_end().ends_with("&&"),
                "limit {limit} left a dangling shell operator: {out:?}"
            );
            assert!(
                !out.contains("&& ping -c 5 1.1.1.1\"}") || serde_json::from_str::<Value>(&out).is_ok(),
                "limit {limit} produced a usable-looking truncated command: {out:?}"
            );
            assert_ne!(out, safe_head(ping, limit), "limit {limit} must differ from raw head");
        }
        // A limit above the payload length passes through untouched.
        assert_eq!(safe_args_for_transcript(ping, 500), ping);
        // Short payloads pass through untouched.
        assert_eq!(safe_args_for_transcript("{}", 250), "{}");
    }

    #[test]
    fn extract_prompt_skips_injected_system_updates() {
        let messages = vec![
            json!({"role": "user", "content": "rename this variable"}),
            json!({"role": "user", "content": "<system-update>\nThe Code Mode tool catalog has changed. board schematic pcb\n</system-update>"}),
        ];
        assert_eq!(extract_prompt(&messages), "rename this variable");
    }

    /// 2026-11-05: Pi's array content read as an empty prompt, so every Pi turn
    /// went to the `free` tier and its MCP prompt channel was never written.
    #[test]
    fn extract_prompt_reads_text_parts() {
        let messages = vec![json!({"role": "user", "content": [
            {"type": "text", "text": "redesign the"},
            {"type": "image_url", "image_url": {"url": "data:..."}},
            {"type": "text", "text": "scheduler"}
        ]})];
        assert_eq!(extract_prompt(&messages), "redesign the\nscheduler");

        let image_only = vec![
            json!({"role": "user", "content": "earlier text"}),
            json!({"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}),
        ];
        assert_eq!(extract_prompt(&image_only), "earlier text");
    }

    #[test]
    fn extract_prompt_returns_empty_for_only_system_updates() {
        let messages = vec![json!({"role": "user", "content": "<system-update>tool catalog</system-update>"})];
        assert_eq!(extract_prompt(&messages), "");
    }
}

