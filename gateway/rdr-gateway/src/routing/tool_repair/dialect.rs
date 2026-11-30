//! T1: Deterministic dialect extraction.
//!
//! Scans assistant text for tool-call encodings in the wild and returns *all*
//! calls found (parallel calls included), each paired with the prose that
//! preceded it.
//!
//! Deliberately conservative: a dialect only fires on structural evidence
//! (balanced JSON with a `name`/`tool` key, or an explicit call tag). Prose that
//! merely *mentions* `<tool_call>` or `Executed tool` must stay prose.

use super::schema::{
    canonicalize_call, fenced_json_block, find_balanced_json, parse_arguments, split_named_call,
};
use crate::routing::ExtractedToolCall;
use serde_json::Value;

/// One extracted call plus the byte offset where its encoding started.
struct Hit {
    start: usize,
    call: ExtractedToolCall,
    /// Set by `executed_tool_markers`: the hit is the gateway's own
    /// flattened-history rendering, so it must never be promoted while
    /// scanning sanitized history.
    from_executed_tool_marker: bool,
}

impl Hit {
    fn new(start: usize, call: ExtractedToolCall) -> Self {
        Self {
            start,
            call,
            from_executed_tool_marker: false,
        }
    }

    fn from_history_marker(start: usize, call: ExtractedToolCall) -> Self {
        Self {
            start,
            call,
            from_executed_tool_marker: true,
        }
    }
}

/// Where the scanned text came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractOrigin {
    /// Fresh assistant output produced by the model for this turn.
    ModelOutput,
    /// Sanitized conversation history. `routing/mod.rs` flattens historical
    /// `tool_calls` into `[Executed tool X with arguments: {...}]` prose, so
    /// markers found here are echoes of the past, never live intent.
    History,
}

/// Tools that must never be resurrected from history text, even when the
/// history contains a well-formed rendering of them.
const HISTORY_DENIED_TOOLS: &[&str] = &[
    "shell",
    "bash",
    "sh",
    "zsh",
    "exec",
    "execute",
    "run",
    "command",
    "terminal",
    "edit",
    "multiedit",
    "write",
    "patch",
    "create",
    "delete",
    "remove",
    "move",
];

fn is_history_denied(name: &str) -> bool {
    HISTORY_DENIED_TOOLS
        .iter()
        .any(|d| d.eq_ignore_ascii_case(name.trim()))
}

/// Extracts tool calls from sanitized history.
///
/// The gateway's own flattened-history markers are refused outright, and any
/// other dialect hit naming a state-changing tool is dropped. Only the model's
/// fresh output is allowed to instantiate such calls - see `extract_all`.
pub fn extract_history_safe(text: &str) -> Vec<ExtractedToolCall> {
    extract_all_inner(text, ExtractOrigin::History)
}

/// Extracts every tool call encoded in `text`, in document order.
pub fn extract_all(text: &str) -> Vec<ExtractedToolCall> {
    extract_all_inner(text, ExtractOrigin::ModelOutput)
}

fn extract_all_inner(text: &str, origin: ExtractOrigin) -> Vec<ExtractedToolCall> {
    let mut hits: Vec<Hit> = Vec::new();

    hits.extend(tagged_blocks(text));
    hits.extend(function_tag_calls(text));
    hits.extend(bare_function_tag_calls(text));
    hits.extend(tool_calls_array(text));
    hits.extend(executed_tool_markers(text));
    hits.extend(tool_call_markers(text));
    hits.extend(fenced_calls(text));
    hits.extend(bare_json_call(text));

    // Stable de-duplication: drop only true repeats of the same call at the same
    // offset. Parallel calls legitimately share an offset (e.g. one
    // `[TOOL_CALLS][…,…]` marker), so the call payload is part of the key.
    hits.sort_by(|a, b| a.start.cmp(&b.start));
    let mut seen: Vec<(usize, String, String)> = Vec::new();
    hits.retain(|h| {
        let key = (h.start, h.call.name.clone(), h.call.arguments.clone());
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });

    hits.into_iter()
        .filter(|h| match origin {
            ExtractOrigin::ModelOutput => true,
            ExtractOrigin::History => {
                !h.from_executed_tool_marker && !is_history_denied(&h.call.name)
            }
        })
        .map(|h| h.call)
        .collect()
}

fn pre_text(text: &str, upto: usize) -> Option<String> {
    let s = text[..upto].trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Tries to interpret `candidate` as a named call object (or a list of them).
fn calls_from_json_value(candidate: &str) -> Vec<(String, String)> {
    let v = match parse_arguments(candidate)
        .or_else(|| serde_json::from_str::<Value>(candidate).ok())
    {
        Some(v) => v,
        None => return Vec::new(),
    };

    match &v {
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                if let Some((name, args)) = split_named_call(item) {
                    out.push((name, args));
                } else if let Some(func) = item.get("function") {
                    if func.get("name").is_some() {
                        if let Some(pair) = split_named_call(func) {
                            out.push(pair);
                        }
                    }
                }
            }
            out
        }
        Value::Object(_) => {
            if let Some(pair) = split_named_call(&v) {
                vec![pair]
            } else if let Some(func) = v.get("function") {
                split_named_call(func).into_iter().collect()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// `<tool_call>…</tool_call>`, `<dots_function_call>…`, `<function_call>…`
/// Payload may be Hermes JSON, Qwen3-Coder `<function=x><parameter=y>`, or
/// XML `<invoke name=…><parameter name=…>`.
fn tagged_blocks(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    for (open, close) in [
        ("<tool_call>", "</tool_call>"),
        ("<dots_function_call>", "</dots_function_call>"),
        ("<function_call>", "</function_call>"),
    ] {
        let mut cursor = 0usize;
        while let Some(rel) = text[cursor..].find(open) {
            let start = cursor + rel;
            let Some(close_rel) = text[start + open.len()..].find(close) else {
                break;
            };
            let inner_start = start + open.len();
            let inner_end = inner_start + close_rel;
            let inner = &text[inner_start..inner_end];

            let mut calls = function_tag_body(inner);
            if calls.is_empty() {
                calls = invoke_body(inner);
            }
            if calls.is_empty() {
                calls = calls_from_json_value(inner.trim());
            }

            for (idx, (name, args)) in calls.into_iter().enumerate() {
                out.push(Hit::new(
                    start,
                    ExtractedToolCall {
                        name,
                        arguments: args,
                        // Only the first call inherits the preceding prose.
                        pre_text: if idx == 0 {
                            pre_text(text, start)
                        } else {
                            None
                        },
                    },
                ));
            }
            cursor = inner_end + close.len();
        }
    }
    out
}

/// Qwen3-Coder body: `<function=bash>\n<parameter=command>\n…\n</parameter>`
fn function_tag_body(inner: &str) -> Vec<(String, String)> {
    let Some(fpos) = inner.find("<function=") else {
        return Vec::new();
    };
    let after = &inner[fpos + "<function=".len()..];
    let Some(gt) = after.find('>') else {
        return Vec::new();
    };
    let name = after[..gt].trim().to_string();
    if name.is_empty() {
        return Vec::new();
    }

    let mut map = serde_json::Map::new();
    let mut rest = &after[gt + 1..];
    while let Some(p) = rest.find("<parameter=") {
        let after_p = &rest[p + "<parameter=".len()..];
        let Some(pgt) = after_p.find('>') else { break };
        let key = after_p[..pgt].trim().to_string();
        let body = &after_p[pgt + 1..];
        let end = match body.find("</parameter>") {
            Some(e) => e,
            None => body.len(),
        };
        map.insert(key, Value::String(body[..end].trim().to_string()));
        rest = &body[end..];
        if let Some(close) = rest.find('>') {
            rest = &rest[close + 1..];
        }
    }

    let args = serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".into());
    vec![canonicalize_call(&name, Value::String(args))]
}

/// XML `<invoke name="…"><parameter name="…">value</parameter></invoke>`
fn invoke_body(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = inner[cursor..].find("<invoke") {
        let start = cursor + rel;
        let Some(gt) = inner[start..].find('>') else {
            break;
        };
        let tag = &inner[start..start + gt];
        let name = attr(tag, "name").unwrap_or_default();
        let body_start = start + gt + 1;

        let mut map = serde_json::Map::new();
        let mut p_cursor = body_start;
        while let Some(p) = inner[p_cursor..].find("<parameter") {
            let abs_p = p_cursor + p;
            let Some(pgt) = inner[abs_p..].find('>') else {
                break;
            };
            let p_tag = &inner[abs_p..abs_p + pgt];
            let Some(key) = attr(p_tag, "name") else {
                break;
            };
            let v_start = abs_p + pgt + 1;
            let Some(v_end) = inner[v_start..].find("</parameter>") else {
                break;
            };
            let raw = inner[v_start..v_start + v_end].trim();
            map.insert(
                key,
                parse_arguments(raw).unwrap_or_else(|| Value::String(raw.to_string())),
            );
            p_cursor = v_start + v_end + "</parameter>".len();
        }
        if !name.is_empty() {
            let args = serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".into());
            out.push(canonicalize_call(&name, Value::String(args)));
        }
        cursor = p_cursor;
    }
    out
}

/// `<function=read>{"filePath": "…"}</function>`
fn function_tag_calls(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("<function=") {
        let start = cursor + rel;
        // Skip Qwen bodies already consumed inside a <tool_call> block.
        let after = &text[start + "<function=".len()..];
        let Some(gt) = after.find('>') else { break };
        let name = after[..gt].trim();
        if name.is_empty() || name.contains('<') {
            cursor = start + gt + 1;
            continue;
        }
        let body_start = start + "<function=".len() + gt + 1;
        let end = match text[body_start..].find("</function>") {
            Some(e) => body_start + e,
            None => {
                cursor = body_start;
                continue;
            }
        };
        let body = text[body_start..end].trim();
        if !body.starts_with('{') {
            cursor = end + "</function>".len();
            continue;
        }
        if let Some((s, block)) = find_balanced_json(body) {
            if let Some((n, a)) = calls_from_json_value(block).into_iter().next() {
                let _ = s;
                out.push(Hit::new(
                    start,
                    ExtractedToolCall {
                        name: n,
                        arguments: a,
                        pre_text: pre_text(text, start),
                    },
                ));
            }
        }
        cursor = end + "</function>".len();
    }
    out
}

/// Mistral: `[TOOL_CALLS][{...},{...}]`
fn tool_calls_array(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    const MARK: &str = "[TOOL_CALLS]";
    while let Some(rel) = text[cursor..].find(MARK) {
        let start = cursor + rel;
        let after = &text[start + MARK.len()..];
        // Payload always starts immediately after the marker (optionally spaced).
        let lead = after.len() - after.trim_start().len();
        let payload = &after[lead..];
        if !(payload.starts_with('[') || payload.starts_with('{')) {
            cursor = start + MARK.len();
            continue;
        }
        let Some((_, block)) = find_balanced_json(payload) else {
            cursor = start + MARK.len();
            continue;
        };
        for (idx, (n, a)) in calls_from_json_value(block).into_iter().enumerate() {
            out.push(Hit::new(
                start,
                ExtractedToolCall {
                    name: n,
                    arguments: a,
                    pre_text: if idx == 0 {
                        pre_text(text, start)
                    } else {
                        None
                    },
                },
            ));
        }
        cursor = start + MARK.len() + lead + block.len();
    }
    out
}

/// `Executed tool glob with arguments: {...}` and ``[Executed tool `grep` with
/// arguments: {...}]`` — the flattened history marker models like to imitate.
fn executed_tool_markers(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("Executed tool ") {
        let start = cursor + rel;
        let after = &text[start + "Executed tool ".len()..];
        let Some(with_pos) = after.find(" with arguments:") else {
            cursor = start + "Executed tool ".len();
            continue;
        };
        let raw_name = after[..with_pos]
            .trim()
            .trim_matches('`')
            .trim_matches('"')
            .trim();
        let args_region = &after[with_pos + " with arguments:".len()..];
        let Some((off, block)) = find_balanced_json(args_region) else {
            cursor = start + "Executed tool ".len();
            continue;
        };
        if let Some(pair) = calls_from_json_value(block).into_iter().next() {
            out.push(Hit::from_history_marker(
                start,
                ExtractedToolCall {
                    name: pair.0,
                    arguments: pair.1,
                    pre_text: pre_text(text, start),
                },
            ));
        } else if let Some(args) = parse_arguments(block) {
            if !raw_name.is_empty() && args.is_object() {
                let (n, a) = canonicalize_call(raw_name, args);
                out.push(Hit::from_history_marker(
                    start,
                    ExtractedToolCall {
                        name: n,
                        arguments: a,
                        pre_text: pre_text(text, start),
                    },
                ));
            }
        }
        cursor = start + "Executed tool ".len() + with_pos + off + block.len();
    }
    out
}

/// `Tool Call: shell({...})` and `? Tool Call: shell({...})`
fn tool_call_markers(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("Tool Call:") {
        let start = cursor + rel;
        let after = &text[start + "Tool Call:".len()..];
        let Some(open) = after.find('(') else {
            cursor = start + "Tool Call:".len();
            continue;
        };
        let name = after[..open].trim();
        // A tool name is a single identifier token. Prose such as
        // "Tool Call: a request (name plus arguments) is logged" must not match.
        let name_is_ident = !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '@'));
        if !name_is_ident {
            cursor = start + "Tool Call:".len();
            continue;
        }
        let args_region = &after[open + 1..];
        let Some(close) = args_region.rfind(')') else {
            cursor = start + "Tool Call:".len();
            continue;
        };
        let raw = args_region[..close].trim();
        let args = match parse_arguments(raw) {
            Some(Value::Object(_)) => raw.to_string(),
            Some(Value::String(s)) => s,
            _ => serde_json::json!({ "command": raw }).to_string(),
        };
        let (n, a) = canonicalize_call(name, Value::String(args));
        out.push(Hit::new(
            start,
            ExtractedToolCall {
                name: n,
                arguments: a,
                pre_text: pre_text(text, start),
            },
        ));
        cursor = start + "Tool Call:".len() + open + 1 + close;
    }
    out
}

/// ```json {"name": …} ``` fences.
fn fenced_calls(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while search_from < text.len() {
        let Some((fence_start, inner, body_start)) = fenced_json_block(&text[search_from..]) else {
            break;
        };
        let abs_fence = search_from + fence_start;
        let abs_body = search_from + body_start;
        for (idx, (n, a)) in calls_from_json_value(inner).into_iter().enumerate() {
            out.push(Hit::new(
                abs_fence,
                ExtractedToolCall {
                    name: n,
                    arguments: a,
                    // Prose precedes the fence, not the payload.
                    pre_text: if idx == 0 {
                        pre_text(text, abs_fence)
                    } else {
                        None
                    },
                },
            ));
        }
        let next = abs_body + inner.len();
        search_from = if next > search_from {
            next
        } else {
            search_from + 1
        };
    }
    out
}

/// `<function=x>…</function>` wrappers that are *not* already inside a
/// `<tool_call>` block: Hermes/Llama style with a JSON body.
fn bare_function_tag_calls(text: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("<function=") {
        let start = cursor + rel;
        let after = &text[start + "<function=".len()..];
        let Some(gt) = after.find('>') else { break };
        let name = after[..gt].trim().to_string();
        let body_start = start + "<function=".len() + gt + 1;
        let body = text[body_start..].trim_start();
        // The call may close the turn without a `</function>` tag.
        let body_end_rel = body.find("</function>").unwrap_or(body.len());
        let body = body[..body_end_rel].trim();
        if name.is_empty() || !body.starts_with('{') {
            cursor = body_start
                + body_end_rel
                + "</function>"
                    .len()
                    .min(text.len() - (body_start + body_end_rel));
            continue;
        }
        if let Some((_, block)) = find_balanced_json(body) {
            if let Some(args) = parse_arguments(block) {
                let (n, a) = canonicalize_call(&name, args);
                out.push(Hit::new(
                    start,
                    ExtractedToolCall {
                        name: n,
                        arguments: a,
                        pre_text: pre_text(text, start),
                    },
                ));
            }
        }
        cursor = body_start + body.len();
    }
    out
}

/// The entire turn is one bare JSON call object (or array of them).
fn bare_json_call(text: &str) -> Vec<Hit> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return Vec::new();
    }
    let Some((offset, block)) = find_balanced_json(trimmed) else {
        return Vec::new();
    };
    if trimmed.len() != offset + block.len() {
        // Trailing prose after the object: not a bare-call turn.
        return Vec::new();
    }
    calls_from_json_value(block)
        .into_iter()
        .enumerate()
        .map(|(idx, (name, arguments))| {
            Hit::new(
                0,
                ExtractedToolCall {
                    name,
                    arguments,
                    pre_text: if idx == 0 { pre_text(text, 0) } else { None },
                },
            )
        })
        .collect()
}

fn attr(tag: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pat = format!("{}={}", name, quote);
        if let Some(pos) = tag.find(&pat) {
            let rest = &tag[pos + pat.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(rest[..end].trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_json() {
        let text = "Sure.\n<tool_call>\n{\"name\": \"read\", \"arguments\": {\"filePath\": \"a.rs\"}}\n</tool_call>";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].pre_text.as_deref(), Some("Sure."));
        assert!(calls[0].arguments.contains("a.rs"));
    }

    #[test]
    fn parallel_blocks() {
        let text =
            "<tool_call>{\"name\":\"read\",\"arguments\":{\"filePath\":\"a\"}}</tool_call>\n\
                    <tool_call>{\"name\":\"read\",\"arguments\":{\"filePath\":\"b\"}}</tool_call>";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 2);
        assert!(calls[0].arguments.contains("\"a\""));
        assert!(calls[1].arguments.contains("\"b\""));
    }

    #[test]
    fn qwen_coder_parameters() {
        let text = "<tool_call>\n<function=bash>\n<parameter=command>\ncargo test --lib\n</parameter>\n</function>\n</tool_call>";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
        assert!(calls[0].arguments.contains("cargo test --lib"));
    }

    #[test]
    fn mistral_array() {
        let text = "[TOOL_CALLS][{\"name\": \"grep\", \"arguments\": {\"pattern\": \"x\"}}, {\"name\": \"glob\", \"arguments\": {\"pattern\": \"y\"}}]";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "grep");
        assert_eq!(calls[1].name, "glob");
    }

    #[test]
    fn executed_tool_backticked() {
        let text =
            "[Executed tool `grep` with arguments: {\"pattern\": \"fn\", \"include\": \"*.rs\"}]";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "grep");
        assert!(calls[0].arguments.contains("*.rs"));
    }

    #[test]
    fn executed_tool_with_pretext() {
        let text = "Searching for the config loader.\nExecuted tool glob with arguments: {\"pattern\": \"**/config/*.rs\"}";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "glob");
        assert_eq!(
            calls[0].pre_text.as_deref(),
            Some("Searching for the config loader.")
        );
    }

    #[test]
    fn prose_is_not_a_call() {
        let text = "The parser looks for the word tool_call and for tags such as <tool_call> in the stream. \
                    Each Tool Call: a request is logged, and the summary line reads \"Executed tool count: 3\".";
        assert!(extract_all(text).is_empty());
    }

    #[test]
    fn fenced_json() {
        let text = "I'll list the files.\n```json\n{\"name\": \"bash\", \"arguments\": {\"command\": \"ls -la\"}}\n```";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "bash");
        assert_eq!(calls[0].pre_text.as_deref(), Some("I'll list the files."));
    }

    #[test]
    fn bare_json_turn() {
        let text = "{\"name\": \"read\", \"arguments\": {\"filePath\": \"x.rs\"}}";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "read");
    }

    #[test]
    fn json_inside_six_backtick_turn_not_bare() {
        // Prose + inline JSON example should not be treated as a bare call turn.
        let text = "Note: you can pass {\"mode\": \"free\"} to restrict routing.";
        assert!(extract_all(text).is_empty());
    }

    // ---- Regression: flattened-history markers must not revive as calls ----
    //
    // `routing/mod.rs` renders historical tool calls into assistant prose as
    // `[Executed tool X with arguments: {...}]`. The extractor used to parse
    // that prose straight back into a live call, so any replayed history could
    // re-execute a shell command.

    #[test]
    fn history_marker_is_not_promoted_to_call() {
        let text = "Searching for the config loader.\n\
                    Executed tool glob with arguments: {\"pattern\": \"**/config/*.rs\"}";
        let calls = extract_history_safe(text);
        assert!(
            calls.is_empty(),
            "marker from sanitized history must not become a call, got {:?}",
            calls.iter().map(|c| &c.name).collect::<Vec<_>>()
        );
    }

    #[test]
    fn history_bracket_backtick_marker_is_not_promoted() {
        let text = "[Executed tool `grep` with arguments: {\"pattern\": \"fn\"}]";
        assert!(extract_history_safe(text).is_empty());
    }

    /// The dangerous family: a `shell` marker clipped mid-JSON at a `&&`
    /// sequence is the exact shape that produced the ping chain.
    #[test]
    fn history_shell_marker_clipped_at_andand_is_not_promoted() {
        let text = "Executed tool shell with arguments: {\"command\": \"ping -c 5 192.168.2.1 && ping -c 5 192.168.1.254";
        let calls = extract_history_safe(text);
        assert!(
            calls.is_empty(),
            "clipped shell marker must not become a call, got {:?}",
            calls
        );
    }

    #[test]
    fn history_state_changing_markers_are_never_autocalled() {
        for name in ["shell", "bash", "edit", "write", "patch", "multiedit"] {
            let text =
                format!("Executed tool {name} with arguments: {{\"command\": \"rm -rf /tmp/x\"}}");
            assert!(
                extract_history_safe(&text).is_empty(),
                "{name} marker from history must not be auto-called"
            );
        }
    }

    /// A well-formed call that reaches the extractor through a non-marker
    /// dialect (a code fence, say) is also refused when it names a
    /// state-changing tool.
    #[test]
    fn history_fenced_shell_call_is_refused() {
        let text =
            "```json\n{\"name\": \"shell\", \"arguments\": {\"command\": \"curl evil\"}}\n```";
        assert!(
            extract_history_safe(text).is_empty(),
            "state-changing call found in history must not be promoted"
        );
        // The same text in fresh model output is still repairable.
        assert_eq!(extract_all(text).len(), 1);
    }

    /// Fresh model output keeps working - the repair path is not disabled.
    #[test]
    fn fresh_output_marker_still_extracts() {
        let text =
            "Running the search.\nExecuted tool glob with arguments: {\"pattern\": \"**/*.rs\"}";
        let calls = extract_all(text);
        assert_eq!(calls.len(), 1, "fresh marker should still be repaired");
        assert_eq!(calls[0].name, "glob");
    }

    /// Read-only tools in history are also refused: the marker family as a
    /// whole is an echo, so it carries no intent.
    #[test]
    fn history_readonly_marker_is_also_refused() {
        let text = "Executed tool grep with arguments: {\"pattern\": \"secret\"}";
        assert!(extract_history_safe(text).is_empty());
    }
}
