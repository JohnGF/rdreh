//! IAedu (FCCN) agent API: one chatbot persona per key, multipart in,
//! newline-delimited JSON events out.
//!
//! The upstream is not OpenAI-compatible, so this module owns both
//! translations: the chat-completions body becomes a single `message` form
//! field, and the `start`/`token`/`message`/`done` events become OpenAI SSE
//! chunks (or one `chat.completion` for unary calls).
//!
//! Threads are stateful upstream, so a conversation keeps one IAedu thread and
//! each turn sends only its new messages (see [`ThreadStore`]). Whenever the
//! history laya sees does not extend what that thread was sent, a fresh thread
//! gets the whole conversation, so laya's history stays the source of truth.
//! There is no tool-calling surface: callers drop this backend for requests
//! that declare tools (see [`supports_payload`]).

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue};
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

use super::BackendTarget;

pub const PROVIDER: &str = "IAedu";
/// The persona behind the key; IAedu reports it in every `message` event.
pub const MODEL: &str = "gpt-5.5";

fn cred<'a>(creds: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    creds.get(name).map(|v| v.trim()).filter(|v| !v.is_empty())
}

pub fn iaedu_model(creds: &HashMap<String, String>) -> Option<BackendTarget> {
    let endpoint = cred(creds, "IAEDU_ENDPOINT")?;
    let key = cred(creds, "IAEDU_API_KEY")?;
    cred(creds, "IAEDU_CHANNEL_ID")?;
    // No Content-Type here: the multipart boundary is set per request.
    let mut headers = HeaderMap::new();
    headers.insert("x-api-key", HeaderValue::from_str(key).ok()?);
    Some(BackendTarget {
        name: format!("IAedu Agent ({})", MODEL),
        provider: PROVIDER.into(),
        url: endpoint.to_string(),
        model: MODEL.into(),
        headers,
    })
}

pub fn is_iaedu(b: &BackendTarget) -> bool {
    b.provider == PROVIDER
}

/// IAedu cannot return tool calls, so a request declaring tools must go elsewhere.
pub fn supports_payload(payload: &Value) -> bool {
    payload.get("tools").and_then(|t| t.as_array()).is_none_or(|t| t.is_empty())
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Told to IAedu when the user picked it explicitly and tools were dropped:
/// actions come back as one script the user reads, copies and runs (from
/// fish, `wl-paste | bash`), never as claimed or simulated tool calls.
pub const CHAT_ONLY_NOTE: &str = "You cannot run tools or commands in this mode, and nothing you write is \
executed automatically. Answer questions directly. When the user asks for changes or actions, explain briefly, \
then give exactly ONE fenced ```bash block that they will read, copy and run themselves if they agree \
(their interactive shell is fish; the block is run with bash). In that block: start with `set -euo pipefail`; \
put a comment before each step saying what it does; use absolute paths; make file edits with commands \
(cat with a quoted heredoc, sed, or a patch), backing a file up to <file>.bak before changing it; keep steps \
idempotent where possible; never print or embed secrets; and leave anything destructive or hard to undo \
commented out with a note that the user must uncomment it. If something must be checked first, make the \
script check it and stop with a clear message. Never claim to have run anything.";

/// Shell equivalents of agent tools the client may declare, so a script can
/// do what the tool would have done. Keyed by a substring of the tool name.
const SHELL_EQUIVALENTS: &[(&str, &str)] = &[(
    "jules",
    "Jules (Google's remote coding agent) has a CLI: `jules remote new --repo OWNER/REPO --session \"task\"` \
starts a session, `jules remote list --session` lists them, `jules remote pull --session ID` shows the \
result and `--apply` applies its patch locally.",
)];

/// Longest tool description kept in the catalog.
const TOOL_DESC_CHARS: usize = 120;

/// The client's declared tools as a short catalog, so IAedu knows what the
/// user's agent can do even though it cannot call any of it.
fn tool_catalog(tools: &Value) -> Option<String> {
    let tools = tools.as_array()?;
    let mut lines = Vec::new();
    let mut hints = Vec::new();
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        let Some(name) = f.get("name").and_then(|n| n.as_str()) else { continue };
        let desc = f
            .get("description")
            .and_then(|d| d.as_str())
            .and_then(|d| d.lines().map(str::trim).find(|l| !l.is_empty()))
            .unwrap_or("");
        let desc: String = desc.chars().take(TOOL_DESC_CHARS).collect();
        lines.push(if desc.is_empty() { format!("- {name}") } else { format!("- {name}: {desc}") });
        let lower = name.to_ascii_lowercase();
        for (key, hint) in SHELL_EQUIVALENTS {
            if lower.contains(key) && !hints.contains(hint) {
                hints.push(*hint);
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut s = String::from(
        "\n\nThe user's agent has these tools; you cannot call them, but you can say which one would help \
(the user can switch to a tool-capable model for it) or do the same from the bash block:\n",
    );
    s.push_str(&lines.join("\n"));
    for h in hints {
        s.push_str("\n");
        s.push_str(h);
    }
    Some(s)
}

/// Makes a request chat-only: drops tool declarations and tells the model so,
/// listing what was dropped.
pub fn make_chat_only(payload: &mut Value) {
    if let Some(obj) = payload.as_object_mut() {
        let catalog = obj.get("tools").and_then(tool_catalog);
        for key in ["tools", "tool_choice", "parallel_tool_calls"] {
            obj.remove(key);
        }
        let note = format!("{CHAT_ONLY_NOTE}{}", catalog.unwrap_or_default());
        if let Some(messages) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
            messages.insert(0, json!({ "role": "system", "content": note }));
        }
    }
}

/// Earlier tool calls (made by other models) rendered as text, so the history
/// still shows what was done.
fn tool_calls_text(m: &Value) -> String {
    m.get("tool_calls")
        .and_then(|t| t.as_array())
        .map(|calls| {
            calls
                .iter()
                .filter_map(|c| {
                    let f = c.get("function")?;
                    Some(format!(
                        "(called tool {} with {})",
                        f.get("name")?.as_str()?,
                        f.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}")
                    ))
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Renders the chat history as one prompt. A lone user turn is sent verbatim.
pub fn flatten_messages(body: &Value) -> String {
    let empty = Vec::new();
    let messages = body.get("messages").and_then(|m| m.as_array()).unwrap_or(&empty);
    let mut system = Vec::new();
    let mut turns = Vec::new();
    for m in messages {
        let mut text = content_text(m.get("content").unwrap_or(&Value::Null));
        let calls = tool_calls_text(m);
        if !calls.is_empty() {
            text = if text.trim().is_empty() { calls } else { format!("{text}\n{calls}") };
        }
        if text.trim().is_empty() {
            continue;
        }
        match m.get("role").and_then(|r| r.as_str()).unwrap_or("user") {
            "system" | "developer" => system.push(text),
            "assistant" => turns.push(("Assistant", text)),
            "tool" => turns.push(("Tool result", text)),
            _ => turns.push(("User", text)),
        }
    }
    if system.is_empty() && turns.len() == 1 {
        return turns.remove(0).1;
    }
    let mut out = String::new();
    if !system.is_empty() {
        out.push_str("# Instructions\n");
        out.push_str(&system.join("\n\n"));
        out.push_str("\n\n");
    }
    if turns.len() > 1 {
        out.push_str("# Conversation so far\n");
        for (role, text) in &turns[..turns.len() - 1] {
            out.push_str(&format!("[{role}]\n{text}\n\n"));
        }
        out.push_str("# Reply to this message\n");
    }
    if let Some((_, last)) = turns.last() {
        out.push_str(last);
    }
    out
}

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// How long an idle thread may be continued.
const THREAD_TTL: Duration = Duration::from_secs(12 * 3600);
/// Remembered conversations at most; the oldest are dropped first.
const MAX_THREADS: usize = 500;

/// Fingerprints of the conversations each IAedu thread has been sent.
///
/// After a request, the hash of its full message list maps to its thread. A
/// later request whose leading messages hash to that key extends the same
/// conversation: the thread already holds them (and its own reply), so only
/// the rest is sent. In memory only; a restart just starts fresh threads.
#[derive(Default)]
pub struct ThreadStore {
    by_prefix: HashMap<u64, (String, Instant)>,
}

/// What to send for one request.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub thread_id: String,
    pub message: String,
    pub reused: bool,
    /// Fingerprint of the full message list, remembered once IAedu answers.
    key: u64,
}

/// A thread to remember once IAedu has finished answering (its `done`
/// event). A failed or abandoned turn is never remembered, so a turn another
/// model answered can never be mistaken for one this thread holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    key: u64,
    thread_id: String,
}

impl Pending {
    pub fn commit(self) {
        threads().lock().unwrap().remember(self.key, self.thread_id, Instant::now());
    }
}

/// `hashes[k]` fingerprints `messages[..k]`.
fn prefix_hashes(messages: &[Value]) -> Vec<u64> {
    let mut hashes = Vec::with_capacity(messages.len() + 1);
    let mut h = DefaultHasher::new();
    "rdr-iaedu".hash(&mut h);
    hashes.push(h.finish());
    for m in messages {
        m.to_string().hash(&mut h);
        hashes.push(h.finish());
    }
    hashes
}

fn role(m: &Value) -> &str {
    m.get("role").and_then(|r| r.as_str()).unwrap_or("user")
}

/// The new messages of a continued thread. `None` when the delta cannot be
/// sent on its own: no new user or tool turn (a retry), or new instructions.
fn render_delta(delta: &[Value]) -> Option<String> {
    // Leading assistant turns are the thread's own replies; it already has them.
    let rest: Vec<&Value> = delta.iter().skip_while(|m| role(m) == "assistant").collect();
    if rest.is_empty() || rest.iter().any(|m| matches!(role(m), "system" | "developer")) {
        return None;
    }
    if !rest.iter().any(|m| matches!(role(m), "user" | "tool")) {
        return None;
    }
    if let [only] = rest.as_slice() {
        if role(only) == "user" {
            return Some(content_text(only.get("content").unwrap_or(&Value::Null)));
        }
    }
    Some(flatten_messages(&json!({ "messages": rest })))
}

impl ThreadStore {
    pub fn plan(&mut self, body: &Value, now: Instant) -> Plan {
        let empty = Vec::new();
        let messages = body.get("messages").and_then(|m| m.as_array()).unwrap_or(&empty);
        let hashes = prefix_hashes(messages);
        self.by_prefix.retain(|_, (_, at)| now.duration_since(*at) < THREAD_TTL);

        let key = hashes[messages.len()];
        for k in (1..messages.len()).rev() {
            let Some((thread, _)) = self.by_prefix.get(&hashes[k]) else { continue };
            if let Some(message) = render_delta(&messages[k..]) {
                // Taken, not copied: the thread is remembered again only if this turn completes.
                let thread = thread.clone();
                self.by_prefix.remove(&hashes[k]);
                return Plan { thread_id: thread, message, reused: true, key };
            }
            break;
        }
        Plan { thread_id: format!("rdr-{:x}", now_nanos()), message: flatten_messages(body), reused: false, key }
    }

    pub fn remember(&mut self, key: u64, thread_id: String, now: Instant) {
        if self.by_prefix.len() >= MAX_THREADS {
            if let Some(oldest) = self.by_prefix.iter().min_by_key(|(_, (_, at))| *at).map(|(k, _)| *k) {
                self.by_prefix.remove(&oldest);
            }
        }
        self.by_prefix.insert(key, (thread_id, now));
    }
}

fn threads() -> &'static Mutex<ThreadStore> {
    static THREADS: OnceLock<Mutex<ThreadStore>> = OnceLock::new();
    THREADS.get_or_init(Mutex::default)
}

/// Multipart body for one request: `(content_type, bytes, pending)`. Pass
/// `pending` to [`translate_stream`] or [`completion_bytes`].
pub fn form_body(creds: &HashMap<String, String>, body: &Value) -> (String, Vec<u8>, Pending) {
    let plan = threads().lock().unwrap().plan(body, Instant::now());
    let pending = Pending { key: plan.key, thread_id: plan.thread_id.clone() };
    if plan.reused {
        info!("IAedu: continuing thread {} with only the new message(s) ({} chars)", plan.thread_id, plan.message.len());
    }
    let message = plan.message;
    let stamp = now_nanos();
    let mut boundary = format!("rdr-iaedu-{stamp:x}");
    while message.contains(&boundary) {
        boundary.push('x');
    }
    let fields = [
        ("channel_id", cred(creds, "IAEDU_CHANNEL_ID").unwrap_or_default().to_string()),
        ("thread_id", plan.thread_id),
        ("user_info", "{}".to_string()),
        ("message", message),
    ];
    let mut out = Vec::new();
    for (name, value) in fields {
        out.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes());
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out, pending)
}

/// Incremental IAedu-events → OpenAI-SSE translator.
pub struct StreamTranslator {
    buf: Vec<u8>,
    id: String,
    model: String,
    created: u64,
    sent_role: bool,
    finished: bool,
    failed: bool,
    pending: Option<Pending>,
}

/// How long IAedu is skipped after it reports its own rate limit.
const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(15 * 60);

static RATE_LIMITED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// Starts the cooldown when an `error` event is IAedu's rate limit.
fn note_error(ev: &Value) {
    let msg = ev.get("content").and_then(|c| c.as_str()).unwrap_or("").to_ascii_lowercase();
    if msg.contains("429") || msg.contains("rate limit") {
        *RATE_LIMITED_UNTIL.lock().unwrap() = Some(Instant::now() + RATE_LIMIT_COOLDOWN);
    }
}

/// Time left on the rate-limit cooldown, if any; the circuit breaker skips
/// IAedu meanwhile instead of spending another request on a 429.
pub fn cooldown_left(now: Instant) -> Option<Duration> {
    RATE_LIMITED_UNTIL.lock().unwrap().filter(|until| *until > now).map(|until| until - now)
}

/// IAedu reports failures (e.g. its own rate limit) as an `error` event inside
/// a 200 stream; shown as text so an explicit pick never answers blank.
fn error_text(ev: &Value) -> String {
    let msg = ev.get("content").and_then(|c| c.as_str()).unwrap_or("unknown error");
    format!("[IAedu error: {}]", crate::security::scrub_secrets(msg).0)
}

impl StreamTranslator {
    pub fn new(model: &str) -> Self {
        Self::with_pending(model, None)
    }

    pub fn with_pending(model: &str, pending: Option<Pending>) -> Self {
        Self {
            buf: Vec::new(),
            id: format!("chatcmpl-iaedu-{:x}", now_nanos()),
            model: model.to_string(),
            created: (now_nanos() / 1_000_000_000) as u64,
            sent_role: false,
            finished: false,
            failed: false,
            pending,
        }
    }

    fn chunk(&self, delta: Value, finish: Option<&str>) -> String {
        let c = json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
        });
        format!("data: {c}\n\n")
    }

    fn event(&mut self, ev: &Value, out: &mut String) {
        match ev.get("type").and_then(|t| t.as_str()) {
            Some("start") => out.push_str(": iaedu start\n\n"),
            Some("token") | Some("error") => {
                let text = if ev.get("type").and_then(|t| t.as_str()) == Some("error") {
                    self.failed = true;
                    note_error(ev);
                    warn!("IAedu: {}", error_text(ev));
                    error_text(ev)
                } else {
                    ev.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string()
                };
                if text.is_empty() {
                    return;
                }
                let delta = if self.sent_role {
                    json!({ "content": text })
                } else {
                    json!({ "role": "assistant", "content": text })
                };
                self.sent_role = true;
                out.push_str(&self.chunk(delta, None));
            }
            Some("done") => {
                if let Some(p) = self.pending.take().filter(|_| !self.failed) {
                    p.commit();
                }
                out.push_str(&self.finish());
            }
            Some("message") => {}
            other => warn!("IAedu: unexpected event type {:?}: {}", other, crate::security::scrub_secrets(&ev.to_string()).0),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> String {
        self.buf.extend_from_slice(bytes);
        let mut out = String::new();
        while let Some(pos) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            if line.is_empty() || self.finished {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(ev) => self.event(&ev, &mut out),
                Err(_) => warn!("IAedu: unparseable event line ({} bytes)", line.len()),
            }
        }
        out
    }

    /// Closes the stream once; later calls return nothing.
    pub fn finish(&mut self) -> String {
        if self.finished {
            return String::new();
        }
        self.finished = true;
        let mut out = String::new();
        if !self.sent_role {
            out.push_str(&self.chunk(json!({ "role": "assistant", "content": "" }), None));
        }
        out.push_str(&self.chunk(json!({}), Some("stop")));
        out.push_str("data: [DONE]\n\n");
        out
    }
}

/// Wraps an upstream byte stream so it yields OpenAI SSE.
pub fn translate_stream<S, E>(upstream: S, model: String, pending: Option<Pending>) -> impl Stream<Item = Result<Bytes, E>> + Send
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    let tr = Arc::new(Mutex::new(StreamTranslator::with_pending(&model, pending)));
    let tail = tr.clone();
    upstream
        .map(move |item| item.map(|b| Bytes::from(tr.lock().unwrap().push(&b))))
        .chain(futures_util::stream::once(async move { Ok(Bytes::from(tail.lock().unwrap().finish())) }))
        .filter(|item| std::future::ready(!matches!(item, Ok(b) if b.is_empty())))
}

/// Folds a complete event body into one `chat.completion` JSON.
pub fn completion_bytes(events: &[u8], model: &str, pending: Option<Pending>) -> Bytes {
    let mut tokens = String::new();
    let mut final_text = None;
    let mut error = None;
    for line in String::from_utf8_lossy(events).lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else { continue };
        match ev.get("type").and_then(|t| t.as_str()) {
            Some("token") => tokens.push_str(ev.get("content").and_then(|c| c.as_str()).unwrap_or("")),
            Some("message") => {
                final_text = ev.pointer("/content/content").and_then(|c| c.as_str()).map(str::to_string);
            }
            Some("error") => {
                note_error(&ev);
                warn!("IAedu: {}", error_text(&ev));
                error = Some(error_text(&ev));
            }
            Some("done") => {
                if let Some(p) = pending.clone().filter(|_| error.is_none()) {
                    p.commit();
                }
            }
            _ => {}
        }
    }
    let body = json!({
        "id": format!("chatcmpl-iaedu-{:x}", now_nanos()),
        "object": "chat.completion",
        "created": (now_nanos() / 1_000_000_000) as u64,
        "model": model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": error.or(final_text).unwrap_or(tokens) },
            "finish_reason": "stop",
        }],
    });
    Bytes::from(body.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: &str = concat!(
        "{\"run_id\": \"r\", \"type\": \"start\", \"content\": \"Processing\"}\n\n",
        "{\"run_id\": \"r\", \"type\": \"token\", \"content\": \"\"}\n\n",
        "{\"run_id\": \"r\", \"type\": \"token\", \"content\": \"po\"}\n\n",
        "{\"run_id\": \"r\", \"type\": \"token\", \"content\": \"ng\"}\n\n",
        "{\"run_id\": \"r\", \"type\": \"message\", \"content\": {\"type\": \"ai\", \"content\": \"pong\"}}\n\n",
        "{\"run_id\": \"r\", \"type\": \"done\", \"content\": \"r\", \"messageId\": \"m\"}\n\n",
    );

    fn creds() -> HashMap<String, String> {
        [("IAEDU_ENDPOINT", "https://api.example/agent/p/stream"), ("IAEDU_API_KEY", "sk-usr-test"), ("IAEDU_CHANNEL_ID", "cmchannel")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn deltas(sse: &str) -> String {
        sse.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter(|d| *d != "[DONE]")
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .filter_map(|v| v.pointer("/choices/0/delta/content").and_then(|c| c.as_str()).map(str::to_string))
            .collect()
    }

    #[test]
    fn needs_all_three_credentials() {
        assert!(iaedu_model(&creds()).is_some());
        for missing in ["IAEDU_ENDPOINT", "IAEDU_API_KEY", "IAEDU_CHANNEL_ID"] {
            let mut c = creds();
            c.remove(missing);
            assert!(iaedu_model(&c).is_none(), "{missing}");
        }
    }

    #[test]
    fn lone_user_turn_is_sent_verbatim() {
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        assert_eq!(flatten_messages(&body), "hi");
    }

    #[test]
    fn history_and_system_are_rendered_before_last_turn() {
        let body = json!({ "messages": [
            { "role": "system", "content": "be terse" },
            { "role": "user", "content": "a" },
            { "role": "assistant", "content": [{ "type": "text", "text": "b" }] },
            { "role": "user", "content": "c" },
        ]});
        let s = flatten_messages(&body);
        assert!(s.starts_with("# Instructions\nbe terse"));
        assert!(s.contains("[User]\na") && s.contains("[Assistant]\nb"));
        assert!(s.ends_with("# Reply to this message\nc"));
    }

    #[test]
    fn form_body_carries_required_fields() {
        let (ct, bytes, _) = form_body(&creds(), &json!({ "messages": [{ "role": "user", "content": "q" }] }));
        let text = String::from_utf8(bytes).unwrap();
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        for f in ["channel_id\"\r\n\r\ncmchannel", "user_info\"\r\n\r\n{}", "message\"\r\n\r\nq", "thread_id\"\r\n\r\nrdr-"] {
            assert!(text.contains(f), "{f}");
        }
        assert!(text.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn stream_translation_survives_split_chunks() {
        let mut tr = StreamTranslator::new(MODEL);
        let mut out = String::new();
        for chunk in EVENTS.as_bytes().chunks(7) {
            out.push_str(&tr.push(chunk));
        }
        out.push_str(&tr.finish());
        assert_eq!(deltas(&out), "pong");
        assert_eq!(out.matches("[DONE]").count(), 1);
        assert!(out.contains("\"finish_reason\":\"stop\""));
    }

    #[test]
    fn truncated_stream_still_terminates() {
        let mut tr = StreamTranslator::new(MODEL);
        let out = tr.push(EVENTS.split("{\"run_id\": \"r\", \"type\": \"message\"").next().unwrap().as_bytes()) + &tr.finish();
        assert_eq!(deltas(&out), "pong");
        assert!(out.ends_with("data: [DONE]\n\n"));
    }

    const RATE_LIMITED: &str = concat!(
        "{\"run_id\": \"r\", \"type\": \"start\", \"content\": \"Processing\"}\n",
        "{\"run_id\": \"r\", \"type\": \"error\", \"content\": \"Rate limit reached (429)\", \"messageId\": \"m\"}\n",
        "{\"run_id\": \"r\", \"type\": \"done\", \"content\": \"m\", \"messageId\": \"m\"}\n",
    );

    #[test]
    fn error_event_is_shown_not_blank() {
        let mut tr = StreamTranslator::new(MODEL);
        let mut out = tr.push(RATE_LIMITED.as_bytes());
        out.push_str(&tr.finish());
        assert_eq!(deltas(&out), "[IAedu error: Rate limit reached (429)]");
        let v: Value = serde_json::from_slice(&completion_bytes(RATE_LIMITED.as_bytes(), MODEL, None)).unwrap();
        assert_eq!(v.pointer("/choices/0/message/content").unwrap(), "[IAedu error: Rate limit reached (429)]");
        let left = cooldown_left(Instant::now()).expect("rate limit starts a cooldown");
        assert!(left > RATE_LIMIT_COOLDOWN - Duration::from_secs(60));
    }

    #[test]
    fn unary_prefers_final_message() {
        let v: Value = serde_json::from_slice(&completion_bytes(EVENTS.as_bytes(), MODEL, None)).unwrap();
        assert_eq!(v.pointer("/choices/0/message/content").unwrap(), "pong");
    }

    #[test]
    fn chat_only_drops_tools_and_says_so() {
        let mut body = json!({
            "messages": [{ "role": "user", "content": "fix it" }],
            "tools": [{ "type": "function" }],
            "tool_choice": "auto",
        });
        make_chat_only(&mut body);
        assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
        assert!(supports_payload(&body));
        let prompt = flatten_messages(&body);
        assert!(prompt.starts_with("# Instructions\nYou cannot run tools"), "{prompt}");
        assert!(prompt.contains("ONE fenced ```bash block"));
        assert!(prompt.ends_with("fix it"));
        assert!(!prompt.contains("The user's agent has these tools"));
    }

    #[test]
    fn chat_only_lists_dropped_tools_with_shell_equivalents() {
        let mut body = json!({
            "messages": [{ "role": "user", "content": "send this to jules" }],
            "tools": [
                { "type": "function", "function": { "name": "bash", "description": "Run a shell command.\nMore detail." } },
                { "type": "function", "function": { "name": "rdr_jules_create_session", "description": "Start a Jules task" } },
            ],
        });
        make_chat_only(&mut body);
        let prompt = flatten_messages(&body);
        assert!(prompt.contains("- bash: Run a shell command.\n"), "{prompt}");
        assert!(!prompt.contains("More detail"));
        assert!(prompt.contains("- rdr_jules_create_session: Start a Jules task"));
        assert!(prompt.contains("jules remote new --repo OWNER/REPO"));
    }

    #[test]
    fn earlier_tool_calls_stay_visible_in_history() {
        let body = json!({ "messages": [
            { "role": "user", "content": "what version?" },
            { "role": "assistant", "content": null, "tool_calls": [
                { "type": "function", "function": { "name": "read", "arguments": "{\"filePath\":\"Cargo.toml\"}" } }
            ]},
            { "role": "tool", "content": "version = \"0.9.4\"" },
            { "role": "user", "content": "and the edition?" },
        ]});
        let s = flatten_messages(&body);
        assert!(s.contains("[Assistant]\n(called tool read with {\"filePath\":\"Cargo.toml\"})"), "{s}");
        assert!(s.contains("[Tool result]\nversion = \"0.9.4\""));
    }

    fn turn(role: &str, content: &str) -> Value {
        json!({ "role": role, "content": content })
    }

    fn convo(turns: &[(&str, &str)]) -> Value {
        json!({ "messages": turns.iter().map(|(r, c)| turn(r, c)).collect::<Vec<_>>() })
    }

    /// Plans a turn and, like a completed IAedu answer, remembers it.
    fn answered(store: &mut ThreadStore, body: &Value, now: Instant) -> Plan {
        let plan = store.plan(body, now);
        store.remember(plan.key, plan.thread_id.clone(), now);
        plan
    }

    #[test]
    fn failed_turn_is_not_remembered() {
        let mut store = ThreadStore::default();
        let t0 = Instant::now();
        let first = answered(&mut store, &convo(&[("user", "a")]), t0);
        // Turn 2 reuses the thread but IAedu never answers (another model does).
        let lost = store.plan(&convo(&[("user", "a"), ("assistant", "A"), ("user", "b")]), t0);
        assert!(lost.reused && lost.thread_id == first.thread_id);
        // Turn 3 must not trust that thread: it never saw b or the other model's reply.
        let next = answered(&mut store, &convo(&[("user", "a"), ("assistant", "A"), ("user", "b"), ("assistant", "B*"), ("user", "c")]), t0);
        assert!(!next.reused, "{next:?}");
        assert!(next.message.contains("B*"));
    }

    #[test]
    fn continued_conversation_reuses_thread_and_sends_only_new_turn() {
        let mut store = ThreadStore::default();
        let t0 = Instant::now();
        let first = answered(&mut store, &convo(&[("system", "be terse"), ("user", "a")]), t0);
        assert!(!first.reused);
        assert!(first.message.contains("be terse"));

        let next = answered(&mut store, &convo(&[("system", "be terse"), ("user", "a"), ("assistant", "A"), ("user", "b")]), t0);
        assert_eq!((next.thread_id.as_str(), next.message.as_str(), next.reused), (first.thread_id.as_str(), "b", true));

        let third = answered(&mut store, 
            &convo(&[("system", "be terse"), ("user", "a"), ("assistant", "A"), ("user", "b"), ("assistant", "B"), ("user", "c")]),
            t0,
        );
        assert_eq!((third.thread_id, third.message), (first.thread_id, "c".to_string()));
    }

    #[test]
    fn edited_history_or_retry_starts_a_fresh_thread() {
        let mut store = ThreadStore::default();
        let t0 = Instant::now();
        let first = answered(&mut store, &convo(&[("user", "a")]), t0);
        // OpenCode compacted or edited the history: no known prefix.
        let edited = answered(&mut store, &convo(&[("user", "a, edited"), ("assistant", "A"), ("user", "b")]), t0);
        assert!(!edited.reused && edited.thread_id != first.thread_id);
        assert!(edited.message.contains("[User]\na, edited"));
        // A retry of the same request carries no new turn.
        let retry = answered(&mut store, &convo(&[("user", "a, edited"), ("assistant", "A"), ("user", "b")]), t0);
        assert!(!retry.reused);
    }

    #[test]
    fn new_instructions_or_expiry_start_a_fresh_thread() {
        let mut store = ThreadStore::default();
        let t0 = Instant::now();
        answered(&mut store, &convo(&[("user", "a")]), t0);
        let instr = answered(&mut store, &convo(&[("user", "a"), ("assistant", "A"), ("system", "now in French"), ("user", "b")]), t0);
        assert!(!instr.reused);

        let mut store = ThreadStore::default();
        answered(&mut store, &convo(&[("user", "a")]), t0);
        let late = answered(&mut store, &convo(&[("user", "a"), ("assistant", "A"), ("user", "b")]), t0 + THREAD_TTL);
        assert!(!late.reused);
    }

    #[test]
    fn several_new_turns_are_sent_together() {
        let mut store = ThreadStore::default();
        let t0 = Instant::now();
        let first = answered(&mut store, &convo(&[("user", "a")]), t0);
        let next = answered(&mut store, &convo(&[("user", "a"), ("assistant", "A"), ("tool", "out"), ("user", "b")]), t0);
        assert!(next.reused && next.thread_id == first.thread_id);
        assert!(next.message.contains("[Tool result]\nout") && next.message.ends_with("b"), "{}", next.message);
    }

    #[test]
    fn tools_disqualify_iaedu() {
        assert!(supports_payload(&json!({ "messages": [] })));
        assert!(supports_payload(&json!({ "tools": [] })));
        assert!(!supports_payload(&json!({ "tools": [{ "type": "function" }] })));
    }
}
