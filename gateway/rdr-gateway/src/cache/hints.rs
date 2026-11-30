//! Phase 1 — `cache_control` handling.
//!
//! The Anthropic endpoint translates requests into OpenAI shape, which destroys
//! `cache_control` breakpoints. We therefore treat them as a *routing hint*:
//!
//! * detect and count breakpoints at the valid locations
//! * never leak the field into the translated OpenAI payload
//! * tolerate malformed values (clients send junk)
//!
//! Phase 1 is option B: when a breakpoint is present the request is marked
//! `prefix_locked`, which signals Phase 2's sanitiser not to rewrite the prefix.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Anthropic documents a maximum of four cache breakpoints per request.
pub const MAX_CACHE_BREAKPOINTS: usize = 4;

/// Routing-relevant summary of a request's `cache_control` usage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CacheHints {
    /// True if at least one valid breakpoint was found.
    pub has_breakpoints: bool,
    /// Number of valid breakpoints, capped at [`MAX_CACHE_BREAKPOINTS`].
    pub breakpoint_count: usize,
    /// Breakpoints beyond the documented maximum that were dropped.
    pub dropped_count: usize,
    /// True if any breakpoint carried a `ttl` (e.g. `5m`, `1h`).
    pub has_ttl: bool,
    /// Set when breakpoints exist, meaning the prefix must not be rewritten.
    pub prefix_locked: bool,
    /// Longest TTL any breakpoint asked for, in seconds. Anthropic's default
    /// (no `ttl`) is 5 minutes; `None` when there are no breakpoints at all.
    pub max_ttl_secs: Option<u64>,
}

/// Anthropic's default `ephemeral` cache lifetime.
pub const DEFAULT_CACHE_TTL_SECS: u64 = 300;

/// Parses a `cache_control.ttl` value (`"5m"`, `"1h"`, `"300s"`) into seconds.
pub fn parse_cache_ttl(ttl: &str) -> Option<u64> {
    let ttl = ttl.trim();
    let (num, unit) = ttl.split_at(ttl.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = num.parse().ok()?;
    match unit {
        "s" => Some(n),
        "m" => Some(n * 60),
        "h" => Some(n * 3600),
        _ => None,
    }
}

/// Returns `true` for a well-formed `cache_control` object.
///
/// Anything that is not an object with a string `type` is junk and is ignored
/// rather than rejected — a 400 here would break otherwise valid requests.
fn is_valid_cache_control(v: &Value) -> bool {
    v.as_object()
        .map(|o| o.get("type").and_then(|t| t.as_str()).is_some())
        .unwrap_or(false)
}

/// Scans an Anthropic-shaped request and reports its cache breakpoints.
///
/// Checks every documented breakpoint location: system blocks, tool
/// definitions, and individual content blocks (text / tool_result / image).
pub fn extract_cache_hints(req: &Value) -> CacheHints {
    let mut count = 0usize;
    let mut has_ttl = false;
    let mut max_ttl: Option<u64> = None;

    let mut observe = |block: &Value| {
        if let Some(cc) = block.get("cache_control") {
            if is_valid_cache_control(cc) {
                count += 1;
                let ttl = cc.get("ttl").filter(|t| !t.is_null());
                if ttl.is_some() {
                    has_ttl = true;
                }
                let secs = ttl
                    .and_then(|t| t.as_str())
                    .and_then(parse_cache_ttl)
                    .unwrap_or(DEFAULT_CACHE_TTL_SECS);
                max_ttl = Some(max_ttl.map_or(secs, |m| m.max(secs)));
            }
        }
    };

    // Top-level automatic caching places one breakpoint on the last cacheable block.
    observe(req);

    // system: string or array of blocks
    if let Some(system) = req.get("system").and_then(|s| s.as_array()) {
        for block in system {
            observe(block);
        }
    }

    // tools[]: each tool may carry a cache_control breakpoint
    if let Some(tools) = req.get("tools").and_then(|t| t.as_array()) {
        for tool in tools {
            observe(tool);
        }
    }

    // messages[].content: string or array of blocks
    if let Some(messages) = req.get("messages").and_then(|m| m.as_array()) {
        for msg in messages {
            if let Some(blocks) = msg.get("content").and_then(|c| c.as_array()) {
                for block in blocks {
                    observe(block);
                }
            }
        }
    }

    let dropped = count.saturating_sub(MAX_CACHE_BREAKPOINTS);
    let effective = count.min(MAX_CACHE_BREAKPOINTS);

    CacheHints {
        has_breakpoints: effective > 0,
        breakpoint_count: effective,
        dropped_count: dropped,
        has_ttl,
        prefix_locked: effective > 0,
        max_ttl_secs: if effective > 0 { max_ttl } else { None },
    }
}

/// Removes every `cache_control` key from an Anthropic-shaped request in place.
///
/// Used on the translation path so the field never reaches an OpenAI-dialect
/// backend, where it is meaningless and some providers reject unknown fields.
pub fn strip_cache_control(v: &mut Value) {
    match v {
        Value::Object(map) => {
            map.remove("cache_control");
            for (_, child) in map.iter_mut() {
                strip_cache_control(child);
            }
        }
        Value::Array(arr) => {
            for child in arr.iter_mut() {
                strip_cache_control(child);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // C1
    #[test]
    fn system_block_breakpoint_detected() {
        let req = json!({
            "model": "claude-3-5-sonnet",
            "system": [{ "type": "text", "text": "be terse", "cache_control": { "type": "ephemeral" } }],
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let h = extract_cache_hints(&req);
        assert!(h.has_breakpoints);
        assert_eq!(h.breakpoint_count, 1);
        assert!(h.prefix_locked);
    }

    // C2
    #[test]
    fn excess_breakpoints_dropped_not_rejected() {
        let mk = || json!({ "type": "text", "text": "x", "cache_control": { "type": "ephemeral" } });
        let req = json!({
            "messages": [{ "role": "user", "content": [mk(), mk(), mk(), mk(), mk(), mk()] }]
        });
        let h = extract_cache_hints(&req);
        assert_eq!(h.breakpoint_count, MAX_CACHE_BREAKPOINTS);
        assert_eq!(h.dropped_count, 2);
    }

    // C3
    #[test]
    fn malformed_cache_control_is_ignored() {
        let req = json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "a", "cache_control": "yes" },
                    { "type": "text", "text": "b", "cache_control": { "type": 123 } },
                    { "type": "text", "text": "c", "cache_control": null }
                ]
            }]
        });
        let h = extract_cache_hints(&req);
        assert!(!h.has_breakpoints, "junk must not count as a breakpoint");
        assert!(!h.prefix_locked);
    }

    // C4
    #[test]
    fn tool_and_tool_result_breakpoints_detected() {
        let req = json!({
            "tools": [{ "name": "bash", "input_schema": {}, "cache_control": { "type": "ephemeral" } }],
            "messages": [{
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "out",
                              "cache_control": { "type": "ephemeral" } }]
            }]
        });
        let h = extract_cache_hints(&req);
        assert_eq!(h.breakpoint_count, 2);
    }

    // C5 + C4 negative
    #[test]
    fn strip_removes_field_everywhere() {
        let mut req = json!({
            "system": [{ "type": "text", "text": "s", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "bash", "cache_control": { "type": "ephemeral" } }],
            "messages": [{
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "t", "content": "o",
                              "cache_control": { "type": "ephemeral" } }]
            }]
        });
        strip_cache_control(&mut req);
        let s = serde_json::to_string(&req).unwrap();
        assert!(!s.contains("cache_control"), "field must not leak: {}", s);
    }

    // C6
    #[test]
    fn ttl_is_recorded() {
        let req = json!({
            "system": [{ "type": "text", "text": "s", "cache_control": { "type": "ephemeral", "ttl": "1h" } }],
            "messages": []
        });
        assert!(extract_cache_hints(&req).has_ttl);
    }

    // C7
    #[test]
    fn no_breakpoints_means_prefix_not_locked() {
        let req = json!({ "messages": [{ "role": "user", "content": "plain" }] });
        let h = extract_cache_hints(&req);
        assert!(!h.prefix_locked);
        assert_eq!(h.breakpoint_count, 0);
    }
}
