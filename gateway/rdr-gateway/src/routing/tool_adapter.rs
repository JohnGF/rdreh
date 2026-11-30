use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedToolCall {
    pub name: String,
    pub arguments: String,
    pub pre_text: Option<String>,
}

/// Normalizes an upstream *dialect alias* to the canonical tool name.
///
/// Only unambiguous upstream spellings are mapped. Names that are themselves
/// plausible client tools (`read_file`, `edit_file`, …) are returned untouched
/// so the gateway never renames a tool the client actually declared.
pub fn normalize_tool_name(name: &str) -> String {
    let clean = name.trim().trim_matches('"').trim_matches('\'');
    match clean.to_lowercase().as_str() {
        "shell" | "sh" | "terminal" | "cmd" | "command" | "exec" | "execute" | "run_command" => {
            "bash".to_string()
        }
        "str_replace_editor" | "str_replace" => "edit".to_string(),
        "readfile" => "read".to_string(),
        _ => clean.to_string(),
    }
}

/// Checks whether `text` plausibly begins a tool-call encoding.
///
/// Conservative by design. A marker that appears outside a code fence only
/// counts when real structure follows it (a JSON opener, a tag body, …), so
/// prose that merely *mentions* `tool_call` or `Executed tool` stays prose.
pub fn is_potential_tool_call_start(text: &str) -> bool {
    let tail = text.trim();

    const MARKERS: [&str; 8] = [
        "<tool_call",
        "<dots_function_call",
        "<function_call",
        "<function=",
        "[TOOL_CALLS]",
        "[Executed tool",
        "Executed tool ",
        "Tool Call:",
    ];
    // Only the section after the last completed call block can start a call.
    // Prose that merely mentions the syntax always follows a closed block.
    let tail = {
        let mut end = 0usize;
        for close in ["</tool_call>", "</dots_function_call>", "</function_call>", "</function>"] {
            if let Some(p) = tail.rfind(close) {
                end = end.max(p + close.len());
            }
        }
        &tail[end..].trim_start().to_string()
    };
    let tail: &str = if tail.is_empty() { "" } else { tail };

    for marker in MARKERS {
        let mut from = 0;
        while let Some(rel) = tail[from..].find(marker) {
            let abs = from + rel;
            // `<function_call>` also matches the `<function=` prefix; skip such
            // hits so the dedicated `<function=name>{json}` rule can see them.
            if marker == "<function_call" && tail[abs..].starts_with("<function=") {
                from = abs + marker.len();
                continue;
            }
            let after_marker = &tail[abs + marker.len()..];
            let trimmed = after_marker.trim_start();
            // `<function=name>{json}` — an identifier then the JSON body.
            let function_body = marker == "<function=" && {
                match trimmed.find('>') {
                    Some(gt) => trimmed[gt + 1..].trim_start().starts_with('{'),
                    None => false,
                }
            };
            // Docs quoting the bare syntax: `<tool_call>` / `<tool_call></tool_call>`
            // with nothing in between.
            let closed_immediately = !function_body
                && (trimmed.starts_with("></") || trimmed == ">");
            // The payload may sit on the next line after a bare opener.
            let after_open_tag = trimmed.strip_prefix('>').map(|r| r.trim_start()).unwrap_or("");
            let follows_structure = trimmed.starts_with('{')
                || trimmed.starts_with('[')
                || trimmed.starts_with('<')
                || trimmed.starts_with('`')
                || trimmed.contains(" with arguments:")
                || after_open_tag.starts_with('{')
                || after_open_tag.starts_with('<');
            // A bare opener tag is structure too: the payload may start on the
            // next line (`<tool_call>\n{...}`), and chunking can split it.
            // The opener alone, with no payload yet (payload may arrive next chunk).
            // `trimmed == ">"` keeps streaming chunked calls working while prose
            // that continues after `>` stays prose.
            // A freshly-arrived opener: at most a short payload fragment after it.
            // Prose such as "tags such as <tool_call> appear in the stream" has
            // far more text following, so it stays prose.
            // A fresh opener may follow leading prose, so judge it by whether the
            // marker is the last opening tag in the buffer and little or nothing
            // trails before its payload. Prose such as "tags such as <tool_call>
            // appear in the stream" trails substantially.
            let bare_opener = matches!(marker, "<tool_call" | "<dots_function_call" | "<function_call")
                && (trimmed.is_empty() || (trimmed.starts_with('>') && trimmed.len() <= 16))
                && tail[abs + marker.len()..].matches('<').count() <= 1;
            // `Tool Call: shell(...)` — identifier immediately followed by `(`.
            let name_then_paren = marker == "Tool Call:" && {
                let name: String = trimmed
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
                    .collect();
                !name.is_empty() && trimmed[name.len()..].trim_start().starts_with('(')
            };
            if (follows_structure || bare_opener || function_body || name_then_paren) && !closed_immediately {
                return true;
            }
            from = abs + marker.len();
        }
    }
    tail.trim_start().starts_with('{') || tail.contains("```json") || tail.contains("```tool")
}

/// Extracts the tool names declared in an OpenAI-style request body, if any.
pub fn declared_tool_names(payload: &Value) -> Vec<String> {
    payload
        .get("tools")
        .and_then(|t| t.as_array())
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| {
                    t.get("function")
                        .and_then(|f| f.get("name"))
                        .or_else(|| t.get("name"))
                        .and_then(|n| n.as_str())
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Extracts a pseudo tool call (XML tags, text markers, or code blocks) from text.
pub fn extract_pseudo_tool_call(text: &str) -> Option<ExtractedToolCall> {
    // 1. Format: <dots_function_call>...</dots_function_call> or <tool_call>...</tool_call>
    for (open_tag, close_tag) in &[
        ("<dots_function_call>", "</dots_function_call>"),
        ("<tool_call>", "</tool_call>"),
        ("<function_call>", "</function_call>"),
    ] {
        if let Some(start_pos) = text.find(open_tag) {
            if let Some(end_rel) = text[start_pos..].find(close_tag) {
                let end_pos = start_pos + end_rel;
                let pre_text = text[..start_pos].trim();
                let pre_text = if pre_text.is_empty() { None } else { Some(pre_text.to_string()) };
                let inner = &text[start_pos + open_tag.len()..end_pos].trim();

                // 1a. XML structure with <invoke name="..."> and <parameter name="...">
                if let Some(invoke_start) = inner.find("<invoke") {
                    if let Some(invoke_end) = inner[invoke_start..].find('>') {
                        let tag_str = &inner[invoke_start..invoke_start + invoke_end];
                        let tool_name = extract_attr(tag_str, "name").unwrap_or_else(|| "bash".into());

                        let mut params = HashMap::new();
                        let mut scan_idx = invoke_start + invoke_end + 1;
                        while let Some(p_start) = inner[scan_idx..].find("<parameter") {
                            let abs_p_start = scan_idx + p_start;
                            if let Some(tag_close) = inner[abs_p_start..].find('>') {
                                let p_tag = &inner[abs_p_start..abs_p_start + tag_close];
                                if let Some(p_name) = extract_attr(p_tag, "name") {
                                    let val_start = abs_p_start + tag_close + 1;
                                    if let Some(val_end) = inner[val_start..].find("</parameter>") {
                                        let p_val = inner[val_start..val_start + val_end].trim();
                                        params.insert(p_name, p_val.to_string());
                                        scan_idx = val_start + val_end + "</parameter>".len();
                                        continue;
                                    }
                                }
                            }
                            break;
                        }

                        let args_val = if params.is_empty() {
                            json!({})
                        } else {
                            json!(params)
                        };

                        return Some(ExtractedToolCall {
                            name: normalize_tool_name(&tool_name),
                            arguments: serde_json::to_string(&args_val).unwrap_or_else(|_| "{}".into()),
                            pre_text,
                        });
                    }
                }

                // 1b. JSON structure inside <tool_call>...</tool_call>
                if let Ok(val) = serde_json::from_str::<Value>(inner) {
                    if let Some(name) = val.get("name").and_then(|n| n.as_str()) {
                        let args = val.get("arguments")
                            .map(|a| if a.is_string() { a.as_str().unwrap().to_string() } else { serde_json::to_string(a).unwrap_or_default() })
                            .unwrap_or_else(|| "{}".into());
                        return Some(ExtractedToolCall {
                            name: normalize_tool_name(name),
                            arguments: args,
                            pre_text,
                        });
                    }
                }
            }
        }
    }

    // 2. Format: Tool Call: name({...}) or ? Tool Call: name({...})
    for marker in &["Tool Call:", "? Tool Call:"] {
        if let Some(m_pos) = text.find(marker) {
            let pre_text = text[..m_pos].trim();
            let pre_text = if pre_text.is_empty() { None } else { Some(pre_text.to_string()) };
            let remainder = text[m_pos + marker.len()..].trim_start();
            if let Some(paren_start) = remainder.find('(') {
                let name = remainder[..paren_start].trim();
                let after_paren = &remainder[paren_start + 1..];
                if let Some(paren_end) = after_paren.rfind(')') {
                    let raw_args = after_paren[..paren_end].trim();
                    let clean_args = if serde_json::from_str::<Value>(raw_args).is_ok() {
                        raw_args.to_string()
                    } else {
                        // Wrap as command argument if raw bash line
                        json!({"command": raw_args}).to_string()
                    };
                    return Some(ExtractedToolCall {
                        name: normalize_tool_name(name),
                        arguments: clean_args,
                        pre_text,
                    });
                }
            }
        }
    }

    None
}

fn extract_attr(tag_str: &str, attr: &str) -> Option<String> {
    let pattern = format!("{}=\"", attr);
    if let Some(pos) = tag_str.find(&pattern) {
        let val_start = pos + pattern.len();
        if let Some(quote_end) = tag_str[val_start..].find('"') {
            return Some(tag_str[val_start..val_start + quote_end].to_string());
        }
    }
    let pattern_single = format!("{}='", attr);
    if let Some(pos) = tag_str.find(&pattern_single) {
        let val_start = pos + pattern_single.len();
        if let Some(quote_end) = tag_str[val_start..].find('\'') {
            return Some(tag_str[val_start..val_start + quote_end].to_string());
        }
    }
    None
}

/// Synthesizes standard OpenAI SSE chunks for an extracted tool call.
pub fn synthesize_tool_call_sse(trace_id: &str, provider: &str, tool: &ExtractedToolCall) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut chunks = Vec::new();

    // 1. If there was pre_text, emit it first as content
    if let Some(ref pre) = tool.pre_text {
        let pre_chunk = json!({
            "id": format!("chatcmpl-{}", trace_id),
            "object": "chat.completion.chunk",
            "created": now,
            "model": provider,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": format!("{}\n", pre)
                },
                "finish_reason": null
            }]
        });
        chunks.push(format!("data: {}\n\n", serde_json::to_string(&pre_chunk).unwrap_or_default()));
    }

    // 2. Synthesize tool_calls delta
    let call_id = format!("call_{}", trace_id);
    let tool_chunk = json!({
        "id": format!("chatcmpl-{}", trace_id),
        "object": "chat.completion.chunk",
        "created": now,
        "model": provider,
        "choices": [{
            "index": 0,
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": &tool.name,
                        "arguments": &tool.arguments
                    }
                }]
            },
            "finish_reason": null
        }]
    });
    chunks.push(format!("data: {}\n\n", serde_json::to_string(&tool_chunk).unwrap_or_default()));

    // 3. Finish reason: tool_calls
    let finish_chunk = json!({
        "id": format!("chatcmpl-{}", trace_id),
        "object": "chat.completion.chunk",
        "created": now,
        "model": provider,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": "tool_calls"
        }]
    });
    chunks.push(format!("data: {}\n\n", serde_json::to_string(&finish_chunk).unwrap_or_default()));
    chunks.push("data: [DONE]\n\n".to_string());

    chunks.join("")
}

/// Extracts ALL tool calls encoded in `text` (parallel calls included),
/// delegating to the modular repair pipeline in `routing::tool_repair`.
pub fn extract_all_pseudo_tool_calls(text: &str) -> Vec<ExtractedToolCall> {
    crate::routing::tool_repair::extract_all_tool_calls(text)
}

/// Extracts all tool calls, honouring the names the client declared so an
/// alias is never substituted for a tool the client actually registered.
pub fn extract_all_tool_calls_for_client(
    text: &str,
    declared: &[String],
    reasoning: &str,
) -> Vec<ExtractedToolCall> {
    crate::routing::tool_repair::Extractor::new(declared.to_vec(), reasoning.to_string()).extract(text)
}

/// Synthesizes SSE for MULTIPLE tool calls in a single turn. Each call gets a
/// distinct id and `index` so clients can pair tool results back correctly.
pub fn synthesize_tool_calls_sse(
    trace_id: &str,
    provider: &str,
    tools: &[ExtractedToolCall],
) -> String {
    if tools.len() <= 1 {
        return match tools.first() {
            Some(t) => synthesize_tool_call_sse(trace_id, provider, t),
            None => String::new(),
        };
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let tool_calls: Vec<Value> = tools
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            json!({
                "index": idx,
                "id": format!("call_{}_{}", trace_id, idx),
                "type": "function",
                "function": { "name": &t.name, "arguments": &t.arguments }
            })
        })
        .collect();

    let tool_chunk = json!({
        "id": format!("chatcmpl-{}", trace_id),
        "object": "chat.completion.chunk",
        "created": now,
        "model": provider,
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "tool_calls": tool_calls },
            "finish_reason": null
        }]
    });

    let finish_chunk = json!({
        "id": format!("chatcmpl-{}", trace_id),
        "object": "chat.completion.chunk",
        "created": now,
        "model": provider,
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    });

    [
        format!("data: {}\n\n", serde_json::to_string(&tool_chunk).unwrap_or_default()),
        format!("data: {}\n\n", serde_json::to_string(&finish_chunk).unwrap_or_default()),
        "data: [DONE]\n\n".to_string(),
    ]
    .join("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_dots_function_call() {
        let xml = r#"I will run grep on the esp_adc header:
<dots_function_call>
<invoke name="shell">
<parameter name="command">
grep -E "(ADC_ATTEN_DB_11)" /path/to/header.h
</parameter>
</invoke>
</dots_function_call>"#;

        let res = extract_pseudo_tool_call(xml).expect("Should extract dots function call");
        assert_eq!(res.name, "bash"); // 'shell' normalized to 'bash'
        assert_eq!(res.pre_text, Some("I will run grep on the esp_adc header:".into()));
        let args: Value = serde_json::from_str(&res.arguments).unwrap();
        assert_eq!(args["command"], "grep -E \"(ADC_ATTEN_DB_11)\" /path/to/header.h");
    }

    #[test]
    fn test_extract_tool_call_marker() {
        let text = r#"Tool Call: shell({"command":"cd /home/john/git/kinect2pipe && ./start.sh","timeout":15000})"#;
        let res = extract_pseudo_tool_call(text).expect("Should extract Tool Call marker");
        assert_eq!(res.name, "bash");
        assert_eq!(res.pre_text, None);
        let args: Value = serde_json::from_str(&res.arguments).unwrap();
        assert_eq!(args["command"], "cd /home/john/git/kinect2pipe && ./start.sh");
        assert_eq!(args["timeout"], 15000);
    }

    #[test]
    fn test_extract_tool_call_json() {
        let xml = r#"<tool_call>
{"name": "read_file", "arguments": {"path": "src/main.rs"}}
</tool_call>"#;
        let res = extract_pseudo_tool_call(xml).expect("Should extract tool_call JSON");
        // `read_file` is a plausible client tool name, so it must be preserved
        // verbatim rather than aliased to `read`.
        assert_eq!(res.name, "read_file");
        let args: Value = serde_json::from_str(&res.arguments).unwrap();
        assert_eq!(args["path"], "src/main.rs");
    }

    #[test]
    fn test_potential_tool_call_start() {
        assert!(is_potential_tool_call_start("<dots_function_call>\n<invoke..."));
        assert!(is_potential_tool_call_start("Checking files:\nTool Call: shell({\"command\": \"ls\"})"));
        assert!(!is_potential_tool_call_start("This is regular conversation text."));
        // Prose that merely mentions the syntax must not trigger buffering.
        assert!(!is_potential_tool_call_start("Each Tool Call: a request (name plus arguments) is logged."));
        assert!(!is_potential_tool_call_start("tags such as <tool_call> appear in the stream"));
    }
}
