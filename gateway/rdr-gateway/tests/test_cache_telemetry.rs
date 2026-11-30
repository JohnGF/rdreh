//! Phase 0 — prompt-cache telemetry.
//!
//! Covers the T-matrix: provider dialect normalisation, absent/zero/malformed
//! usage, SSE chunk splitting, and cached-response replay.

use rdr_gateway::cache::{merge_usage, parse_usage, CachedUsage};
use rdr_gateway::{openai_response_to_anthropic, OpenAiToAnthropicStreamState};
use serde_json::json;

// T1 — OpenAI shape keys off prompt_tokens, never total_tokens.
#[test]
fn t1_openai_cached_tokens_use_prompt_denominator() {
    let u = json!({
        "prompt_tokens": 2048,
        "completion_tokens": 50,
        "total_tokens": 2098,
        "prompt_tokens_details": { "cached_tokens": 1792 }
    });
    let r = parse_usage(Some(&u)).unwrap();
    assert_eq!(r.cached_tokens, 1792);
    assert!((r.hit_ratio().unwrap() - 0.875).abs() < 1e-9);
}

// T2 — Anthropic read and write are distinct; write never counts as a hit.
#[test]
fn t2_anthropic_read_and_write_are_not_summed() {
    let u = json!({
        "input_tokens": 20,
        "output_tokens": 5,
        "cache_read_input_tokens": 900,
        "cache_creation_input_tokens": 100
    });
    let r = parse_usage(Some(&u)).unwrap();
    assert_eq!(r.cached_tokens, 900, "cache writes must not inflate hits");
    assert_eq!(r.cache_write_tokens, 100);
    assert_eq!(r.prompt_tokens, 1020);
}

// T3 — DeepSeek direct hit/miss split.
#[test]
fn t3_deepseek_hit_miss_split() {
    let u = json!({
        "prompt_cache_hit_tokens": 640,
        "prompt_cache_miss_tokens": 60,
        "completion_tokens": 10
    });
    let r = parse_usage(Some(&u)).unwrap();
    assert_eq!(r.prompt_tokens, 700);
    assert_eq!(r.cached_tokens, 640);
}

// T4 — absent usage must be None, not a fake zero ratio.
#[test]
fn t4_absent_usage_is_none() {
    assert_eq!(parse_usage(None), None);
    assert_eq!(parse_usage(Some(&json!(null))), None);
    assert_eq!(parse_usage(Some(&json!("not-an-object"))), None);
    assert_eq!(parse_usage(Some(&json!([1, 2, 3]))), None);
}

// T5 — zero prompt tokens must not divide by zero.
#[test]
fn t5_zero_prompt_tokens_no_panic() {
    let u = json!({ "prompt_tokens": 0, "prompt_tokens_details": { "cached_tokens": 10 } });
    let r = parse_usage(Some(&u)).unwrap();
    assert_eq!(r.hit_ratio(), None);
    assert_eq!(r.cached_tokens, 10, "raw numbers preserved even when ratio is unusable");
}

// T6 — provider bug: cached > prompt must clamp, never exceed 1.0.
#[test]
fn t6_cached_exceeding_prompt_is_clamped() {
    let u = json!({ "prompt_tokens": 100, "prompt_tokens_details": { "cached_tokens": 500 } });
    let r = parse_usage(Some(&u)).unwrap();
    assert_eq!(r.hit_ratio(), Some(1.0));
}

// T7 — SSE where usage arrives on a trailing chunk after content, and where it
//      never arrives at all. Neither may panic or fabricate a ratio.
#[test]
fn t7_sse_trailing_and_missing_usage() {
    let mut st = OpenAiToAnthropicStreamState::new("trc_t7a", "deepseek-chat");
    st.handle_openai_chunk(&json!({
        "choices": [{ "delta": { "content": "hello" }, "finish_reason": null }]
    }));
    // Usage-bearing chunk after the content chunk.
    st.handle_openai_chunk(&json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 500,
            "completion_tokens": 3,
            "prompt_tokens_details": { "cached_tokens": 400 }
        }
    }));
    let u = st.usage.clone().expect("trailing usage must be captured");
    assert_eq!(u.cached_tokens, 400);
    assert_eq!(u.hit_ratio(), Some(0.8));

    // No usage at all anywhere in the stream.
    let mut st2 = OpenAiToAnthropicStreamState::new("trc_t7b", "deepseek-chat");
    st2.handle_openai_chunk(&json!({
        "choices": [{ "delta": { "content": "hi" }, "finish_reason": "stop" }]
    }));
    assert!(st2.usage.is_none(), "missing usage must stay None");
}

// T8 — usage split across two chunks must merge, not overwrite.
#[test]
fn t8_split_usage_chunks_merge() {
    let mut st = OpenAiToAnthropicStreamState::new("trc_t8", "deepseek-chat");
    st.handle_openai_chunk(&json!({ "usage": { "prompt_tokens": 300 } }));
    st.handle_openai_chunk(&json!({ "usage": { "completion_tokens": 42 } }));
    let u = st.usage.clone().unwrap();
    assert_eq!(u.prompt_tokens, 300, "second chunk must not zero the first");
    assert_eq!(u.completion_tokens, 42);
}

// T9 — a replayed/cached body must retain the usage captured at insert time.
#[test]
fn t9_cached_usage_survives_into_anthropic_response() {
    let openai_body = json!({
        "choices": [{ "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
        "usage": {
            "prompt_tokens": 1000,
            "completion_tokens": 20,
            "prompt_tokens_details": { "cached_tokens": 768 }
        }
    });
    let an = openai_response_to_anthropic(&openai_body, "claude-3-5-sonnet", "trc_t9");
    assert_eq!(an["usage"]["cache_read_input_tokens"], 768);
    // Anthropic semantics: `input_tokens` is the uncached remainder (1000 - 768).
    assert_eq!(an["usage"]["input_tokens"], 232);
    assert_eq!(an["usage"]["output_tokens"], 20);
}

#[test]
fn merge_from_none_is_identity() {
    let n = CachedUsage { prompt_tokens: 7, cached_tokens: 3, ..Default::default() };
    assert_eq!(merge_usage(None, n.clone()), n);
}

#[test]
fn merge_takes_max_of_each_counter() {
    let a = CachedUsage { prompt_tokens: 100, cached_tokens: 10, ..Default::default() };
    let b = CachedUsage { prompt_tokens: 50, cached_tokens: 40, completion_tokens: 5, ..Default::default() };
    let m = merge_usage(Some(a), b);
    assert_eq!(m.prompt_tokens, 100);
    assert_eq!(m.cached_tokens, 40);
    assert_eq!(m.completion_tokens, 5);
}
