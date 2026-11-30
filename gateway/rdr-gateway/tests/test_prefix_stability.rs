//! Phase 2 — prefix stability across backend failover.
//!
//! A provider prompt cache is keyed on an exact token prefix. If the gateway
//! renders history differently per backend, a mid-conversation failover costs a
//! full re-cache. These tests assert the prefix is byte-identical regardless of
//! which backend is asked, and that history is left alone as it grows.

use rdr_gateway::routing::{render_history_once, sanitize_history, sanitize_payload};
use rdr_gateway::BackendTarget;
use serde_json::{json, Value};

fn backend(url: &str, model: &str) -> BackendTarget {
    BackendTarget {
        name: model.to_string(),
        provider: "test".to_string(),
        url: url.to_string(),
        model: model.to_string(),
        headers: axum::http::HeaderMap::new(),
    }
}

fn deepseek() -> BackendTarget {
    backend("https://api.deepseek.com/v1/chat/completions", "deepseek-chat")
}

fn gemini() -> BackendTarget {
    backend(
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        "gemini-2.0-flash",
    )
}

/// Long conversation with tool results, sufficient to trigger micro-pruning of
/// everything before the last four messages.
fn long_transcript() -> Value {
    let big = "x".repeat(3000);
    let mut msgs = vec![
        json!({ "role": "system", "content": "You are a careful assistant." }),
        json!({ "role": "user", "content": "Investigate the failing build." }),
    ];
    for i in 0..6 {
        msgs.push(json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": format!("call_{}", i),
                "type": "function",
                "function": { "name": "bash", "arguments": "{\"command\":\"ls\"}" }
            }]
        }));
        msgs.push(json!({
            "role": "tool",
            "tool_call_id": format!("call_{}", i),
            "content": format!("output block {} {}", i, big)
        }));
    }
    msgs.push(json!({ "role": "user", "content": "Summarise what you found." }));
    json!({ "model": "auto", "messages": msgs, "max_tokens": 32000 })
}

fn prefix_of(v: &Value, take: usize) -> String {
    let msgs = v.get("messages").and_then(|m| m.as_array()).unwrap();
    serde_json::to_string(&msgs.iter().take(take).collect::<Vec<_>>()).unwrap()
}

// P1 — backend order must not change the rendered prefix.
#[test]
fn p1_backend_order_does_not_change_prefix() {
    let body = long_transcript();

    let a = render_history_once(&[deepseek(), gemini()], body.clone());
    let b = render_history_once(&[gemini(), deepseek()], body.clone());

    let ds_from_a = &a[0]; // deepseek first
    let ds_from_b = &b[1]; // deepseek second
    assert_eq!(
        prefix_of(ds_from_a, 3),
        prefix_of(ds_from_b, 3),
        "deepseek prefix must be identical regardless of chain position"
    );

    let gm_from_a = &a[1];
    let gm_from_b = &b[0];
    assert_eq!(
        prefix_of(gm_from_a, 3),
        prefix_of(gm_from_b, 3),
        "gemini prefix must be identical regardless of chain position"
    );
}

// P2 — the system + first user turn survive verbatim for every backend.
#[test]
fn p2_protected_prefix_is_verbatim() {
    let body = long_transcript();
    let rendered = render_history_once(&[deepseek(), gemini()], body.clone());
    let original_prefix = prefix_of(&body, 2);
    for r in &rendered {
        assert_eq!(
            prefix_of(r, 2),
            original_prefix,
            "system + first user must be byte-identical"
        );
    }
}

// P2b — the old per-backend path is exactly what caused drift; rendering once
// must not match the drift-prone per-backend result for a non-Google backend.
#[test]
fn p2b_single_render_matches_first_backend_render() {
    let body = long_transcript();
    let rendered = render_history_once(&[gemini(), deepseek()], body.clone());
    let legacy = sanitize_payload(&gemini(), body.clone());
    // Gemini overlay applied identically either way.
    assert_eq!(
        serde_json::to_string(&rendered[0]).unwrap(),
        serde_json::to_string(&legacy).unwrap()
    );
}

// P3 — rendering changes nothing but the tool-name backfill.
//
// A role="tool" message with no resolvable name is a hard 400 on Gemini
// (`function_response.name: Name cannot be empty`), so the backfill may add `name`
// but must not alter, reorder or drop anything already present.
#[test]
fn p3_history_is_untouched_apart_from_the_backfill() {
    let body = long_transcript();
    let kept = sanitize_history(body.clone());

    let mut expected = body["messages"].clone();
    for msg in expected.as_array_mut().unwrap() {
        if msg.get("role").and_then(|r| r.as_str()) == Some("tool")
            && msg.get("name").is_none()
        {
            msg["name"] = json!("bash");
        }
    }
    assert_eq!(
        serde_json::to_string(&kept["messages"]).unwrap(),
        serde_json::to_string(&expected).unwrap(),
        "history must be untouched apart from the tool-name backfill"
    );
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"))
            .all(|m| m.get("name").is_none()),
        "the caller's body must not be mutated in place"
    );
}

// P4 — tiny conversations are a no-op for both paths.
#[test]
fn p4_short_conversation_untouched() {
    let body = json!({
        "model": "auto",
        "messages": [
            { "role": "system", "content": "sys" },
            { "role": "user", "content": "hi" }
        ]
    });
    let out = sanitize_history(body.clone());
    assert_eq!(
        serde_json::to_string(&out["messages"]).unwrap(),
        serde_json::to_string(&body["messages"]).unwrap()
    );
}

// P7 — repeated renders are deterministic (no wall-clock / trace-id keying).
#[test]
fn p7_render_is_deterministic() {
    let body = long_transcript();
    let first = render_history_once(&[deepseek(), gemini()], body.clone());
    let second = render_history_once(&[deepseek(), gemini()], body.clone());
    for (a, b) in first.iter().zip(second.iter()) {
        assert_eq!(serde_json::to_string(a).unwrap(), serde_json::to_string(b).unwrap());
    }
}

// P8 — Gemini's thought-signature annotation is additive: it adds a sibling
// field to every tool call without rewriting message content, so the whole
// transcript (history and current turn) keeps a stable prefix.
#[test]
fn p8_gemini_signatures_leave_prefix_alone() {
    let body = long_transcript();
    let rendered = render_history_once(&[gemini()], body.clone());
    let g = &rendered[0];
    // Protected prefix identical to source.
    assert_eq!(prefix_of(g, 2), prefix_of(&body, 2));

    // History is preserved structurally rather than flattened.
    let msgs = g["messages"].as_array().unwrap();
    let historical_calls: Vec<&serde_json::Value> = msgs
        .iter()
        .filter(|m| m.get("tool_calls").is_some())
        .collect();
    assert!(
        !historical_calls.is_empty(),
        "tool calls must survive rendering"
    );
    for m in &historical_calls {
        assert!(
            !m["content"]
                .as_str()
                .unwrap_or("")
                .contains("Earlier step:"),
            "history must not be flattened"
        );
    }

    // Every tool call, history included, carries the escape-hatch signature.
    for tc in historical_calls
        .iter()
        .filter_map(|m| m.get("tool_calls").and_then(|t| t.as_array()))
        .flatten()
    {
        assert_eq!(
            tc["extra_content"]["google"]["thought_signature"], "skip_thought_signature_validator",
            "tool call missing signature: {tc}"
        );
    }
}

// P9 — overrides that touch message content only apply to their own backend.
#[test]
fn p9_backend_overlay_scoping() {
    let body = json!({
        "model": "auto",
        "messages": [{ "role": "user", "content": "hi" }],
        "max_tokens": 32000,
        "temperature": 0.9,
        "parallel_tool_calls": true
    });
    let or_backend = backend("https://openrouter.ai/api/v1/chat/completions", "some-model");
    let reasoner = backend("https://api.deepseek.com/v1/chat/completions", "deepseek-reasoner");
    let rendered = render_history_once(&[or_backend, reasoner], body);

    // OpenRouter clamp
    assert_eq!(rendered[0]["max_tokens"], 8192);
    assert_eq!(rendered[0]["temperature"], 0.9);

    // Reasoner drops sampling params
    assert!(rendered[1].get("temperature").is_none());
    // Non-Google backend keeps Gemini-only fields untouched
    assert_eq!(rendered[1]["parallel_tool_calls"], true);
}

// P6 — the request path keeps turn N's history byte-identical at turn N+3.
//
// The old sliding pruner rewrote a tool output once it left the last-4 window,
// so a message cached verbatim on one turn arrived shortened on a later one and
// the provider re-cached from there on every turn.
#[test]
fn p6_history_is_stable_as_the_conversation_grows() {
    let turn_n = long_transcript();
    let mut later = turn_n.clone();
    let n = turn_n["messages"].as_array().unwrap().len();
    {
        let msgs = later["messages"].as_array_mut().unwrap();
        msgs.push(json!({ "role": "assistant", "content": "Found two failures." }));
        msgs.push(json!({ "role": "user", "content": "Fix the first." }));
        msgs.push(json!({ "role": "assistant", "content": "Done." }));
    }

    let at_n = render_history_once(&[deepseek()], turn_n);
    let at_n3 = render_history_once(&[deepseek()], later);
    assert_eq!(
        prefix_of(&at_n[0], n),
        prefix_of(&at_n3[0], n),
        "messages already sent must not be rewritten on later turns"
    );
}
