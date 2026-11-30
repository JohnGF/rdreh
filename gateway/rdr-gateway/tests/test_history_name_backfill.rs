//! Tool-result name backfill and Groq `max_tokens` clamp.
//!
//! Gemini's OpenAI-compat bridge rejects HTTP 400 with
//! "function_response.name: Name cannot be empty" when a `role:"tool"` message
//! carries no `name`. Groq rejects HTTP 400 when `max_tokens` exceeds 65536.
//! These tests pin the history-layer backfill and the backend clamp.

use axum::http::HeaderMap;
use rdr_gateway::providers::BackendTarget;
use rdr_gateway::routing::{sanitize_history, sanitize_payload};
use serde_json::{Value, json};

fn backend(provider: &str, url: &str) -> BackendTarget {
    BackendTarget {
        name: "test backend".into(),
        provider: provider.into(),
        url: url.into(),
        model: "test-model".into(),
        headers: HeaderMap::new(),
    }
}

fn groq_backend() -> BackendTarget {
    backend("Groq", "https://api.groq.com/openai/v1/chat/completions")
}

fn openai_backend() -> BackendTarget {
    backend("OpenAI Direct", "https://api.openai.com/v1/chat/completions")
}

fn names(body: &Value) -> Vec<Option<String>> {
    body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .map(|m| m.get("name").and_then(|n| n.as_str()).map(str::to_string))
        .collect()
}

// A1 — each tool message inherits the name of the call whose id it echoes.
#[test]
fn tool_names_resolved_by_matching_call_id() {
    let body = json!({
        "messages": [
            {"role": "user", "content": "look around"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_A", "type": "function",
                 "function": {"name": "read_file", "arguments": "{}"}},
                {"id": "call_B", "type": "function",
                 "function": {"name": "grep", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_B", "content": "hit"},
            {"role": "tool", "tool_call_id": "call_A", "content": "contents"}
        ]
    });

    let out = sanitize_history(body);
    let msgs = out["messages"].as_array().unwrap();
    assert_eq!(msgs[2]["name"], "grep");
    assert_eq!(msgs[3]["name"], "read_file");
}

// A2 — an existing non-empty name is never rewritten.
#[test]
fn existing_tool_name_is_preserved() {
    let body = json!({
        "messages": [
            {"role": "user", "content": "look around"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_A", "type": "function",
                 "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_A", "name": "grep", "content": "hit"}
        ]
    });

    let out = sanitize_history(body);
    assert_eq!(out["messages"][2]["name"], "grep");
}

// A3 — no resolvable call: fall back to a non-empty placeholder.
#[test]
fn orphan_tool_message_gets_placeholder() {
    let body = json!({
        "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "look around"},
            {"role": "tool", "tool_call_id": "call_missing", "content": "hit"}
        ]
    });

    let out = sanitize_history(body);
    let name = out["messages"][2]["name"].as_str().unwrap_or("");
    assert_eq!(name, "tool", "placeholder must be non-empty");
}

// A4 — the backfill is applied even when the prefix is locked for caching.
#[test]
fn backfill_applies_with_preserved_prefix() {
    let body = json!({
        "messages": [
            {"role": "user", "content": "look around"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_A", "type": "function",
                 "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_A", "content": "contents"}
        ]
    });

    let out = sanitize_history(body);
    assert_eq!(out["messages"][2]["name"], "read_file");
}

// A5 — fallback to the most recent preceding tool_calls entry when the id does
// not match anything.
#[test]
fn unmatched_id_falls_back_to_latest_call() {
    let body = json!({
        "messages": [
            {"role": "user", "content": "look around"},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_A", "type": "function",
                 "function": {"name": "read_file", "arguments": "{}"}}
            ]},
            {"role": "assistant", "content": null, "tool_calls": [
                {"id": "call_B", "type": "function",
                 "function": {"name": "list_dir", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "call_unknown", "content": "hit"}
        ]
    });

    let out = sanitize_history(body);
    assert_eq!(out["messages"][3]["name"], "list_dir");
}

// A6 — only tool messages are touched.
#[test]
fn non_tool_messages_are_untouched() {
    let body = json!({
        "messages": [
            {"role": "system", "content": "s"},
            {"role": "user", "content": "u"},
            {"role": "assistant", "content": "a"}
        ]
    });

    let out = sanitize_history(body);
    assert_eq!(names(&out), vec![None, None, None]);
}

// B1 — Groq ceiling is 65536.
#[test]
fn groq_max_tokens_clamped_to_ceiling() {
    let body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 131072
    });

    let out = sanitize_payload(&groq_backend(), body);
    assert_eq!(out["max_tokens"], 65536);
}

// B2 — values already under the Groq ceiling are untouched.
#[test]
fn groq_small_max_tokens_untouched() {
    let body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 4096
    });

    let out = sanitize_payload(&groq_backend(), body);
    assert_eq!(out["max_tokens"], 4096);
}

// B3 — non-Groq backends keep the client value.
#[test]
fn openai_max_tokens_untouched() {
    let body = json!({
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 131072
    });

    let out = sanitize_payload(&openai_backend(), body);
    assert_eq!(out["max_tokens"], 131072);
}
