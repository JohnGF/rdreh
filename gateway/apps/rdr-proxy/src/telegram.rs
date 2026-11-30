//! Telegram channel for provider-cache warnings, with inline keepalive buttons.
//!
//! Enabled when `LAYA_TELEGRAM_BOT_TOKEN` and `LAYA_TELEGRAM_CHAT_ID` are set in
//! the credential vault or environment. Use a bot dedicated to Laya: the
//! `getUpdates` long poll here conflicts with any other consumer of the same token.
//! Only updates from the configured chat are acted on.

use crate::prelude::*;
use crate::state::AppState;
use rdr_gateway::cache::sessions::SessionView;

const API: &str = "https://api.telegram.org";

pub(crate) struct Telegram {
    client: reqwest::Client,
    token: String,
    chat_id: String,
}

/// Inline keyboard as `(label, callback_data)` rows.
type Buttons = Vec<Vec<(String, String)>>;

impl Telegram {
    pub(crate) fn from_credentials(creds: &std::collections::HashMap<String, String>) -> Option<Self> {
        let get = |k: &str| creds.get(k).cloned().or_else(|| std::env::var(k).ok()).filter(|v| !v.trim().is_empty());
        Some(Self {
            // Long polls hold the connection for up to 50 s.
            client: reqwest::Client::builder().timeout(std::time::Duration::from_secs(70)).build().ok()?,
            token: get("LAYA_TELEGRAM_BOT_TOKEN")?,
            chat_id: get("LAYA_TELEGRAM_CHAT_ID")?,
        })
    }

    async fn call(&self, method: &str, body: Value) -> Result<Value, String> {
        let url = format!("{}/bot{}/{}", API, self.token, method);
        let resp = self.client.post(&url).json(&body).send().await.map_err(|e| e.without_url().to_string())?;
        let v: Value = resp.json().await.map_err(|e| e.without_url().to_string())?;
        if v.get("ok").and_then(|o| o.as_bool()) == Some(true) {
            Ok(v["result"].clone())
        } else {
            Err(v.get("description").and_then(|d| d.as_str()).unwrap_or("telegram error").to_string())
        }
    }

    fn keyboard(buttons: &Buttons) -> Value {
        json!({ "inline_keyboard": buttons.iter().map(|row| row.iter().map(|(text, data)| {
            json!({ "text": text, "callback_data": data })
        }).collect::<Vec<_>>()).collect::<Vec<_>>() })
    }

    /// Edits `notice` (a message id) in place, or sends a new message.
    /// Returns the message id now holding the text.
    pub(crate) async fn post(&self, notice: Option<&str>, text: &str, buttons: Buttons) -> Option<String> {
        if let Some(id) = notice.and_then(|n| n.parse::<i64>().ok()) {
            let edit = self
                .call("editMessageText", json!({
                    "chat_id": self.chat_id, "message_id": id, "text": text,
                    "reply_markup": Self::keyboard(&buttons),
                }))
                .await;
            match edit {
                Ok(_) => return Some(id.to_string()),
                // Unchanged text is not a failure; anything else falls back to a new message.
                Err(e) if e.contains("message is not modified") => return Some(id.to_string()),
                Err(e) => debug!("telegram edit failed, sending new message: {}", e),
            }
        }
        match self
            .call("sendMessage", json!({
                "chat_id": self.chat_id, "text": text, "reply_markup": Self::keyboard(&buttons),
            }))
            .await
        {
            Ok(m) => m.get("message_id").and_then(|i| i.as_i64()).map(|i| i.to_string()),
            Err(e) => {
                warn!("telegram sendMessage failed: {}", e);
                None
            }
        }
    }

    /// Long-polls for button presses and `/cache` commands until the process exits.
    pub(crate) async fn poll(self: std::sync::Arc<Self>, state: AppState) {
        let mut offset: i64 = 0;
        loop {
            let updates = self
                .call("getUpdates", json!({
                    "offset": offset, "timeout": 50,
                    "allowed_updates": ["callback_query", "message"],
                }))
                .await;
            let updates = match updates {
                Ok(Value::Array(u)) => u,
                Ok(_) => Vec::new(),
                Err(e) => {
                    warn!("telegram getUpdates failed: {}; retrying in 30s", e);
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    continue;
                }
            };
            for u in updates {
                if let Some(id) = u.get("update_id").and_then(|i| i.as_i64()) {
                    offset = offset.max(id + 1);
                }
                if let Some(cb) = u.get("callback_query") {
                    self.on_callback(&state, cb).await;
                } else if let Some(msg) = u.get("message") {
                    self.on_message(&state, msg).await;
                }
            }
        }
    }

    fn from_our_chat(&self, chat: Option<&Value>) -> bool {
        let id = chat.and_then(|c| c.get("id"));
        id.map(|i| match i {
            Value::Number(n) => n.to_string() == self.chat_id.trim(),
            Value::String(s) => s == self.chat_id.trim(),
            _ => false,
        })
        .unwrap_or(false)
    }

    async fn on_callback(&self, state: &AppState, cb: &Value) {
        let cb_id = cb.get("id").and_then(|i| i.as_str()).unwrap_or_default().to_string();
        if !self.from_our_chat(cb.pointer("/message/chat")) {
            warn!("telegram: ignored callback from another chat");
            return;
        }
        let data = cb.get("data").and_then(|d| d.as_str()).unwrap_or_default();
        let now = std::time::Instant::now();
        let result = match data.split(':').collect::<Vec<_>>().as_slice() {
            ["ka", id, n] => {
                let n = n.parse().unwrap_or(state.cache_watch.max_pings);
                state.cache_sessions.arm(id, n, now).map(|v| (v, format!("Keeping warm for {} ping(s)", n)))
            }
            ["rel", id] => state.cache_sessions.release(id, now).map(|v| (v, "Letting it expire".to_string())),
            _ => Err("unknown action"),
        };
        let answer = match &result {
            Ok((_, msg)) => msg.clone(),
            Err(e) => e.to_string(),
        };
        let _ = self.call("answerCallbackQuery", json!({ "callback_query_id": cb_id, "text": answer })).await;
        if let Ok((view, _)) = result {
            let (text, buttons) = render(&view, Event::Update, &state.cache_watch);
            let notice = self.post(view.notice.as_deref(), &text, buttons).await;
            state.cache_sessions.set_notice(&view.id, notice);
        }
    }

    async fn on_message(&self, state: &AppState, msg: &Value) {
        if !self.from_our_chat(msg.get("chat")) {
            return;
        }
        let text = msg.get("text").and_then(|t| t.as_str()).unwrap_or_default();
        if !text.starts_with("/cache") {
            return;
        }
        let views = state.cache_sessions.views(std::time::Instant::now());
        let body = if views.is_empty() {
            "No tracked cache sessions.".to_string()
        } else {
            views.iter().take(10).map(summary_line).collect::<Vec<_>>().join("\n")
        };
        let _ = self.call("sendMessage", json!({ "chat_id": self.chat_id, "text": body })).await;
    }
}

/// What happened to a session, for message wording.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Event {
    Warn,
    Pinged,
    PingFailed,
    Expired,
    /// The user pressed a button.
    Update,
}

pub(crate) fn countdown(secs: i64) -> String {
    let s = secs.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

fn ktok(n: u64) -> String {
    if n >= 1000 { format!("{}k", n / 1000) } else { n.to_string() }
}

pub(crate) fn summary_line(v: &SessionView) -> String {
    let left = match v.expires_in_secs {
        Some(s) if s >= 0 => format!("expires in {}", countdown(s)),
        Some(_) => "expired".to_string(),
        None => "no TTL".to_string(),
    };
    let ratio = v.hit_ratio.map(|r| format!(" · {:.0}% hit", r * 100.0)).unwrap_or_default();
    format!("{} · {} · {} cached · {}{}", v.label, v.model, ktok(v.prefix_tokens), left, ratio)
}

/// Message text and buttons for a session event.
pub(crate) fn render(v: &SessionView, event: Event, cfg: &rdr_gateway::cache::sessions::WatchConfig) -> (String, Buttons) {
    let head = match event {
        Event::Warn => "⏳ Prompt cache about to expire",
        Event::Pinged => "🔥 Kept warm",
        Event::PingFailed => "⚠️ Keepalive failed",
        Event::Expired => "❄️ Prompt cache expired",
        Event::Update if v.armed > 0 => "🔥 Keepalive armed",
        Event::Update => "💤 Letting it expire",
    };
    let mut text = format!("{}\n{}", head, summary_line(v));
    if v.pings_sent > 0 {
        text.push_str(&format!("\n{} ping(s) sent this idle stretch, {} armed", v.pings_sent, v.armed));
    }
    let mut buttons: Buttons = Vec::new();
    let live = v.expires_in_secs.is_some_and(|s| s > 0);
    match (live, v.keepalive_available, event) {
        (true, true, Event::Warn | Event::Pinged | Event::PingFailed | Event::Update) => {
            text.push_str("\nA keepalive bills a cache read of the prefix and no output.");
            let n = cfg.max_pings;
            buttons.push(vec![
                (format!("Keep warm ×{}", n), format!("ka:{}:{}", v.id, n)),
                ("Let expire".to_string(), format!("rel:{}", v.id)),
            ]);
        }
        (true, false, _) => {
            if let Some(why) = v.keepalive_blocker {
                text.push_str(&format!("\nNo keepalive: {}", why));
            }
        }
        _ => {}
    }
    (text, buttons)
}
