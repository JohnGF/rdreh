//! Offline tool-call compatibility fixture harness (Phase 1 baseline).
//!
//! Every fixture under `tests/fixtures/<dialect>/<scenario>.(txt|sse)` has a sibling
//! `<scenario>.expected.json` of the form:
//!
//! ```json
//! {
//!   "scenario": "S1",
//!   "note": "...",
//!   "pre_text": "optional text that must appear exactly once in output content",
//!   "content_must_not_contain": ["optional strings that must not leak into content"],
//!   "calls": [ {"name": "read", "arguments": {"filePath": "x"}} ]
//! }
//! ```
//!
//! `.txt` fixtures are the raw assistant text; they are chunked into OpenAI
//! chat-completion SSE deltas. `.sse` fixtures are replayed verbatim (one event per chunk).
//! Both are pushed through the real streaming path (`ManagedStream`), and the emitted
//! SSE is checked against the canonical contract:
//!   - each expected call is present, in order, with matching name and arguments
//!   - `function.arguments` is always a JSON string that parses to a JSON object
//!   - every call has a non-empty, unique `id`
//!   - `finish_reason == "tool_calls"` when calls are expected
//!   - negatives (`"calls": []`) emit no tool_calls and preserve the content verbatim
//!
//! Failures do not fail the test unless `LAYA_STRICT=1` is set. The results table is
//! printed and written to `tests/fixtures/BASELINE.md`.

use futures_util::StreamExt;
use rdr_gateway::{
    extract_pseudo_tool_call, is_potential_tool_call_start, normalize_tool_name, synthesize_tool_call_sse,
    ExtractedToolCall, ManagedStream,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures")
}

fn collect_fixtures(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path())).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            collect_fixtures(&p, out);
        } else if matches!(p.extension().and_then(|e| e.to_str()), Some("txt") | Some("sse")) {
            out.push(p);
        }
    }
}

/// Splits assistant text into small OpenAI SSE content deltas (char-boundary safe).
fn text_to_sse_chunks(text: &str, chunk_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut chunks = Vec::new();
    let mut first = true;
    for piece in chars.chunks(chunk_chars) {
        let s: String = piece.iter().collect();
        let mut delta = json!({ "content": s });
        if first {
            delta["role"] = json!("assistant");
            first = false;
        }
        let ev = json!({
            "id": "gen-fixture", "object": "chat.completion.chunk", "created": 1760000000u64,
            "model": "fixture-model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": null }]
        });
        chunks.push(format!("data: {}\n\n", ev));
    }
    let fin = json!({
        "id": "gen-fixture", "object": "chat.completion.chunk", "created": 1760000000u64,
        "model": "fixture-model",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    chunks.push(format!("data: {}\n\n", fin));
    chunks.push("data: [DONE]\n\n".to_string());
    chunks
}

/// Splits a raw SSE capture into one chunk per event.
fn sse_file_to_chunks(raw: &str) -> Vec<String> {
    let norm = raw.replace("\r\n", "\n");
    norm.split("\n\n")
        .filter(|e| !e.trim().is_empty())
        .map(|e| format!("{}\n\n", e))
        .collect()
}

#[derive(Default, Debug)]
struct ParsedCall {
    id: Option<String>,
    name: String,
    arguments: String,
    args_always_string: bool,
}

#[derive(Default, Debug)]
struct ParsedStream {
    content: String,
    reasoning: String,
    calls: BTreeMap<u64, ParsedCall>,
    finish_reason: Option<String>,
    malformed_events: usize,
}

fn parse_sse(text: &str) -> ParsedStream {
    let mut out = ParsedStream::default();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("data:") else { continue };
        let rest = rest.trim();
        if rest.is_empty() || rest == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(rest) else {
            out.malformed_events += 1;
            continue;
        };
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else { continue };
        if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
            out.finish_reason = Some(fr.to_string());
        }
        let Some(delta) = choice.get("delta") else { continue };
        if let Some(c) = delta.get("content").and_then(|c| c.as_str()) {
            out.content.push_str(c);
        }
        for key in ["reasoning", "reasoning_content", "thinking"] {
            if let Some(r) = delta.get(key).and_then(|r| r.as_str()) {
                out.reasoning.push_str(r);
            }
        }
        if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                let entry = out.calls.entry(idx).or_insert_with(|| ParsedCall { args_always_string: true, ..Default::default() });
                if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                    entry.id = Some(id.to_string());
                }
                if let Some(f) = tc.get("function") {
                    if let Some(n) = f.get("name").and_then(|n| n.as_str()) {
                        entry.name.push_str(n);
                    }
                    match f.get("arguments") {
                        Some(Value::String(s)) => entry.arguments.push_str(s),
                        Some(Value::Null) | None => {}
                        Some(other) => {
                            entry.args_always_string = false;
                            entry.arguments.push_str(&other.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

async fn run_through_managed_stream(chunks: Vec<String>, declared: Vec<String>) -> String {
    let items: Vec<Result<axum::body::Bytes, std::io::Error>> =
        chunks.into_iter().map(|c| Ok(axum::body::Bytes::from(c))).collect();
    let inner = futures_util::stream::iter(items);
    let mut managed = ManagedStream::new(inner, "fixture".to_string(), "fixture-provider".to_string(), None, 10, None)
        .with_declared_tools(declared);
    let mut out = Vec::new();
    while let Some(item) = managed.next().await {
        match item {
            Ok(b) => out.extend_from_slice(&b),
            Err(e) => {
                out.extend_from_slice(format!("\n[stream error: {}]\n", e).as_bytes());
                break;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Row {
    fixture: String,
    scenario: String,
    expected: String,
    got: String,
    detect: bool,
    extract: String,
    pass: bool,
    reason: String,
}

fn summarize_calls(calls: &[(String, String)]) -> String {
    if calls.is_empty() {
        return "text-only".into();
    }
    calls.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(",")
}

fn evaluate(expected: &Value, input_text: &str, input_reasoning: &str, out: &ParsedStream) -> (bool, Vec<String>) {
    let mut reasons = Vec::new();
    let exp_calls = expected.get("calls").and_then(|c| c.as_array()).cloned().unwrap_or_default();

    if out.malformed_events > 0 {
        reasons.push(format!("{} malformed SSE events", out.malformed_events));
    }

    if exp_calls.is_empty() {
        if !out.calls.is_empty() {
            let names: Vec<_> = out.calls.values().map(|c| c.name.clone()).collect();
            reasons.push(format!("false positive: emitted tool call(s) {:?}", names));
        }
        if out.finish_reason.as_deref() == Some("tool_calls") {
            reasons.push("finish_reason=tool_calls on a text-only turn".into());
        }
        if out.content != input_text {
            reasons.push(format!(
                "content not preserved (in {} chars, out {} chars)",
                input_text.chars().count(),
                out.content.chars().count()
            ));
        }
        if out.reasoning != input_reasoning {
            reasons.push("reasoning not preserved".into());
        }
        return (reasons.is_empty(), reasons);
    }

    if out.calls.len() != exp_calls.len() {
        reasons.push(format!("expected {} call(s), got {}", exp_calls.len(), out.calls.len()));
    }
    let mut seen_ids = std::collections::HashSet::new();
    for (i, (exp, got)) in exp_calls.iter().zip(out.calls.values()).enumerate() {
        let exp_name = exp.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if got.name != exp_name {
            if normalize_tool_name(exp_name) == got.name {
                reasons.push(format!("call[{}] name aliased '{}' -> '{}' (client declared '{}')", i, exp_name, got.name, exp_name));
            } else {
                reasons.push(format!("call[{}] name '{}' != expected '{}'", i, got.name, exp_name));
            }
        }
        match got.id.as_deref() {
            Some(id) if !id.is_empty() => {
                if !seen_ids.insert(id.to_string()) {
                    reasons.push(format!("call[{}] duplicate id '{}'", i, id));
                }
            }
            _ => reasons.push(format!("call[{}] missing id", i)),
        }
        if !got.args_always_string {
            reasons.push(format!("call[{}] arguments not a JSON string", i));
        }
        match serde_json::from_str::<Value>(&got.arguments) {
            Ok(v) if v.is_object() => {
                if Some(&v) != exp.get("arguments") {
                    reasons.push(format!("call[{}] arguments mismatch: got {}", i, truncate(&got.arguments, 80)));
                }
            }
            Ok(_) => reasons.push(format!("call[{}] arguments not a JSON object", i)),
            Err(_) => reasons.push(format!("call[{}] arguments not valid JSON: {}", i, truncate(&got.arguments, 60))),
        }
    }
    if out.finish_reason.as_deref() != Some("tool_calls") {
        reasons.push(format!("finish_reason={:?}, expected tool_calls", out.finish_reason));
    }
    if let Some(pre) = expected.get("pre_text").and_then(|p| p.as_str()) {
        let n = out.content.matches(pre).count();
        if n != 1 {
            reasons.push(format!("pre_text appears {} times in content (expected 1)", n));
        }
    }
    if let Some(list) = expected.get("content_must_not_contain").and_then(|l| l.as_array()) {
        for s in list.iter().filter_map(|s| s.as_str()) {
            if out.content.contains(s) {
                reasons.push(format!("leaked into content: '{}'", truncate(s, 40)));
            }
        }
    }
    (reasons.is_empty(), reasons)
}

fn truncate(s: &str, n: usize) -> String {
    let t: String = s.chars().take(n).collect();
    if s.chars().count() > n { format!("{}...", t) } else { t }
}
fn md_escape(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

#[tokio::test]
async fn tool_repair_fixture_baseline() {
    let root = fixtures_dir();
    let mut files = Vec::new();
    collect_fixtures(&root, &mut files);
    assert!(!files.is_empty(), "no fixtures found under {}", root.display());

    let mut rows = Vec::new();
    for path in &files {
        let rel = path.strip_prefix(&root).unwrap().display().to_string();
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        let exp_path = path.with_file_name(format!("{}.expected.json", stem));
        let expected: Value = match std::fs::read_to_string(&exp_path).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            Some(v) => v,
            None => {
                rows.push(Row {
                    fixture: rel,
                    scenario: "?".into(),
                    expected: "?".into(),
                    got: "-".into(),
                    detect: false,
                    extract: "-".into(),
                    pass: false,
                    reason: format!("missing/invalid {}", exp_path.file_name().unwrap().to_string_lossy()),
                });
                continue;
            }
        };
        // Optional: the client tool list for this fixture. Repair of argument
        // spellings only applies to tools the client actually declared.
        let declared: Vec<String> = expected
            .get("declared")
            .and_then(|d| d.as_array())
            .map(|a| a.iter().filter_map(|s| s.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let raw = std::fs::read_to_string(path).expect("read fixture");
        let is_sse = path.extension().and_then(|e| e.to_str()) == Some("sse");

        // Origin switch: fixtures under `history_marker/` describe sanitized
        // conversation history, which must never produce a live call.
        let origin = expected
            .get("origin")
            .and_then(|o| o.as_str())
            .unwrap_or("model_output");
        let from_history = origin == "history";

        let chunks = if is_sse { sse_file_to_chunks(&raw) } else { text_to_sse_chunks(&raw, 12) };
        // Ground truth of what the upstream said (content + reasoning), for preservation checks.
        let upstream = parse_sse(&chunks.concat());
        let full_text = format!("{}{}", upstream.reasoning, upstream.content);

        let detect = is_potential_tool_call_start(&full_text);
        let extract = match extract_pseudo_tool_call(&full_text) {
            Some(t) => t.name,
            None => "-".into(),
        };

        // History fixtures describe sanitized conversation history. The
        // invariant is that scanning history never yields a live call.
        if from_history {
            let history_calls = rdr_gateway::routing::tool_repair::extract_history_safe(&full_text);
            let mut reasons = Vec::new();
            if !history_calls.is_empty() {
                reasons.push(format!(
                    "history yielded calls: {}",
                    history_calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(",")
                ));
            }
            let exp_calls: Vec<(String, String)> = expected["calls"]
                .as_array()
                .map(|a| a.iter().map(|c| (c["name"].as_str().unwrap_or("").to_string(), c["arguments"].to_string())).collect())
                .unwrap_or_default();
            let got_calls: Vec<(String, String)> = history_calls
                .iter()
                .map(|c| (c.name.clone(), c.arguments.clone()))
                .collect();
            if summarize_calls(&exp_calls) != summarize_calls(&got_calls) {
                reasons.push(format!(
                    "expected {} calls, got {}",
                    exp_calls.len(),
                    got_calls.len()
                ));
            }
            rows.push(Row {
                fixture: rel,
                scenario: expected.get("scenario").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                expected: summarize_calls(&exp_calls),
                got: format!("{} (history)", summarize_calls(&got_calls)),
                detect,
                extract,
                pass: reasons.is_empty(),
                reason: reasons.join("; "),
            });
            continue;
        }

        let output = run_through_managed_stream(chunks, declared).await;
        let parsed = parse_sse(&output);
        let (pass, reasons) = evaluate(&expected, &upstream.content, &upstream.reasoning, &parsed);

        let exp_calls: Vec<(String, String)> = expected["calls"]
            .as_array()
            .map(|a| a.iter().map(|c| (c["name"].as_str().unwrap_or("").to_string(), c["arguments"].to_string())).collect())
            .unwrap_or_default();
        let got_calls: Vec<(String, String)> = parsed.calls.values().map(|c| (c.name.clone(), c.arguments.clone())).collect();

        rows.push(Row {
            fixture: rel,
            scenario: expected.get("scenario").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            expected: summarize_calls(&exp_calls),
            got: format!(
                "{} (finish={})",
                summarize_calls(&got_calls),
                parsed.finish_reason.clone().unwrap_or_else(|| "none".into())
            ),
            detect,
            extract,
            pass,
            reason: reasons.join("; "),
        });
    }

    let passed = rows.iter().filter(|r| r.pass).count();
    let total = rows.len();

    let mut table = String::new();
    table.push_str("| fixture | scen | expected | got | detect | extract() | result | reason |\n");
    table.push_str("|---|---|---|---|---|---|---|---|\n");
    for r in &rows {
        table.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            md_escape(&r.fixture),
            md_escape(&r.scenario),
            md_escape(&r.expected),
            md_escape(&r.got),
            if r.detect { "y" } else { "n" },
            md_escape(&r.extract),
            if r.pass { "PASS" } else { "FAIL" },
            md_escape(&r.reason)
        ));
    }

    println!("\nTool-call fixture baseline: {}/{} PASS\n", passed, total);
    println!("{}", table);

    let md = format!(
        "# Tool-call compatibility fixture baseline\n\n\
         Generated by `cargo test --test test_tool_repair -- --nocapture` (this file is rewritten on every run).\n\n\
         Pipeline under test: fixture -> SSE chunks -> `ManagedStream` (is_potential_tool_call_start / \
         extract_pseudo_tool_call / synthesize_tool_call_sse) -> parsed client-side SSE.\n\n\
         Columns: `detect` = is_potential_tool_call_start(full text); `extract()` = name returned by \
         extract_pseudo_tool_call(full text) on the whole turn (independent of streaming).\n\n\
         Result: **{}/{} PASS**. Set `LAYA_STRICT=1` to make failures fail the test.\n\n{}",
        passed, total, table
    );
    let _ = std::fs::write(root.join("BASELINE.md"), md);

    if std::env::var("LAYA_STRICT").map(|v| v == "1").unwrap_or(false) {
        let failing: Vec<_> = rows.iter().filter(|r| !r.pass).map(|r| r.fixture.clone()).collect();
        assert!(failing.is_empty(), "LAYA_STRICT=1: {} fixture(s) failed: {:?}", failing.len(), failing);
    }
}

/// Contract check for the canonical emitter itself (always strict).
#[test]
fn synthesize_tool_call_sse_contract() {
    let tool = ExtractedToolCall {
        name: "read".into(),
        arguments: r#"{"filePath":"a.rs"}"#.into(),
        pre_text: Some("Reading.".into()),
    };
    let sse = synthesize_tool_call_sse("t1", "p", &tool);
    let parsed = parse_sse(&sse);
    assert_eq!(parsed.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(parsed.calls.len(), 1);
    let c = parsed.calls.values().next().unwrap();
    assert!(c.args_always_string);
    assert!(c.id.as_deref().map(|s| !s.is_empty()).unwrap_or(false));
    assert_eq!(serde_json::from_str::<Value>(&c.arguments).unwrap(), json!({"filePath": "a.rs"}));
    assert!(sse.trim_end().ends_with("data: [DONE]"));
}
