pub mod hints;
pub mod usage;

pub mod sessions;
pub mod stats;

pub use hints::{
    extract_cache_hints, parse_cache_ttl, strip_cache_control, CacheHints, DEFAULT_CACHE_TTL_SECS,
    MAX_CACHE_BREAKPOINTS,
};
pub use usage::{merge_usage, parse_usage, CachedUsage};

use axum::{
    body::Body,
    http::HeaderValue,
    response::Response,
};
use ring::digest::{digest, SHA256};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct CachedResponse {
    pub body_bytes: Vec<u8>,
    pub model: String,
    pub provider: String,
    pub tier: String,
    pub created_at: Instant,
    /// Provider prompt-cache accounting captured at insert time, so a replayed
    /// response reports the same numbers instead of zeros.
    pub usage: Option<CachedUsage>,
}

#[derive(Clone)]
pub struct ResponseCache {
    max_entries: usize,
    ttl: Duration,
    entries: Arc<Mutex<HashMap<String, CachedResponse>>>,
    lru_keys: Arc<Mutex<VecDeque<String>>>,
}

impl ResponseCache {
    pub fn new(max_entries: usize, ttl_secs: u64) -> Self {
        Self {
            max_entries,
            ttl: Duration::from_secs(ttl_secs),
            entries: Arc::new(Mutex::new(HashMap::new())),
            lru_keys: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Computes a deterministic SHA-256 hash of the request payload.
    pub fn compute_key(model: &str, payload: &Value) -> Option<String> {
        let temp = payload.get("temperature").and_then(|t| t.as_f64()).unwrap_or(0.0);
        // Only cache deterministic queries (temperature <= 0.05)
        if temp > 0.05 {
            return None;
        }

        let messages = payload.get("messages")?;
        // Declared tools decide which backends may answer (and whether a tool
        // call is possible), so they are part of the key.
        let canonical = serde_json::json!({
            "model": model,
            "messages": messages,
            "tools": payload.get("tools"),
            "tool_choice": payload.get("tool_choice"),
        });

        let serialized = serde_json::to_vec(&canonical).ok()?;
        let hash = digest(&SHA256, &serialized);
        let hex = hash.as_ref().iter().map(|b| format!("{:02x}", b)).collect::<String>();
        Some(hex)
    }

    /// Retrieves an entry if present and not expired.
    pub fn get(&self, key: &str) -> Option<CachedResponse> {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get(key) {
            if entry.created_at.elapsed() < self.ttl {
                return Some(entry.clone());
            } else {
                entries.remove(key);
            }
        }
        None
    }

    /// Stores a response in the LRU cache.
    pub fn insert(&self, key: String, response: CachedResponse) {
        let mut entries = self.entries.lock().unwrap();
        let mut lru = self.lru_keys.lock().unwrap();

        if entries.len() >= self.max_entries {
            if let Some(evicted_key) = lru.pop_front() {
                entries.remove(&evicted_key);
            }
        }

        lru.push_back(key.clone());
        entries.insert(key, response);
    }

    /// Formats a cached unary completion as an SSE stream for streaming clients.
    pub fn to_sse_stream(cached: &CachedResponse, trace_id: &str) -> Option<Response> {
        let val: Value = serde_json::from_slice(&cached.body_bytes).ok()?;
        let content = val
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .unwrap_or_default();

        let chunk = serde_json::json!({
            "id": format!("chatcmpl-{}", trace_id),
            "object": "chat.completion.chunk",
            "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
            "model": cached.model,
            "choices": [{
                "index": 0,
                "delta": { "content": content },
                "finish_reason": "stop"
            }]
        });

        let sse = format!("data: {}\n\ndata: [DONE]\n\n", serde_json::to_string(&chunk).unwrap_or_default());
        let mut response = Response::new(Body::from(sse));
        response.headers_mut().insert("Content-Type", HeaderValue::from_static("text/event-stream"));
        response.headers_mut().insert("x-rdr-cache", HeaderValue::from_static("HIT"));
        if let Ok(val) = HeaderValue::from_str(&cached.model) {
            response.headers_mut().insert("x-rdr-dispatched-model", val);
        }
        if let Ok(val) = HeaderValue::from_str(&cached.provider) {
            response.headers_mut().insert("x-rdr-provider", val);
        }
        if let Ok(val) = HeaderValue::from_str(&cached.tier) {
            response.headers_mut().insert("x-rdr-tier", val);
        }
        if let Ok(val) = HeaderValue::from_str(trace_id) {
            response.headers_mut().insert("x-rdr-trace-id", val);
        }
        Some(response)
    }

    /// Formats a cached completion for unary JSON clients.
    pub fn to_unary_response(cached: &CachedResponse, trace_id: &str) -> Response {
        let mut response = Response::new(Body::from(cached.body_bytes.clone()));
        response.headers_mut().insert("Content-Type", HeaderValue::from_static("application/json"));
        response.headers_mut().insert("x-rdr-cache", HeaderValue::from_static("HIT"));
        if let Ok(val) = HeaderValue::from_str(&cached.model) {
            response.headers_mut().insert("x-rdr-dispatched-model", val);
        }
        if let Ok(val) = HeaderValue::from_str(&cached.provider) {
            response.headers_mut().insert("x-rdr-provider", val);
        }
        if let Ok(val) = HeaderValue::from_str(&cached.tier) {
            response.headers_mut().insert("x-rdr-tier", val);
        }
        if let Ok(val) = HeaderValue::from_str(trace_id) {
            response.headers_mut().insert("x-rdr-trace-id", val);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_compute_key_deterministic() {
        let payload = json!({
            "model": "deepseek-chat",
            "temperature": 0.0,
            "messages": [
                {"role": "user", "content": "cargo check"}
            ]
        });

        let key1 = ResponseCache::compute_key("deepseek-chat", &payload);
        let key2 = ResponseCache::compute_key("deepseek-chat", &payload);
        assert!(key1.is_some());
        assert_eq!(key1, key2);
    }

    #[test]
    fn test_compute_key_non_deterministic() {
        let payload = json!({
            "model": "deepseek-chat",
            "temperature": 0.7,
            "messages": [
                {"role": "user", "content": "write a story"}
            ]
        });

        let key = ResponseCache::compute_key("deepseek-chat", &payload);
        assert!(key.is_none());
    }

    #[test]
    fn test_compute_key_depends_on_declared_tools() {
        let chat = json!({ "messages": [{"role": "user", "content": "say ok"}] });
        let mut agent = chat.clone();
        agent["tools"] = json!([{ "type": "function", "function": { "name": "noop" } }]);
        assert_ne!(ResponseCache::compute_key("free", &chat), ResponseCache::compute_key("free", &agent));
    }

    #[test]
    fn test_cache_insert_and_get() {
        let cache = ResponseCache::new(5, 60);
        let item = CachedResponse {
            body_bytes: b"{\"test\":true}".to_vec(),
            model: "deepseek-chat".into(),
            provider: "DeepSeek Direct".into(),
            tier: "normal".into(),
            created_at: Instant::now(),
            usage: None,
        };

        cache.insert("key1".into(), item);
        let retrieved = cache.get("key1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().model, "deepseek-chat");
    }
}
