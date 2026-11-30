//! `<thought>` blocks that models write into normal assistant text.
//!
//! Gemma puts its reasoning in `content` instead of a reasoning field. Left
//! alone, it shows up as visible text, lands in history, and other models copy
//! the habit after a failover. Only blocks at the very start of a message are
//! touched, so prose that merely mentions the tag is left as written.
//!
//! See `wiki/rdr_thought_tags.md`.

use axum::body::Bytes;
use serde_json::{json, Value};

const OPEN: &str = "<thought>";
const CLOSE: &str = "</thought>";

/// Splits leading thought blocks from `text`, returning `(thoughts, rest)`.
/// `None` means the text does not start with a block. An unterminated block
/// runs to the end of the text.
pub fn split_leading_thoughts(text: &str) -> Option<(String, String)> {
    let mut rest = text.trim_start();
    if !rest.starts_with(OPEN) {
        return None;
    }
    let mut thoughts: Vec<&str> = Vec::new();
    while let Some(body) = rest.strip_prefix(OPEN) {
        match body.find(CLOSE) {
            Some(end) => {
                thoughts.push(body[..end].trim());
                rest = body[end + CLOSE.len()..].trim_start();
            }
            None => {
                thoughts.push(body.trim());
                rest = "";
            }
        }
    }
    Some((thoughts.join("\n"), rest.to_string()))
}

/// Removes the tags from an assistant history message but keeps their text, so
/// the message is never left empty and no context is lost.
pub fn unwrap_leading_thoughts(text: &str) -> Option<String> {
    let (thoughts, rest) = split_leading_thoughts(text)?;
    Some(if rest.is_empty() {
        thoughts
    } else {
        format!("{thoughts}\n\n{rest}")
    })
}

/// Moves leading thoughts in a complete response message to `reasoning_content`.
pub fn move_thoughts_to_reasoning(message: &mut Value) {
    let Some(obj) = message.as_object_mut() else {
        return;
    };
    let Some(content) = obj.get("content").and_then(Value::as_str) else {
        return;
    };
    let Some((thoughts, rest)) = split_leading_thoughts(content) else {
        return;
    };
    obj.insert("content".into(), Value::String(rest));
    let reasoning = match obj.get("reasoning_content").and_then(Value::as_str) {
        Some(existing) if !existing.is_empty() => format!("{existing}\n{thoughts}"),
        _ => thoughts,
    };
    obj.insert("reasoning_content".into(), Value::String(reasoning));
}

/// Applies [`move_thoughts_to_reasoning`] to a serialized chat completion. The
/// bytes come back unchanged unless a message actually has leading thoughts.
pub fn completion_without_thoughts(bytes: Bytes) -> Bytes {
    if !bytes.windows(OPEN.len()).any(|w| w == OPEN.as_bytes()) {
        return bytes;
    }
    let Ok(mut completion) = serde_json::from_slice::<Value>(&bytes) else {
        return bytes;
    };
    let Some(message) = completion.pointer_mut("/choices/0/message") else {
        return bytes;
    };
    let before = message.clone();
    move_thoughts_to_reasoning(message);
    if *message == before {
        return bytes;
    }
    serde_json::to_vec(&completion).map(Bytes::from).unwrap_or(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// At the start of the message or just after a block.
    Detecting,
    /// Inside a block.
    Inside,
    /// Past the leading blocks: everything else passes through untouched.
    Done,
}

/// Does the same as [`move_thoughts_to_reasoning`] for an OpenAI-style SSE
/// stream, where tags and events can be split across network chunks. Streams
/// with no `choices` (Anthropic) pass through with their bytes unchanged.
#[derive(Debug)]
pub struct ThoughtFilter {
    state: State,
    /// Text whose destination is not known yet, such as a partial tag.
    held: String,
    /// An incomplete SSE line waiting for the rest of its bytes.
    partial_line: Vec<u8>,
    seen_block: bool,
}

impl Default for ThoughtFilter {
    fn default() -> Self {
        Self { state: State::Detecting, held: String::new(), partial_line: Vec::new(), seen_block: false }
    }
}

impl ThoughtFilter {
    /// Filters one network chunk. Empty output means the bytes are being held.
    pub fn feed(&mut self, chunk: Bytes) -> Bytes {
        if self.state == State::Done && self.partial_line.is_empty() {
            return chunk;
        }
        self.partial_line.extend_from_slice(&chunk);
        let Some(last_newline) = self.partial_line.iter().rposition(|b| *b == b'\n') else {
            return Bytes::new();
        };
        let tail = self.partial_line.split_off(last_newline + 1);
        let complete = std::mem::replace(&mut self.partial_line, tail);

        let mut out = Vec::with_capacity(complete.len());
        for line in complete.split_inclusive(|b| *b == b'\n') {
            self.filter_line(line, &mut out);
        }
        Bytes::from(out)
    }

    /// Everything still held when the upstream ends.
    pub fn finish(&mut self) -> Bytes {
        let mut out = std::mem::take(&mut self.partial_line);
        self.flush_held_event(&mut out);
        Bytes::from(out)
    }

    fn filter_line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        if self.state != State::Done {
            let payload = std::str::from_utf8(line)
                .ok()
                .and_then(|text| text.trim().strip_prefix("data:"))
                .map(str::trim);
            if payload == Some("[DONE]") {
                self.flush_held_event(out);
            } else if let Some(rewritten) = payload
                .and_then(|p| serde_json::from_str::<Value>(p).ok())
                .and_then(|event| self.filter_event(event))
            {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(rewritten.to_string().as_bytes());
                out.push(b'\n');
                return;
            }
        }
        out.extend_from_slice(line);
    }

    /// Returns the rewritten event, or `None` to keep the original bytes.
    fn filter_event(&mut self, mut event: Value) -> Option<Value> {
        let choice = event.get_mut("choices")?.as_array_mut()?.first_mut()?;
        let finished = choice.get("finish_reason").is_some_and(|f| !f.is_null());
        let delta = choice.get_mut("delta")?.as_object_mut()?;
        let original = delta.get("content").and_then(Value::as_str).map(str::to_string);

        let (mut content, mut reasoning) = self.push_text(original.as_deref().unwrap_or(""));
        if finished {
            let (held_content, held_reasoning) = self.flush_held();
            content.push_str(&held_content);
            reasoning.push_str(&held_reasoning);
        }
        if reasoning.is_empty() && original.as_deref().unwrap_or("") == content {
            return None;
        }
        if original.is_some() || !content.is_empty() {
            delta.insert("content".into(), Value::String(content));
        }
        if !reasoning.is_empty() {
            let existing = delta.get("reasoning_content").and_then(Value::as_str).unwrap_or("");
            let merged = format!("{existing}{reasoning}");
            delta.insert("reasoning_content".into(), Value::String(merged));
        }
        Some(event)
    }

    /// Returns `(content, reasoning)` ready to send after adding `text`.
    fn push_text(&mut self, text: &str) -> (String, String) {
        let (mut content, mut reasoning) = (String::new(), String::new());
        self.held.push_str(text);
        loop {
            match self.state {
                State::Detecting => {
                    let trimmed = self.held.trim_start();
                    if trimmed.is_empty() {
                        if self.seen_block {
                            self.held.clear();
                        }
                        break;
                    }
                    if let Some(body) = trimmed.strip_prefix(OPEN) {
                        self.held = body.to_string();
                        self.state = State::Inside;
                        self.seen_block = true;
                    } else if OPEN.starts_with(trimmed) {
                        break;
                    } else {
                        content.push_str(if self.seen_block { trimmed } else { &self.held });
                        self.held.clear();
                        self.state = State::Done;
                        break;
                    }
                }
                State::Inside => {
                    if let Some(end) = self.held.find(CLOSE) {
                        reasoning.push_str(&self.held[..end]);
                        self.held = self.held[end + CLOSE.len()..].to_string();
                        self.state = State::Detecting;
                    } else {
                        // Keep back only what could still become the closing tag.
                        let keep = (1..CLOSE.len())
                            .rev()
                            .find(|n| self.held.ends_with(&CLOSE[..*n]))
                            .unwrap_or(0);
                        let send = self.held.len() - keep;
                        reasoning.push_str(&self.held[..send]);
                        self.held.drain(..send);
                        break;
                    }
                }
                State::Done => {
                    content.push_str(&self.held);
                    self.held.clear();
                    break;
                }
            }
        }
        (content, reasoning)
    }

    fn flush_held(&mut self) -> (String, String) {
        let held = std::mem::take(&mut self.held);
        let was_inside = self.state == State::Inside;
        self.state = State::Done;
        if was_inside { (String::new(), held) } else { (held, String::new()) }
    }

    /// Emits held text as its own event, for a stream with no finishing chunk.
    fn flush_held_event(&mut self, out: &mut Vec<u8>) {
        let (content, reasoning) = self.flush_held();
        if content.is_empty() && reasoning.is_empty() {
            return;
        }
        let key = if reasoning.is_empty() { "content" } else { "reasoning_content" };
        let text = if reasoning.is_empty() { content } else { reasoning };
        let event = json!({"choices": [{"index": 0, "delta": {key: text}}]});
        out.extend_from_slice(format!("data: {event}\n\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(content: &str) -> String {
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {"content": content}}]}))
    }

    fn finish_event() -> String {
        format!("data: {}\n\n", json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}))
    }

    /// Runs `chunks` through a filter, returning `(content, reasoning, raw output)`.
    fn run(chunks: &[&str]) -> (String, String, String) {
        let mut filter = ThoughtFilter::default();
        let mut raw = String::new();
        for chunk in chunks {
            raw.push_str(std::str::from_utf8(&filter.feed(Bytes::from(chunk.to_string()))).unwrap());
        }
        raw.push_str(std::str::from_utf8(&filter.finish()).unwrap());
        let (mut content, mut reasoning) = (String::new(), String::new());
        for line in raw.lines() {
            let Some(payload) = line.strip_prefix("data: ") else { continue };
            let Ok(value) = serde_json::from_str::<Value>(payload) else { continue };
            let delta = &value["choices"][0]["delta"];
            content.push_str(delta["content"].as_str().unwrap_or(""));
            reasoning.push_str(delta["reasoning_content"].as_str().unwrap_or(""));
        }
        (content, reasoning, raw)
    }

    #[test]
    fn splits_leading_blocks_only() {
        assert_eq!(
            split_leading_thoughts("\n<thought>a</thought> <thought>b</thought>\n\nhello"),
            Some(("a\nb".to_string(), "hello".to_string()))
        );
        assert_eq!(split_leading_thoughts("<thought>open"), Some(("open".to_string(), String::new())));
        assert_eq!(split_leading_thoughts("Gemma writes <thought>x</thought> in text"), None);
    }

    /// 2026-11-05: a thought-only message must not become an empty one.
    #[test]
    fn unwrapping_keeps_the_text() {
        assert_eq!(unwrap_leading_thoughts("<thought>check x</thought>").as_deref(), Some("check x"));
        assert_eq!(unwrap_leading_thoughts("<thought>a</thought>b").as_deref(), Some("a\n\nb"));
        assert_eq!(unwrap_leading_thoughts("plain"), None);
    }

    #[test]
    fn complete_message_moves_thoughts_to_reasoning() {
        let mut message = json!({"role": "assistant", "content": "<thought>why</thought>answer"});
        move_thoughts_to_reasoning(&mut message);
        assert_eq!(message["content"], "answer");
        assert_eq!(message["reasoning_content"], "why");

        let mut plain = json!({"role": "assistant", "content": "answer"});
        move_thoughts_to_reasoning(&mut plain);
        assert!(plain.get("reasoning_content").is_none());
    }

    #[test]
    fn completion_bytes_change_only_when_needed() {
        let tagged = Bytes::from(json!({"choices": [{"message": {"content": "<thought>w</thought>a"}}]}).to_string());
        let out: Value = serde_json::from_slice(&completion_without_thoughts(tagged)).unwrap();
        assert_eq!(out["choices"][0]["message"]["content"], "a");
        assert_eq!(out["choices"][0]["message"]["reasoning_content"], "w");

        let mention = Bytes::from(r#"{"choices":[{"message":{"content":"a <thought> b"}}]}"#);
        assert_eq!(completion_without_thoughts(mention.clone()), mention);
    }

    #[test]
    fn stream_handles_tags_split_across_events() {
        let parts = [event("<tho"), event("ught>why </tho"), event("ught>\n\nans"), event("wer"), finish_event()];
        let chunks: Vec<&str> = parts.iter().map(String::as_str).collect();
        let (content, reasoning, _) = run(&chunks);
        assert_eq!(content, "answer");
        assert_eq!(reasoning, "why ");
    }

    #[test]
    fn stream_handles_events_split_across_network_chunks() {
        let whole = format!("{}{}", event("<thought>why</thought>é"), finish_event());
        let bytes = whole.as_bytes();
        let mut filter = ThoughtFilter::default();
        let mut raw = Vec::new();
        for piece in bytes.chunks(7) {
            raw.extend_from_slice(&filter.feed(Bytes::copy_from_slice(piece)));
        }
        raw.extend_from_slice(&filter.finish());
        let text = String::from_utf8(raw).unwrap();
        assert!(text.contains("\"reasoning_content\":\"why\""), "{text}");
        assert!(text.contains("\"content\":\"é\""), "{text}");
    }

    #[test]
    fn ordinary_streams_keep_their_exact_bytes() {
        let parts = [": keepalive\n\n".to_string(), event(" hello"), event(" <thought>x</thought>"), finish_event(), "data: [DONE]\n\n".to_string()];
        let chunks: Vec<&str> = parts.iter().map(String::as_str).collect();
        let (_, reasoning, raw) = run(&chunks);
        assert_eq!(raw, parts.concat());
        assert_eq!(reasoning, "");
    }

    #[test]
    fn anthropic_events_pass_through() {
        let chunk = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        assert_eq!(run(&[chunk]).2, chunk);
    }

    #[test]
    fn text_that_only_looks_like_a_tag_is_released() {
        let (content, reasoning, _) = run(&[&event("<tho"), &finish_event()]);
        assert_eq!(content, "<tho");
        assert_eq!(reasoning, "");
        // No finishing chunk at all: the end of the stream releases it.
        assert_eq!(run(&[&event("<tho")]).0, "<tho");
        assert_eq!(run(&[&event("<tho"), "data: [DONE]\n\n"]).0, "<tho");
    }

    #[test]
    fn unterminated_thought_stays_reasoning() {
        let (content, reasoning, _) = run(&[&event("<thought>never closed</tho"), &finish_event()]);
        assert_eq!(content, "");
        assert_eq!(reasoning, "never closed</tho");
    }

    #[test]
    fn tool_call_deltas_survive() {
        let tool = format!(
            "data: {}\n\n",
            json!({"choices": [{"index": 0, "delta": {"content": "<thought>x</thought>", "tool_calls": [{"id": "c1"}]}}]})
        );
        let raw = run(&[&tool]).2;
        assert!(raw.contains("\"tool_calls\""), "{raw}");
        assert!(raw.contains("\"reasoning_content\":\"x\""), "{raw}");
    }
}
