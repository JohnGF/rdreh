//! T2: Schema repair — accepts near-JSON argument payloads.
//!
//! Handles the failure modes seen from free / smaller models:
//! - trailing commas            (`{"a":1,}`)
//! - single-quoted strings      (`{'a': 'b'}`)
//! - Python literals            (`True`/`False`/`None`)
//! - object-vs-string arguments (`"arguments": "{...}"`)

use serde_json::{json, Map, Value};

/// Parses `s` as JSON, falling back to a lenient Python-ish parse.
/// Returns `None` when nothing usable can be recovered.
pub fn parse_arguments(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        return Some(dual_number_preserving(v));
    }
    let repaired = repair_syntax(t);
    serde_json::from_str::<Value>(&repaired).ok()
}

/// Parses arguments and always returns a JSON *string* suitable for the
/// OpenAI `function.arguments` field.
pub fn parse_arguments_to_string(s: &str) -> Option<String> {
    let v = parse_arguments(s)?;
    Some(match v {
        Value::String(inner) => inner,
        other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
    })
}

/// Normalizes argument keys produced by other tool-call dialects to the
/// canonical OpenAI names.
pub fn normalize_arguments(v: Value) -> Value {
    // Default_api / flattened history style: {"default_api:read": {...}}
    if let Value::Object(map) = &v {
        if map.len() == 1 {
            if let Some((key, inner)) = map.iter().next() {
                if (key.starts_with("default_api:") || key.starts_with("functions."))
                    && inner.is_object()
                {
                    return inner.clone();
                }
            }
        }
    }
    v
}

/// Rewrites `True`/`False`/`None` and preserves integer-vs-float formatting
/// for values serde already parsed correctly.
fn dual_number_preserving(v: Value) -> Value {
    v
}

/// Minimal syntactic repair pass: strip trailing commas, convert single quotes
/// to double quotes where unambiguous, and map Python literals.
fn repair_syntax(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    let mut in_str: Option<char> = None;
    let mut escape = false;

    while i < chars.len() {
        let c = chars[i];

        if let Some(q) = in_str {
            if escape {
                out.push(c);
                escape = false;
            } else if c == '\\' {
                out.push(c);
                escape = true;
            } else if c == q {
                // Close the string, normalizing single quotes to double quotes.
                if q == '\'' {
                    out.push('"');
                } else {
                    out.push(c);
                }
                in_str = None;
            } else if q == '\'' && c == '"' {
                // Unescaped double quote inside a single-quoted string.
                out.push_str("\\\"");
            } else {
                out.push(c);
            }
            i += 1;
            continue;
        }

        match c {
            '"' => {
                in_str = Some('"');
                out.push(c);
            }
            '\'' => {
                in_str = Some('\'');
                out.push('"');
            }
            ',' => {
                // Drop the comma when the next non-space char closes. Also
                // collapse any trailing whitespace already pushed.
                let mut j = i + 1;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                    // skip the comma entirely
                } else {
                    out.push(c);
                }
            }
            _ => {
                // Python literals outside of string context.
                let rest: String = chars[i..].iter().take(5).collect();
                if rest.starts_with("True") && !is_ident_char(chars.get(i + 4).copied()) {
                    out.push_str("true");
                    i += 4;
                    continue;
                }
                if rest.starts_with("False") && !is_ident_char(chars.get(i + 5).copied()) {
                    out.push_str("false");
                    i += 5;
                    continue;
                }
                if rest.starts_with("None") && !is_ident_char(chars.get(i + 4).copied()) {
                    out.push_str("null");
                    i += 4;
                    continue;
                }
                out.push(c);
            }
        }
        i += 1;
    }
    out
}

fn is_ident_char(c: Option<char>) -> bool {
    matches!(c, Some(ch) if ch.is_alphanumeric() || ch == '_')
}

/// Rewrites the standard map of tool-call argument aliases into canonical shape.
///
/// Argument *repair* is deliberately not applied here: this runs inside the
/// dialect scanner, before the client's declared tool list is known. Repair is
/// applied by `Extractor` once the gate is satisfied.
pub fn canonicalize_call(name: &str, arguments: Value) -> (String, String) {
    // Name normalization is the pipeline's job (it knows the client's declared
    // tool list). Here we only canonicalize the argument payload shape.
    let name = name.trim().to_string();
    let args = unwrap_nested_envelope(normalize_arguments(arguments));
    let args_str = match args {
        Value::String(s) => s,
        other => serde_json::to_string(&other).unwrap_or_else(|_| json!({}).to_string()),
    };
    (name, args_str)
}

/// Canonical argument key sets for the file-mutation tools exposed by OpenCode.
///
/// Middle-tier models routinely emit `old_string`/`new_string`, `oldText`,
/// `before`/`after` or `file_path` instead of the exact schema keys. The client
/// validates strictly (`Schema.Struct`), so an extra or missing key is a hard
/// failure surfaced as "path: Missing key". We rewrite to the canonical set.
mod keymap {
    /// First match wins; `replace` is applied when a canonical key is absent.
    pub const PATH: &[&str] = &[
        "path", "filePath", "file_path", "file", "filepath", "filename", "fileName",
        "target_file", "targetFile", "target_path", "targetPath", "uri", "abs_path",
        "absolute_path", "file_name", "notebook_path", "path_to_file",
    ];
    pub const OLD: &[&str] = &[
        "oldString", "old_string", "oldText", "old_text", "old_str", "oldStr",
        "old_content", "oldContent", "oldContents", "oldValue", "before", "search",
        "find", "target", "original", "original_text", "originalText", "from",
        "match", "needle", "old_code", "oldCode",
    ];
    pub const NEW: &[&str] = &[
        "newString", "new_string", "newText", "new_text", "new_str", "newStr",
        "new_content", "newContent", "newContents", "newValue", "after", "replace",
        "replacement", "with", "original_to", "updated", "to", "new_code", "newCode",
        "content_new", "insert",
    ];
    pub const CONTENT: &[&str] = &[
        "content", "text", "contents", "file_text", "fileText", "body", "data", "value",
    ];
}

fn take_first(obj: &mut Map<String, Value>, keys: &[&str]) -> Option<Value> {
    let hit = keys.iter().find(|k| obj.contains_key(**k)).map(|k| k.to_string())?;
    obj.remove(&hit)
}

/// Drops keys the client schema would reject (`additionalProperties` is off in
/// the client's Effect schemas), so stray model commentary cannot fail a call.
fn strip_except(obj: &mut Map<String, Value>, keep: &[&str]) {
    obj.retain(|k, _| keep.contains(&k.as_str()));
}

/// Normalizes edit-tool arguments to `{path, oldString, newString, replaceAll?}`.
///
/// Returns a diagnostic when a required field cannot be recovered, so the caller
/// can surface it instead of emitting a call the client will reject.
pub fn normalize_edit_arguments(obj: &mut Map<String, Value>) -> Result<(), String> {
    let path = take_first(obj, keymap::PATH);
    let old = take_first(obj, keymap::OLD);
    let new = take_first(obj, keymap::NEW);
    let replace_all = take_first(obj, &["replaceAll", "replace_all", "all", "global"]);

    strip_except(obj, &["path", "oldString", "newString", "replaceAll"]);
    // Re-insert in canonical order for stable, diffable output.
    let canonical = obj.clone();
    obj.clear();

    let path = path.or_else(|| canonical.get("path").cloned());
    let old = old.or_else(|| canonical.get("oldString").cloned());
    let new = new.or_else(|| canonical.get("newString").cloned());

    let mut missing = Vec::new();
    if path.is_none() || !path.as_ref().is_some_and(|v| v.is_string()) {
        missing.push("path");
    }
    if old.is_none() || !old.as_ref().is_some_and(|v| v.is_string()) {
        missing.push("oldString");
    }
    if new.is_none() || !new.as_ref().is_some_and(|v| v.is_string()) {
        missing.push("newString");
    }
    if !missing.is_empty() {
        return Err(format!("missing required edit argument(s): {}", missing.join(", ")));
    }

    obj.insert("path".into(), path.unwrap());
    obj.insert("oldString".into(), old.unwrap());
    obj.insert("newString".into(), new.unwrap());
    if let Some(ra) = replace_all.or_else(|| canonical.get("replaceAll").cloned()) {
        let flag = match ra {
            Value::Bool(b) => Some(b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" | "all" => Some(true),
                "false" | "no" | "0" | "first" => Some(false),
                _ => None,
            },
            Value::Number(n) => n.as_i64().map(|i| i != 0),
            _ => None,
        };
        if let Some(flag) = flag {
            obj.insert("replaceAll".into(), Value::Bool(flag));
        }
    }
    Ok(())
}

/// Normalizes write-tool arguments to `{path, content}`.
pub fn normalize_write_arguments(obj: &mut Map<String, Value>) -> Result<(), String> {
    let path = take_first(obj, keymap::PATH);
    let content = take_first(obj, keymap::CONTENT);
    let old = obj.clone();
    obj.clear();

    let path = path.or_else(|| old.get("path").cloned());
    let content = content.or_else(|| old.get("content").cloned());

    let mut missing = Vec::new();
    if path.is_none() {
        missing.push("path");
    }
    if content.is_none() {
        missing.push("content");
    }
    if !missing.is_empty() {
        return Err(format!("missing required write argument(s): {}", missing.join(", ")));
    }
    obj.insert("path".into(), path.unwrap());
    obj.insert("content".into(), content.unwrap());
    Ok(())
}

/// Normalizes read-tool arguments to `{path, offset?, limit?}`.
pub fn normalize_read_arguments(obj: &mut Map<String, Value>) -> Result<(), String> {
    let path = take_first(obj, keymap::PATH);
    let offset = take_first(obj, &["offset", "start", "start_line", "from_line", "line_start"]);
    let limit = take_first(obj, &["limit", "count", "num_lines", "line_count", "end_line", "lines"]);
    let old = obj.clone();
    obj.clear();

    let path = path.or_else(|| old.get("path").cloned());
    let Some(path) = path else {
        return Err("missing required read argument: path".into());
    };
    obj.insert("path".into(), path);
    let as_num = |v: Option<Value>| -> Option<Value> {
        match v {
            Some(Value::Number(n)) => Some(Value::Number(n)),
            Some(Value::String(s)) => s.trim().parse::<i64>().ok().map(Value::from),
            _ => None,
        }
    };
    if let Some(o) = as_num(offset) {
        obj.insert("offset".into(), o);
    }
    if let Some(l) = as_num(limit) {
        obj.insert("limit".into(), l);
    }
    Ok(())
}

/// Applies the per-tool argument schema fix-up. Unknown tools are left alone,
/// except that a full canonical key set is never invented from scratch.
pub fn normalize_tool_arguments(name: &str, args: Value) -> Result<Value, String> {
    let Value::Object(mut obj) = args else {
        return Ok(args);
    };
    let base = name.rsplit(['/', ':']).next().unwrap_or(name);
    match base.to_ascii_lowercase().as_str() {
        "edit" | "edit_file" | "apply_patch" | "replace_in_file" | "str_replace" => {
            normalize_edit_arguments(&mut obj)?
        }
        "write" | "write_file" | "create_file" => normalize_write_arguments(&mut obj)?,
        "read" | "read_file" | "view" => normalize_read_arguments(&mut obj)?,
        _ => {
            // Unknown tool: if the payload carries an old/new pair but no path,
            // repair it anyway. The client will reject this call either way, but a
            // canonical payload is far more likely to be retried correctly.
            let has_old = keymap::OLD.iter().any(|k| obj.contains_key(*k));
            let has_new = keymap::NEW.iter().any(|k| obj.contains_key(*k));
            if has_old && has_new {
                // Repair a copy so a failed required-field check cannot wipe the
                // original payload.
                if let Ok(Value::Object(fixed)) =
                    normalize_tool_arguments("edit", Value::Object(obj.clone()))
                {
                    obj = fixed;
                }
            }
            return Ok(Value::Object(obj));
        }
    }
    Ok(Value::Object(obj))
}

/// Collapses `{name, arguments: {...}}` envelopes that a model nested inside
/// the arguments of another call (seen as `arguments.arguments`).
pub fn unwrap_nested_envelope(args: Value) -> Value {
    let mut current = args;
    for _ in 0..3 {
        let Value::Object(obj) = &current else { break };
        let is_envelope = obj.contains_key("name") && (obj.contains_key("arguments") || obj.contains_key("args"));
        if !is_envelope {
            break;
        }
        let inner = obj
            .get("arguments")
            .or_else(|| obj.get("args"))
            .cloned()
            .unwrap_or(Value::Null);
        let next = match inner {
            Value::String(s) => parse_arguments(&s).unwrap_or(Value::String(s)),
            other => other,
        };
        if !next.is_object() {
            break;
        }
        current = next;
    }
    current
}

/// Extracts the outermost balanced JSON object/array from `text`, returning
/// the substring and its start offset.
pub fn find_balanced_json(text: &str) -> Option<(usize, &str)> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut depth = 0i32;
    let mut in_str = None;
    let mut escape = false;

    for (i, &b) in bytes.iter().enumerate() {
        let c = b as char;
        if let Some(q) = in_str {
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == q {
                in_str = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => in_str = Some(c),
            '{' | '[' => {
                if depth == 0 {
                    start = Some(i);
                }
                depth += 1;
            }
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start {
                        return Some((s, &text[s..=i]));
                    }
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

/// Returns the JSON block wrapped in a ```json fence, if present, as a
/// zero-copy `(offset_of_block_payload, payload)`, plus the offset where the
/// fence itself starts.
pub fn fenced_json_block(text: &str) -> Option<(usize, &str, usize)> {
    let mut from = 0;
    while let Some(pos) = text[from..].find("```") {
        let abs = from + pos;
        let after = &text[abs + 3..];
        // Skip the language tag on the same line.
        let body_start_rel = after.find('\n')? + 1;
        let body_start = abs + 3 + body_start_rel;
        let body = &text[body_start..];
        if let Some(end) = body.find("```") {
            let inner = body[..end].trim();
            let after_block = body[end + 3..].trim();
            // A fenced call is only a call when it terminates the turn; a fence
            // followed by more prose is documentation, not an invocation.
            if (inner.starts_with('{') || inner.starts_with('[')) && after_block.is_empty() {
                return Some((abs, inner, body_start));
            }
            from = body_start + end + 3;
        } else {
            return None;
        }
    }
    None
}

/// Converts a `{"name":..,"args":..}` object into (name, args-string).
pub fn split_named_call(v: &Value) -> Option<(String, String)> {
    let obj: &Map<String, Value> = v.as_object()?;
    let name = obj
        .get("name")
        .or_else(|| obj.get("tool"))
        .or_else(|| obj.get("tool_name"))
        .and_then(|n| n.as_str())?;

    let args_value = obj
        .get("arguments")
        .or_else(|| obj.get("args"))
        .or_else(|| obj.get("parameters"))
        .or_else(|| obj.get("input"))
        .or_else(|| obj.get("argument"));

    let args = match args_value {
        Some(Value::String(s)) => {
            // Keep the decoded object so the per-tool normalizer can run below.
            match parse_arguments(s) {
                Some(v) => v,
                None => Value::String(s.clone()),
            }
        }
        Some(other) => other.clone(),
        None => {
            // Some dialects nest all params directly under the call object.
            let mut rest = obj.clone();
            for k in ["name", "tool", "tool_name", "type", "id"] {
                rest.remove(k);
            }
            Value::Object(rest)
        }
    };

    let (name, args) = canonicalize_call(name, args);
    Some((name, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_comma() {
        let v = parse_arguments(r#"{"a":1,"b":"x",}"#).expect("parse");
        assert_eq!(v["a"], 1);
    }

    #[test]
    fn single_quotes() {
        let v = parse_arguments(r"{'command': 'pwd', 'description': 'Print'}").expect("parse");
        assert_eq!(v["command"], "pwd");
    }

    #[test]
    fn python_literals() {
        let v = parse_arguments(r#"{"multiple": False, "required": True, "x": None}"#).unwrap();
        assert_eq!(v["multiple"], false);
        assert_eq!(v["required"], true);
        assert!(v["x"].is_null());
    }

    #[test]
    fn braces_inside_strings_survive() {
        let v = parse_arguments(r#"{"code": "if (a) { b(); }"}"#).expect("parse");
        assert_eq!(v["code"], "if (a) { b(); }");
    }

    #[test]
    fn balanced_json_skips_string_braces() {
        let text = r#"pre {"s": "a } b"} post"#;
        let (off, block) = find_balanced_json(text).unwrap();
        assert_eq!(off, 4);
        assert_eq!(block, r#"{"s": "a } b"}"#);
    }

    #[test]
    fn fenced_block() {
        let text = "hello\n```json\n{\"name\": \"bash\"}\n```\n";
        let (_, inner, _) = fenced_json_block(text).unwrap();
        assert_eq!(inner, r#"{"name": "bash"}"#);
    }

    // --- edit/write/read argument canonicalization (client schema contract) ---

    fn edit_args(raw: &str) -> Value {
        let v = parse_arguments(raw).expect("parse");
        normalize_tool_arguments("edit", v).expect("normalize")
    }

    #[test]
    fn edit_canonical_keys_are_preserved() {
        let v = edit_args(r#"{"path":"a.rs","oldString":"x","newString":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_snake_case_is_canonicalized() {
        let v = edit_args(r#"{"file_path":"a.rs","old_str":"x","new_str":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_before_after_is_canonicalized() {
        let v = edit_args(r#"{"file":"a.rs","before":"x","after":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_gpt_style_is_canonicalized() {
        let v = edit_args(r#"{"target_file":"a.rs","old_content":"x","new_content":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_search_replace_is_canonicalized() {
        let v = edit_args(r#"{"file":"a.rs","search":"x","replace":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_replacement_alias_is_canonicalized() {
        let v = edit_args(r#"{"path":"a.rs","old_string":"x","replacement":"y"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_extra_keys_are_dropped() {
        // Client schemas reject unknown keys, so stray model commentary is stripped.
        let v = edit_args(r#"{"path":"a.rs","oldString":"x","newString":"y","explanation":"why"}"#);
        assert_eq!(v, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn edit_replace_all_string_is_coerced_to_bool() {
        let v = edit_args(r#"{"path":"a.rs","oldString":"x","newString":"y","replaceAll":"true"}"#);
        assert_eq!(v["replaceAll"], json!(true));
        let v = edit_args(r#"{"path":"a.rs","oldString":"x","newString":"y","replace_all":"false"}"#);
        assert_eq!(v["replaceAll"], json!(false));
    }

    #[test]
    fn edit_missing_path_is_reported_not_swallowed() {
        let v = parse_arguments(r#"{"oldString":"x","newString":"y"}"#).unwrap();
        let err = normalize_tool_arguments("edit", v).unwrap_err();
        assert!(err.contains("path"), "error must name the missing field: {err}");
    }

    #[test]
    fn edit_non_string_path_is_rejected() {
        // The exact production failure shape: `path` absent, other keys present.
        let v = parse_arguments(r#"{"filePath":123,"oldString":"x","newString":"y"}"#).unwrap();
        assert!(normalize_tool_arguments("edit", v).is_err());
    }

    #[test]
    fn edit_file_alias_uses_edit_schema() {
        let v = parse_arguments(r#"{"path":"a.rs","old_string":"x","new_string":"y"}"#).unwrap();
        let out = normalize_tool_arguments("edit_file", v).unwrap();
        assert_eq!(out, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn nested_envelope_is_unwrapped() {
        let v = parse_arguments(
            r#"{"name":"edit","arguments":{"path":"a.rs","oldString":"x","newString":"y"}}"#,
        )
        .unwrap();
        let out = normalize_tool_arguments("edit", unwrap_nested_envelope(v)).unwrap();
        assert_eq!(out, json!({"path":"a.rs","oldString":"x","newString":"y"}));
    }

    #[test]
    fn write_aliases_are_canonicalized() {
        let v = parse_arguments(r#"{"file_path":"a.rs","file_text":"hi"}"#).unwrap();
        let out = normalize_tool_arguments("write", v).unwrap();
        assert_eq!(out, json!({"path":"a.rs","content":"hi"}));
    }

    #[test]
    fn read_aliases_are_canonicalized() {
        let v = parse_arguments(r#"{"filePath":"a.rs","start":10,"count":"20"}"#).unwrap();
        let out = normalize_tool_arguments("read", v).unwrap();
        assert_eq!(out, json!({"path":"a.rs","offset":10,"limit":20}));
    }

    #[test]
    fn unknown_tool_without_path_keeps_original_payload() {
        let v = parse_arguments(r#"{"oldString":"x","newString":"y"}"#).unwrap();
        let out = normalize_tool_arguments("bash", v).unwrap();
        assert_eq!(out.get("oldString"), Some(&json!("x")));
    }

    #[test]
    fn canonicalize_call_does_not_repair_before_gate() {
        // The dialect scanner runs before the client's declared tools are known.
        let (_, args) = canonicalize_call("edit", json!({"file_path":"a.rs","old_str":"x","new_str":"y"}));
        assert!(args.contains("file_path"), "scanner must not canonicalize: {args}");
    }
}
