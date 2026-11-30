//! Repair pipeline façade.
//!
//! `Extractor` is the single entry point used by the streaming layer. It wraps
//! the T1 dialect scan (plus T2 argument repair) and adds client-aware tool
//! name resolution and reasoning-aware pre-text handling.

use super::dialect;
use super::schema;
use crate::routing::ExtractedToolCall;
use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct Extractor {
    /// Tool names declared by the client in the request. When non-empty, an
    /// extracted name that aliases a declared name is left untouched.
    declared: Vec<String>,
    /// Reasoning text already streamed to the client. Used to strip duplicated
    /// pre-text that originates from a reasoning channel.
    reasoning: String,
}

impl Extractor {
    pub fn new(declared: Vec<String>, reasoning: String) -> Self {
        Self {
            declared: declared.into_iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect(),
            reasoning,
        }
    }

    /// Extracts all tool calls encoded in `text`, normalized for the client.
    pub fn extract(&self, text: &str) -> Vec<ExtractedToolCall> {
        let mut calls = dialect::extract_all(text);
        for call in &mut calls {
            call.name = self.resolve_name(&call.name);
            call.pre_text = self.clean_pre_text(call.pre_text.take());
            self.sanitize_arguments(call);
        }
        calls
    }

    /// Re-applies the per-tool argument schema after the name has been resolved.
    ///
    /// Only runs for tools the client actually declared: the client is the only
    /// authority on its own argument schema, so an undeclared name (a harness
    /// fixture, a proxy client using its own convention) is forwarded verbatim.
    /// When required fields cannot be recovered the call is forwarded as-is and
    /// the reason is logged rather than silently reshaped.
    fn sanitize_arguments(&self, call: &mut ExtractedToolCall) {
        if self.declared.is_empty()
            || !self.declared.iter().any(|d| d.eq_ignore_ascii_case(&call.name))
        {
            return;
        }
        let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments) else {
            return;
        };
        // A model may nest a second {name,arguments} envelope inside the first.
        value = schema::unwrap_nested_envelope(value);
        let Value::Object(obj) = value else {
            return;
        };
        match schema::normalize_tool_arguments(&call.name, Value::Object(obj)) {
            Ok(Value::Object(fixed)) => {
                call.arguments = serde_json::to_string(&Value::Object(fixed))
                    .unwrap_or_else(|_| call.arguments.clone());
            }
            Ok(_) => {}
            Err(reason) => {
                tracing::warn!(
                    "[tool_repair] {} call left unrepairable ({}); forwarding as-is",
                    call.name,
                    reason
                );
            }
        }
    }

    /// Returns the single first call, if any.
    pub fn extract_one(&self, text: &str) -> Option<ExtractedToolCall> {
        self.extract(text).into_iter().next()
    }

    /// True when `text` looks like it is starting a tool-call encoding.
    pub fn is_call_start(&self, text: &str) -> bool {
        crate::routing::is_potential_tool_call_start(text)
    }

    /// Honours client-declared names: never rename a name the client actually
    /// declared (`edit_file` must stay `edit_file`, not become `edit`).
    fn resolve_name(&self, extracted: &str) -> String {
        let name = extracted.trim();
        if let Some(declared) = self.declared.iter().find(|d| d.eq_ignore_ascii_case(name)) {
            return declared.clone();
        }
        // Only alias when the client did not declare the original name.
        if self.declared.iter().any(|d| d.eq_ignore_ascii_case(&crate::routing::normalize_tool_name(name)))
            && self.declared.iter().all(|d| !d.eq_ignore_ascii_case(name))
        {
            // Keep the extracted alias; the client doesn't know it, so prefer
            // whichever declared tool the alias maps to.
            return self
                .declared
                .iter()
                .find(|d| d.eq_ignore_ascii_case(&crate::routing::normalize_tool_name(name)))
                .cloned()
                .unwrap_or_else(|| crate::routing::normalize_tool_name(name));
        }
        crate::routing::normalize_tool_name(name)
    }

    /// Drops pre-text that merely repeats the reasoning already sent.
    fn clean_pre_text(&self, pre: Option<String>) -> Option<String> {
        let pre = pre?;
        if self.reasoning.is_empty() {
            return Some(pre);
        }
        let pre_norm = collapse_ws(&pre);
        let reasoning_norm = collapse_ws(&self.reasoning);
        if pre_norm.is_empty() {
            return None;
        }
        if reasoning_norm.contains(&pre_norm) {
            // Pre-text duplicates reasoning -> do not re-emit it as content.
            return None;
        }
        Some(pre)
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Convenience wrapper for callers without client context.
pub fn extract_all_tool_calls(text: &str) -> Vec<ExtractedToolCall> {
    Extractor::default().extract(text)
}

/// Repairs a single raw call (name + argument text) via T2.
pub fn repair_tool_call(name: &str, raw_arguments: &str, declared: &[String]) -> (String, String) {
    let args = schema::parse_arguments(raw_arguments)
        .unwrap_or_else(|| Value::String(raw_arguments.trim().to_string()));
    let extractor = Extractor::new(declared.to_vec(), String::new());
    let call = ExtractedToolCall {
        name: extractor.resolve_name(name),
        arguments: args.to_string(),
        pre_text: None,
    };
    let mut calls = vec![call];
    for c in &mut calls {
        extractor.sanitize_arguments(c);
    }
    (calls[0].name.clone(), calls[0].arguments.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_name_is_preserved() {
        let ex = Extractor::new(vec!["edit_file".into()], String::new());
        let calls = ex.extract("<tool_call>{\"name\":\"edit_file\",\"arguments\":{\"path\":\"a.c\"}}</tool_call>");
        assert_eq!(calls[0].name, "edit_file");
    }

    #[test]
    fn undeclared_alias_is_normalized() {
        let ex = Extractor::new(vec!["edit".into()], String::new());
        // Only unambiguous dialect aliases are rewritten; a plausible client
        // tool name such as `edit_file` is preserved verbatim.
        let calls = ex.extract("<tool_call>{\"name\":\"str_replace_editor\",\"arguments\":{\"path\":\"a.c\"}}</tool_call>");
        assert_eq!(calls[0].name, "edit");
        let calls = ex.extract("<tool_call>{\"name\":\"edit_file\",\"arguments\":{\"path\":\"a.c\"}}</tool_call>");
        assert_eq!(calls[0].name, "edit_file");
    }

    #[test]
    fn reasoning_pretext_is_dropped() {
        let ex = Extractor::new(
            vec!["read".into()],
            "I should read Cargo.toml first.".into(),
        );
        let calls = ex.extract(
            "I should read Cargo.toml first.\n<tool_call>{\"name\":\"read\",\"arguments\":{\"filePath\":\"Cargo.toml\"}}</tool_call>",
        );
        assert!(calls[0].pre_text.is_none(), "reasoning pre-text must not be re-emitted");
    }

    #[test]
    fn declared_edit_arguments_are_canonicalized() {
        let ex = Extractor::new(vec!["edit".into()], String::new());
        let calls = ex.extract(
            "<tool_call>{\"name\":\"edit\",\"arguments\":{\"file_path\":\"a.rs\",\"old_str\":\"x\",\"new_str\":\"y\"}}</tool_call>",
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&calls[0].arguments).unwrap(),
            serde_json::json!({"newString": "y", "oldString": "x", "path": "a.rs"}),
            "declared edit must be reshaped to the client schema"
        );
    }

    #[test]
    fn undeclared_tool_arguments_pass_through_verbatim() {
        // Nothing declared: the client is not known to own this schema, so do
        // not rewrite its payload (harnesses and third-party clients rely on it).
        let ex = Extractor::new(vec![], String::new());
        let calls = ex.extract(
            "<tool_call>{\"name\":\"edit\",\"arguments\":{\"file_path\":\"a.rs\",\"old_str\":\"x\",\"new_str\":\"y\"}}</tool_call>",
        );
        assert!(calls[0].arguments.contains("file_path"));
    }

    #[test]
    fn declared_tool_with_unrecoverable_args_is_forwarded_as_is() {
        // Missing `path`: forward the original rather than emitting `{}`, so the
        // model's retry still sees what it sent.
        let ex = Extractor::new(vec!["edit".into()], String::new());
        let calls = ex.extract("<tool_call>{\"name\":\"edit\",\"arguments\":{\"oldString\":\"x\",\"newString\":\"y\"}}</tool_call>");
        assert!(calls[0].arguments.contains("oldString"));
        assert!(!calls[0].arguments.contains("\"path\""));
    }
}
